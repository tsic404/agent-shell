//! 单元测试夹具：私有 session bus + 按剧本应答的 portal mock。
//!
//! 与 `tests/acceptance` 的验收夹具同源（真实 `dbus-daemon`、真实 zbus 客户端
//! 路径），但不依赖验收 crate：unit tests 只在本 crate 内运行，证明 portal
//! 请求/响应、超时与清理走的是生产代码。

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::zvariant::{OwnedValue, Value};

pub const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// 私有 dbus-daemon：socket 落在 0700 临时目录，允许占用任意 well-known 名，
/// 关闭标准 service 激活，避免拉起宿主机真实 portal。
pub struct PrivateBus {
    addr: String,
    child: Child,
    _dir: tempfile::TempDir,
}

impl PrivateBus {
    pub fn start() -> Self {
        let dir = tempfile::tempdir().expect("dbus config dir");
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("restrict dbus sandbox permissions");
        let socket = dir.path().join("bus.sock");
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={socket}</listen>
  <policy context="default">
    <allow own="*"/>
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
  </policy>
  <limit name="max_incoming_bytes">10000000</limit>
</busconfig>
"#,
                socket = socket.display()
            ),
        )
        .expect("write dbus config");
        let mut child = Command::new("dbus-daemon")
            .args(["--nofork", "--print-address=1", "--config-file"])
            .arg(&config)
            .env("XDG_DATA_DIRS", dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is required for the headless unit fixture");
        let stdout = child.stdout.take().expect("piped stdout");
        let addr = read_address_line(stdout);
        assert!(
            addr.starts_with("unix:"),
            "dbus-daemon printed unexpected address: {addr:?}"
        );
        Self {
            addr,
            child,
            _dir: dir,
        }
    }

    pub async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("dbus-daemon address must parse")
            .build()
            .await
            .expect("connect to private session bus")
    }

    /// 在指定路径注册接口，返回承载它的连接（可继续占用服务名）。
    pub async fn serve<I>(&self, path: &str, iface: I) -> zbus::Connection
    where
        I: zbus::object_server::Interface + Send + Sync + 'static,
    {
        let server = self.connect().await;
        server
            .object_server()
            .at(path, iface)
            .await
            .expect("register mock interface");
        server
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        // SAFETY: `id()` 是存活子进程 PID，发 SIGTERM 无内存安全风险。
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

pub async fn claim(conn: &zbus::Connection, service: &str) {
    let name = zbus::names::WellKnownName::try_from(service).expect("valid bus name");
    conn.request_name(name).await.expect("claim service name");
}

fn read_address_line(stdout: std::process::ChildStdout) -> String {
    let mut reader = BufReader::new(stdout);
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0u8; 1];
        match reader.read_exact(&mut buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => panic!("read dbus-daemon address: {e}"),
        }
        bytes.push(buf[0]);
        if buf[0] == b'\n' {
            break;
        }
    }
    let line = String::from_utf8(bytes).expect("dbus-daemon address must be UTF-8");
    assert!(!line.is_empty(), "dbus-daemon printed no address line");
    line.trim_end_matches('\n').to_string()
}

fn sender_segment(header: &zbus::message::Header<'_>) -> String {
    header
        .sender()
        .map(|s| s.as_str().trim_start_matches(':').replace('.', "_"))
        .unwrap_or_else(|| "unknown".into())
}

fn request_path(
    options: &HashMap<String, OwnedValue>,
    header: &zbus::message::Header<'_>,
) -> String {
    let token = options
        .get("handle_token")
        .and_then(|v| String::try_from(v.clone()).ok())
        .unwrap_or_else(|| "agent-shell-test".into());
    format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        sender_segment(header),
        token
    )
}

fn value_string(value: &str) -> Value<'static> {
    Value::from(value.to_string())
}

fn owned_string(value: &str) -> OwnedValue {
    OwnedValue::try_from(value_string(value)).expect("owned string value")
}

fn results_with(key: &str, value: OwnedValue) -> HashMap<String, OwnedValue> {
    let mut results = HashMap::new();
    results.insert(key.to_owned(), value);
    results
}

/// 写一个单像素 PNG（`rgba` 为 RGBA8 字节），返回路径。
pub fn write_png(path: &std::path::Path, width: u32, height: u32, data: &[u8]) {
    let file = std::fs::File::create(path).expect("create png");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(data).expect("png data");
}

/// 编码一个 RGBA8 PNG 到内存。
pub fn encode_png(width: u32, height: u32, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(data).expect("png data");
    }
    bytes
}

/// 一个 2×1 非黑 RGBA PNG：左红右绿，供“成功截图”断言逐字节比较。
pub fn sample_png() -> Vec<u8> {
    encode_png(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255])
}

// ---------------------------------------------------------------------------
// portal Screenshot mock
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotBehavior {
    /// code 0 + `uri` 指向本次落盘的 PNG。
    Success,
    /// code 1（用户取消）。
    Cancel,
    /// code 0 但 results 无 `uri`。
    NoUri,
    /// code 0 但 `uri` 不是 file://。
    BadUri,
    /// 方法调用返回非权限类 D-Bus 错误（瞬态，可重试）。
    Error,
    /// 方法调用返回 AccessDenied（归一到 Permission，不重试）。
    AccessDenied,
    /// 方法返回 Request 路径但永不发 Response（授权窗无人应答）。
    Hang,
    /// 方法返回非规范 Request 路径，延迟后在返回路径上发成功 Response。
    WrongPathSuccess,
    /// 方法挂住；Request.Close 时才发 code 0（带一个真实落盘文件），供
    /// 守卫 Drop 的晚响应清理路径断言文件被删除。
    HangWithLateFile,
    /// 方法返回 Request 路径后挂住（确认界面在等用户），指定延时后以成功
    /// Response 完成——供「确认预算内确认同一请求」的正向断言。
    ConfirmAfter(Duration),
}

struct ShotState {
    behavior: Mutex<ShotBehavior>,
    interactive_behavior: Mutex<Option<ShotBehavior>>,
    png: Mutex<Vec<u8>>,
    root: PathBuf,
    calls: AtomicUsize,
    interactive_calls: AtomicUsize,
    request_closes: AtomicUsize,
    late_files: Mutex<Vec<PathBuf>>,
}

#[derive(Clone)]
pub struct ScreenshotMock {
    state: Arc<ShotState>,
}

impl ScreenshotMock {
    pub fn new(root: PathBuf, png: Vec<u8>) -> Self {
        Self {
            state: Arc::new(ShotState {
                behavior: Mutex::new(ShotBehavior::Success),
                interactive_behavior: Mutex::new(None),
                png: Mutex::new(png),
                root,
                calls: AtomicUsize::new(0),
                interactive_calls: AtomicUsize::new(0),
                request_closes: AtomicUsize::new(0),
                late_files: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn set_behavior(&self, behavior: ShotBehavior) {
        *self.state.behavior.lock().expect("shot behavior") = behavior;
    }

    pub fn set_interactive_behavior(&self, behavior: ShotBehavior) {
        *self
            .state
            .interactive_behavior
            .lock()
            .expect("shot behavior") = Some(behavior);
    }

    pub fn calls(&self) -> usize {
        self.state.calls.load(Ordering::SeqCst)
    }

    pub fn interactive_calls(&self) -> usize {
        self.state.interactive_calls.load(Ordering::SeqCst)
    }

    pub fn request_closes(&self) -> usize {
        self.state.request_closes.load(Ordering::SeqCst)
    }

    pub fn late_files(&self) -> Vec<PathBuf> {
        self.state.late_files.lock().expect("late files").clone()
    }

    fn png_path(&self, index: usize) -> PathBuf {
        let path = self.state.root.join(format!("shot-{index}.png"));
        std::fs::write(&path, self.state.png.lock().expect("shot png").clone())
            .expect("write mock portal png");
        path
    }

    fn late_png_path(&self, index: usize) -> PathBuf {
        let path = self.state.root.join(format!("late-{index}.png"));
        std::fs::write(&path, self.state.png.lock().expect("shot png").clone())
            .expect("write mock late png");
        self.state
            .late_files
            .lock()
            .expect("late files")
            .push(path.clone());
        path
    }
}

#[zbus::interface(name = "org.freedesktop.portal.Screenshot")]
impl ScreenshotMock {
    async fn screenshot(
        &self,
        _parent_window: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let index = self.state.calls.fetch_add(1, Ordering::SeqCst);
        let interactive = options
            .get("interactive")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(false);
        if interactive {
            self.state.interactive_calls.fetch_add(1, Ordering::SeqCst);
        }
        let behavior = if interactive {
            self.state
                .interactive_behavior
                .lock()
                .expect("shot behavior")
                .unwrap_or_else(|| *self.state.behavior.lock().expect("shot behavior"))
        } else {
            *self.state.behavior.lock().expect("shot behavior")
        };
        let path = request_path(&options, &header);
        let parsed = zbus::zvariant::OwnedObjectPath::try_from(path.clone())
            .map_err(|e| zbus::fdo::Error::Failed(format!("request path: {e}")));

        match behavior {
            ShotBehavior::Error => {
                return Err(zbus::fdo::Error::Failed(
                    "mock portal backend failure".into(),
                ))
            }
            ShotBehavior::AccessDenied => {
                return Err(zbus::fdo::Error::AccessDenied("mock denied".into()))
            }
            ShotBehavior::WrongPathSuccess => {
                let returned = format!("{path}_unexpected");
                register_shot_request(conn, &returned, &self.state, None).await?;
                let mock = self.clone();
                let conn = conn.clone();
                let emitted_path = returned.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let png = mock.png_path(index);
                    let uri = format!("file://{}", png.display());
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            emitted_path.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(0u32, results_with("uri", owned_string(&uri))),
                        )
                        .await;
                    finish_shot_request(&conn, &emitted_path).await;
                });
                return parsed_path(&returned);
            }
            ShotBehavior::ConfirmAfter(delay) => {
                // 复刻确认界面：方法立即返回 Request 路径，用户在确认预算内
                // 点击后才发成功 Response。
                register_shot_request(conn, &path, &self.state, None).await?;
                let mock = self.clone();
                let conn = conn.clone();
                let emitted_path = path.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let png = mock.png_path(index);
                    let uri = format!("file://{}", png.display());
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            emitted_path.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(0u32, results_with("uri", owned_string(&uri))),
                        )
                        .await;
                    finish_shot_request(&conn, &emitted_path).await;
                });
                return parsed_path(&path);
            }
            ShotBehavior::Hang => {
                register_shot_request(conn, &path, &self.state, None).await?;
                tokio::time::sleep(Duration::from_secs(3600)).await;
                return Err(zbus::fdo::Error::Failed("mock hang released".into()));
            }
            ShotBehavior::HangWithLateFile => {
                let png = self.late_png_path(index);
                register_shot_request(
                    conn,
                    &path,
                    &self.state,
                    Some(format!("file://{}", png.display())),
                )
                .await?;
                tokio::time::sleep(Duration::from_secs(3600)).await;
                return Err(zbus::fdo::Error::Failed("mock hang released".into()));
            }
            _ => {}
        }

        register_shot_request(conn, &path, &self.state, None).await?;
        let (code, results) = match behavior {
            ShotBehavior::Success => {
                let png = self.png_path(index);
                let uri = format!("file://{}", png.display());
                (0u32, results_with("uri", owned_string(&uri)))
            }
            ShotBehavior::Cancel => (1u32, HashMap::new()),
            ShotBehavior::NoUri => (0u32, HashMap::new()),
            ShotBehavior::BadUri => (
                0u32,
                results_with("uri", owned_string("https://example.com/x.png")),
            ),
            other => unreachable!("{other:?} handled above"),
        };
        conn.emit_signal(
            None::<&str>,
            path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(code, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(format!("emit Response: {e}")))?;
        finish_shot_request(conn, &path).await;
        parsed
    }
}

struct MockShotRequest {
    path: String,
    state: Arc<ShotState>,
    late_uri: Option<String>,
}

#[zbus::interface(name = "org.freedesktop.portal.Request")]
impl MockShotRequest {
    async fn close(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::object_server::ObjectServer,
    ) {
        self.state.request_closes.fetch_add(1, Ordering::SeqCst);
        if let Some(uri) = &self.late_uri {
            let _ = conn
                .emit_signal(
                    None::<&str>,
                    self.path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results_with("uri", owned_string(uri))),
                )
                .await;
        }
        let _ = server
            .remove::<MockShotRequest, _>(self.path.as_str())
            .await;
    }
}

async fn register_shot_request(
    conn: &zbus::Connection,
    path: &str,
    state: &Arc<ShotState>,
    late_uri: Option<String>,
) -> zbus::fdo::Result<()> {
    conn.object_server()
        .at(
            path,
            MockShotRequest {
                path: path.to_owned(),
                state: Arc::clone(state),
                late_uri,
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(format!("register screenshot request: {e}")))?;
    Ok(())
}

async fn finish_shot_request(conn: &zbus::Connection, path: &str) {
    let _ = conn
        .object_server()
        .remove::<MockShotRequest, _>(path)
        .await;
}

pub async fn serve_screenshot_portal(bus: &PrivateBus, mock: ScreenshotMock) -> zbus::Connection {
    let server = bus.serve(PORTAL_PATH, mock).await;
    claim(&server, PORTAL_SERVICE).await;
    server
}

// ---------------------------------------------------------------------------
// portal PermissionStore mock
// ---------------------------------------------------------------------------

pub const PERMISSION_STORE_SERVICE: &str = "org.freedesktop.impl.portal.PermissionStore";
const PERMISSION_STORE_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";

pub struct PermissionStoreMock {
    permissions: Mutex<HashMap<String, Vec<String>>>,
}

impl PermissionStoreMock {
    pub fn new(app_id: &str, permissions: &[&str]) -> Self {
        Self::with_entries(&[(app_id, permissions)])
    }

    pub fn with_entries(entries: &[(&str, &[&str])]) -> Self {
        let permissions = entries
            .iter()
            .map(|(app_id, perms)| {
                (
                    (*app_id).to_owned(),
                    perms.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                )
            })
            .collect();
        Self {
            permissions: Mutex::new(permissions),
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.PermissionStore")]
impl PermissionStoreMock {
    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }

    fn get_permission(
        &self,
        _table: String,
        _id: String,
        app_id: String,
    ) -> zbus::fdo::Result<Vec<String>> {
        self.permissions
            .lock()
            .expect("permission store mock")
            .get(&app_id)
            .cloned()
            .ok_or_else(|| zbus::fdo::Error::UnknownObject("No entry for screenshot".into()))
    }
}

pub async fn serve_permission_store(
    bus: &PrivateBus,
    mock: PermissionStoreMock,
) -> zbus::Connection {
    let server = bus.serve(PERMISSION_STORE_PATH, mock).await;
    claim(&server, PERMISSION_STORE_SERVICE).await;
    server
}

// ---------------------------------------------------------------------------
// portal ScreenCast mock
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScCreate {
    Ok,
    MismatchOk,
    Cancel,
    Error,
    AccessDenied,
    Hang,
    MissingSessionHandle,
    BadSessionHandle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScSelect {
    Ok,
    MismatchOk,
    Cancel,
    Error,
    AccessDenied,
    Hang,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScStart {
    Ok,
    OkNoStreams,
    OkBadStreams,
    MismatchOk,
    Cancel,
    Error,
    AccessDenied,
    Hang,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScOpen {
    Ok,
    Error,
    AccessDenied,
    Hang,
}

#[derive(Clone, Debug, Default)]
pub struct SeenOptions {
    pub create_session_handle_token: Option<String>,
    pub select_types: Option<u32>,
    pub select_multiple: Option<bool>,
    pub select_persist_mode: Option<u32>,
    pub select_restore_token: Option<String>,
    pub select_session_handle: Option<String>,
    pub start_session_handle: Option<String>,
}

struct ScState {
    create: Mutex<ScCreate>,
    select: Mutex<ScSelect>,
    start: Mutex<ScStart>,
    open: Mutex<ScOpen>,
    node_id: Mutex<u32>,
    new_restore_token: Mutex<Option<String>>,
    calls: AtomicUsize,
    create_calls: AtomicUsize,
    select_calls: AtomicUsize,
    start_calls: AtomicUsize,
    open_calls: AtomicUsize,
    request_closes: AtomicUsize,
    session_closes: AtomicUsize,
    sessions_created: AtomicUsize,
    seen: Mutex<SeenOptions>,
}

#[derive(Clone)]
pub struct ScreenCastMock {
    state: Arc<ScState>,
}

impl ScreenCastMock {
    pub fn new() -> Self {
        Self {
            state: Arc::new(ScState {
                create: Mutex::new(ScCreate::Ok),
                select: Mutex::new(ScSelect::Ok),
                start: Mutex::new(ScStart::Ok),
                open: Mutex::new(ScOpen::Ok),
                node_id: Mutex::new(42),
                new_restore_token: Mutex::new(None),
                calls: AtomicUsize::new(0),
                create_calls: AtomicUsize::new(0),
                select_calls: AtomicUsize::new(0),
                start_calls: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                request_closes: AtomicUsize::new(0),
                session_closes: AtomicUsize::new(0),
                sessions_created: AtomicUsize::new(0),
                seen: Mutex::new(SeenOptions::default()),
            }),
        }
    }

    pub fn set_create(&self, behavior: ScCreate) {
        *self.state.create.lock().expect("create behavior") = behavior;
    }

    pub fn set_select(&self, behavior: ScSelect) {
        *self.state.select.lock().expect("select behavior") = behavior;
    }

    pub fn set_start(&self, behavior: ScStart) {
        *self.state.start.lock().expect("start behavior") = behavior;
    }

    pub fn set_open(&self, behavior: ScOpen) {
        *self.state.open.lock().expect("open behavior") = behavior;
    }

    pub fn set_node_id(&self, node_id: u32) {
        *self.state.node_id.lock().expect("node id") = node_id;
    }

    pub fn set_new_restore_token(&self, token: Option<&str>) {
        *self.state.new_restore_token.lock().expect("restore token") = token.map(str::to_owned);
    }

    pub fn calls(&self) -> usize {
        self.state.calls.load(Ordering::SeqCst)
    }

    pub fn create_calls(&self) -> usize {
        self.state.create_calls.load(Ordering::SeqCst)
    }

    pub fn select_calls(&self) -> usize {
        self.state.select_calls.load(Ordering::SeqCst)
    }

    pub fn start_calls(&self) -> usize {
        self.state.start_calls.load(Ordering::SeqCst)
    }

    pub fn open_calls(&self) -> usize {
        self.state.open_calls.load(Ordering::SeqCst)
    }

    pub fn request_closes(&self) -> usize {
        self.state.request_closes.load(Ordering::SeqCst)
    }

    pub fn session_closes(&self) -> usize {
        self.state.session_closes.load(Ordering::SeqCst)
    }

    pub fn sessions_created(&self) -> usize {
        self.state.sessions_created.load(Ordering::SeqCst)
    }

    pub fn seen(&self) -> SeenOptions {
        self.state.seen.lock().expect("seen options").clone()
    }

    fn session_path(&self, sender: &str) -> String {
        let index = self.state.sessions_created.fetch_add(1, Ordering::SeqCst) + 1;
        format!("/org/freedesktop/portal/desktop/session/{sender}/agent_shell_test_{index}")
    }

    fn stream_results(&self, token: Option<&str>) -> HashMap<String, OwnedValue> {
        let node_id = *self.state.node_id.lock().expect("node id");
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = vec![(node_id, HashMap::new())];
        let mut results = results_with(
            "streams",
            OwnedValue::try_from(Value::from(streams)).expect("streams value"),
        );
        if let Some(token) = token {
            results.insert("restore_token".into(), owned_string(token));
        }
        results
    }
}

impl Default for ScreenCastMock {
    fn default() -> Self {
        Self::new()
    }
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl ScreenCastMock {
    async fn create_session(
        &self,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        self.state.create_calls.fetch_add(1, Ordering::SeqCst);
        self.state
            .seen
            .lock()
            .expect("seen options")
            .create_session_handle_token = options
            .get("session_handle_token")
            .and_then(|v| String::try_from(v.clone()).ok());
        let path = request_path(&options, &header);
        let sender = sender_segment(&header);
        let behavior = *self.state.create.lock().expect("create behavior");
        match behavior {
            ScCreate::Error => {
                return Err(zbus::fdo::Error::Failed(
                    "mock CreateSession failure".into(),
                ))
            }
            ScCreate::AccessDenied => {
                return Err(zbus::fdo::Error::AccessDenied(
                    "mock CreateSession denied".into(),
                ))
            }
            ScCreate::Hang => {
                register_sc_request(conn, &path, &self.state).await?;
                return parsed_path(&path);
            }
            ScCreate::MismatchOk => {
                let returned = format!("{path}_mismatch");
                register_sc_request(conn, &returned, &self.state).await?;
                let mock = self.clone();
                let conn = conn.clone();
                let emitted = returned.clone();
                let sender = sender.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let session = mock.session_path(&sender);
                    register_sc_session(&conn, &session, &mock.state).await.ok();
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            emitted.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(0u32, results_with("session_handle", owned_string(&session))),
                        )
                        .await;
                    finish_sc_request(&conn, &emitted, &mock.state).await;
                });
                return parsed_path(&returned);
            }
            _ => {}
        }
        register_sc_request(conn, &path, &self.state).await?;
        let results = match behavior {
            ScCreate::Cancel => {
                emit_sc_response(conn, &path, 1, HashMap::new()).await?;
                // Request 保持注册：客户端收尾的 Close 仍可命中并计数。
                return parsed_path(&path);
            }
            ScCreate::MissingSessionHandle => HashMap::new(),
            ScCreate::BadSessionHandle => {
                results_with("session_handle", owned_string("not-a-path"))
            }
            ScCreate::Ok => {
                let session = self.session_path(&sender);
                register_sc_session(conn, &session, &self.state).await?;
                results_with("session_handle", owned_string(&session))
            }
            other => unreachable!("{other:?} handled above"),
        };
        emit_sc_response(conn, &path, 0, results).await?;
        finish_sc_request(conn, &path, &self.state).await;
        parsed_path(&path)
    }

    async fn select_sources(
        &self,
        session_handle: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        self.state.select_calls.fetch_add(1, Ordering::SeqCst);
        {
            let mut seen = self.state.seen.lock().expect("seen options");
            seen.select_session_handle = Some(session_handle.as_str().to_owned());
            seen.select_types = options
                .get("types")
                .and_then(|v| u32::try_from(v.clone()).ok());
            seen.select_multiple = options
                .get("multiple")
                .and_then(|v| bool::try_from(v.clone()).ok());
            seen.select_persist_mode = options
                .get("persist_mode")
                .and_then(|v| u32::try_from(v.clone()).ok());
            seen.select_restore_token = options
                .get("restore_token")
                .and_then(|v| String::try_from(v.clone()).ok());
        }
        let path = request_path(&options, &header);
        let behavior = *self.state.select.lock().expect("select behavior");
        match behavior {
            ScSelect::Error => {
                return Err(zbus::fdo::Error::Failed(
                    "mock SelectSources failure".into(),
                ))
            }
            ScSelect::AccessDenied => {
                return Err(zbus::fdo::Error::AccessDenied(
                    "mock SelectSources denied".into(),
                ))
            }
            ScSelect::Hang => {
                register_sc_request(conn, &path, &self.state).await?;
                return parsed_path(&path);
            }
            ScSelect::MismatchOk => {
                let returned = format!("{path}_mismatch");
                register_sc_request(conn, &returned, &self.state).await?;
                let mock = self.clone();
                let conn = conn.clone();
                let emitted = returned.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            emitted.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(0u32, HashMap::<String, OwnedValue>::new()),
                        )
                        .await;
                    finish_sc_request(&conn, &emitted, &mock.state).await;
                });
                return parsed_path(&returned);
            }
            ScSelect::Ok | ScSelect::Cancel => {}
        }
        register_sc_request(conn, &path, &self.state).await?;
        match behavior {
            ScSelect::Cancel => emit_sc_response(conn, &path, 1, HashMap::new()).await?,
            ScSelect::Ok => {
                emit_sc_response(conn, &path, 0, HashMap::new()).await?;
                finish_sc_request(conn, &path, &self.state).await;
            }
            other => unreachable!("{other:?} handled above"),
        }
        parsed_path(&path)
    }

    async fn start(
        &self,
        session_handle: zbus::zvariant::ObjectPath<'_>,
        _parent_window: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        self.state.start_calls.fetch_add(1, Ordering::SeqCst);
        self.state
            .seen
            .lock()
            .expect("seen options")
            .start_session_handle = Some(session_handle.as_str().to_owned());
        let path = request_path(&options, &header);
        let behavior = *self.state.start.lock().expect("start behavior");
        match behavior {
            ScStart::Error => return Err(zbus::fdo::Error::Failed("mock Start failure".into())),
            ScStart::AccessDenied => {
                return Err(zbus::fdo::Error::AccessDenied("mock Start denied".into()))
            }
            ScStart::Hang => {
                register_sc_request(conn, &path, &self.state).await?;
                return parsed_path(&path);
            }
            ScStart::MismatchOk => {
                let returned = format!("{path}_mismatch");
                register_sc_request(conn, &returned, &self.state).await?;
                let mock = self.clone();
                let conn = conn.clone();
                let emitted = returned.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let results = mock.stream_results(
                        mock.state
                            .new_restore_token
                            .lock()
                            .expect("restore token")
                            .as_deref(),
                    );
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            emitted.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(0u32, results),
                        )
                        .await;
                    finish_sc_request(&conn, &emitted, &mock.state).await;
                });
                return parsed_path(&returned);
            }
            _ => {}
        }
        register_sc_request(conn, &path, &self.state).await?;
        match behavior {
            ScStart::Cancel => {
                emit_sc_response(conn, &path, 1, HashMap::new()).await?;
                return parsed_path(&path);
            }
            ScStart::Ok => {
                let token = self
                    .state
                    .new_restore_token
                    .lock()
                    .expect("restore token")
                    .clone();
                emit_sc_response(conn, &path, 0, self.stream_results(token.as_deref())).await?
            }
            ScStart::OkNoStreams => emit_sc_response(conn, &path, 0, HashMap::new()).await?,
            ScStart::OkBadStreams => {
                let results = results_with("streams", owned_string("not-array"));
                emit_sc_response(conn, &path, 0, results).await?
            }
            other => unreachable!("{other:?} handled above"),
        }
        finish_sc_request(conn, &path, &self.state).await;
        parsed_path(&path)
    }

    #[zbus(name = "OpenPipeWireRemote")]
    async fn open_pipewire_remote(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        self.state.open_calls.fetch_add(1, Ordering::SeqCst);
        let behavior = *self.state.open.lock().expect("open behavior");
        match behavior {
            ScOpen::Ok => {
                let (socket, _peer) = std::os::unix::net::UnixStream::pair()
                    .map_err(|e| zbus::fdo::Error::Failed(format!("socketpair: {e}")))?;
                let fd: std::os::fd::OwnedFd = socket.into();
                Ok(zbus::zvariant::OwnedFd::from(fd))
            }
            ScOpen::Error => Err(zbus::fdo::Error::Failed(
                "mock OpenPipeWireRemote failure".into(),
            )),
            ScOpen::AccessDenied => Err(zbus::fdo::Error::AccessDenied(
                "mock OpenPipeWireRemote denied".into(),
            )),
            ScOpen::Hang => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Err(zbus::fdo::Error::Failed("mock hang released".into()))
            }
        }
    }
}

fn parsed_path(path: &str) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
    zbus::zvariant::OwnedObjectPath::try_from(path.to_owned())
        .map_err(|e| zbus::fdo::Error::Failed(format!("request path: {e}")))
}

async fn emit_sc_response(
    conn: &zbus::Connection,
    path: &str,
    code: u32,
    results: HashMap<String, OwnedValue>,
) -> zbus::fdo::Result<()> {
    conn.emit_signal(
        None::<&str>,
        path,
        "org.freedesktop.portal.Request",
        "Response",
        &(code, results),
    )
    .await
    .map_err(|e| zbus::fdo::Error::Failed(format!("emit Response: {e}")))
}

struct MockScRequest {
    path: String,
    state: Arc<ScState>,
}

#[zbus::interface(name = "org.freedesktop.portal.Request")]
impl MockScRequest {
    async fn close(&self, #[zbus(object_server)] server: &zbus::object_server::ObjectServer) {
        self.state.request_closes.fetch_add(1, Ordering::SeqCst);
        let _ = server.remove::<MockScRequest, _>(self.path.as_str()).await;
    }
}

struct MockScSession {
    path: String,
    state: Arc<ScState>,
    open: AtomicBool,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl MockScSession {
    async fn close(&self, #[zbus(object_server)] server: &zbus::object_server::ObjectServer) {
        if self.open.swap(false, Ordering::SeqCst) {
            self.state.session_closes.fetch_add(1, Ordering::SeqCst);
        }
        let _ = server.remove::<MockScSession, _>(self.path.as_str()).await;
    }
}

async fn register_sc_request(
    conn: &zbus::Connection,
    path: &str,
    state: &Arc<ScState>,
) -> zbus::fdo::Result<()> {
    conn.object_server()
        .at(
            path,
            MockScRequest {
                path: path.to_owned(),
                state: Arc::clone(state),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(format!("register screencast request: {e}")))?;
    Ok(())
}

async fn finish_sc_request(conn: &zbus::Connection, path: &str, _state: &ScState) {
    let _ = conn.object_server().remove::<MockScRequest, _>(path).await;
}

async fn register_sc_session(
    conn: &zbus::Connection,
    path: &str,
    state: &Arc<ScState>,
) -> zbus::fdo::Result<()> {
    conn.object_server()
        .at(
            path,
            MockScSession {
                path: path.to_owned(),
                state: Arc::clone(state),
                open: AtomicBool::new(true),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(format!("register screencast session: {e}")))?;
    Ok(())
}

pub async fn serve_screencast_portal(bus: &PrivateBus, mock: ScreenCastMock) -> zbus::Connection {
    let server = bus.serve(PORTAL_PATH, mock).await;
    claim(&server, PORTAL_SERVICE).await;
    server
}
