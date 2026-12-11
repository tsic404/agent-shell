//! 单测基座：把 daemon 的状态目录钉在一次性沙箱里。
//!
//! 单测直接调 `dispatch()` 时，门禁审计与 portal 会话状态按生产 XDG 解析落盘：
//! 不隔离就会写进被测主机（`~/.local/state/agent-shell`），每跑一次 `cargo test`
//! 即向宿主追加一批审计记录，既污染主机又无法与其它运行区分、更无法回滚。
//!
//! 只换目录位置，不换行为：装配仍走生产 [`Daemon::connect_with_state_dir`]，审计与
//! portal 会话仍走各自的生产写入路径；隔离不走环境变量——`set_var` 是进程级状态，
//! 与本 crate 并行执行的单测天然冲突。

use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_shell_core::security::{AgentShellConfig, SecurityManager};

use crate::portal_sessions::PortalSessionManager;
use crate::state::Daemon;

/// 状态目录沙箱：生产 `state_dir()` 的替身，随测试结束整目录删除。
///
/// 审计记录、portal 会话状态（`sessions.json`，含注入 `capture` 的 restore_token
/// 后端）都落在其内，宿主状态目录不写任何记录；装配期 `SecurityManager` 仍会按
/// 生产路径确保状态目录存在（空目录，幂等）。
pub(crate) struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    pub(crate) fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("test sandbox"),
        }
    }

    /// 状态目录替身（与生产同构：沙箱根下的 `agent-shell`）。
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.root.path().join("agent-shell")
    }

    /// 审计锚点（生产为 `state_dir()/audit.jsonl`；实际记录在各进程分段里）。
    pub(crate) fn audit_path(&self) -> PathBuf {
        self.state_dir().join("audit.jsonl")
    }

    /// 沙箱内全部审计文件（旧主日志 + 各进程分段）的原始文本。
    pub(crate) fn audit_text(&self) -> String {
        audit_text_at(&self.audit_path())
    }

    /// 单测专用安全配置：默认配置 + 审计落沙箱。
    ///
    /// 用默认配置而非宿主 `config.toml`：宿主已授予的级别与自定义审计路径不得
    /// 左右单测判定（需要具名 caller 或自定义路径的测试在基座返回值上显式覆盖）。
    pub(crate) fn security(&self) -> SecurityManager {
        let mut config = AgentShellConfig::default();
        config.security.audit_log_path = Some(self.audit_path().to_string_lossy().into_owned());
        SecurityManager::with_config(config)
    }

    /// portal 会话管理器：状态目录指向沙箱。
    pub(crate) fn portal_sessions(&self) -> Arc<PortalSessionManager> {
        Arc::new(PortalSessionManager::new(self.state_dir()))
    }
}

/// 某个审计锚点对应文件的原始文本拼接（测试断言用）。
pub(crate) fn audit_text_at(anchor: &std::path::Path) -> String {
    let mut text = String::new();
    for file in agent_shell_core::audit::audit_files(anchor) {
        text.push_str(&std::fs::read_to_string(file).unwrap_or_default());
    }
    text
}

/// 单测基座装配出的 daemon：与其状态目录沙箱同生死。
///
/// 解引用到 [`Daemon`]，测试体按 daemon 使用即可（`&mut d` 经解引用传给
/// `dispatch`）。需要裸 `Daemon`（如 `Arc<Mutex<Daemon>>`）时用
/// [`TestDaemon::into_parts`]，并在测试体内自行持有沙箱，使其活过测试。
pub(crate) struct TestDaemon {
    daemon: Daemon,
    sandbox: Sandbox,
}

impl TestDaemon {
    /// 装配：状态根在装配期就钉在沙箱上，portal 会话与注入 `capture` 的
    /// restore_token 后端因此共用同一个沙箱实例，无需事后替换。
    ///
    /// `caller_id` 回落 `"*"`——调用方身份来自环境注入，不参与单测判定。
    pub(crate) async fn start(idle_timeout: Duration) -> Self {
        let sandbox = Sandbox::new();
        let mut daemon = Daemon::connect_with_state_dir(idle_timeout, sandbox.state_dir()).await;
        daemon.caller_id = "*".into();
        daemon.security = sandbox.security();
        Self { daemon, sandbox }
    }

    /// 沙箱（断言审计落点等场景用）。
    pub(crate) fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    /// 拆成裸 daemon 与沙箱：调用方负责让沙箱活过测试（Drop 即清除）。
    pub(crate) fn into_parts(self) -> (Daemon, Sandbox) {
        (self.daemon, self.sandbox)
    }
}

impl Deref for TestDaemon {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.daemon
    }
}

impl DerefMut for TestDaemon {
    fn deref_mut(&mut self) -> &mut Daemon {
        &mut self.daemon
    }
}

// ───────────────────── 合成器/输入/无障碍测试夹具 ─────────────────────

use agent_shell_a11y::{A11yOps, AtspiRole, AtspiState, ElementNode};
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result as CoreResult};
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    DesktopEnvironment, KeyCombo, MonitorInfo, MouseButton, Rect, WindowId, WindowInfo,
    WindowState, WindowType, WorkspaceId, WorkspaceInfo,
};
use agent_shell_input::{InputComponentHandle, InputService};
use parking_lot::Mutex;

/// 脚本化桌面状态：窗口、工作区与调用记录。
pub(crate) struct FakeDesktopState {
    pub windows: Vec<WindowInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
    pub calls: Vec<String>,
    pub focused: Option<String>,
    pub subscribe_calls: usize,
    pub doctor_lines: Vec<String>,
    /// `Some(reason)` = list_windows/list_workspaces 返回后端错误。
    pub list_failure: Option<String>,
    /// `Some(reason)` = 窗口写操作与 get_window_info 返回后端错误。
    pub op_failure: Option<String>,
}

impl Default for FakeDesktopState {
    fn default() -> Self {
        Self {
            windows: Vec::new(),
            workspaces: Vec::new(),
            calls: Vec::new(),
            focused: None,
            subscribe_calls: 0,
            doctor_lines: Vec::new(),
            list_failure: None,
            op_failure: None,
        }
    }
}

/// 无图形会话下的合成器替身（经 `install_acceptance_compositor` 注入）。
#[derive(Clone)]
pub(crate) struct FakeCompositor {
    state: Arc<Mutex<FakeDesktopState>>,
    name: &'static str,
}

impl FakeCompositor {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeDesktopState::default())),
            name: "fake-desktop",
        }
    }

    pub(crate) fn named(name: &'static str) -> Self {
        Self {
            name,
            ..Self::new()
        }
    }

    pub(crate) fn state(&self) -> Arc<Mutex<FakeDesktopState>> {
        Arc::clone(&self.state)
    }

    pub(crate) fn with_windows(self, windows: Vec<WindowInfo>) -> Self {
        self.state.lock().windows = windows;
        self
    }

    pub(crate) fn with_workspaces(self, workspaces: Vec<WorkspaceInfo>) -> Self {
        self.state.lock().workspaces = workspaces;
        self
    }

    pub(crate) fn with_list_failure(self, reason: &str) -> Self {
        self.state.lock().list_failure = Some(reason.to_string());
        self
    }

    pub(crate) fn with_op_failure(self, reason: &str) -> Self {
        self.state.lock().op_failure = Some(reason.to_string());
        self
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.state.lock().calls.clone()
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, FakeDesktopState> {
        self.state.lock()
    }

    fn find(&self, id: &str) -> CoreResult<WindowInfo> {
        if let Some(reason) = self.lock().op_failure.clone() {
            return Err(AgentShellError::BackendUnavailable(reason));
        }
        self.lock()
            .windows
            .iter()
            .find(|w| w.id.native_id == id)
            .cloned()
            .ok_or_else(|| AgentShellError::WindowNotFound(format!("window not found: {id:?}")))
    }
}

/// 窗口条目构造：完整形状，几何与边框几何一致。
pub(crate) fn fake_window(native_id: &str, title: &str, app_id: &str) -> WindowInfo {
    let geometry = Rect {
        x: 10,
        y: 20,
        width: 800,
        height: 600,
    };
    WindowInfo {
        id: WindowId {
            native_id: native_id.into(),
            de_type: DesktopEnvironment::KDE,
        },
        title: title.into(),
        app_id: app_id.into(),
        pid: 4242,
        geometry,
        frame_geometry: geometry,
        states: Vec::new(),
        workspace_id: None,
        monitor_id: None,
        stacking_order: 0,
        desktop_file: None,
        window_type: WindowType::Normal,
        icon_geometry: None,
        keep_above: false,
    }
}

/// 工作区条目构造。
pub(crate) fn fake_workspace(
    native_id: &str,
    name: &str,
    number: u32,
    is_active: bool,
) -> WorkspaceInfo {
    WorkspaceInfo {
        id: WorkspaceId {
            native_id: native_id.into(),
            de_type: DesktopEnvironment::KDE,
        },
        name: name.into(),
        number,
        is_active,
        monitor_ids: Vec::new(),
        window_ids: Vec::new(),
    }
}

#[async_trait::async_trait]
impl DesktopComponent for FakeCompositor {
    fn name(&self) -> &'static str {
        self.name
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn health(&self) -> ComponentHealth {
        ComponentHealth::Healthy
    }
}

#[async_trait::async_trait]
impl CompositorComponent for FakeCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            window_management: true,
            workspace_management: true,
            monitor_layout: false,
            window_events: true,
            workspace_events: true,
            native_input: false,
            native_capture: false,
            virtual_desktops: true,
            effects_control: false,
        }
    }

    fn lazy_capabilities(&self) -> &'static [&'static str] {
        &["window_events", "workspace_events"]
    }

    async fn list_windows(&self) -> CoreResult<Vec<WindowInfo>> {
        if let Some(reason) = self.lock().list_failure.clone() {
            return Err(AgentShellError::BackendUnavailable(reason));
        }
        Ok(self.lock().windows.clone())
    }

    async fn get_active_window(&self) -> CoreResult<Option<WindowInfo>> {
        let focused = self.lock().focused.clone();
        Ok(focused.and_then(|id| {
            self.lock()
                .windows
                .iter()
                .find(|w| w.id.native_id == id)
                .cloned()
        }))
    }

    async fn focus_window(&self, id: &WindowId) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        state.focused = Some(id.native_id.clone());
        state.calls.push(format!("focus:{}", id.native_id));
        Ok(())
    }

    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        if let Some(w) = state
            .windows
            .iter_mut()
            .find(|w| w.id.native_id == id.native_id)
        {
            w.geometry.x = x;
            w.geometry.y = y;
            w.frame_geometry.x = x;
            w.frame_geometry.y = y;
        }
        state.calls.push(format!("move:{}:{x},{y}", id.native_id));
        Ok(())
    }

    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        if let Some(win) = state
            .windows
            .iter_mut()
            .find(|w| w.id.native_id == id.native_id)
        {
            win.geometry.width = w;
            win.geometry.height = h;
            win.frame_geometry.width = w;
            win.frame_geometry.height = h;
        }
        state.calls.push(format!("resize:{}:{w},{h}", id.native_id));
        Ok(())
    }

    async fn minimize_window(&self, id: &WindowId) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        if let Some(w) = state
            .windows
            .iter_mut()
            .find(|w| w.id.native_id == id.native_id)
        {
            if !w.states.contains(&WindowState::Minimized) {
                w.states.push(WindowState::Minimized);
            }
        }
        state.calls.push(format!("minimize:{}", id.native_id));
        Ok(())
    }

    async fn unminimize_window(&self, id: &WindowId) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        if let Some(w) = state
            .windows
            .iter_mut()
            .find(|w| w.id.native_id == id.native_id)
        {
            w.states.retain(|s| *s != WindowState::Minimized);
        }
        state.calls.push(format!("restore:{}", id.native_id));
        Ok(())
    }

    async fn maximize_window(&self, id: &WindowId) -> CoreResult<()> {
        self.find(&id.native_id)?;
        self.lock().calls.push(format!("maximize:{}", id.native_id));
        Ok(())
    }

    async fn close_window(&self, id: &WindowId) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        state.windows.retain(|w| w.id.native_id != id.native_id);
        state.calls.push(format!("close:{}", id.native_id));
        Ok(())
    }

    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> CoreResult<()> {
        self.find(&id.native_id)?;
        let mut state = self.lock();
        if let Some(w) = state
            .windows
            .iter_mut()
            .find(|w| w.id.native_id == id.native_id)
        {
            w.geometry = geo;
            w.frame_geometry = geo;
        }
        state.calls.push(format!("geometry:{}", id.native_id));
        Ok(())
    }

    async fn get_window_info(&self, id: &WindowId) -> CoreResult<WindowInfo> {
        self.find(&id.native_id)
    }

    async fn list_workspaces(&self) -> CoreResult<Vec<WorkspaceInfo>> {
        if let Some(reason) = self.lock().list_failure.clone() {
            return Err(AgentShellError::BackendUnavailable(reason));
        }
        Ok(self.lock().workspaces.clone())
    }

    async fn activate_workspace(&self, id: &WorkspaceId) -> CoreResult<()> {
        let mut state = self.lock();
        if !state
            .workspaces
            .iter()
            .any(|w| w.id.native_id == id.native_id)
        {
            return Err(AgentShellError::WindowNotFound(format!(
                "workspace not found: {:?}",
                id.native_id
            )));
        }
        for ws in &mut state.workspaces {
            ws.is_active = ws.id.native_id == id.native_id;
        }
        state.calls.push(format!("activate:{}", id.native_id));
        Ok(())
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> CoreResult<()> {
        self.lock()
            .calls
            .push(format!("move-ws:{}:{}", wid.native_id, ws.native_id));
        Ok(())
    }

    async fn list_monitors(&self) -> CoreResult<Vec<MonitorInfo>> {
        Ok(Vec::new())
    }

    async fn subscribe(&self) -> CoreResult<Box<dyn EventStream>> {
        self.lock().subscribe_calls += 1;
        Err(AgentShellError::NotImplemented(
            "fake compositor has no event stream".into(),
        ))
    }
}

/// 脚本化输入后端：可用性/健康状态/注入记录可配置。
#[derive(Clone)]
pub(crate) struct FakeInput {
    name: &'static str,
    available: bool,
    health: ComponentHealth,
    failure: Option<&'static str>,
    hang: bool,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeInput {
    pub(crate) fn healthy(name: &'static str) -> Self {
        Self {
            name,
            available: true,
            health: ComponentHealth::Healthy,
            failure: None,
            hang: false,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn degraded(name: &'static str, reason: &'static str) -> Self {
        Self {
            health: ComponentHealth::Degraded(reason.to_string()),
            ..Self::healthy(name)
        }
    }

    pub(crate) fn unavailable(name: &'static str) -> Self {
        Self {
            health: ComponentHealth::Unavailable,
            ..Self::healthy(name)
        }
    }

    pub(crate) fn failing(name: &'static str, reason: &'static str) -> Self {
        Self {
            failure: Some(reason),
            ..Self::healthy(name)
        }
    }

    pub(crate) fn hanging(name: &'static str) -> Self {
        Self {
            hang: true,
            ..Self::healthy(name)
        }
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }

    async fn record(&self, call: String) -> CoreResult<()> {
        self.calls.lock().push(call);
        if self.hang {
            std::future::pending::<()>().await;
        }
        match self.failure {
            Some(reason) => Err(AgentShellError::BackendUnavailable(reason.to_string())),
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl InputService for FakeInput {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn is_available(&self) -> bool {
        self.available
    }

    async fn health(&self) -> ComponentHealth {
        self.health.clone()
    }

    async fn send_key(&self, combo: &KeyCombo) -> CoreResult<()> {
        self.record(format!("key:{}", combo.keys.len())).await
    }

    async fn type_text(&self, text: &str, _delay_ms: u32) -> CoreResult<()> {
        self.record(format!("type:{text}")).await
    }

    async fn mouse_move(&self, x: i32, y: i32) -> CoreResult<()> {
        self.record(format!("move:{x},{y}")).await
    }

    async fn mouse_click(&self, button: MouseButton) -> CoreResult<()> {
        self.record(format!("click:{button:?}")).await
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> CoreResult<()> {
        self.record(format!("scroll:{dx},{dy}")).await
    }
}

/// 由给定后端装配输入句柄（后端可用才成功；全部不可用返回空链错误）。
pub(crate) async fn fake_input_handle(
    backends: Vec<Box<dyn InputService>>,
) -> CoreResult<InputComponentHandle> {
    InputComponentHandle::from_candidates(DesktopEnvironment::KDE, backends).await
}

/// 脚本化无障碍组件：`locate` 返回给定节点，`locate_by_path` 返回单个节点。
pub(crate) struct ScriptedA11y {
    pub nodes: Vec<ElementNode>,
    pub locate_failure: Option<String>,
    pub located_by_path: Mutex<Vec<(Option<String>, String)>>,
    pub clicks: Mutex<Vec<String>>,
}

impl ScriptedA11y {
    pub(crate) fn new(nodes: Vec<ElementNode>) -> Self {
        Self {
            nodes,
            locate_failure: None,
            located_by_path: Mutex::new(Vec::new()),
            clicks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn node(name: &str) -> ElementNode {
        ElementNode {
            bus_name: ":1.7".into(),
            path: "/org/a11y/atspi/accessible/7".into(),
            name: name.into(),
            role: AtspiRole {
                code: 43,
                name: "push button".into(),
            },
            states: AtspiState::FOCUSABLE,
        }
    }
}

#[async_trait::async_trait]
impl A11yOps for ScriptedA11y {
    async fn locate(
        &self,
        _target: &agent_shell_core::types::SemanticTarget,
    ) -> CoreResult<Vec<ElementNode>> {
        match &self.locate_failure {
            Some(reason) => Err(AgentShellError::BackendUnavailable(reason.clone())),
            None => Ok(self.nodes.clone()),
        }
    }

    async fn locate_by_path(&self, bus: Option<&str>, path: &str) -> CoreResult<ElementNode> {
        self.located_by_path
            .lock()
            .push((bus.map(str::to_string), path.to_string()));
        self.nodes
            .iter()
            .find(|n| n.path == path && bus.is_none_or(|b| b == n.bus_name))
            .cloned()
            .ok_or_else(|| AgentShellError::WindowNotFound(format!("no node at {path}")))
    }

    async fn click(
        &self,
        element: &ElementNode,
        _pointer: &dyn agent_shell_a11y::PointerInput,
    ) -> CoreResult<()> {
        self.clicks.lock().push(element.path.clone());
        Ok(())
    }
}

// ───────────────────── 私有总线上的 rootd mock ─────────────────────

/// rootd mock 的连接地址：`rootd_connect` 是函数指针，测试经此静态注入
/// 私有总线地址。使用方必须持有 [`ROOTD_MOCK_MUTEX`]（并行测试会互相覆盖）。
static MOCK_ROOTD_ADDRESS: Mutex<Option<String>> = Mutex::new(None);

/// 串行化所有注入 rootd mock 地址的测试。
pub(crate) static ROOTD_MOCK_MUTEX: Mutex<()> = Mutex::new(());

pub(crate) fn set_mock_rootd_address(addr: Option<String>) {
    *MOCK_ROOTD_ADDRESS.lock() = addr;
}

/// 测试连接器：连到 [`MOCK_ROOTD_ADDRESS`] 指向的私有总线并构造 rootd 代理。
pub(crate) fn mock_rootd_connector() -> crate::rootd_client::RootdConnector {
    || {
        Box::pin(async {
            let addr = MOCK_ROOTD_ADDRESS.lock().clone()?;
            let conn = zbus::connection::Builder::address(addr.as_str())
                .ok()?
                .build()
                .await
                .ok()?;
            crate::rootd_client::RootdProxy::builder(&conn)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .ok()
        })
    }
}

/// rootd 白名单方法的脚本化 mock（返回固定值，不执行任何系统命令）。
struct MockRootd {
    security_model: u64,
}

#[zbus::interface(name = "org.agentshell.Rootd")]
impl MockRootd {
    async fn hello(&self) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({
            "version": "0.9.9 (mock)",
            "security_model": self.security_model,
        })
        .to_string())
    }

    async fn package_install(&self, _packages: Vec<String>) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({"job_id": "job-install", "pm": "Mock"}).to_string())
    }

    async fn package_remove(&self, _packages: Vec<String>) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({"job_id": "job-remove", "pm": "Mock"}).to_string())
    }

    async fn package_update(&self, _packages: Vec<String>) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({"job_id": "job-update", "pm": "Mock"}).to_string())
    }

    async fn package_refresh(&self) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({"job_id": "job-refresh", "pm": "Mock"}).to_string())
    }

    async fn service_start(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn service_stop(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn service_restart(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn service_reload(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn service_enable(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn service_disable(&self, _unit: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn daemon_reload(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn journal_query(&self, _filter: String) -> zbus::fdo::Result<String> {
        Ok("mock-journal-line".into())
    }

    async fn sysctl_get(&self, key: String) -> zbus::fdo::Result<String> {
        Ok(format!("mock-value-for-{key}"))
    }

    async fn sysctl_set(
        &self,
        _key: String,
        _value: zbus::zvariant::Value<'_>,
    ) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn hostname_set(&self, _hostname: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn process_kill(&self, _pid: i32, _signal: i32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn mount(
        &self,
        _device: String,
        _target: String,
        _fstype: String,
        _options: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn unmount(&self, _target: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn set_token(&self, _token: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn job_status(&self, job_id: String) -> zbus::fdo::Result<String> {
        Ok(serde_json::json!({"found": true, "job_id": job_id, "done": true}).to_string())
    }
}

/// 私有 dbus-daemon 上的 rootd mock；Drop 时 SIGTERM 关闭总线。
pub(crate) struct MockRootdBus {
    pub addr: String,
    child: std::process::Child,
    _server: zbus::Connection,
}

impl MockRootdBus {
    pub(crate) async fn start(security_model: u64) -> Self {
        use std::io::BufRead as _;
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for daemon rootd tests");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read dbus-daemon address");
        let addr = line.trim().to_string();
        assert!(addr.starts_with("unix:"), "unexpected address: {addr:?}");

        let server = zbus::connection::Builder::address(addr.as_str())
            .expect("address parses")
            .build()
            .await
            .expect("connect to private bus");
        server
            .object_server()
            .at("/org/agentshell/Rootd", MockRootd { security_model })
            .await
            .expect("register mock rootd");
        server
            .request_name("org.agentshell.Rootd")
            .await
            .expect("own rootd name");
        Self {
            addr,
            child,
            _server: server,
        }
    }

    /// 连接器与静态地址：调用方须持有 [`ROOTD_MOCK_MUTEX`]。
    pub(crate) fn connector(&self) -> crate::rootd_client::RootdConnector {
        set_mock_rootd_address(Some(self.addr.clone()));
        mock_rootd_connector()
    }
}

impl Drop for MockRootdBus {
    fn drop(&mut self) {
        // SAFETY: `id()` 是存活的子进程 PID；SIGTERM 让 dbus-daemon 清理 socket。
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
        set_mock_rootd_address(None);
    }
}

/// 无服务目录的私有 session bus：任何未注册名字都不可激活，测试不会意外
/// 拉起宿主会话服务（at-spi2-registryd 等）。
pub(crate) struct MinimalBus {
    pub addr: String,
    child: std::process::Child,
    _dir: tempfile::TempDir,
}

impl MinimalBus {
    pub(crate) async fn start() -> Self {
        use std::io::BufRead as _;
        let dir = tempfile::tempdir().expect("bus config dir");
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        )
        .expect("write bus config");
        let mut child = std::process::Command::new("dbus-daemon")
            .args([
                "--config-file",
                config.to_str().expect("config path utf-8"),
                "--nofork",
                "--print-address=1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for a11y tests");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read bus address");
        let addr = line.trim().to_string();
        assert!(addr.starts_with("unix:"), "unexpected address: {addr:?}");
        Self {
            addr,
            child,
            _dir: dir,
        }
    }

    pub(crate) async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("address parses")
            .build()
            .await
            .expect("connect to minimal bus")
    }
}

impl Drop for MinimalBus {
    fn drop(&mut self) {
        // SAFETY: `id()` 是存活的子进程 PID；SIGTERM 让 dbus-daemon 清理 socket。
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}
