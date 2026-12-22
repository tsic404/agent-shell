//! MutterCompositor：GNOME 合成器组件（设计文档 §8.4，`mod.rs` 职责）。
//!
//! 双路径组合并实现 [`CompositorComponent`] 全部 17 方法：
//! - 路径选择按版本探测 + 探测回退（§8.4）：GNOME <47 → Eval 先行；
//!   47+ → Extension 先行；初始路径不可用自动回退另一条。
//! - 显示器配置走 `Mutter.DisplayConfig`（会话无关共享）。
//! - Wayland 会话额外组合纯 core 的 [`WaylandDisplayServer`] 基类通道，
//!   落地 [`WaylandCompositor`] 继承层次（§3.3）；X11 会话下 D-Bus 仍是
//!   唯一基础通道，无 Wayland 协议通道。
use crate::display_config::DisplayConfig;
use crate::error::{MutterError, Result, DAEMON_BUS_NAME};
use crate::eval::GnomeEvalBridge;
use crate::extension::ExtensionRunner;
use crate::version::{GnomeMajor, GnomeVersion};
use agent_shell_compositor_wayland_core::WaylandCompositor;
use agent_shell_core::component::{CompositorComponent, DesktopComponent};
use agent_shell_displayserver_wayland::WaylandDisplayServer;
use async_trait::async_trait;
use zbus::Connection;

/// Mutter 会话类型（构造时确定，决定协议通道形态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// Wayland 会话：组合纯 core 的 [`WaylandDisplayServer`] 基类通道 +
    /// org.gnome.Shell D-Bus（Eval/Extension 双路径）。
    Wayland,
    /// X11 会话：无 Wayland 协议通道，基础通道即 org.gnome.Shell D-Bus。
    X11,
}

/// 窗口语义路径标识（不含桥接句柄，供 daemon 事件源映射等外部使用——
/// 与 DDE `CompositorKind` 同角色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GnomePathKind {
    /// org.gnome.Shell.Eval（GNOME <47，polling 桥接）。
    Eval,
    /// Shell Extension AgentShell 接口（GNOME 47+，信号推送）。
    Extension,
}

/// 窗口语义双路径（§8.4 核心接口）。
pub enum GnomePath {
    /// org.gnome.Shell.Eval 直接执行（GNOME <47）。
    Eval(GnomeEvalBridge),
    /// Shell Extension 注册的 AgentShell 接口（GNOME 47+ 推荐）。
    Extension(ExtensionRunner),
}

impl GnomePath {
    /// 路径标识（doctor 输出用）。
    pub fn kind(&self) -> &'static str {
        match self {
            GnomePath::Eval(_) => "Eval",
            GnomePath::Extension(_) => "Extension",
        }
    }

    /// 路径标识枚举（不含桥接句柄，可复制、可穷举）。
    pub fn path_kind(&self) -> GnomePathKind {
        match self {
            GnomePath::Eval(_) => GnomePathKind::Eval,
            GnomePath::Extension(_) => GnomePathKind::Extension,
        }
    }
}

/// GNOME 合成器组件（§3.3 继承层次：`MutterCompositor` 直接继承
/// `WaylandCompositor`——D-Bus Eval/Extension 为共享基础通道）。
///
/// 继承表达：Wayland 会话下额外持有纯 core 的 [`WaylandDisplayServer`]
/// 基类通道（`display_server()` 返回它）；`wayland_core` 为 None 时
/// （X11 会话，或 Wayland 会话 wl_display 连接失败降级）`WaylandCompositor`
/// 的 `display_server()` 按通道可用性 `expect` 短路，调用方须先经
/// [`Self::wayland_display_server`] 确认通道在位。
///
/// 会话无关共享：org.gnome.Shell D-Bus / Eval / Extension /
/// DisplayConfig 在 Wayland 与 X11 会话下行为一致（§8.4 共享能力表）。
pub struct MutterCompositor {
    /// 基类协议通道（仅 Wayland 会话为 Some；GNOME 无私有 Wayland 协议，
    /// 纯 core 层仅供 doctor 报告「协议通道基础」）。
    wayland_core: Option<WaylandDisplayServer>,
    /// 构造期确定的会话类型（审查修正：不再从 `wayland_core` 反推——
    /// Wayland 会话下 wl_display 连接失败降级后仍是 Wayland 会话）。
    session: SessionKind,
    /// Wayland 会话捕获的 display 名（doctor 显示；`WAYLAND_DISPLAY`
    /// 优先，其次 `WAYLAND_SOCKET`，兜底 `"wayland"`）。X11 会话为 None。
    wayland_display_name: Option<String>,
    /// 窗口语义通道（探测后确定）。
    path: GnomePath,
    /// Mutter.DisplayConfig 显示器配置通道。
    display_config: DisplayConfig,
    /// 探测到的版本（决定双路径选择与 doctor 报告）。
    version: GnomeVersion,
    /// session bus 连接（保活句柄，所有 proxy 共享；proxy 内部按需克隆）。
    conn: Connection,
    /// org.gnome.ScreenSaver 探测缓存（doctor 输出用；None=未探测，
    /// Some(false)=不在位——ScreenSaver 归 backends/gnome，本组件只读）。
    screensaver_probe: std::sync::atomic::AtomicU8,
}

impl MutterCompositor {
    /// Wayland 会话装配：连接 session bus → 版本探测 → 双路径选择，
    /// 并组合纯 core 的 [`WaylandDisplayServer`] 基类通道。
    ///
    /// 选择逻辑（§8.4）：
    /// - GNOME <47：先探 Eval；被禁用/失败 → 回退 Extension；
    /// - GNOME 47+：先探 Extension；未安装 → 回退 Eval（若仍可开）。
    ///
    /// 两条路径都不可用时报 [`crate::error::MutterError::Extension`]——
    /// 窗口语义整体缺失，组件不可装配。
    pub async fn new_wayland() -> Result<Self> {
        let conn = Connection::session()
            .await
            .map_err(|e| MutterError::Version(format!("session bus connect: {e}")))?;
        acquire_daemon_bus_name(&conn).await;
        // 构造期捕获 display 名（doctor 输出用）——`WAYLAND_DISPLAY` 优先，
        // `WAYLAND_SOCKET` 次之（`fd:{fd}` 与 `Connection::connect_to_env`
        // 的消费语义一致），两者均缺失时兜底 "wayland"（不应发生：调用方
        // 已按会话探测选定 Wayland）。
        let display_name = wayland_display_name_from_env();
        // wl_display 连接失败不使整个装配失败：D-Bus Eval/Extension 仍是
        // 可用基础通道，降级为 None 并如实记录。
        let wayland_core = degrade_wayland_failure(WaylandDisplayServer::connect());
        Self::with_session(conn, SessionKind::Wayland, wayland_core, Some(display_name)).await
    }

    /// X11 会话装配：无 Wayland 协议通道（D-Bus 即基础通道），仅连接
    /// session bus → 版本探测 → 双路径选择。
    pub async fn new_x11() -> Result<Self> {
        let conn = Connection::session()
            .await
            .map_err(|e| MutterError::Version(format!("session bus connect: {e}")))?;
        acquire_daemon_bus_name(&conn).await;
        Self::with_session(conn, SessionKind::X11, None, None).await
    }

    /// 基于既有 session bus 连接装配（daemon 共享 dbus 句柄场景），
    /// 语义等价于 X11 会话装配（无 Wayland 协议通道，D-Bus 即基础通道）。
    pub async fn with_connection(conn: Connection) -> Result<Self> {
        Self::with_session(conn, SessionKind::X11, None, None).await
    }

    /// 会话无关装配主体：版本探测 → 双路径选择。
    async fn with_session(
        conn: Connection,
        session: SessionKind,
        wayland_core: Option<WaylandDisplayServer>,
        wayland_display_name: Option<String>,
    ) -> Result<Self> {
        let version = crate::version::detect_version(&conn).await?;
        let eval = GnomeEvalBridge::new(conn.clone(), version.clone());
        let extension = ExtensionRunner::new(conn.clone());

        // 首选路径由版本归类决定（§8.4），失败即回退另一路径。
        let path = match version.major {
            GnomeMajor::Pre47 => match eval.probe().await {
                Ok(()) => GnomePath::Eval(eval),
                Err(eval_err) => {
                    tracing::info!(%eval_err, "gnome eval probe failed; falling back to extension");
                    extension
                        .probe()
                        .await
                        .map(|_| GnomePath::Extension(extension))?
                }
            },
            GnomeMajor::V47Plus => match extension.probe().await {
                Ok(()) => GnomePath::Extension(extension),
                Err(ext_err) => {
                    tracing::info!(%ext_err, "gnome extension probe failed; falling back to eval");
                    match eval.probe().await {
                        Ok(()) => GnomePath::Eval(eval),
                        Err(eval_err) => {
                            // 47+ 的 Eval 已被 Shell 默认移除：扩展探测失败才是
                            // 可行动的根因。透出 Eval 文案会给出 47+ 不可执行的
                            // 「install & enable」，并掩盖「已启用但当前会话未
                            // 装载」的真实状态（C-034② / AC-01）。
                            return Err(gnome_47_plus_unavailable_error(
                                &ext_err,
                                &eval_err,
                                &extension_unavailable_recovery(),
                            ));
                        }
                    }
                }
            },
        };

        let display_config = DisplayConfig::new(conn.clone());
        Ok(Self {
            wayland_core,
            session,
            wayland_display_name,
            path,
            version,
            display_config,
            conn,
            screensaver_probe: std::sync::atomic::AtomicU8::new(0),
        })
    }

    /// 会话类型（构造期确定）。
    pub fn session_kind(&self) -> SessionKind {
        self.session
    }

    /// 当前激活的窗口语义路径标识。daemon 事件源标注用——Eval 走 polling
    /// 桥接（`MutterEval`），Extension 走 Shell Extension 信号
    /// （`MutterExtension`），两者事件源标签不同。
    pub fn path_kind(&self) -> GnomePathKind {
        self.path.path_kind()
    }

    /// `WaylandCompositor` 基类通道（§3.3：Wayland 系合成器共享的纯 core
    /// 层）。X11 会话无 Wayland 通道——此时合成器不经 `WaylandCompositor`
    /// 抽象使用（D-Bus 即基础通道），与设计文档一致。
    pub fn wayland_display_server(&self) -> Option<&WaylandDisplayServer> {
        self.wayland_core.as_ref()
    }

    /// 探测并缓存 org.gnome.ScreenSaver 在位性（doctor 输出用）。
    ///
    /// ScreenSaver 服务本身归 backends/gnome 装配——本组件只做**只读
    /// 探测**（NameHasOwner），不调用其方法。
    pub async fn ensure_screensaver_probe(&self) -> bool {
        use std::sync::atomic::Ordering;
        // 0=未探测，1=不在位，2=在位。
        if self.screensaver_probe.load(Ordering::Relaxed) == 2 {
            return true;
        }
        let bus_name =
            zbus::names::BusName::try_from("org.gnome.ScreenSaver").expect("static bus name");
        let dbus = match zbus::fdo::DBusProxy::new(&self.conn).await {
            Ok(d) => d,
            Err(_) => return false,
        };
        let ok = dbus.name_has_owner(bus_name).await.unwrap_or(false);
        self.screensaver_probe
            .store(if ok { 2 } else { 1 }, Ordering::Relaxed);
        ok
    }

    /// doctor 输出（§8.4 验证输出格式）。
    ///
    /// ScreenSaver 位按 [`Self::ensure_screensaver_probe`] 缓存结果渲染，
    /// 未探测/不在位时如实显示 ⚠——不硬编码 ✓。
    pub fn doctor_lines(&self) -> Vec<String> {
        use std::sync::atomic::Ordering;
        let screensaver = match self.screensaver_probe.load(Ordering::Relaxed) {
            2 => "✓",
            _ => "⚠",
        };
        let mut lines = Vec::new();
        match self.session {
            SessionKind::Wayland => match (&self.wayland_core, &self.wayland_display_name) {
                (Some(wl), Some(name)) => {
                    lines.push(wayland_protocol_line(name, wl.global_count()))
                }
                _ => lines.push(degraded_wayland_protocol_line(
                    self.wayland_display_name.as_deref().unwrap_or("wayland"),
                )),
            },
            SessionKind::X11 => lines.push(x11_protocol_line()),
        }
        lines.extend([
            format!(
                "{} GNOME 版本   : GNOME {} ({})",
                "✓",
                self.version.full,
                if self.version.is_47_plus() {
                    "Eval 受限"
                } else {
                    "Eval 可用"
                }
            ),
            format!(
                "✓ 后端路径     : {} (agent-shell-bridge@tsic.top)",
                self.path.kind()
            ),
            format!(
                "✓ D-Bus 接口   : org.gnome.Shell ✓, DisplayConfig ✓, ScreenSaver {screensaver}"
            ),
            "⚠ 窗口操作     : 受限（无 move/resize/workspace）".to_string(),
        ]);
        lines
    }

    /// doctor 输出的异步版本：先补齐 org.gnome.ScreenSaver 在位性懒探测
    /// 再渲染（与 KWin `/Scripting`、DDE 分支的 `doctor_lines_async` 同口径，
    /// 使 daemon doctor 路径不落空——同类的懒探测修正）。
    pub async fn doctor_lines_async(&self) -> Vec<String> {
        let _ = self.ensure_screensaver_probe().await;
        self.doctor_lines()
    }

    // ───────────────────────── 内部分派 ─────────────────────────

    /// 列窗口：按当前路径分派。
    async fn windows(
        &self,
    ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WindowInfo>> {
        match &self.path {
            GnomePath::Eval(e) => Ok(e.list_windows().await?),
            GnomePath::Extension(x) => Ok(x.list_windows().await?),
        }
    }

    /// 单窗操作分派（focus/close/minimize/maximize）。
    async fn window_op(
        &self,
        id: &agent_shell_core::types::WindowId,
        op: OpKind,
    ) -> agent_shell_core::error::Result<()> {
        let nid = id.native_id.as_str();
        match (&self.path, op) {
            (GnomePath::Eval(e), OpKind::Focus) => Ok(e.focus_window(nid).await?),
            (GnomePath::Eval(e), OpKind::Close) => Ok(e.close_window(nid).await?),
            (GnomePath::Eval(e), OpKind::Minimize(v)) => Ok(e.minimize_window(nid, v).await?),
            (GnomePath::Eval(e), OpKind::Maximize(v)) => Ok(e.maximize_window(nid, v).await?),
            (GnomePath::Extension(x), OpKind::Focus) => Ok(x.focus_window(nid).await?),
            (GnomePath::Extension(x), OpKind::Close) => Ok(x.close_window(nid).await?),
            (GnomePath::Extension(x), OpKind::Minimize(v)) => Ok(x.minimize_window(nid, v).await?),
            (GnomePath::Extension(x), OpKind::Maximize(v)) => Ok(x.maximize_window(nid, v).await?),
        }
    }
}

/// 从环境捕获 Wayland display 名（doctor 输出用）。
///
/// `WAYLAND_DISPLAY` 优先；`WAYLAND_SOCKET` 次之，渲染为 `fd:{fd}`（与
/// `wayland_client::Connection::connect_to_env` 的 socket 消费语义一致，
/// 该连接会从环境移除 WAYLAND_SOCKET——须在 connect 前捕获）。两者均缺失
/// 时兜底 `"wayland"`（正常不应发生：调用方已按会话探测选定 Wayland）。
fn wayland_display_name_from_env() -> String {
    wayland_display_name(
        std::env::var("WAYLAND_DISPLAY").ok(),
        std::env::var("WAYLAND_SOCKET").ok(),
    )
}

/// 由两个环境变量值解析 display 名（纯函数，可注入测试）。
///
/// `WAYLAND_DISPLAY` 优先；`WAYLAND_SOCKET` 次之，渲染为 `fd:{fd}`（与
/// `wayland_client::Connection::connect_to_env` 的 socket 消费语义一致）；
/// 两者均缺失时兜底 `"wayland"`。
fn wayland_display_name(wayland_display: Option<String>, wayland_socket: Option<String>) -> String {
    if let Some(name) = wayland_display.filter(|s| !s.is_empty()) {
        return name;
    }
    if let Some(fd) = wayland_socket.filter(|s| !s.is_empty()) {
        return format!("fd:{fd}");
    }
    "wayland".to_string()
}

/// wl_display 连接失败降级：D-Bus Eval/Extension 仍是可用基础通道，
/// 整体装配不失败（审查项 2）。返回 None 并记录专用错误分类（审查项 1）。
fn degrade_wayland_failure(
    result: agent_shell_core::error::Result<WaylandDisplayServer>,
) -> Option<WaylandDisplayServer> {
    match result {
        Ok(wl) => Some(wl),
        Err(e) => {
            let err = MutterError::Wayland(e.to_string());
            tracing::warn!(error = %err, "wayland display server connect failed; falling back to D-Bus-only channel");
            None
        }
    }
}

/// 在 session bus 上申请 daemon 的 well-known 名（[`DAEMON_BUS_NAME`]）。
///
/// extension.js 据此校验 `org.gnome.Shell.AgentShell` 的方法调用确实来自
/// agent-shell-daemon（而非任意同 uid 进程）。申请失败不阻断装配——extension
/// 侧的 sender 校验会在 probe 阶段如实报错，走既有降级链（§8.1 安全）。
async fn acquire_daemon_bus_name(conn: &Connection) {
    // request_name 用默认 flags（含 DoNotQueue）——名称已被他人持有时直接
    // 返回 Error::NameTaken。单实例锁下正常应为 PrimaryOwner；失败不阻断装配，
    // extension 侧的 sender 校验会在 probe 阶段如实报错，走既有降级链。
    if let Err(e) = conn.request_name(DAEMON_BUS_NAME).await {
        tracing::warn!(
            error = %e,
            name = DAEMON_BUS_NAME,
            "request daemon well-known name failed; extension sender validation will reject calls"
        );
    }
}

/// 扩展不可用时的恢复动作：按安装目录与 user-enabled 真值分类。
///
/// 只有真值明确才下结论；探测命令不可达时保留原因，不猜测状态。
fn extension_unavailable_recovery() -> String {
    let is_installed = crate::install::is_installed();
    let enabled_state = if is_installed {
        crate::install::probe_enabled_for_installed()
    } else {
        crate::install::EnableProbe::Disabled
    };
    crate::install::unavailable_recovery(is_installed, &enabled_state)
}

/// GNOME 47+ 两条路径都失败时的装配错误。
///
/// Eval 在 47+ 是预期不可用（Shell 已移除 developer-tools key）；扩展探测
/// 错误才是可行动的根因。错误必须同时保留两者并附按当前状态分类的恢复动作，
/// 不能把 47+ 的 Eval 文案当作最终原因（C-020 明确原因 / C-034② 可归因）。
fn gnome_47_plus_unavailable_error(
    extension_error: &MutterError,
    eval_error: &MutterError,
    recovery: &str,
) -> MutterError {
    let recovery = if recovery.is_empty() {
        String::new()
    } else {
        format!("; {recovery}")
    };
    MutterError::Extension(format!(
        "Shell Extension path unavailable: {extension_error}; \
         Eval fallback unavailable on GNOME 47+: {eval_error}{recovery}"
    ))
}

/// Wayland 协议通道 doctor 行（connected 分支）。
fn wayland_protocol_line(display: &str, globals: usize) -> String {
    format!("✓ Wayland 显示  : {display} (wl_display connected, {globals} globals)")
}

/// Wayland 协议通道 doctor 行（wl_display 连接失败降级分支）。
fn degraded_wayland_protocol_line(display: &str) -> String {
    format!(
        "⚠ 协议通道     : D-Bus（org.gnome.Shell；Wayland 会话 {display} 连接失败，仅 D-Bus 可用）"
    )
}

/// X11 协议通道 doctor 行。
fn x11_protocol_line() -> String {
    "⚠ 协议通道     : D-Bus（org.gnome.Shell，X11 会话无 Wayland 绑定）".to_string()
}

/// 窗口写操作类别（内部分派用，避免四份重复 match）。
enum OpKind {
    Focus,
    Close,
    Minimize(bool),
    Maximize(bool),
}

/// §3.3 继承层次落地：`MutterCompositor` 直接继承 `WaylandCompositor`
/// （组合 `WaylandDisplayServer` 基类通道）。
///
/// 仅协议通道在位（`wayland_core == Some`）时满足本抽象——X11 会话、
/// 以及 Wayland 会话 wl_display 连接失败降级后 `wayland_core == None`，
/// 合成器不经 Wayland 系抽象使用（D-Bus Eval/Extension 即基础通道）。
impl WaylandCompositor for MutterCompositor {
    fn display_server(&self) -> &WaylandDisplayServer {
        self.wayland_core
            .as_ref()
            .expect("Wayland display channel unavailable: wl_display connection is None (X11 session or degraded Wayland session); check wayland_display_server() first")
    }
}

#[async_trait]
impl DesktopComponent for MutterCompositor {
    fn name(&self) -> &'static str {
        "mutter-compositor"
    }

    fn component_type(&self) -> agent_shell_core::component::ComponentType {
        agent_shell_core::component::ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用（双路径至少其一已确认）
    }

    async fn health(&self) -> agent_shell_core::component::ComponentHealth {
        use agent_shell_core::component::ComponentHealth;
        // DisplayConfig 可达性是唯一会话级健康信号——窗口路径构造时已
        // 确认，DisplayConfig 失败只降级显示器布局能力。
        match self.display_config.probe().await {
            Ok(()) => ComponentHealth::Healthy,
            Err(e) => ComponentHealth::Degraded(format!("DisplayConfig unreachable: {e}")),
        }
    }
}

#[async_trait]
impl CompositorComponent for MutterCompositor {
    /// 能力矩阵如实上报（§8.4）：GNOME 无 move/resize/工作区切换/
    /// 原生事件流；工作区列表只读可枚举。monitor_layout=true 仅代表
    /// 可读布局（GetCurrentState）。
    fn capabilities(&self) -> agent_shell_core::component::BackendCapabilities {
        agent_shell_core::component::BackendCapabilities {
            // focus/close/minimize/maximize 经 Eval/Extension 可用。
            window_management: true,
            // 工作区切换/移窗仍无接口——列表只读能力不声明为「管理」。
            workspace_management: false,
            monitor_layout: true,
            // Extension 三信号存在，但归一化依赖 extension.js 部署且
            // WindowOpened 详情为空——T3b 前不声明，避免调用方依赖
            // 一个语义未定的流（与 KWin 同口径）。
            window_events: false,
            workspace_events: false,
            native_input: false,   // portal RemoteDesktop（输入组件）
            native_capture: false, // portal ScreenCast（capture 组件）
            virtual_desktops: false,
            effects_control: false,
        }
    }

    async fn list_windows(
        &self,
    ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WindowInfo>> {
        self.windows().await
    }

    async fn focus_window(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<()> {
        self.window_op(id, OpKind::Focus).await
    }

    /// 当前活动窗口（hasFocus 位筛选；桌面无焦点返回 None）。
    async fn get_active_window(
        &self,
    ) -> agent_shell_core::error::Result<Option<agent_shell_core::types::WindowInfo>> {
        match &self.path {
            GnomePath::Eval(e) => Ok(e.get_active_window().await?),
            GnomePath::Extension(x) => Ok(x.get_active_window().await?),
        }
    }

    /// 移动：Extension 路径有 `MoveWindow`（meta_window.move_frame）——
    /// X11 会话下有效，Wayland 会话下 Mutter 可能静默拒绝（move_frame
    /// 对不可移动窗口为 no-op）；Eval 路径无稳定 move 接口。能力矩阵
    /// 不声明 move（见 capabilities），本方法仅供显式调用方使用。
    async fn move_window(
        &self,
        id: &agent_shell_core::types::WindowId,
        x: i32,
        y: i32,
    ) -> agent_shell_core::error::Result<()> {
        match &self.path {
            GnomePath::Extension(ext) => Ok(ext.move_window(&id.native_id, x, y).await?),
            GnomePath::Eval(_) => Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "mutter: window move unavailable on Eval path".into(),
            )),
        }
    }

    /// 缩放：同 move_window，受限报错。
    async fn resize_window(
        &self,
        _id: &agent_shell_core::types::WindowId,
        _w: i32,
        _h: i32,
    ) -> agent_shell_core::error::Result<()> {
        Err(agent_shell_core::error::AgentShellError::NotImplemented(
            "mutter: window resize not supported on GNOME (no protocol; portal-only)".into(),
        ))
    }

    async fn minimize_window(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<()> {
        self.window_op(id, OpKind::Minimize(true)).await
    }

    async fn unminimize_window(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<()> {
        self.window_op(id, OpKind::Minimize(false)).await
    }

    async fn maximize_window(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<()> {
        self.window_op(id, OpKind::Maximize(true)).await
    }

    async fn close_window(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<()> {
        self.window_op(id, OpKind::Close).await
    }

    /// 几何一次设定：move+resize 均受限，整体报错。
    async fn set_window_geometry(
        &self,
        _id: &agent_shell_core::types::WindowId,
        _geo: agent_shell_core::types::Rect,
    ) -> agent_shell_core::error::Result<()> {
        Err(agent_shell_core::error::AgentShellError::NotImplemented(
            "mutter: set_geometry not supported on GNOME (no protocol; portal-only)".into(),
        ))
    }

    /// 单窗查询：list_windows 过滤。
    async fn get_window_info(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<agent_shell_core::types::WindowInfo> {
        self.windows()
            .await?
            .into_iter()
            .find(|w| w.id == *id)
            .ok_or_else(|| {
                agent_shell_core::error::AgentShellError::WindowNotFound(id.native_id.clone())
            })
    }

    /// 原始窗口标识枚举是否仍包含目标（Eval 与 Extension 各自直读 actor id）。
    ///
    /// 只有原始枚举明确不含目标才是权威缺席；逐窗详情投影失败不再把仍存在
    /// 的窗口误报成 `NotFound`。
    async fn window_presence(
        &self,
        id: &agent_shell_core::types::WindowId,
    ) -> agent_shell_core::error::Result<Option<bool>> {
        let present = match &self.path {
            GnomePath::Eval(e) => e.window_presence(&id.native_id).await?,
            GnomePath::Extension(x) => x.window_presence(&id.native_id).await?,
        };
        Ok(Some(present))
    }

    /// 工作区列表：按当前路径分派。GNOME 工作区以 0 基序号为原生标识
    /// （与窗口 `workspace` 字段同一标识空间），`number` 为从 1 开始的
    /// 展示序号；名称由 GNOME 侧按序号合成（Meta.Workspace 无名称接口）。
    /// 单一工作区同样是单元素列表。
    async fn list_workspaces(
        &self,
    ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WorkspaceInfo>> {
        match &self.path {
            GnomePath::Eval(e) => Ok(e.list_workspaces().await?),
            GnomePath::Extension(x) => Ok(x.list_workspaces().await?),
        }
    }

    async fn activate_workspace(
        &self,
        _id: &agent_shell_core::types::WorkspaceId,
    ) -> agent_shell_core::error::Result<()> {
        Err(agent_shell_core::error::AgentShellError::NotImplemented(
            "mutter: workspace activation not supported on GNOME".into(),
        ))
    }

    async fn move_window_to_workspace(
        &self,
        _wid: &agent_shell_core::types::WindowId,
        _ws: &agent_shell_core::types::WorkspaceId,
    ) -> agent_shell_core::error::Result<()> {
        Err(agent_shell_core::error::AgentShellError::NotImplemented(
            "mutter: move-to-workspace not supported on GNOME".into(),
        ))
    }

    /// 监视器列表：Mutter.DisplayConfig GetCurrentState → core MonitorInfo。
    ///
    /// 尺寸来源：逻辑监视器承载的物理监视器的**当前活动模式**（物理像素）；
    /// `geometry` 按缩放因子换算为逻辑像素（与 core 类型注释一致——
    /// Wayland 系 geometry 为缩放后坐标）。活动模式探测失败时尺寸为 0
    /// 并记录 warn（不猜测）。物理尺寸填 physical_geometry。
    async fn list_monitors(
        &self,
    ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::MonitorInfo>> {
        let layout = self.display_config.get_current_state().await?;
        Ok(layout
            .logical_monitors
            .iter()
            .enumerate()
            .map(|(i, lm)| {
                // 首个连接器对应的物理监视器（克隆模式下取主承载者）。
                let phys = lm
                    .connectors
                    .first()
                    .and_then(|c| layout.monitors.iter().find(|m| &m.connector == c));
                let (w, h) = phys.and_then(|m| m.active_mode_size()).unwrap_or((0, 0));
                if phys.and_then(|m| m.active_mode_size()).is_none() {
                    tracing::warn!(
                        connectors = ?lm.connectors,
                        "active mode size unknown for logical monitor {i}"
                    );
                }
                agent_shell_core::types::MonitorInfo {
                    id: agent_shell_core::types::MonitorId {
                        native_id: lm
                            .connectors
                            .first()
                            .cloned()
                            .unwrap_or_else(|| format!("logical-{i}")),
                        de_type: agent_shell_core::types::DesktopEnvironment::GNOME,
                    },
                    name: lm.connectors.first().cloned().unwrap_or_default(),
                    geometry: agent_shell_core::types::Rect {
                        x: lm.x,
                        y: lm.y,
                        width: if lm.scale > 0.0 {
                            (w as f64 / lm.scale).round() as i32
                        } else {
                            w
                        },
                        height: if lm.scale > 0.0 {
                            (h as f64 / lm.scale).round() as i32
                        } else {
                            h
                        },
                    },
                    physical_geometry: agent_shell_core::types::Rect {
                        x: lm.x,
                        y: lm.y,
                        width: w,
                        height: h,
                    },
                    scale: lm.scale,
                    is_primary: lm.primary,
                    workspace_id: None,
                }
            })
            .collect())
    }

    /// 订阅事件流：仅 Extension 路径有三信号可订阅；Eval 路径无事件流。
    ///
    /// 返回的是 Extension 三信号的原始归一化流（WindowOpened /
    /// ActiveWindowChanged→Focused / WindowClosed）。capabilities().
    /// window_events 为 false——DesktopEvent 全量归一化在 T3b 落地；
    /// 调用方若订阅拿到的是明确的信号子集而非永不产出的空壳。
    async fn subscribe(
        &self,
    ) -> agent_shell_core::error::Result<Box<dyn agent_shell_core::EventStream>> {
        match &self.path {
            GnomePath::Extension(x) => Ok(x.subscribe().await?),
            GnomePath::Eval(_) => Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "mutter: no event stream on Eval path (install extension for signals)".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::WindowType;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// 独立私有 session bus（避免 `Connection::session()` 环境变量在并行
    /// 测试间竞争）。daemon 与 mock shell 服务共享同一地址。
    struct TestBus {
        addr: String,
        _child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = {
                let _fork_guard = crate::fork_guard::lock();
                std::process::Command::new("dbus-daemon")
                    .args(["--session", "--nofork", "--print-address=1"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("dbus-daemon must be installed for mutter doctor tests")
            };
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

    /// 逐字节读地址行：`dbus-daemon --print-address=1` 恰好一行。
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

    /// mock `org.gnome.Shell.Eval`：工作区脚本按真实 shell 的编码层回包
    /// （`JSON.stringify(eval(code))`，脚本自身 stringify 后即为带引号的
    /// JSON 字符串）；其余脚本返回 `(true, "null")`——`null` 是合法 JSON，
    /// `eval_js` 解析通过即 `probe()` 成功。
    struct FakeShell {
        version: String,
        eval_succeeds: bool,
        windows_payload: String,
        ids_payload: String,
        ids_fail: bool,
    }

    #[zbus::interface(name = "org.gnome.Shell")]
    impl FakeShell {
        fn eval(&self, script: String) -> (bool, String) {
            if !self.eval_succeeds {
                return (false, "shell-side failure: Eval unavailable".to_string());
            }
            if script == GnomeEvalBridge::LIST_WINDOW_IDS_JS {
                if self.ids_fail {
                    return (
                        false,
                        "shell-side failure: id enumeration failed".to_string(),
                    );
                }
                return (
                    true,
                    serde_json::to_string(&self.ids_payload)
                        .expect("encode window ids Eval result"),
                );
            }
            if script.contains("workspace_manager") {
                return (
                    true,
                    serde_json::to_string(GNOME_LIST_WORKSPACES_PAYLOAD)
                        .expect("encode shell Eval result"),
                );
            }
            // 窗口列表脚本（唯一带 hasFocus 的 JS 片段）。
            if script.contains("get_window_actors") && script.contains("hasFocus") {
                return (
                    true,
                    serde_json::to_string(&self.windows_payload).expect("encode shell Eval result"),
                );
            }
            // 聚焦脚本返回 'true'/'false' 字符串（窗口是否找到）。
            if script.contains("meta_window.activate") {
                let found = script.contains("52877633");
                return (
                    true,
                    format!("\"{}\"", if found { "true" } else { "false" }),
                );
            }
            (true, "null".to_string())
        }

        #[zbus(property)]
        fn shell_version(&self) -> String {
            self.version.clone()
        }
    }

    async fn spawn_fake_shell(bus: &TestBus) -> zbus::Connection {
        spawn_fake_shell_version(bus, "45.2", true).await
    }

    async fn spawn_fake_shell_version(
        bus: &TestBus,
        version: &str,
        eval_succeeds: bool,
    ) -> zbus::Connection {
        spawn_fake_shell_config(
            bus,
            version,
            eval_succeeds,
            GNOME_LIST_WINDOWS_PAYLOAD,
            "[52877633]",
            false,
        )
        .await
    }

    async fn spawn_fake_shell_config(
        bus: &TestBus,
        version: &str,
        eval_succeeds: bool,
        windows_payload: &str,
        ids_payload: &str,
        ids_fail: bool,
    ) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                "/org/gnome/Shell",
                FakeShell {
                    version: version.to_string(),
                    eval_succeeds,
                    windows_payload: windows_payload.to_string(),
                    ids_payload: ids_payload.to_string(),
                    ids_fail,
                },
            )
            .await
            .expect("register org.gnome.Shell");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.gnome.Shell".to_string()).expect("valid bus name");
        conn.request_name(name)
            .await
            .expect("claim org.gnome.Shell");
        conn
    }

    async fn spawn_eval_disabled_shell(bus: &TestBus, version: &str) -> zbus::Connection {
        spawn_fake_shell_version(bus, version, false).await
    }

    /// mock `org.gnome.Shell.AgentShell`：ListWindows 原样返回固定载荷。
    struct FakeAgentShell {
        payload: String,
        ids_payload: String,
    }

    #[zbus::interface(name = "org.gnome.Shell.AgentShell")]
    impl FakeAgentShell {
        fn list_windows(&self) -> String {
            self.payload.clone()
        }
        fn list_window_ids(&self) -> String {
            self.ids_payload.clone()
        }
        fn list_workspaces(&self) -> String {
            GNOME_LIST_WORKSPACES_PAYLOAD.to_string()
        }
        fn get_active_window(&self) -> String {
            String::new()
        }
        fn focus_window(&self, _window_id: u32) {}
        fn move_window(&self, _window_id: u32, _x: i32, _y: i32) {}
        fn close_window(&self, _window_id: u32) {}
        fn minimize_window(&self, _window_id: u32, _minimize: bool) {}
        fn maximize_window(&self, _window_id: u32, _maximize: bool) {}
    }

    async fn spawn_fake_agent_shell(bus: &TestBus, payload: &str) -> zbus::Connection {
        spawn_fake_agent_shell_with_ids(bus, payload, "[52877633]").await
    }

    async fn spawn_fake_agent_shell_with_ids(
        bus: &TestBus,
        payload: &str,
        ids_payload: &str,
    ) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                "/org/gnome/Shell/AgentShell",
                FakeAgentShell {
                    payload: payload.to_string(),
                    ids_payload: ids_payload.to_string(),
                },
            )
            .await
            .expect("register org.gnome.Shell.AgentShell");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.gnome.Shell.AgentShell".to_string())
            .expect("valid bus name");
        conn.request_name(name)
            .await
            .expect("claim org.gnome.Shell.AgentShell");
        conn
    }

    /// 旧版扩展：仍声明同一 D-Bus 接口并可执行 `CloseWindow`，但没有
    /// `ListWindowIds`（升级 daemon 不会替换已装载的扩展代码）。
    struct LegacyAgentShell {
        close_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[zbus::interface(name = "org.gnome.Shell.AgentShell")]
    impl LegacyAgentShell {
        fn list_windows(&self) -> String {
            GNOME_LIST_WINDOWS_PAYLOAD.to_string()
        }
        fn list_workspaces(&self) -> String {
            GNOME_LIST_WORKSPACES_PAYLOAD.to_string()
        }
        fn get_active_window(&self) -> String {
            String::new()
        }
        fn focus_window(&self, _window_id: u32) {}
        fn move_window(&self, _window_id: u32, _x: i32, _y: i32) {}
        fn close_window(&self, _window_id: u32) {
            self.close_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn minimize_window(&self, _window_id: u32, _minimize: bool) {}
        fn maximize_window(&self, _window_id: u32, _maximize: bool) {}
    }

    async fn spawn_legacy_agent_shell(
        bus: &TestBus,
        close_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                "/org/gnome/Shell/AgentShell",
                LegacyAgentShell { close_calls },
            )
            .await
            .expect("register legacy org.gnome.Shell.AgentShell");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.gnome.Shell.AgentShell".to_string())
            .expect("valid bus name");
        conn.request_name(name)
            .await
            .expect("claim org.gnome.Shell.AgentShell");
        conn
    }

    /// 更新并重载后的扩展：声明 `ListWindowIds`，`CloseWindow` 真实移除目标。
    struct RecoveredAgentShell {
        window_ids: std::sync::Mutex<Vec<u32>>,
        close_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[zbus::interface(name = "org.gnome.Shell.AgentShell")]
    impl RecoveredAgentShell {
        fn list_windows(&self) -> String {
            if self.window_ids.lock().unwrap().contains(&52877633) {
                GNOME_LIST_WINDOWS_PAYLOAD.to_string()
            } else {
                "[]".to_string()
            }
        }
        fn list_window_ids(&self) -> String {
            serde_json::to_string(&*self.window_ids.lock().unwrap()).expect("encode window ids")
        }
        fn list_workspaces(&self) -> String {
            GNOME_LIST_WORKSPACES_PAYLOAD.to_string()
        }
        fn get_active_window(&self) -> String {
            String::new()
        }
        fn focus_window(&self, _window_id: u32) {}
        fn move_window(&self, _window_id: u32, _x: i32, _y: i32) {}
        fn close_window(&self, window_id: u32) {
            self.close_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.window_ids
                .lock()
                .unwrap()
                .retain(|id| *id != window_id);
        }
        fn minimize_window(&self, _window_id: u32, _minimize: bool) {}
        fn maximize_window(&self, _window_id: u32, _maximize: bool) {}
    }

    async fn spawn_recovered_agent_shell(
        bus: &TestBus,
        window_ids: Vec<u32>,
        close_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                "/org/gnome/Shell/AgentShell",
                RecoveredAgentShell {
                    window_ids: std::sync::Mutex::new(window_ids),
                    close_calls,
                },
            )
            .await
            .expect("register recovered org.gnome.Shell.AgentShell");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.gnome.Shell.AgentShell".to_string())
            .expect("valid bus name");
        conn.request_name(name)
            .await
            .expect("claim org.gnome.Shell.AgentShell");
        conn
    }

    /// GNOME 51.1 Wayland 真机会话 `ListWindows` 的返回串（真窗口取值）。
    ///
    /// 采集自 gnome-text-editor 窗口：几何是 `get_frame_rect` 四边显式取值的
    /// 结果；`workspace` 是 0 基序号；`windowType` 是契约枚举名。载荷形状即
    /// 扩展与 daemon 之间的线格式。
    const GNOME_LIST_WINDOWS_PAYLOAD: &str = r#"[{"id":52877633,"title":"New Document (Draft) - Text Editor","appId":"org.gnome.TextEditor","pid":619,"minimized":false,"maximized":false,"fullscreen":false,"geometry":{"x":290,"y":156,"width":700,"height":520},"workspace":0,"windowType":"Normal","keepAbove":false,"hasFocus":true}]"#;

    /// GNOME 51.1 真机会话 `ListWorkspaces` 的返回串（两工作区，第 1 个当前）。
    const GNOME_LIST_WORKSPACES_PAYLOAD: &str = r#"[{"id":0,"name":"Workspace 1","number":1,"isActive":true},{"id":1,"name":"Workspace 2","number":2,"isActive":false}]"#;

    /// Extension 载荷 → core `WindowInfo`：几何/工作区/类型不得退化为默认值。
    #[tokio::test]
    async fn extension_list_windows_projects_geometry_type_and_workspace() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_agent_shell(&bus, GNOME_LIST_WINDOWS_PAYLOAD).await;
        let conn = bus.connect().await;
        let windows = crate::extension::ExtensionRunner::new(conn)
            .list_windows()
            .await
            .expect("extension payload parses over D-Bus");
        assert_eq!(windows.len(), 1, "one window in the captured payload");
        let window = &windows[0];
        assert_eq!(window.id.native_id, "52877633");
        assert_eq!(
            window.geometry,
            agent_shell_core::types::Rect {
                x: 290,
                y: 156,
                width: 700,
                height: 520,
            }
        );
        // 载荷不带 frameGeometry 时按既有规则回落内容几何（同源）。
        assert_eq!(window.frame_geometry, window.geometry);
        assert_eq!(
            window.workspace_id.as_ref().map(|w| w.native_id.as_str()),
            Some("0")
        );
        assert_eq!(window.window_type, WindowType::Normal);
        assert!(!window.keep_above);
    }

    /// Eval 路径：正常关闭后原始 id 枚举明确不含目标 → `Some(false)`（可确认关闭）。
    #[tokio::test]
    async fn eval_window_presence_reports_authoritative_absence_after_close() {
        use agent_shell_core::types::{DesktopEnvironment, WindowId};
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_config(&bus, "45.2", true, "[]", "[]", false).await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Eval);
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert_eq!(
            comp.window_presence(&id).await.expect("eval presence"),
            Some(false)
        );
    }

    /// Eval 路径：原始 id 仍含目标但详情投影漏项 → `Some(true)`；原始枚举
    /// 读取失败 → 错误（均不得被当作缺席确认关闭）。
    #[tokio::test]
    async fn eval_window_presence_rejects_projection_omission_and_read_failure() {
        use agent_shell_core::types::{DesktopEnvironment, WindowId};
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_config(
            &bus,
            "45.2",
            true,
            r#"[{"title":"entry without id"}]"#,
            "[52877633]",
            false,
        )
        .await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Eval);
        assert!(
            comp.list_windows().await.is_err(),
            "detail projection must fail"
        );
        assert_eq!(
            comp.window_presence(&id)
                .await
                .expect("raw id still present"),
            Some(true)
        );

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_config(
            &bus,
            "45.2",
            true,
            GNOME_LIST_WINDOWS_PAYLOAD,
            "[52877633]",
            true,
        )
        .await;
        let comp = build(&bus, None).await;
        assert!(
            comp.window_presence(&id).await.is_err(),
            "raw enumeration failure must not confirm absence"
        );
    }

    /// Extension 路径：正常关闭后原始 id 枚举明确不含目标 → `Some(false)`。
    #[tokio::test]
    async fn extension_window_presence_reports_authoritative_absence_after_close() {
        use agent_shell_core::types::{DesktopEnvironment, WindowId};
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", true).await;
        let _agent = spawn_fake_agent_shell_with_ids(&bus, "[]", "[]").await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert_eq!(
            comp.window_presence(&id).await.expect("extension presence"),
            Some(false)
        );
    }

    /// Extension 路径：原始 id 仍含目标但详情投影漏项 → `Some(true)`；
    /// 原始枚举载荷损坏 → 错误（均不得被当作缺席确认关闭）。
    #[tokio::test]
    async fn extension_window_presence_rejects_projection_omission_and_read_failure() {
        use agent_shell_core::types::{DesktopEnvironment, WindowId};
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", true).await;
        let _agent = spawn_fake_agent_shell_with_ids(
            &bus,
            r#"[{"title":"entry without id"}]"#,
            "[52877633]",
        )
        .await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);
        assert!(comp.list_windows().await.expect("list").is_empty());
        assert_eq!(
            comp.window_presence(&id)
                .await
                .expect("raw id still present"),
            Some(true)
        );

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", true).await;
        let _agent = spawn_fake_agent_shell_with_ids(&bus, "[]", "not-json").await;
        let comp = build(&bus, None).await;
        assert!(
            comp.window_presence(&id).await.is_err(),
            "malformed raw enumeration must not confirm absence"
        );
    }

    /// 旧版扩展已装载且未声明 `ListWindowIds`：仍可装配并用 `ListWindows`
    /// 完成列表与单窗查询；依赖 `ListWindowIds` 的关闭在发出 `CloseWindow`
    /// 之前拒绝，并透出更新与重载路径。
    #[tokio::test]
    async fn legacy_extension_keeps_reads_and_rejects_close_before_send() {
        use agent_shell_core::error::AgentShellError;
        use agent_shell_core::types::{DesktopEnvironment, Rect, WindowId};

        let bus = TestBus::start().await;
        // GNOME 47+ 默认没有可回退的 Eval。
        let _shell = spawn_fake_shell_version(&bus, "51.1", false).await;
        let close_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _legacy = spawn_legacy_agent_shell(&bus, std::sync::Arc::clone(&close_calls)).await;

        let conn = bus.connect().await;
        let comp = MutterCompositor::with_connection(conn)
            .await
            .expect("a loaded legacy extension still serves ListWindows operations");
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };

        let windows = comp
            .list_windows()
            .await
            .expect("list must keep working through ListWindows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id.native_id, "52877633");
        let info = comp
            .get_window_info(&id)
            .await
            .expect("info must keep working through ListWindows");
        assert_eq!(
            info.geometry,
            Rect {
                x: 290,
                y: 156,
                width: 700,
                height: 520,
            }
        );
        let presence_err = comp
            .window_presence(&id)
            .await
            .expect_err("raw id enumeration is unavailable on the legacy extension");
        assert!(
            presence_err
                .to_string()
                .contains("agent-shell extension install"),
            "presence must surface the actionable update path: {presence_err}"
        );

        let err = comp
            .close_window(&id)
            .await
            .expect_err("close requires ListWindowIds to confirm absence");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err}"
        );
        let message = err.to_string();
        assert!(message.contains("ListWindowIds"), "{message}");
        assert!(
            message.contains("agent-shell extension install"),
            "update path must be executable: {message}"
        );
        assert!(
            message.contains("log out and back in"),
            "reload path must be executable: {message}"
        );
        assert!(
            !message.contains("not registered"),
            "outdated extension is loaded, not missing: {message}"
        );
        assert_eq!(
            close_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "close must be rejected before any CloseWindow is issued"
        );
    }

    /// 更新扩展文件并重载进入新会话后，关闭实际执行并由原始 id 枚举确认。
    #[tokio::test]
    async fn reloaded_extension_with_list_window_ids_confirms_actual_close() {
        use agent_shell_core::error::AgentShellError;
        use agent_shell_core::types::{DesktopEnvironment, WindowId};

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", false).await;
        let close_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _recovered =
            spawn_recovered_agent_shell(&bus, vec![52877633], std::sync::Arc::clone(&close_calls))
                .await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);
        let id = WindowId {
            native_id: "52877633".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert_eq!(
            comp.window_presence(&id)
                .await
                .expect("present before close"),
            Some(true)
        );

        comp.close_window(&id)
            .await
            .expect("extension close executes");
        assert_eq!(
            close_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the recovered extension path must actually issue CloseWindow"
        );
        assert_eq!(
            comp.window_presence(&id)
                .await
                .expect("raw enumeration after close"),
            Some(false),
            "ListWindowIds must confirm the window actually disappeared"
        );
        assert!(matches!(
            comp.get_window_info(&id).await,
            Err(AgentShellError::WindowNotFound(_))
        ));
    }

    /// GNOME <47：工作区列表按 Eval 分派并解析；切换仍如实报未实现，
    /// 能力矩阵不声明 workspace_management。
    #[tokio::test]
    async fn eval_list_workspaces_dispatches_and_keeps_switch_unimplemented() {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId};

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Eval);

        let spaces = comp
            .list_workspaces()
            .await
            .expect("eval workspace listing parses");
        assert_eq!(spaces.len(), 2, "captured payload carries two workspaces");
        assert_eq!(spaces[0].id.native_id, "0");
        assert_eq!(spaces[0].id.de_type, DesktopEnvironment::GNOME);
        assert_eq!(spaces[0].name, "Workspace 1");
        assert_eq!(spaces[0].number, 1);
        assert!(spaces[0].is_active);
        assert_eq!(spaces[1].number, 2);
        assert!(!spaces[1].is_active);

        let err = comp
            .activate_workspace(&WorkspaceId {
                native_id: "1".into(),
                de_type: DesktopEnvironment::GNOME,
            })
            .await
            .expect_err("GNOME workspace switching must stay unimplemented");
        assert!(matches!(
            err,
            agent_shell_core::error::AgentShellError::NotImplemented(_)
        ));
        assert!(!comp.capabilities().workspace_management);
    }

    /// GNOME 47+：工作区列表按 Extension 分派并解析（与 Eval 同一投影形态）。
    #[tokio::test]
    async fn extension_list_workspaces_dispatches_and_parses() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", true).await;
        let _agent = spawn_fake_agent_shell(&bus, GNOME_LIST_WINDOWS_PAYLOAD).await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);

        let spaces = comp
            .list_workspaces()
            .await
            .expect("extension workspace listing parses");
        assert_eq!(spaces.len(), 2, "captured payload carries two workspaces");
        assert_eq!(spaces[0].id.native_id, "0");
        assert_eq!(spaces[0].name, "Workspace 1");
        assert_eq!(spaces[0].number, 1);
        assert!(spaces[0].is_active);
        assert_eq!(spaces[1].number, 2);
        assert!(!spaces[1].is_active);
    }

    /// 原始 Wayland 服务端线程：`UnixStream::pair()` 一侧交给 `Backend`，
    /// 空转 dispatch/flush 直至客户端 `roundtrip` 完成。`wl_display` 不注册
    /// 任何 global，因此 `global_count()` 为 0。
    struct WaylandTestServer {
        done: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl WaylandTestServer {
        fn start() -> (Self, wayland_client::Connection) {
            let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
            let done = Arc::new(AtomicBool::new(false));
            let done_t = Arc::clone(&done);
            let join = std::thread::spawn(move || {
                let mut backend =
                    wayland_backend::rs::server::Backend::<()>::new().expect("wayland backend");
                let mut handle = backend.handle();
                handle
                    .insert_client(server_stream, Arc::new(()))
                    .expect("insert client");
                for _ in 0..100_000 {
                    if done_t.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = backend.dispatch_all_clients(&mut ());
                    let _ = backend.flush(None);
                    std::thread::sleep(Duration::from_micros(100));
                }
            });
            let conn =
                wayland_client::Connection::from_socket(client_stream).expect("client connection");
            (
                Self {
                    done,
                    join: Some(join),
                },
                conn,
            )
        }
    }

    impl Drop for WaylandTestServer {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Relaxed);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    async fn build(bus: &TestBus, wayland_core: Option<WaylandDisplayServer>) -> MutterCompositor {
        let conn = bus.connect().await;
        MutterCompositor::with_session(
            conn,
            if wayland_core.is_some() {
                SessionKind::Wayland
            } else {
                SessionKind::X11
            },
            wayland_core,
            Some("wayland-9".to_string()),
        )
        .await
        .expect("assemble mutter compositor on private bus")
    }

    /// X11 会话：协议通道只有 D-Bus，无 Wayland 绑定。
    #[tokio::test]
    async fn x11_session_doctor_line_is_dbus_only() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let comp = build(&bus, None).await;

        let lines = comp.doctor_lines();

        assert_eq!(lines[0], x11_protocol_line());
        assert!(lines[1].contains("GNOME 45.2 (Eval 可用)"), "{}", lines[1]);
        assert!(
            lines[2].contains("Eval (agent-shell-bridge@tsic.top)"),
            "{}",
            lines[2]
        );
    }

    /// Wayland 会话但 wl_display 连接失败降级：D-Bus 仍是唯一通道。
    #[tokio::test]
    async fn wayland_degraded_doctor_line_reports_fallback() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let conn = bus.connect().await;
        let comp = MutterCompositor::with_session(
            conn,
            SessionKind::Wayland,
            None,
            Some("wayland-9".to_string()),
        )
        .await
        .expect("assemble degraded mutter compositor");

        let lines = comp.doctor_lines();

        assert!(lines[0].starts_with("⚠ 协议通道"));
        assert!(lines[0].contains("Wayland 会话 wayland-9 连接失败"));
        assert!(lines[0].contains("仅 D-Bus 可用"));
    }

    #[test]
    #[allow(non_snake_case)]
    fn gnome_47_plus_dual_failure__keeps_extension_root_cause_over_eval_hint() {
        // 扩展已 enabled、当前会话未装载时，Eval 的 47+ 文案不是根因。
        let recovery =
            crate::install::unavailable_recovery(true, &crate::install::EnableProbe::Enabled);
        let err = gnome_47_plus_unavailable_error(
            &MutterError::Extension(
                "org.gnome.Shell.AgentShell is not registered at \
                 /org/gnome/Shell/AgentShell: ServiceUnknown"
                    .into(),
            ),
            &MutterError::Eval("shell-side failure: Eval unavailable".into()),
            &recovery,
        );
        let message = err.to_string();
        assert!(matches!(err, MutterError::Extension(_)), "{message}");
        assert!(
            message.contains("Shell Extension path unavailable"),
            "{message}"
        );
        assert!(message.contains("not registered"), "{message}");
        assert!(message.contains("not loaded"), "{message}");
        assert!(message.contains("log out and back in"), "{message}");
        assert!(!message.contains("install & enable"), "{message}");
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn gnome_47_plus_assembly__missing_extension_object_path_reports_extension_failure() {
        let bus = TestBus::start().await;
        let _shell = spawn_eval_disabled_shell(&bus, "51.1").await;
        let conn = bus.connect().await;
        let err = match MutterCompositor::with_connection(conn).await {
            Ok(_) => panic!(
                "51.1 without the extension object path and with Eval disabled must not assemble"
            ),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(matches!(err, MutterError::Extension(_)), "{message}");
        // 真实根因是扩展对象路径未注册；Eval 只是 47+ 的预期不可用。
        assert!(
            message.contains("Shell Extension path unavailable"),
            "{message}"
        );
        assert!(message.contains("not registered"), "{message}");
        // Eval 只作为回退细节出现，且不再携带 47+ 不可执行的安装动作。
        assert!(message.contains("Eval fallback unavailable"), "{message}");
        assert!(!message.contains("install & enable"), "{message}");
    }

    /// Wayland 会话且 wl_display 在位：协议通道行报告 display 名与
    /// global 数。裸服务端无任何 global，计数为 0。
    #[tokio::test]
    async fn wayland_connected_doctor_line_reports_globals() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let (_server, client_conn) = WaylandTestServer::start();
        let wls = WaylandDisplayServer::connect_with(client_conn)
            .expect("connect to socketpair wayland server");
        let conn = bus.connect().await;
        let comp = MutterCompositor::with_session(
            conn,
            SessionKind::Wayland,
            Some(wls),
            Some("wayland-9".to_string()),
        )
        .await
        .expect("assemble connected mutter compositor");

        let lines = comp.doctor_lines();

        assert_eq!(
            lines[0],
            "✓ Wayland 显示  : wayland-9 (wl_display connected, 0 globals)"
        );
    }

    #[test]
    fn session_kind_is_debug_visible() {
        // 会话类型需要可打印以便诊断输出区分两会话（真实行为：Debug
        // 值随枚举变体变化，且二者可区分）。
        assert_eq!(format!("{:?}", SessionKind::Wayland), "Wayland");
        assert_eq!(format!("{:?}", SessionKind::X11), "X11");
    }

    #[test]
    fn wayland_protocol_line_uses_captured_display_name() {
        // 审查项 5：display 名来自构造期捕获，而非硬编码 wayland-0。
        let line = wayland_protocol_line("wayland-1", 42);
        assert_eq!(
            line,
            "✓ Wayland 显示  : wayland-1 (wl_display connected, 42 globals)"
        );
    }

    #[test]
    fn degraded_wayland_line_reports_session_display_and_failure() {
        let line = degraded_wayland_protocol_line("wayland-2");
        assert!(line.starts_with("⚠ 协议通道"));
        assert!(line.contains("Wayland 会话 wayland-2 连接失败"));
        assert!(line.contains("仅 D-Bus 可用"));
    }

    #[test]
    fn x11_protocol_line_reports_dbus_only() {
        let line = x11_protocol_line();
        assert!(line.starts_with("⚠ 协议通道"));
        assert!(line.contains("X11 会话无 Wayland 绑定"));
    }

    #[test]
    fn degrade_wayland_failure_maps_error_and_returns_none() {
        // 审查项 1 + 2：connect 失败映射为专用 MutterError::Wayland 分类，
        // 且降级为 None（不整体失败）。
        let err =
            agent_shell_core::error::AgentShellError::BackendUnavailable("no compositor".into());
        let result = degrade_wayland_failure(Err(err));
        assert!(result.is_none());
    }

    #[test]
    fn display_name_resolution_prefers_wayland_display_then_socket() {
        // 纯函数断言：不触碰进程全局环境（避免并行测试竞态）。
        assert_eq!(
            wayland_display_name(Some("wayland-7".into()), Some("3".into())),
            "wayland-7"
        );
        assert_eq!(wayland_display_name(None, Some("3".into())), "fd:3");
        assert_eq!(wayland_display_name(None, None), "wayland");
        assert_eq!(
            wayland_display_name(Some("".into()), Some("3".into())),
            "fd:3"
        );
    }

    /// Eval 路径（<47）：窗口分发方法全部走 org.gnome.Shell.Eval 且
    /// 不支持移动/缩放/工作区切换/事件流。
    #[tokio::test]
    async fn eval_path_dispatches_window_ops_and_rejects_unsupported_ones() {
        use agent_shell_core::error::AgentShellError;
        use agent_shell_core::types::{DesktopEnvironment, WindowId, WorkspaceId};

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Eval);

        let windows = comp.list_windows().await.expect("eval windows");
        assert_eq!(windows.len(), 1);
        let id = windows[0].id.clone();
        assert_eq!(id.native_id, "52877633");
        assert_eq!(
            comp.get_window_info(&id).await.unwrap().title,
            windows[0].title
        );

        let active = comp
            .get_active_window()
            .await
            .expect("eval active window")
            .expect("hasFocus=true makes it active");
        assert_eq!(active.id, id);

        comp.focus_window(&id).await.expect("focus found window");
        let absent = WindowId {
            native_id: "424242".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(
            matches!(
                comp.focus_window(&absent).await,
                Err(AgentShellError::DBus(_))
            ),
            "shell-side false must surface as an eval error"
        );
        let injection = WindowId {
            native_id: "1; rm -rf /".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(matches!(
            comp.focus_window(&injection).await,
            Err(AgentShellError::DBus(_))
        ));

        comp.close_window(&id).await.expect("close");
        comp.minimize_window(&id).await.expect("minimize");
        comp.unminimize_window(&id).await.expect("unminimize");
        comp.maximize_window(&id).await.expect("maximize");

        assert!(matches!(
            comp.move_window(&id, 1, 2).await,
            Err(AgentShellError::NotImplemented(_))
        ));
        assert!(matches!(
            comp.resize_window(&id, 10, 20).await,
            Err(AgentShellError::NotImplemented(_))
        ));
        assert!(matches!(
            comp.set_window_geometry(&id, agent_shell_core::types::Rect::default())
                .await,
            Err(AgentShellError::NotImplemented(_))
        ));
        let ws = WorkspaceId {
            native_id: "0".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(matches!(
            comp.activate_workspace(&ws).await,
            Err(AgentShellError::NotImplemented(_))
        ));
        assert!(matches!(
            comp.move_window_to_workspace(&id, &ws).await,
            Err(AgentShellError::NotImplemented(_))
        ));
        assert!(matches!(
            comp.subscribe().await,
            Err(AgentShellError::NotImplemented(_))
        ));

        let missing = WindowId {
            native_id: "777".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(matches!(
            comp.get_window_info(&missing).await,
            Err(AgentShellError::WindowNotFound(_))
        ));

        // DisplayConfig 服务不在 fake bus 上：健康降级、布局读取报错。
        assert!(matches!(
            comp.health().await,
            agent_shell_core::component::ComponentHealth::Degraded(_)
        ));
        assert!(comp.list_monitors().await.is_err());

        // 异步 doctor 补齐 ScreenSaver 探测（未注册 → ⚠）。
        let lines = comp.doctor_lines_async().await;
        assert!(lines[3].contains("ScreenSaver ⚠"), "{lines:?}");
        assert!(lines[1].contains("GNOME 45.2 (Eval 可用)"), "{lines:?}");

        let caps = comp.capabilities();
        assert!(caps.window_management);
        assert!(!caps.workspace_management);
        assert!(caps.monitor_layout);
        assert!(!caps.window_events);
        assert!(!caps.workspace_events);
        assert!(!caps.native_input);
        assert!(!caps.native_capture);
        assert!(!caps.virtual_desktops);
        assert_eq!(comp.name(), "mutter-compositor");
        assert!(comp.is_available());
    }

    /// Extension 路径（47+）：窗口方法经 org.gnome.Shell.AgentShell 调用，
    /// 三个 D-Bus 信号归一化为统一事件；坏载荷跳过不中断流。
    #[tokio::test]
    async fn extension_path_dispatches_window_ops() {
        use agent_shell_core::error::AgentShellError;
        use agent_shell_core::types::{DesktopEnvironment, WindowId};

        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell_version(&bus, "51.1", true).await;
        let _agent = spawn_fake_agent_shell(&bus, GNOME_LIST_WINDOWS_PAYLOAD).await;
        let comp = build(&bus, None).await;
        assert_eq!(comp.path_kind(), GnomePathKind::Extension);

        let windows = comp.list_windows().await.expect("extension windows");
        assert_eq!(windows.len(), 1);
        let id = windows[0].id.clone();
        assert!(comp
            .get_active_window()
            .await
            .expect("active call")
            .is_none());

        comp.focus_window(&id).await.expect("extension focus");
        comp.close_window(&id).await.expect("extension close");
        comp.minimize_window(&id).await.expect("extension minimize");
        comp.unminimize_window(&id)
            .await
            .expect("extension unminimize");
        comp.maximize_window(&id).await.expect("extension maximize");
        comp.move_window(&id, 5, 6).await.expect("extension move");

        let bad = WindowId {
            native_id: "not-a-number".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(matches!(
            comp.focus_window(&bad).await,
            Err(AgentShellError::BackendUnavailable(_))
        ));
        assert!(matches!(
            comp.move_window(&bad, 0, 0).await,
            Err(AgentShellError::BackendUnavailable(_))
        ));

        let missing = WindowId {
            native_id: "999".into(),
            de_type: DesktopEnvironment::GNOME,
        };
        assert!(matches!(
            comp.get_window_info(&missing).await,
            Err(AgentShellError::WindowNotFound(_))
        ));

        // 事件流可订阅；信号归一化在 extension.rs 单测覆盖（本连接无匹配
        // 规则，广播信号不进入 MessageStream）。
        let stream = comp.subscribe().await.expect("extension signals");
        drop(stream);

        assert!(comp.list_monitors().await.is_err());
        assert!(matches!(
            comp.health().await,
            agent_shell_core::component::ComponentHealth::Degraded(_)
        ));
    }

    /// ScreenSaver 服务在位性探测：注册即 ✓，并缓存结果供后续渲染。
    #[tokio::test]
    async fn screensaver_probe_reflects_registered_service() {
        let bus = TestBus::start().await;
        let _shell = spawn_fake_shell(&bus).await;
        let conn = bus.connect().await;
        use zbus::names::WellKnownName;
        conn.request_name(
            WellKnownName::try_from("org.gnome.ScreenSaver".to_string()).expect("valid name"),
        )
        .await
        .expect("claim screensaver name");

        let comp = build(&bus, None).await;
        assert!(comp.ensure_screensaver_probe().await);
        assert!(comp.ensure_screensaver_probe().await, "cached true");
        let lines = comp.doctor_lines();
        assert!(lines[3].contains("ScreenSaver ✓"), "{lines:?}");
    }
}
