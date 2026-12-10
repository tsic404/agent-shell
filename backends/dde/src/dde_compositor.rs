//! DdeCompositor：Deepin 合成器组件（设计文档 §10.1–§10.4，`mod.rs` 职责）。
//!
//! 复合装配（§10.4 / 决策 D9）：
//!
//! ```text
//! pub enum Compositor { DeepinKwin(KWinCompositor), Treeland(Treeland), X11(KWinCompositor) }
//! pub struct DdeCompositor { compositor: Compositor, dde: DdeApi, version: DdeVersion }
//! ```
//!
//! - **窗口管理**全部委托给 `compositor` 分支后端：
//!   deepin-kwin → 复用 [`KWinCompositor`] 双通道（org_kde_* 协议基础 +
//!   Scripting 补充，不重写）；Treeland → treeland_* 私有协议通道
//!   （T3b 事件聚合落地前窗口查询显式 NotImplemented）；X11 → 复用
//!   [`KWinCompositor::new_x11`]（EWMH/ICCCM + org.kde.KWin D-Bus 桥）。
//! - **DDE 系统服务**（音量/显示/电源/通知/壁纸）走 `DdeApi`——会话无关，
//!   Wayland/X11 共享；版本路由见 [`crate::version`]。
//!
//! 检测顺序由 core::de_detection 保证「先判 DDE 再判 KDE」（deepin-kwin
//! 注册 org.kde.KWin 但 XDG_CURRENT_DESKTOP=Deepin）；本组件只在已确认
//! DDE 后装配，`name()` 返回静态标识 `"dde-compositor"`——具体分支细节
//! （deepin-kwin / Treeland / X11）由 [`DdeCompositor::doctor_lines_async`]
//! 呈现。

use std::sync::Arc;

use async_trait::async_trait;
use zbus::Connection;

use crate::compositor::{detect_compositor, CompositorKind};
use crate::treeland::{doctor_line as treeland_doctor_line, TreelandBindings};
use crate::version::{candidates_for, DdeVersion, SERVICE_FAMILIES};
use agent_shell_compositor_kwin::KWinCompositor;
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    MonitorInfo, Rect, WindowId, WindowInfo, WorkspaceId, WorkspaceInfo,
};
use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// DDE 合成器分支后端（§10.4 复合形态）。
pub enum Compositor {
    /// deepin-kwin：复用 KWin 双通道（当前 DDE 25 的实际路径）。
    DeepinKwin(Box<KWinCompositor>),
    /// Treeland：treeland_* 私有协议通道（未来首选，迁移中）。
    Treeland {
        /// 共享 Wayland 基类通道（保活连接与 globals）。
        display_server: Arc<WaylandDisplayServer>,
        /// treeland_* 协议绑定集合。
        bindings: TreelandBindings,
    },
    /// X11 会话：复用 [`KWinCompositor::new_x11`]（EWMH/ICCCM + org.kde.KWin D-Bus 桥）。
    X11(Box<KWinCompositor>),
}

impl std::fmt::Debug for Compositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeepinKwin(_) => f.write_str("DeepinKwin(KWinCompositor)"),
            Self::Treeland {
                display_server,
                bindings,
            } => f
                .debug_struct("Treeland")
                .field("display_server", display_server)
                .field("bindings", bindings)
                .finish(),
            Self::X11(_) => f.write_str("X11(KWinCompositor)"),
        }
    }
}

impl Compositor {
    /// 分支形态标签（doctor 输出）。
    pub fn kind(&self) -> CompositorKind {
        match self {
            Self::DeepinKwin(_) => CompositorKind::DeepinKwin,
            Self::Treeland { .. } => CompositorKind::Treeland,
            Self::X11(_) => CompositorKind::X11,
        }
    }
}

/// Deepin 合成器组件：复合装配 + DDE 系统服务补充。
pub struct DdeCompositor {
    /// 窗口管理分支后端（委托目标）。
    pub compositor: Compositor,
    /// DDE 版本探测结果（20 vs 25 服务名路由记录）。
    pub version: DdeVersion,
}

impl DdeCompositor {
    /// 全自动装配：检测合成器形态 → 构造对应分支 → 探测 dde-api 服务族。
    ///
    /// 任一 Wayland 协议通道部分失败都保持可用（回退语义）；两条通道全
    /// 不可用才报 BackendUnavailable。DdeApi 服务族探测失败只记入
    /// [`DdeVersion`]（health 表达），不让系统服务缺席拖垮窗口管理。
    pub async fn connect() -> Result<Self> {
        let kind = detect_compositor().await.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "no usable DDE compositor channel detected".to_string(),
            )
        })?;
        let compositor = match kind {
            CompositorKind::DeepinKwin => {
                Compositor::DeepinKwin(Box::new(KWinCompositor::new_wayland().await?))
            }
            CompositorKind::Treeland => {
                let ds = tokio::task::spawn_blocking(WaylandDisplayServer::connect)
                    .await
                    .map_err(|e| {
                        AgentShellError::BackendUnavailable(format!("wayland task: {e}"))
                    })??;
                let bindings = TreelandBindings::probe(&ds)?;
                Compositor::Treeland {
                    display_server: Arc::new(ds),
                    bindings,
                }
            }
            CompositorKind::X11 => Compositor::X11(Box::new(KWinCompositor::new_x11().await?)),
        };
        let version = probe_service_families().await;
        Ok(Self {
            compositor,
            version,
        })
    }

    /// 从既有分支构造（检测逻辑外置的注入式入口，测试/手动装配用）。
    pub fn with_parts(compositor: Compositor, version: DdeVersion) -> Self {
        Self {
            compositor,
            version,
        }
    }

    /// doctor 输出的异步版本：deepin-kwin 分支先补齐 `/Scripting` 探测
    /// 证据再渲染（假阴性修复；将 DDE 后端与 daemon doctor 的 async
    /// 契约对齐）。
    pub async fn doctor_lines_async(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!(
            "{} DDE 版本     : {} ({}/{} service families resolved)",
            if self.version.resolved_count() > 0 {
                "✓"
            } else {
                "⚠"
            },
            self.version.major().label(),
            self.version.resolved_count(),
            SERVICE_FAMILIES.len(),
        ));
        match &self.compositor {
            Compositor::DeepinKwin(kwin) => {
                lines.extend(
                    kwin.doctor_lines_async()
                        .await
                        .into_iter()
                        .map(|l| l.replace("KWin 服务", "deepin-kwin")),
                );
            }
            Compositor::Treeland { bindings, .. } => {
                lines.push(treeland_doctor_line(bindings));
            }
            Compositor::X11(kwin) => {
                lines.extend(
                    kwin.doctor_lines_async()
                        .await
                        .into_iter()
                        .map(|l| l.replace("KWin 服务", "deepin-kwin")),
                );
            }
        }
        lines.push(format!(
            "{} DDE 服务     : {}",
            if self.version.resolved_count() > 0 {
                "✓"
            } else {
                "⚠"
            },
            self.version
                .resolved
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        ));
        lines
    }
}

/// 探测全部服务族（session bus 与 system bus 各按族归属探测）。
async fn probe_service_families() -> DdeVersion {
    // 族归属（§3.5 调研）：audio/notification 在 session bus；
    // display/power/lock/appearance 在 system bus。
    const SESSION_FAMILIES: [&str; 2] = ["audio", "notification"];
    const SYSTEM_FAMILIES: [&str; 4] = ["display", "power", "lock", "appearance"];

    let session = Connection::session().await.ok();
    let system = Connection::system().await.ok();

    let mut probes = Vec::new();
    for (families, conn) in [
        (&SESSION_FAMILIES[..], session.as_ref()),
        (&SYSTEM_FAMILIES[..], system.as_ref()),
    ] {
        let Some(conn) = conn else { continue };
        for family in families {
            let Some(candidates) = candidates_for(family) else {
                continue;
            };
            for name in candidates {
                if agent_shell_power::service_exists(conn, name)
                    .await
                    .unwrap_or(false)
                {
                    probes.push(((*family).to_string(), (*name).to_string()));
                    break;
                }
            }
        }
    }
    DdeVersion::from_probes(probes)
}

#[async_trait]
impl DesktopComponent for DdeCompositor {
    fn name(&self) -> &'static str {
        "dde-compositor"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用；降级由 health 表达
    }

    async fn health(&self) -> ComponentHealth {
        match &self.compositor {
            Compositor::DeepinKwin(kwin) => {
                let inner = kwin.health().await;
                if matches!(inner, ComponentHealth::Healthy)
                    && self.version.resolved_count() < SERVICE_FAMILIES.len()
                {
                    return ComponentHealth::Degraded(format!(
                        "window mgmt healthy but only {}/{} dde services reachable",
                        self.version.resolved_count(),
                        SERVICE_FAMILIES.len(),
                    ));
                }
                inner
            }
            Compositor::Treeland { bindings, .. } => {
                if bindings.foreign_toplevel.is_some() && bindings.window_management.is_some() {
                    ComponentHealth::Degraded(
                        "treeland protocols bound; window queries pending T3b aggregation".into(),
                    )
                } else {
                    ComponentHealth::Degraded("treeland protocols partial".into())
                }
            }
            Compositor::X11(kwin) => kwin.health().await,
        }
    }
}

/// 窗口管理委托矩阵：
///
/// | 分支 | 实现来源 |
/// |------|---------|
/// | DeepinKwin | KWinCompositor 双通道原样复用（含协议/Scripting 回退语义） |
/// | Treeland | T3b 事件聚合前显式 NotImplemented（请求通道已就绪，见 treeland.rs） |
/// | X11 | KWinCompositor::new_x11 复用（EWMH/ICCCM + org.kde.KWin D-Bus 桥） |
///
/// Treeland 分支返回带明确原因的错误而非静默空列表——调用方据此走
/// FallbackChain（core/src/fallback.rs）降级到 portal/AT-SPI。
#[async_trait]
impl CompositorComponent for DdeCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        match &self.compositor {
            Compositor::DeepinKwin(kwin) => kwin.capabilities(),
            Compositor::Treeland { .. } => BackendCapabilities {
                window_management: false, // 查询未就绪（T3b）；操作通道见 treeland.rs
                ..BackendCapabilities::default()
            },
            Compositor::X11(kwin) => kwin.capabilities(),
        }
    }

    /// 懒启动能力随分支后端声明：deepin-kwin / X11 复用 KWin 事件脚本
    /// （首次 subscribe 才 load）；Treeland 无懒启动事件流。
    fn lazy_capabilities(&self) -> &'static [&'static str] {
        match &self.compositor {
            Compositor::DeepinKwin(kwin) => kwin.lazy_capabilities(),
            Compositor::Treeland { .. } => &[],
            Compositor::X11(kwin) => kwin.lazy_capabilities(),
        }
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        self.delegate_list_windows().await
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.get_active_window().await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.get_active_window().await,
        }
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.focus_window(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.focus_window(id).await,
        }
    }

    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.move_window(id, x, y).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.move_window(id, x, y).await,
        }
    }

    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.resize_window(id, w, h).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.resize_window(id, w, h).await,
        }
    }

    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.minimize_window(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.minimize_window(id).await,
        }
    }

    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.unminimize_window(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.unminimize_window(id).await,
        }
    }

    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.maximize_window(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.maximize_window(id).await,
        }
    }

    async fn close_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.close_window(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.close_window(id).await,
        }
    }

    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.set_window_geometry(id, geo).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.set_window_geometry(id, geo).await,
        }
    }

    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.get_window_info(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.get_window_info(id).await,
        }
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.list_workspaces().await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.list_workspaces().await,
        }
    }

    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.activate_workspace(id).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.activate_workspace(id).await,
        }
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.move_window_to_workspace(wid, ws).await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.move_window_to_workspace(wid, ws).await,
        }
    }

    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.list_monitors().await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.list_monitors().await,
        }
    }

    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.subscribe().await,
            Compositor::Treeland { .. } => Err(AgentShellError::NotImplemented(
                "treeland event stream lands with T3b events".into(),
            )),
            Compositor::X11(k) => k.subscribe().await,
        }
    }
}

fn treeland_pending() -> AgentShellError {
    AgentShellError::NotImplemented(
        "treeland window ops need toplevel event aggregation (T3b); \
         raw protocol channel ready in backends/dde/src/treeland.rs"
            .into(),
    )
}

impl DdeCompositor {
    /// list_windows 的分支实现（deepin-kwin 复用 KWin 批量脚本查询）。
    async fn delegate_list_windows(&self) -> Result<Vec<WindowInfo>> {
        match &self.compositor {
            Compositor::DeepinKwin(k) => k.list_windows().await,
            Compositor::Treeland { .. } => Err(treeland_pending()),
            Compositor::X11(k) => k.list_windows().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::classify;
    use crate::version::DdeMajor;
    use std::process::Stdio;

    use agent_shell_compositor_kwin::dbus_bridge::KWinBridge;

    #[test]
    fn detection_order_matches_design() {
        // §10.4 检测顺序：org_kde_plasma_window_management → deepin-kwin；
        // treeland_* 出现则优先 Treeland（D9）。
        assert_eq!(
            classify(true, &["org_kde_plasma_window_management"]),
            Some(CompositorKind::DeepinKwin)
        );
        assert_eq!(
            classify(
                true,
                &[
                    "org_kde_plasma_window_management",
                    "treeland_foreign_toplevel_manager_v1"
                ]
            ),
            Some(CompositorKind::Treeland)
        );
    }

    #[test]
    fn version_routing_covers_all_families() {
        // 每个服务族都有 DDE25→DDE20 候选序（§21.36 兼容矩阵全覆盖）。
        for (family, names) in SERVICE_FAMILIES {
            assert_eq!(candidates_for(family), Some(&names), "family {family}");
            assert!(names[0].starts_with("org.deepin.dde."));
            assert!(names[1].starts_with("com.deepin.daemon."));
        }
    }

    /// 独立私有 session bus（避免 `Connection::session()` 环境变量在并行
    /// 测试间竞争）。与 kwin 组件测试同款最小设施。
    struct TestBus {
        addr: String,
        _child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for DDE doctor tests");
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_address_line(stdout);
            assert!(
                addr.starts_with("unix:"),
                "dbus-daemon printed unexpected address: {addr:?}"
            );
            Self {
                addr,
                _child: child,
            }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("dbus-daemon address must parse")
                .build()
                .await
                .expect("connect to private session bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            // `kill()` 发 SIGKILL，跳过 dbus-daemon 正常退出路径，其 /tmp/dbus-*
            // socket 不 unlink、累积 stale 文件；SIGTERM 让其自行清理。
            // SAFETY: `_child.id()` 是存活的子进程 PID，发 SIGTERM 无内存安全风险。
            unsafe { libc::kill(self._child.id() as i32, libc::SIGTERM) };
            let _ = self._child.wait();
        }
    }

    /// 逐字节读地址行（与 kwin 测试设施一致：`--print-address=1` 恰好一行）。
    fn read_address_line(stdout: std::process::ChildStdout) -> String {
        use std::io::Read as _;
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

    /// 注册 org.kde.KWin 的 /Scripting 单例（仅声明接口，供 introspect 判定）。
    struct KWinScripting;

    #[zbus::interface(name = "org.kde.kwin.Scripting")]
    impl KWinScripting {
        fn load_script(&self, _file_path: String, _plugin_name: String) -> i32 {
            0
        }
    }

    async fn spawn_fake_kwin(bus: &TestBus) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at("/Scripting", KWinScripting)
            .await
            .expect("register /Scripting");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.kde.KWin".to_string()).expect("valid bus name");
        conn.request_name(name).await.expect("claim org.kde.KWin");
        conn
    }

    async fn bridge_on(bus: &TestBus) -> KWinBridge {
        KWinBridge::with_connection(bus.connect().await)
            .await
            .expect("build KWinBridge on private bus")
    }

    #[tokio::test]
    async fn doctor_lines_async_deepin_kwin_branch_renames_and_probes() {
        let bus = TestBus::start().await;
        let _kwin = spawn_fake_kwin(&bus).await;

        // 最小 KWin 实例：/Scripting 探测初值 None——只有走
        // doctor_lines_async 才会触发懒探测并把桥接行升级为「就绪」。
        let kwin = KWinCompositor::for_test(bridge_on(&bus).await, None).await;
        let v = DdeVersion::from_probes([("display".into(), "org.deepin.dde.Display1".into())]);
        let c = DdeCompositor::with_parts(Compositor::DeepinKwin(Box::new(kwin)), v);

        let lines = c.doctor_lines_async().await;

        // (c) 行数与版本标签一致：1 版本行 + 3 KWin 行 + 1 DDE 服务行。
        assert_eq!(lines.len(), 5, "unexpected doctor line count: {lines:#?}");
        assert!(
            lines[0].contains("DDE 25"),
            "version label missing: {}",
            lines[0]
        );

        // (a) 调用链走 doctor_lines_async：未探测初值经异步探测升级为就绪。
        assert!(
            lines.iter().any(|l| l.contains("✓ D-Bus 桥接")),
            "async probe must run via doctor_lines_async: {lines:#?}"
        );

        // (b) "KWin 服务" 被替换为 "deepin-kwin"。
        assert!(
            !lines.iter().any(|l| l.contains("KWin 服务")),
            "raw KWin 服务 label must be renamed: {lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("deepin-kwin") && l.contains("org.kde.KWin")),
            "renamed version line missing: {lines:#?}"
        );
    }

    #[tokio::test]
    async fn doctor_lines_async_x11_branch_delegates_to_kwin() {
        let bus = TestBus::start().await;
        // A1：X11 分支持有真实 `KWinCompositor`（`new_x11` 的 EWMH/ICCCM +
        // D-Bus 桥）。离线用 `for_test` 注入最小实例——`protocols=None` 等价
        // X11 会话，doctor 必须经 KWin 委托渲染并重命名服务行。
        let kwin = KWinCompositor::for_test(bridge_on(&bus).await, None).await;
        let c = DdeCompositor::with_parts(Compositor::X11(Box::new(kwin)), DdeVersion::default());

        let lines = c.doctor_lines_async().await;

        // 1 版本行 + 3 KWin 行（服务/桥接/事件脚本）+ 1 DDE 服务行。
        assert_eq!(lines.len(), 5, "unexpected doctor line count: {lines:#?}");
        assert!(lines[0].contains("unknown"));
        assert!(lines[4].contains("DDE 服务"));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("deepin-kwin") && l.contains("org.kde.KWin")),
            "X11 branch must delegate to KWin and rename service line: {lines:#?}"
        );
    }

    #[test]
    fn major_label_used_in_doctor() {
        let v = DdeVersion::from_probes([("display".into(), "org.deepin.dde.Display1".into())]);
        assert_eq!(v.major(), DdeMajor::V25);
        assert_eq!(v.major().label(), "DDE 25");
    }

    #[test]
    fn treeland_pending_error_names_the_missing_aggregation() {
        let err = treeland_pending();
        assert!(matches!(err, AgentShellError::NotImplemented(_)), "{err:?}");
        assert!(err.to_string().contains("T3b"), "{err}");
    }

    #[tokio::test]
    async fn x11_branch_delegates_identity_capabilities_and_health() {
        let bus = TestBus::start().await;
        let kwin = KWinCompositor::for_test(bridge_on(&bus).await, None).await;
        let caps = kwin.capabilities();
        let lazy = kwin.lazy_capabilities();
        let c = DdeCompositor::with_parts(Compositor::X11(Box::new(kwin)), DdeVersion::default());

        assert_eq!(c.compositor.kind(), CompositorKind::X11);
        assert_eq!(c.capabilities(), caps);
        assert_eq!(c.lazy_capabilities(), lazy);
        assert_eq!(c.name(), "dde-compositor");
        assert_eq!(c.component_type(), ComponentType::Compositor);
        assert!(c.is_available());
        // 健康检查委托给 KWin 分支：注入实例无 Wayland 协议绑定 → Degraded。
        let health = c.health().await;
        assert!(
            matches!(&health, ComponentHealth::Degraded(msg) if msg.contains("X11 session")),
            "{health:?}"
        );
    }

    #[tokio::test]
    async fn deepin_kwin_branch_reports_its_kind() {
        let bus = TestBus::start().await;
        let kwin = KWinCompositor::for_test(bridge_on(&bus).await, None).await;
        let c = DdeCompositor::with_parts(
            Compositor::DeepinKwin(Box::new(kwin)),
            DdeVersion::default(),
        );
        assert_eq!(c.compositor.kind(), CompositorKind::DeepinKwin);
    }
}
