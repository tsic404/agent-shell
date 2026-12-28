//! 测试专用设施：独立私有 D-Bus session bus 与最小 Wayland 假服务端。
//!
//! 生产代码无任何引用；仅 `#[cfg(test)]` 编译。私有总线避免依赖（或污染）
//! 测试机的真实 session/system bus；假 Wayland 服务端让 Treeland 协议绑定
//! 路径无需真实合成器即可覆盖。

#![cfg(any(test, feature = "test-support"))]

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// 进程级环境变量锁：本 crate 内所有改动环境变量的用例共享同一把锁。
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

/// 临时设置环境变量，Drop 时恢复原值。
pub struct EnvGuard {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    pub fn set(vars: &[(&str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for (key, value) in vars {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            match previous {
                Some(value) => std::env::set_var(&key, value),
                None => std::env::remove_var(&key),
            }
        }
    }
}

/// 独立私有 session bus（`dbus-daemon --session --print-address`）。
pub struct TestBus {
    pub addr: String,
    child: std::process::Child,
}

impl TestBus {
    pub async fn start() -> Self {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for DDE tests");
        let stdout = child.stdout.take().expect("piped stdout");
        let addr = read_address_line(stdout);
        assert!(
            addr.starts_with("unix:"),
            "dbus-daemon printed unexpected address: {addr:?}"
        );
        Self { addr, child }
    }

    pub async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("dbus-daemon address must parse")
            .build()
            .await
            .expect("connect to private session bus")
    }

    /// 在私有总线上注册一个接口对象并申请 well-known 名（服务端连接）。
    pub async fn serve<I>(&self, name: &str, path: &str, iface: I) -> zbus::Connection
    where
        I: zbus::object_server::Interface + 'static,
    {
        let conn = self.connect().await;
        conn.object_server()
            .at(path, iface)
            .await
            .expect("register interface on private bus");
        claim_name(&conn, name).await;
        conn
    }
}

/// 在既有连接上申请 well-known 名。
pub async fn claim_name(conn: &zbus::Connection, name: &str) {
    use zbus::names::WellKnownName;
    let parsed = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
    conn.request_name(parsed)
        .await
        .unwrap_or_else(|e| panic!("claim {name}: {e}"));
}

impl Drop for TestBus {
    fn drop(&mut self) {
        // SIGTERM（非 SIGKILL）让 dbus-daemon 走正常退出路径并 unlink 其
        // /tmp/dbus-* socket，避免 stale 文件累积。
        // SAFETY: `child.id()` 是存活的子进程 PID，发 SIGTERM 无内存安全风险。
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

/// 逐字节读地址行（`--print-address=1` 恰好一行）。
fn read_address_line(stdout: std::process::ChildStdout) -> String {
    let mut reader = std::io::BufReader::new(stdout);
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

/// Wayland 服务端创建对象的 id 起点（客户端 id 均小于该值）。
pub const SERVER_ID_START: u32 = 0xff00_0000;

/// 假 Treeland toplevel 的初始属性（seed 或 `Open` 命令）。
#[derive(Clone, Debug)]
pub struct FakeToplevel {
    pub identifier: Option<u32>,
    pub title: String,
    pub app_id: String,
    pub pid: Option<u32>,
    pub states: Vec<u8>,
}

impl FakeToplevel {
    pub fn new(identifier: Option<u32>, title: &str, app_id: &str, pid: Option<u32>) -> Self {
        Self {
            identifier,
            title: title.to_string(),
            app_id: app_id.to_string(),
            pid,
            states: Vec::new(),
        }
    }
}

/// 假服务端向客户端注入的事件命令（在下一次 `wl_display.sync` 前写出）。
#[derive(Clone, Debug)]
pub enum FakeTreelandCommand {
    SetTitle { handle: u32, title: String },
    SetState { handle: u32, states: Vec<u8> },
    Close { handle: u32 },
    Open(FakeToplevel),
}

/// 假服务端记录到的客户端请求（断言操作用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeTreelandRequest {
    Activate { handle: u32, seat: u32 },
    SetMaximized { handle: u32 },
    UnsetMaximized { handle: u32 },
    SetMinimized { handle: u32 },
    UnsetMinimized { handle: u32 },
    Close { handle: u32 },
    Destroy { handle: u32 },
}

struct FakeShared {
    commands: Vec<FakeTreelandCommand>,
    requests: Vec<FakeTreelandRequest>,
    activate_effect: bool,
    close_on_state_request: bool,
}

impl Default for FakeShared {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            requests: Vec::new(),
            activate_effect: true,
            close_on_state_request: false,
        }
    }
}

/// 测试控制柄：注入事件并读取记录到的请求。
#[derive(Clone)]
pub struct FakeTreelandController {
    shared: Arc<Mutex<FakeShared>>,
}

impl FakeTreelandController {
    /// seed `index` 对应的 handle 对象 id（`probe` 绑定时服务端按序分配）。
    pub fn seed_handle(index: usize) -> u32 {
        SERVER_ID_START + index as u32
    }

    pub fn set_title(&self, handle: u32, title: &str) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commands
            .push(FakeTreelandCommand::SetTitle {
                handle,
                title: title.to_string(),
            });
    }

    pub fn set_state(&self, handle: u32, states: &[u8]) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commands
            .push(FakeTreelandCommand::SetState {
                handle,
                states: states.to_vec(),
            });
    }

    pub fn close(&self, handle: u32) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commands
            .push(FakeTreelandCommand::Close { handle });
    }

    pub fn open(&self, toplevel: FakeToplevel) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commands
            .push(FakeTreelandCommand::Open(toplevel));
    }

    /// 关闭 activate 的状态变更效果，用于验证读回失败路径。
    pub fn set_activate_effect(&self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .activate_effect = enabled;
    }

    /// 收到状态类请求时直接关闭目标窗口（不改变状态），用于验证目标消失
    /// 不得被判为状态操作成功（C-035）。
    pub fn set_close_on_state_request(&self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close_on_state_request = enabled;
    }

    pub fn take_requests(&self) -> Vec<FakeTreelandRequest> {
        std::mem::take(
            &mut self
                .shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .requests,
        )
    }
}

/// 启动假 Wayland 服务端并完成 `WaylandDisplayServer` 初始化。
///
/// 广播的 globals 由调用方给定（接口名 + 公布版本）；`seeds` 非空且
/// 客户端绑定 `treeland_foreign_toplevel_manager_v1` 时，服务端按协议
/// 发送初始 toplevel 事件，并响应 handle 上的窗口操作请求。服务端线程
/// 随连接关闭自行退出。
///
/// `globals` 的版本号可为 0：客户端按 `1..=N` 绑定时会得到 BindError，
/// 用于覆盖「协议未公布可用版本」的回退分支。
pub fn fake_wayland(globals: Vec<(&'static str, u32)>) -> WaylandDisplayServer {
    fake_treeland(globals, Vec::new()).0
}

/// 与 [`fake_wayland`] 相同，但额外返回控制柄以注入事件/读取请求。
pub fn fake_treeland(
    globals: Vec<(&'static str, u32)>,
    seeds: Vec<FakeToplevel>,
) -> (WaylandDisplayServer, FakeTreelandController) {
    let (client, server) = UnixStream::pair().expect("wayland socketpair");
    let shared = Arc::new(Mutex::new(FakeShared::default()));
    let controller = FakeTreelandController {
        shared: Arc::clone(&shared),
    };
    std::thread::spawn(move || serve_wayland(server, globals, seeds, shared));
    let conn = wayland_client::Connection::from_socket(client)
        .expect("wayland client connection from socketpair");
    let display =
        WaylandDisplayServer::connect_with(conn).expect("registry init on fake wayland display");
    (display, controller)
}

/// 监听真实 Unix socket 的假 Wayland 服务端，返回 socket 路径供
/// `WAYLAND_DISPLAY` 指向它。
///
/// 与 socketpair 版的差别在于客户端必须经公开连接入口
/// （`WaylandDisplayServer::connect` / `DdeCompositor::connect`）真实连接，
/// 用于覆盖「版本准入 → 连接 → 绑定」的完整装配路径；Drop 时删除 socket 文件。
pub struct FakeWaylandEndpoint {
    path: PathBuf,
    controller: FakeTreelandController,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeWaylandEndpoint {
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn path_string(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    pub fn controller(&self) -> FakeTreelandController {
        self.controller.clone()
    }
}

impl Drop for FakeWaylandEndpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}

static ENDPOINT_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 与 [`fake_treeland`] 相同，但经真实 Unix socket 监听提供连接。
///
/// socket 放在系统临时目录根下，让路径长度留在 `sun_path` 上限内。
pub fn fake_wayland_endpoint(
    globals: Vec<(&'static str, u32)>,
    seeds: Vec<FakeToplevel>,
) -> FakeWaylandEndpoint {
    let seq = ENDPOINT_SEQ.fetch_add(1, Ordering::SeqCst);
    let path =
        std::env::temp_dir().join(format!("agent-shell-wl-{}-{seq}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind fake wayland socket");
    let shared = Arc::new(Mutex::new(FakeShared::default()));
    let controller = FakeTreelandController {
        shared: Arc::clone(&shared),
    };
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("fake wayland listener must support nonblocking mode");
        while !thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .expect("accepted stream must support blocking mode");
                    serve_wayland(stream, globals.clone(), seeds.clone(), Arc::clone(&shared));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    FakeWaylandEndpoint {
        path,
        controller,
        stop,
    }
}

struct FakeHandle {
    object_id: u32,
    identifier: Option<u32>,
    title: String,
    app_id: String,
    pid: Option<u32>,
    states: Vec<u8>,
    alive: bool,
}

fn serve_wayland(
    mut sock: UnixStream,
    globals: Vec<(&'static str, u32)>,
    seeds: Vec<FakeToplevel>,
    shared: Arc<Mutex<FakeShared>>,
) {
    let mut registry_id: Option<u32> = None;
    let mut manager_id: Option<u32> = None;
    let mut handles: Vec<FakeHandle> = Vec::new();
    let mut next_handle_id = SERVER_ID_START;
    loop {
        let Some((object, opcode, body)) = read_wire_message(&mut sock) else {
            return;
        };
        if Some(object) == registry_id {
            if opcode == 0 {
                let Some((iface, next)) = read_wire_string(&body, 4) else {
                    return;
                };
                let Some(new_id) = read_u32(&body, next + 4) else {
                    return;
                };
                if iface == "treeland_foreign_toplevel_manager_v1" {
                    manager_id = Some(new_id);
                    for seed in &seeds {
                        let handle = FakeHandle {
                            object_id: next_handle_id,
                            identifier: seed.identifier,
                            title: seed.title.clone(),
                            app_id: seed.app_id.clone(),
                            pid: seed.pid,
                            states: seed.states.clone(),
                            alive: true,
                        };
                        next_handle_id += 1;
                        write_wire_message(&mut sock, new_id, 0, &handle.object_id.to_ne_bytes());
                        write_handle_initial(&mut sock, &handle);
                        handles.push(handle);
                    }
                }
            }
            continue;
        }
        match (object, opcode) {
            // wl_display.sync(new_id) → 先刷新注入事件，再回 wl_callback.done
            (1, 0) => {
                flush_commands(
                    &mut sock,
                    &shared,
                    &mut handles,
                    &mut next_handle_id,
                    manager_id,
                );
                let Some(id) = read_u32(&body, 0) else { return };
                write_wire_message(&mut sock, id, 0, &0u32.to_ne_bytes());
            }
            // wl_display.get_registry(new_id) → N × wl_registry.global
            (1, 1) => {
                let Some(id) = read_u32(&body, 0) else { return };
                registry_id = Some(id);
                for (index, (iface, version)) in globals.iter().enumerate() {
                    let mut payload = Vec::new();
                    payload.extend_from_slice(&(index as u32 + 1).to_ne_bytes());
                    put_wire_string(&mut payload, iface);
                    payload.extend_from_slice(&version.to_ne_bytes());
                    write_wire_message(&mut sock, id, 0, &payload);
                }
            }
            _ => {
                if let Some(handle) = handles
                    .iter_mut()
                    .find(|h| h.object_id == object && h.alive)
                {
                    handle_handle_request(&mut sock, &shared, handle, opcode, &body);
                }
            }
        }
    }
}

fn write_handle_initial(sock: &mut UnixStream, handle: &FakeHandle) {
    if let Some(pid) = handle.pid {
        write_wire_message(sock, handle.object_id, 0, &pid.to_ne_bytes());
    }
    let mut payload = Vec::new();
    put_wire_string(&mut payload, &handle.title);
    write_wire_message(sock, handle.object_id, 1, &payload);
    let mut payload = Vec::new();
    put_wire_string(&mut payload, &handle.app_id);
    write_wire_message(sock, handle.object_id, 2, &payload);
    if let Some(identifier) = handle.identifier {
        write_wire_message(sock, handle.object_id, 3, &identifier.to_ne_bytes());
    }
    send_handle_state(sock, handle);
}

/// state(array) + done：原子提交一组状态位。
fn send_handle_state(sock: &mut UnixStream, handle: &FakeHandle) {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(handle.states.len() as u32).to_ne_bytes());
    payload.extend_from_slice(&handle.states);
    while payload.len() % 4 != 0 {
        payload.push(0);
    }
    write_wire_message(sock, handle.object_id, 6, &payload);
    write_wire_message(sock, handle.object_id, 7, &[]);
}

fn handle_handle_request(
    sock: &mut UnixStream,
    shared: &Arc<Mutex<FakeShared>>,
    handle: &mut FakeHandle,
    opcode: u16,
    body: &[u8],
) {
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    if guard.close_on_state_request && matches!(opcode, 0..=4) {
        guard.requests.push(match opcode {
            0 => FakeTreelandRequest::SetMaximized {
                handle: handle.object_id,
            },
            1 => FakeTreelandRequest::UnsetMaximized {
                handle: handle.object_id,
            },
            2 => FakeTreelandRequest::SetMinimized {
                handle: handle.object_id,
            },
            3 => FakeTreelandRequest::UnsetMinimized {
                handle: handle.object_id,
            },
            _ => FakeTreelandRequest::Activate {
                handle: handle.object_id,
                seat: read_u32(body, 0).unwrap_or(0),
            },
        });
        handle.alive = false;
        write_wire_message(sock, handle.object_id, 8, &[]);
        return;
    }
    match opcode {
        0 => {
            guard.requests.push(FakeTreelandRequest::SetMaximized {
                handle: handle.object_id,
            });
            handle.states = vec![0];
            send_handle_state(sock, handle);
        }
        1 => {
            guard.requests.push(FakeTreelandRequest::UnsetMaximized {
                handle: handle.object_id,
            });
            handle.states.clear();
            send_handle_state(sock, handle);
        }
        2 => {
            guard.requests.push(FakeTreelandRequest::SetMinimized {
                handle: handle.object_id,
            });
            handle.states = vec![1];
            send_handle_state(sock, handle);
        }
        3 => {
            guard.requests.push(FakeTreelandRequest::UnsetMinimized {
                handle: handle.object_id,
            });
            handle.states.clear();
            send_handle_state(sock, handle);
        }
        4 => {
            let seat = read_u32(body, 0).unwrap_or(0);
            guard.requests.push(FakeTreelandRequest::Activate {
                handle: handle.object_id,
                seat,
            });
            if guard.activate_effect && !handle.states.contains(&2) {
                handle.states.push(2);
            }
            send_handle_state(sock, handle);
        }
        5 => {
            guard.requests.push(FakeTreelandRequest::Close {
                handle: handle.object_id,
            });
            handle.alive = false;
            write_wire_message(sock, handle.object_id, 8, &[]);
        }
        7 => {
            guard.requests.push(FakeTreelandRequest::Destroy {
                handle: handle.object_id,
            });
            handle.alive = false;
        }
        _ => {}
    }
}

fn flush_commands(
    sock: &mut UnixStream,
    shared: &Arc<Mutex<FakeShared>>,
    handles: &mut Vec<FakeHandle>,
    next_handle_id: &mut u32,
    manager_id: Option<u32>,
) {
    let commands: Vec<FakeTreelandCommand> = {
        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut guard.commands)
    };
    for command in commands {
        match command {
            FakeTreelandCommand::SetTitle { handle, title } => {
                if let Some(h) = handles
                    .iter_mut()
                    .find(|h| h.object_id == handle && h.alive)
                {
                    h.title = title;
                    let mut payload = Vec::new();
                    put_wire_string(&mut payload, &h.title);
                    write_wire_message(sock, h.object_id, 1, &payload);
                    write_wire_message(sock, h.object_id, 7, &[]);
                }
            }
            FakeTreelandCommand::SetState { handle, states } => {
                if let Some(h) = handles
                    .iter_mut()
                    .find(|h| h.object_id == handle && h.alive)
                {
                    h.states = states;
                    send_handle_state(sock, h);
                }
            }
            FakeTreelandCommand::Close { handle } => {
                if let Some(h) = handles
                    .iter_mut()
                    .find(|h| h.object_id == handle && h.alive)
                {
                    h.alive = false;
                    write_wire_message(sock, h.object_id, 8, &[]);
                }
            }
            FakeTreelandCommand::Open(seed) => {
                let Some(manager) = manager_id else { continue };
                let handle = FakeHandle {
                    object_id: *next_handle_id,
                    identifier: seed.identifier,
                    title: seed.title,
                    app_id: seed.app_id,
                    pid: seed.pid,
                    states: seed.states,
                    alive: true,
                };
                *next_handle_id += 1;
                write_wire_message(sock, manager, 0, &handle.object_id.to_ne_bytes());
                write_handle_initial(sock, &handle);
                handles.push(handle);
            }
        }
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}

/// 读 wayland wire 字符串（len 含 NUL，数据按 4 字节对齐填充）。
fn read_wire_string(bytes: &[u8], offset: usize) -> Option<(String, usize)> {
    let len = read_u32(bytes, offset)? as usize;
    if len == 0 {
        return None;
    }
    let start = offset + 4;
    let raw = bytes.get(start..start + len)?;
    let text = std::str::from_utf8(&raw[..len - 1]).ok()?.to_string();
    let next = start + len.div_ceil(4) * 4;
    Some((text, next))
}

fn read_exact_or_eof(sock: &mut UnixStream, buf: &mut [u8]) -> bool {
    let mut read = 0;
    while read < buf.len() {
        match sock.read(&mut buf[read..]) {
            Ok(0) => return false,
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    true
}

/// 读一条 Wayland wire 消息：头 8 字节（object u32 / size u16 / opcode u16）。
fn read_wire_message(sock: &mut UnixStream) -> Option<(u32, u16, Vec<u8>)> {
    let mut header = [0u8; 8];
    if !read_exact_or_eof(sock, &mut header) {
        return None;
    }
    // wire 头第二个 u32 = `(size << 16) | opcode`（wayland-backend rs/wire.rs）：
    // 小端下 opcode 位于 4..6、size 位于 6..8。
    let object = u32::from_ne_bytes(header[0..4].try_into().expect("object id bytes"));
    let opcode = u16::from_ne_bytes(header[4..6].try_into().expect("opcode bytes"));
    let size = u16::from_ne_bytes(header[6..8].try_into().expect("size bytes")) as usize;
    if size < 8 {
        return None;
    }
    let mut body = vec![0u8; size - 8];
    if !body.is_empty() && !read_exact_or_eof(sock, &mut body) {
        return None;
    }
    Some((object, opcode, body))
}

fn write_wire_message(sock: &mut UnixStream, object: u32, opcode: u16, body: &[u8]) {
    let mut msg = Vec::with_capacity(8 + body.len());
    msg.extend_from_slice(&object.to_ne_bytes());
    msg.extend_from_slice(&((((8 + body.len()) as u32) << 16) | u32::from(opcode)).to_ne_bytes());
    msg.extend_from_slice(body);
    // 忽略写错误：客户端断开后服务端线程自然退出。
    let _ = sock.write_all(&msg);
}

fn put_wire_string(buf: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    buf.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
    buf.extend_from_slice(bytes);
    buf.push(0);
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}
