//! DdeCompositor：Deepin 合成器组件（C-031 / C-035 / C-036 / ADR-002）。
//!
//! 复合装配：
//!
//! ```text
//! pub enum Compositor { Treeland { display_server, bindings }, X11(KWinCompositor) }
//! pub struct DdeCompositor { compositor: Compositor, version: DdeVersion, admission: Option<AdmissionReport> }
//! ```
//!
//! - **Wayland**：仅 Treeland 通道。装配前先按 `/etc/os-release` 做版本准入
//!   （仅 `ID=deepin` 且 `VERSION_ID=25`）；必需窗口通道协议
//!   `treeland_foreign_toplevel_manager_v1` 绑定失败属通道故障（C-034），
//!   不是版本不受支持。
//! - **X11**：复用 [`KWinCompositor::new_x11`]（EWMH/ICCCM + org.kde.KWin
//!   D-Bus 桥），不做运行时版本检查（C-031）。
//! - **DDE 系统服务**（音量/显示/电源/通知/壁纸）走 `DdeApi`——会话无关，
//!   Wayland/X11 共享；版本路由见 [`crate::version`]。
//!
//! deepin-kwin Wayland 不属于 DDE 支持通道（C-035）：`classify()` 不再命中
//! `org_kde_plasma_window_management`，Wayland 会话也不会因 XWayland 的
//! `DISPLAY` 回退到 X11。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use zbus::Connection;

#[cfg(feature = "dde-treeland")]
use crate::admission;
use crate::admission::AdmissionReport;
use crate::compositor::CompositorKind;
use crate::treeland::{
    doctor_line as treeland_doctor_line, to_window_info, ToplevelInfo, ToplevelOps,
    TreelandBindings, TreelandEventStream,
};
use crate::version::{candidates_for, DdeVersion, SERVICE_FAMILIES};
use agent_shell_compositor_kwin::KWinCompositor;
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
    WindowListProjection,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    MonitorInfo, Rect, WindowId, WindowInfo, WorkspaceId, WorkspaceInfo,
};
use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// 状态读回轮询次数与间隔：请求发送后刷新缓存并确认目标状态。
const READBACK_ATTEMPTS: u32 = 3;
const READBACK_INTERVAL: Duration = Duration::from_millis(10);

/// DDE 合成器分支后端。
pub enum Compositor {
    /// Treeland：DDE v25 Wayland 的唯一支持通道。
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
    /// Treeland 通道的版本准入记录（doctor 展示字段来源）。
    pub admission: Option<AdmissionReport>,
}

impl DdeCompositor {
    /// 全自动装配：按会话类型分流 → 分支装配（Wayland 先版本准入）→
    /// 探测 dde-api 服务族。
    ///
    /// 仅「版本不受支持」与「对应特性未编译」返回错误（C-031 / ADR-002）；
    /// 通道故障（必需协议未绑定、连接失败）由 daemon 表达为合成器不可用
    /// 并保留根因（C-034）。DdeApi 服务族探测失败只记入 [`DdeVersion`]
    /// （health 表达），不让系统服务缺席拖垮窗口管理。
    pub async fn connect() -> Result<Self> {
        // 版本准入先于协议连接（C-031）：不能先探测 Wayland 协议再查准入，
        // 否则不合规的 DDE Wayland 会被折成「无通道」并绕过「版本不受支持」，
        // 已准入会话的协议缺失也会丢失具体根因。
        let (compositor, admission) = match crate::assemble::SessionType::from_env() {
            crate::assemble::SessionType::Wayland => connect_treeland().await?,
            crate::assemble::SessionType::X11 => (connect_x11().await?, None),
        };
        let version = probe_service_families().await;
        Ok(Self {
            compositor,
            version,
            admission,
        })
    }

    /// 从既有分支构造（检测逻辑外置的注入式入口，测试/手动装配用）。
    pub fn with_parts(compositor: Compositor, version: DdeVersion) -> Self {
        Self {
            compositor,
            version,
            admission: None,
        }
    }

    /// 从既有分支构造并携带版本准入记录（doctor 展示准入字段）。
    pub fn with_parts_and_admission(
        compositor: Compositor,
        version: DdeVersion,
        admission: Option<AdmissionReport>,
    ) -> Self {
        Self {
            compositor,
            version,
            admission,
        }
    }

    /// doctor 输出：版本行 + 分支行（Treeland 含准入字段与协议摘要）+ DDE 服务行。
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
            Compositor::Treeland { bindings, .. } => {
                if let Some(admission) = &self.admission {
                    lines.push(admission.doctor_line());
                }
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

/// Treeland 通道装配：版本准入 → 连接 Wayland → 绑定协议 → 必需窗口通道检查。
async fn connect_treeland() -> Result<(Compositor, Option<AdmissionReport>)> {
    #[cfg(not(feature = "dde-treeland"))]
    {
        let _ = CompositorKind::Treeland;
        Err(AgentShellError::UnsupportedDE(
            "backend feature 'dde-treeland' not compiled in; \
             rebuild with --features dde-treeland"
                .to_string(),
        ))
    }
    #[cfg(feature = "dde-treeland")]
    {
        let report = admission::assess_host();
        connect_admitted_treeland(report).await
    }
}

/// 已读取发行事实后的 Treeland 装配：先准入（拒绝发生在连接协议之前），
/// 再连接 Wayland 并绑定协议。拆出本函数使准入矩阵无需改动进程环境即可单测。
#[cfg(feature = "dde-treeland")]
async fn connect_admitted_treeland(
    report: AdmissionReport,
) -> Result<(Compositor, Option<AdmissionReport>)> {
    report.ensure_admitted()?;
    let ds = tokio::task::spawn_blocking(WaylandDisplayServer::connect)
        .await
        .map_err(|e| AgentShellError::BackendUnavailable(format!("wayland task: {e}")))??;
    let bindings = TreelandBindings::probe(&ds)?;
    if !bindings.window_channel_ready() {
        return Err(AgentShellError::BackendUnavailable(format!(
            "Treeland window channel unavailable: {}",
            bindings.required_protocol_failure()
        )));
    }
    Ok((
        Compositor::Treeland {
            display_server: Arc::new(ds),
            bindings,
        },
        Some(report),
    ))
}

/// X11 通道装配：EWMH/ICCCM + org.kde.KWin D-Bus 桥；不做运行时版本检查。
async fn connect_x11() -> Result<Compositor> {
    #[cfg(not(feature = "dde-x11"))]
    {
        let _ = CompositorKind::X11;
        Err(AgentShellError::UnsupportedDE(
            "backend feature 'dde-x11' not compiled in; rebuild with --features dde-x11"
                .to_string(),
        ))
    }
    #[cfg(feature = "dde-x11")]
    {
        if !std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
            return Err(AgentShellError::BackendUnavailable(
                "X11 session has no DISPLAY endpoint".to_string(),
            ));
        }
        Ok(Compositor::X11(Box::new(KWinCompositor::new_x11().await?)))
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
            Compositor::Treeland { bindings, .. } => {
                let reasons = bindings.degraded_reasons();
                if !reasons.is_empty() {
                    return ComponentHealth::Degraded(reasons.join("; "));
                }
                if self.version.resolved_count() < SERVICE_FAMILIES.len() {
                    return ComponentHealth::Degraded(format!(
                        "window mgmt healthy but only {}/{} dde services reachable",
                        self.version.resolved_count(),
                        SERVICE_FAMILIES.len(),
                    ));
                }
                ComponentHealth::Healthy
            }
            Compositor::X11(kwin) => kwin.health().await,
        }
    }
}

/// 窗口管理委托矩阵：
///
/// | 分支 | 实现来源 |
/// |------|---------|
/// | Treeland | `treeland_foreign_toplevel_manager_v1` 协议事件聚合；仅支持 C-035 操作集，其余显式 NotImplemented（C-043） |
/// | X11 | KWinCompositor::new_x11 复用（EWMH/ICCCM + org.kde.KWin D-Bus 桥） |
#[async_trait]
impl CompositorComponent for DdeCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                let ready = bindings.window_channel_ready();
                BackendCapabilities {
                    window_management: ready,
                    window_events: ready,
                    ..BackendCapabilities::default()
                }
            }
            Compositor::X11(kwin) => kwin.capabilities(),
        }
    }

    /// 懒启动能力随分支后端声明：X11 复用 KWin 事件脚本（首次 subscribe
    /// 才 load）；Treeland 协议事件流随订阅建立，无懒启动能力。
    fn lazy_capabilities(&self) -> &'static [&'static str] {
        match &self.compositor {
            Compositor::Treeland { .. } => &[],
            Compositor::X11(kwin) => kwin.lazy_capabilities(),
        }
    }

    fn window_list_projection(&self) -> WindowListProjection {
        match &self.compositor {
            // Treeland 协议不提供几何/层叠序/窗口类型/置顶真值（C-010 / C-035）。
            Compositor::Treeland { .. } => WindowListProjection::NONE,
            Compositor::X11(kwin) => kwin.window_list_projection(),
        }
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                require_treeland_window_channel(bindings)?;
                bindings.refresh().await?;
                Ok(bindings
                    .snapshot()
                    .iter()
                    .enumerate()
                    .map(|(index, (_, info))| to_window_info(info, index as u32))
                    .collect())
            }
            Compositor::X11(k) => k.list_windows().await,
        }
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                require_treeland_window_channel(bindings)?;
                bindings.refresh().await?;
                Ok(bindings
                    .snapshot()
                    .iter()
                    .enumerate()
                    .find(|(_, (_, info))| info.is_activated())
                    .map(|(index, (_, info))| to_window_info(info, index as u32)))
            }
            Compositor::X11(k) => k.get_active_window().await,
        }
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                let seat = bindings.seat.clone().ok_or_else(|| {
                    AgentShellError::BackendUnavailable(format!(
                        "treeland focus requires wl_seat: {}",
                        bindings
                            .seat_failure()
                            .unwrap_or_else(|| "wl_seat: not bound".to_string())
                    ))
                })?;
                bindings.refresh().await?;
                let handle = bindings
                    .find_handle(&id.native_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))?;
                ToplevelOps::new(&handle).activate(&seat);
                // 聚焦必须观察到 activated 状态，发送请求本身不算成功（C-035）。
                readback(bindings, &id.native_id, |info| info.is_activated(), "focus").await
            }
            Compositor::X11(k) => k.focus_window(id).await,
        }
    }

    async fn move_window(&self, _id: &WindowId, _x: i32, _y: i32) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "move_window",
                "Treeland window management has no geometry control",
            )),
            Compositor::X11(k) => k.move_window(_id, _x, _y).await,
        }
    }

    async fn resize_window(&self, _id: &WindowId, _w: i32, _h: i32) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "resize_window",
                "Treeland window management has no geometry control",
            )),
            Compositor::X11(k) => k.resize_window(_id, _w, _h).await,
        }
    }

    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                bindings.refresh().await?;
                let handle = bindings
                    .find_handle(&id.native_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))?;
                ToplevelOps::new(&handle).set_minimized(true);
                readback(
                    bindings,
                    &id.native_id,
                    |info| info.is_minimized(),
                    "minimize",
                )
                .await
            }
            Compositor::X11(k) => k.minimize_window(id).await,
        }
    }

    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                bindings.refresh().await?;
                let handle = bindings
                    .find_handle(&id.native_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))?;
                ToplevelOps::new(&handle).set_minimized(false);
                readback(
                    bindings,
                    &id.native_id,
                    |info| !info.is_minimized(),
                    "unminimize",
                )
                .await
            }
            Compositor::X11(k) => k.unminimize_window(id).await,
        }
    }

    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                bindings.refresh().await?;
                let handle = bindings
                    .find_handle(&id.native_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))?;
                ToplevelOps::new(&handle).set_maximized(true);
                readback(
                    bindings,
                    &id.native_id,
                    |info| info.is_maximized(),
                    "maximize",
                )
                .await
            }
            Compositor::X11(k) => k.maximize_window(id).await,
        }
    }

    async fn close_window(&self, id: &WindowId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                bindings.refresh().await?;
                let handle = bindings
                    .find_handle(&id.native_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))?;
                ToplevelOps::new(&handle).close();
                for _ in 0..READBACK_ATTEMPTS {
                    bindings.refresh().await?;
                    if bindings.find_info(&id.native_id).is_none() {
                        return Ok(());
                    }
                    tokio::time::sleep(READBACK_INTERVAL).await;
                }
                Err(AgentShellError::Other(
                    format!(
                        "treeland close_window: window {} still present after close",
                        id.native_id
                    )
                    .into(),
                ))
            }
            Compositor::X11(k) => k.close_window(id).await,
        }
    }

    async fn set_window_geometry(&self, _id: &WindowId, _geo: Rect) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "set_window_geometry",
                "Treeland window management has no geometry control",
            )),
            Compositor::X11(k) => k.set_window_geometry(_id, _geo).await,
        }
    }

    async fn get_window_info(&self, _id: &WindowId) -> Result<WindowInfo> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "get_window_info",
                "Treeland protocol exposes no geometry/workspace detail",
            )),
            Compositor::X11(k) => k.get_window_info(_id).await,
        }
    }

    async fn window_presence(&self, id: &WindowId) -> Result<Option<bool>> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                require_treeland_window_channel(bindings)?;
                bindings.refresh().await?;
                Ok(Some(bindings.find_info(&id.native_id).is_some()))
            }
            Compositor::X11(k) => k.window_presence(id).await,
        }
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "list_workspaces",
                "Treeland has no native workspace channel",
            )),
            Compositor::X11(k) => k.list_workspaces().await,
        }
    }

    async fn activate_workspace(&self, _id: &WorkspaceId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "activate_workspace",
                "Treeland has no native workspace channel",
            )),
            Compositor::X11(k) => k.activate_workspace(_id).await,
        }
    }

    async fn move_window_to_workspace(&self, _wid: &WindowId, _ws: &WorkspaceId) -> Result<()> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "move_window_to_workspace",
                "Treeland has no native workspace channel",
            )),
            Compositor::X11(k) => k.move_window_to_workspace(_wid, _ws).await,
        }
    }

    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        match &self.compositor {
            Compositor::Treeland { .. } => Err(treeland_capability_gap(
                "list_monitors",
                "Treeland protocol provides no monitor layout channel",
            )),
            Compositor::X11(k) => k.list_monitors().await,
        }
    }

    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        match &self.compositor {
            Compositor::Treeland { bindings, .. } => {
                require_treeland_window_channel(bindings)?;
                Ok(Box::new(TreelandEventStream::new(bindings.clone())))
            }
            Compositor::X11(k) => k.subscribe().await,
        }
    }
}

/// C-034：窗口通道故障必须报错并保留根因，不得返回空列表或假缺席。
fn require_treeland_window_channel(bindings: &TreelandBindings) -> Result<()> {
    if bindings.window_channel_ready() {
        return Ok(());
    }
    Err(AgentShellError::BackendUnavailable(format!(
        "Treeland window channel unavailable: {}",
        bindings.required_protocol_failure()
    )))
}

/// C-043：能力缺失必须报错，不得返回空集/占位详情/假成功。
fn treeland_capability_gap(operation: &str, reason: &str) -> AgentShellError {
    AgentShellError::NotImplemented(format!("treeland {operation} unavailable: {reason}"))
}

/// 发送请求后轮询读回，直到 `predicate` 在目标窗口上成立。
///
/// 仅关闭操作以窗口消失判成功（`close_window` 自有循环）；状态类操作在目标
/// 消失时必须失败，避免目标状态从未被观察却报告成功（C-035）。
async fn readback(
    bindings: &TreelandBindings,
    native_id: &str,
    predicate: impl Fn(&ToplevelInfo) -> bool,
    operation: &str,
) -> Result<()> {
    for _ in 0..READBACK_ATTEMPTS {
        bindings.refresh().await?;
        match bindings.find_info(native_id) {
            Some(info) if predicate(&info) => return Ok(()),
            None => {
                return Err(AgentShellError::Other(
                    format!(
                        "treeland {operation}: target window {native_id} disappeared before the requested state was observed"
                    )
                    .into(),
                ))
            }
            Some(_) => tokio::time::sleep(READBACK_INTERVAL).await,
        }
    }
    Err(AgentShellError::Other(
        format!("treeland {operation}: target state not observed on window {native_id}").into(),
    ))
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
        // C-035：Treeland 协议命中 Treeland；deepin-kwin 的 KWin 协议不再命中。
        assert_eq!(classify(true, &["org_kde_plasma_window_management"]), None);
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

    async fn bridge_on(bus: &TestBus) -> KWinBridge {
        KWinBridge::with_connection(bus.connect().await)
            .await
            .expect("build KWinBridge on private bus")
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
}

/// 分支矩阵：Treeland 窗口通道（C-035 / C-036 / C-043）与 X11 分支委托。
#[cfg(test)]
mod branch_tests {
    use super::*;
    use crate::admission::{assess_text, OS_RELEASE_PATH};
    use crate::test_support::{
        fake_treeland, fake_wayland, fake_wayland_endpoint, FakeToplevel, FakeTreelandController,
        FakeTreelandRequest, TestBus,
    };
    use crate::version::DdeMajor;
    use agent_shell_compositor_kwin::dbus_bridge::KWinBridge;
    use agent_shell_core::event::{DesktopEvent, EventSource};
    use agent_shell_core::types::{DesktopEnvironment, WindowState};

    fn treeland_with(
        globals: Vec<(&'static str, u32)>,
        admission: Option<AdmissionReport>,
    ) -> DdeCompositor {
        let display = fake_wayland(globals);
        let bindings = TreelandBindings::probe(&display).expect("bind treeland globals");
        DdeCompositor::with_parts_and_admission(
            Compositor::Treeland {
                display_server: Arc::new(display),
                bindings,
            },
            DdeVersion::default(),
            admission,
        )
    }

    fn admitted_report() -> AdmissionReport {
        assess_text(OS_RELEASE_PATH, "ID=deepin\nVERSION_ID=\"25\"\n")
    }

    fn treeland(globals: Vec<(&'static str, u32)>) -> DdeCompositor {
        treeland_with(globals, Some(admitted_report()))
    }

    fn full_treeland_globals() -> Vec<(&'static str, u32)> {
        vec![
            (crate::compositor::TREELAND_FOREIGN_TOPLEVEL, 2),
            (crate::compositor::TREELAND_WINDOW_MANAGEMENT, 1),
            ("wl_seat", 1),
        ]
    }

    fn treeland_with_controller(
        globals: Vec<(&'static str, u32)>,
        seeds: Vec<FakeToplevel>,
    ) -> (DdeCompositor, FakeTreelandController) {
        let (display, controller) = fake_treeland(globals, seeds);
        let bindings = TreelandBindings::probe(&display).expect("bind treeland globals");
        let compositor = DdeCompositor::with_parts_and_admission(
            Compositor::Treeland {
                display_server: Arc::new(display),
                bindings,
            },
            DdeVersion::default(),
            Some(admitted_report()),
        );
        (compositor, controller)
    }

    fn window_id(native_id: &str) -> WindowId {
        WindowId {
            native_id: native_id.to_string(),
            de_type: DesktopEnvironment::DDE,
        }
    }

    fn workspace_id() -> WorkspaceId {
        WorkspaceId {
            native_id: "1".to_string(),
            de_type: DesktopEnvironment::DDE,
        }
    }

    #[tokio::test]
    async fn treeland_full_bindings_ready_with_window_channel() {
        let c = treeland(vec![
            (crate::compositor::TREELAND_FOREIGN_TOPLEVEL, 2),
            (crate::compositor::TREELAND_WINDOW_MANAGEMENT, 1),
            ("wl_seat", 1),
        ]);

        assert_eq!(c.compositor.kind(), CompositorKind::Treeland);
        assert!(
            c.capabilities().window_management,
            "window channel ready once foreign_toplevel binds"
        );
        assert!(c.capabilities().window_events);
        assert!(c.lazy_capabilities().is_empty());
        assert_eq!(c.window_list_projection(), WindowListProjection::NONE);

        let lines = c.doctor_lines_async().await;
        assert_eq!(
            lines.len(),
            4,
            "version + admission + treeland + service lines: {lines:#?}"
        );
        assert!(lines[0].starts_with('⚠'), "empty version: {}", lines[0]);
        assert!(lines[1].starts_with('✓'), "admission line: {}", lines[1]);
        assert!(lines[1].contains("ID=deepin"), "{}", lines[1]);
        assert!(lines[1].contains("VERSION_ID=25"), "{}", lines[1]);
        assert!(lines[2].contains("2/2 globals bound"), "got: {}", lines[2]);
        assert!(lines[2].contains("(seat ✓)"), "got: {}", lines[2]);
        assert!(lines[3].contains("DDE 服务"), "got: {}", lines[3]);
    }

    #[tokio::test]
    async fn treeland_missing_foreign_toplevel_reports_channel_root_cause() {
        let c = treeland(vec![(crate::compositor::TREELAND_WINDOW_MANAGEMENT, 1)]);
        assert!(!c.capabilities().window_management);
        match c.health().await {
            ComponentHealth::Degraded(message) => {
                assert!(
                    message.contains("treeland window channel unavailable"),
                    "got: {message}"
                );
                assert!(
                    message.contains("treeland_foreign_toplevel_manager_v1"),
                    "root cause must name the protocol: {message}"
                );
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
        // C-034：协议通道故障不是空成功——list_windows 必须报错。
        let err = c
            .list_windows()
            .await
            .expect_err("missing window channel must not return success empty");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn treeland_auxiliary_missing_keeps_window_channel_ready() {
        let c = treeland(vec![
            (crate::compositor::TREELAND_FOREIGN_TOPLEVEL, 2),
            ("wl_seat", 1),
        ]);
        assert!(c.capabilities().window_management);
        match c.health().await {
            ComponentHealth::Degraded(message) => assert!(
                message.contains("treeland_window_management_v1"),
                "auxiliary root cause must be reported: {message}"
            ),
            other => panic!("expected Degraded, got {other:?}"),
        }
        // 辅助协议缺席不影响窗口列表通道。
        assert!(c.list_windows().await.expect("list works").is_empty());
    }

    #[tokio::test]
    async fn treeland_missing_seat_lists_but_focus_reports_seat_unavailable() {
        let c = treeland(vec![
            (crate::compositor::TREELAND_FOREIGN_TOPLEVEL, 2),
            (crate::compositor::TREELAND_WINDOW_MANAGEMENT, 1),
        ]);
        assert!(c.capabilities().window_management);
        match c.health().await {
            ComponentHealth::Degraded(message) => {
                assert!(message.contains("focus unavailable"), "got: {message}");
                assert!(message.contains("wl_seat"), "got: {message}");
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
        let windows = c.list_windows().await.expect("list works without seat");
        assert!(windows.is_empty());
        let err = c
            .focus_window(&window_id("0x1"))
            .await
            .expect_err("focus without seat must fail");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "unexpected error: {err:?}"
        );
        assert!(format!("{err}").contains("wl_seat"), "{err}");
    }

    async fn assert_capability_gaps(c: &DdeCompositor) {
        let wid = window_id("0x1");
        let ws = workspace_id();
        let geo = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let errors: Vec<AgentShellError> = vec![
            c.get_window_info(&wid).await.expect_err("detail gap"),
            c.move_window(&wid, 1, 2).await.expect_err("move gap"),
            c.resize_window(&wid, 3, 4).await.expect_err("resize gap"),
            c.set_window_geometry(&wid, geo)
                .await
                .expect_err("geometry gap"),
            c.list_workspaces().await.expect_err("workspace list gap"),
            c.activate_workspace(&ws)
                .await
                .expect_err("workspace activate gap"),
            c.move_window_to_workspace(&wid, &ws)
                .await
                .expect_err("workspace move gap"),
            c.list_monitors().await.expect_err("monitor gap"),
        ];
        for err in errors {
            assert!(
                matches!(err, AgentShellError::NotImplemented(_)),
                "C-043 requires an explicit capability error, got: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn treeland_unsupported_operations_report_capability_gaps() {
        let c = treeland(vec![
            (crate::compositor::TREELAND_FOREIGN_TOPLEVEL, 2),
            (crate::compositor::TREELAND_WINDOW_MANAGEMENT, 1),
            ("wl_seat", 1),
        ]);
        assert_capability_gaps(&c).await;
    }

    #[tokio::test]
    async fn treeland_list_keeps_missing_pid_absent_and_given_pid_verbatim() {
        let seeds = vec![
            FakeToplevel::new(Some(11), "Files", "deepin-files", None),
            FakeToplevel::new(Some(12), "Editor", "deepin-editor", Some(4242)),
        ];
        let (c, _controller) = treeland_with_controller(full_treeland_globals(), seeds);

        let windows = c.list_windows().await.expect("list seeded windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].pid, None, "absent protocol pid must stay absent");
        assert_eq!(
            windows[1].pid,
            Some(4242),
            "given pid must be kept verbatim"
        );
    }

    #[tokio::test]
    async fn treeland_lists_windows_with_protocol_pid_and_readback_operations() {
        let seed = FakeToplevel::new(Some(11), "Files", "deepin-files", Some(5150));
        let (c, controller) = treeland_with_controller(full_treeland_globals(), vec![seed]);

        let windows = c.list_windows().await.expect("list seeded window");
        assert_eq!(windows.len(), 1);
        let window = &windows[0];
        assert_eq!(window.id.native_id, "11");
        assert_eq!(window.title, "Files");
        assert_eq!(window.app_id, "deepin-files");
        assert_eq!(window.pid, Some(5150), "pid must be the protocol truth");
        assert_eq!(window.states, vec![WindowState::Normal]);
        assert_eq!(window.geometry, Rect::default());
        assert_eq!(window.stacking_order, 0);

        let wid = window_id("11");
        let handle = FakeTreelandController::seed_handle(0);

        c.focus_window(&wid).await.expect("focus observed");
        let requests = controller.take_requests();
        assert!(
            matches!(
                requests.as_slice(),
                [FakeTreelandRequest::Activate { handle: h, seat }]
                    if *h == handle && *seat != 0
            ),
            "focus must activate with the bound seat: {requests:?}"
        );
        let active = c
            .get_active_window()
            .await
            .expect("read active window")
            .expect("activated window reported");
        assert_eq!(active.id.native_id, "11");

        c.minimize_window(&wid).await.expect("minimize observed");
        assert_eq!(
            c.list_windows().await.expect("list")[0].states,
            vec![WindowState::Minimized]
        );
        c.unminimize_window(&wid)
            .await
            .expect("unminimize observed");
        assert_eq!(
            c.list_windows().await.expect("list")[0].states,
            vec![WindowState::Normal]
        );
        c.maximize_window(&wid).await.expect("maximize observed");
        assert_eq!(
            c.list_windows().await.expect("list")[0].states,
            vec![WindowState::Maximized]
        );

        let requests = controller.take_requests();
        assert!(
            requests.contains(&FakeTreelandRequest::SetMinimized { handle }),
            "{requests:?}"
        );
        assert!(
            requests.contains(&FakeTreelandRequest::UnsetMinimized { handle }),
            "{requests:?}"
        );
        assert!(
            requests.contains(&FakeTreelandRequest::SetMaximized { handle }),
            "{requests:?}"
        );

        assert_eq!(c.window_presence(&wid).await.expect("presence"), Some(true));
        c.close_window(&wid)
            .await
            .expect("close observed by disappearance");
        assert!(c.list_windows().await.expect("list").is_empty());
        assert_eq!(
            c.window_presence(&wid).await.expect("presence"),
            Some(false)
        );
        assert!(
            controller
                .take_requests()
                .contains(&FakeTreelandRequest::Close { handle }),
            "close request must reach the protocol handle"
        );
    }

    #[tokio::test]
    async fn treeland_focus_fails_when_activated_state_not_observed() {
        let seed = FakeToplevel::new(Some(11), "Files", "deepin-files", Some(5150));
        let (c, controller) = treeland_with_controller(full_treeland_globals(), vec![seed]);
        controller.set_activate_effect(false);

        let err = c
            .focus_window(&window_id("11"))
            .await
            .expect_err("focus without observed activated state must fail");
        assert!(
            format!("{err}").contains("focus"),
            "error must name the operation: {err}"
        );
    }

    #[tokio::test]
    async fn treeland_state_operations_fail_when_target_disappears() {
        // C-035：状态类操作只有观察到实际状态变化才算成功；目标窗口在请求
        // 后消失不得判为成功（仅 close 以消失判成功）。
        let seeds = vec![
            FakeToplevel::new(Some(11), "Files", "deepin-files", Some(5150)),
            FakeToplevel::new(Some(12), "Editor", "deepin-editor", Some(6000)),
            FakeToplevel::new(Some(13), "Music", "deepin-music", Some(6100)),
            FakeToplevel::new(Some(14), "Store", "deepin-store", Some(6200)),
            FakeToplevel::new(Some(15), "Calc", "deepin-calc", Some(6300)),
        ];
        let (c, controller) = treeland_with_controller(full_treeland_globals(), seeds);
        controller.set_close_on_state_request(true);

        let state_errors = [
            c.focus_window(&window_id("11"))
                .await
                .expect_err("focus must not succeed on disappearance"),
            c.minimize_window(&window_id("12"))
                .await
                .expect_err("minimize must not succeed on disappearance"),
            c.unminimize_window(&window_id("13"))
                .await
                .expect_err("unminimize must not succeed on disappearance"),
            c.maximize_window(&window_id("14"))
                .await
                .expect_err("maximize must not succeed on disappearance"),
        ];
        for (op, err) in ["focus", "minimize", "unminimize", "maximize"]
            .into_iter()
            .zip(state_errors)
        {
            let message = format!("{err}");
            assert!(message.contains(op), "error must name {op}: {message}");
            assert!(
                message.contains("disappeared"),
                "error must report the target disappeared: {message}"
            );
        }

        let requests = controller.take_requests();
        assert!(
            requests.iter().any(|r| matches!(
                r,
                FakeTreelandRequest::Activate { handle, seat }
                    if *handle == FakeTreelandController::seed_handle(0) && *seat != 0
            )),
            "focus request must reach the protocol: {requests:?}"
        );
        assert!(
            requests.contains(&FakeTreelandRequest::SetMinimized {
                handle: FakeTreelandController::seed_handle(1)
            }),
            "minimize request must reach the protocol: {requests:?}"
        );
        assert!(
            requests.contains(&FakeTreelandRequest::UnsetMinimized {
                handle: FakeTreelandController::seed_handle(2)
            }),
            "unminimize request must reach the protocol: {requests:?}"
        );
        assert!(
            requests.contains(&FakeTreelandRequest::SetMaximized {
                handle: FakeTreelandController::seed_handle(3)
            }),
            "maximize request must reach the protocol: {requests:?}"
        );

        c.close_window(&window_id("15"))
            .await
            .expect("close still succeeds on disappearance");
        assert_eq!(
            c.window_presence(&window_id("15")).await.expect("presence"),
            Some(false)
        );
    }

    #[tokio::test]
    async fn treeland_window_operations_on_missing_window_report_not_found() {
        let (c, _controller) = treeland_with_controller(full_treeland_globals(), Vec::new());
        let wid = window_id("999");
        let errors = [
            c.focus_window(&wid).await.expect_err("focus"),
            c.minimize_window(&wid).await.expect_err("minimize"),
            c.unminimize_window(&wid).await.expect_err("unminimize"),
            c.maximize_window(&wid).await.expect_err("maximize"),
            c.close_window(&wid).await.expect_err("close"),
        ];
        for err in errors {
            assert!(
                matches!(err, AgentShellError::WindowNotFound(_)),
                "got: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn treeland_event_stream_normalizes_protocol_changes() {
        let seed = FakeToplevel::new(Some(11), "Files", "deepin-files", Some(5150));
        let (c, controller) = treeland_with_controller(full_treeland_globals(), vec![seed]);
        let stream = c.subscribe().await.expect("subscribe");
        let handle = FakeTreelandController::seed_handle(0);

        controller.set_title(handle, "Files — Downloads");
        let event = stream.next_event().await.expect("metadata event");
        match event {
            DesktopEvent::WindowMetadataChanged {
                id,
                title,
                app_id,
                source,
                ..
            } => {
                assert_eq!(id.native_id, "11");
                assert_eq!(title.as_deref(), Some("Files — Downloads"));
                assert_eq!(app_id, None);
                assert_eq!(source, EventSource::Treeland);
            }
            other => panic!("expected metadata change, got {other:?}"),
        }

        controller.set_state(handle, &[1]);
        let event = stream.next_event().await.expect("state event");
        match event {
            DesktopEvent::WindowStateChanged {
                id, states, source, ..
            } => {
                assert_eq!(id.native_id, "11");
                assert_eq!(states, vec![WindowState::Minimized]);
                assert_eq!(source, EventSource::Treeland);
            }
            other => panic!("expected state change, got {other:?}"),
        }

        controller.open(FakeToplevel::new(
            Some(12),
            "Editor",
            "deepin-editor",
            Some(6000),
        ));
        let event = stream.next_event().await.expect("opened event");
        match event {
            DesktopEvent::WindowOpened { info, source, .. } => {
                assert_eq!(info.id.native_id, "12");
                assert_eq!(info.title, "Editor");
                assert_eq!(info.pid, Some(6000));
                assert_eq!(source, EventSource::Treeland);
            }
            other => panic!("expected opened event, got {other:?}"),
        }

        controller.close(handle);
        let event = stream.next_event().await.expect("closed event");
        match event {
            DesktopEvent::WindowClosed { id, source, .. } => {
                assert_eq!(id.native_id, "11");
                assert_eq!(source, EventSource::Treeland);
            }
            other => panic!("expected closed event, got {other:?}"),
        }
    }

    /// X11 分支：包装 `KWinCompositor::for_test` 并先取出委托期望值
    /// （inner 被移入枚举后无法再访问）。
    async fn x11_compositor(
        bus: &TestBus,
    ) -> (DdeCompositor, bool, &'static [&'static str], String) {
        let bridge = KWinBridge::with_connection(bus.connect().await)
            .await
            .expect("KWinBridge on private bus");
        let kwin = KWinCompositor::for_test(bridge, None).await;
        let window_management = kwin.capabilities().window_management;
        let lazy = kwin.lazy_capabilities();
        let health = format!("{:?}", kwin.health().await);
        let compositor = DdeCompositor::with_parts(
            Compositor::X11(Box::new(kwin)),
            DdeVersion::from_probes([(
                "display".to_string(),
                "org.deepin.dde.Display1".to_string(),
            )]),
        );
        (compositor, window_management, lazy, health)
    }

    #[tokio::test]
    async fn x11_branch_delegates_health_and_capabilities_to_kwin() {
        let bus = TestBus::start().await;
        let (c, window_management, lazy, health) = x11_compositor(&bus).await;
        assert_eq!(c.compositor.kind(), CompositorKind::X11);
        assert_eq!(format!("{:?}", c.compositor), "X11(KWinCompositor)");
        assert_eq!(c.capabilities().window_management, window_management);
        assert_eq!(c.lazy_capabilities(), lazy);
        assert_eq!(
            format!("{:?}", c.health().await),
            health,
            "X11 health must delegate to KWin"
        );
        match c.health().await {
            ComponentHealth::Degraded(message) => {
                assert!(message.contains("X11 session"), "got: {message}")
            }
            other => panic!("expected Degraded, got {other:?}"),
        }

        let lines = c.doctor_lines_async().await;
        assert!(
            lines[0].contains(DdeMajor::V25.label()),
            "got: {}",
            lines[0]
        );
        assert!(
            lines.iter().any(|l| l.contains("deepin-kwin")),
            "X11 doctor must rename the KWin service line: {lines:#?}"
        );
    }

    #[cfg(feature = "dde-treeland")]
    #[tokio::test]
    async fn rejected_release_facts_fail_before_treeland_assembly() {
        // C-031 / TC-doctor-08：版本准入拒绝发生在协议连接之前，且是
        // UnsupportedDE（不是通道故障 BackendUnavailable）。
        for (text, needle) in [
            ("ID=deepin\nVERSION_ID=\"20\"\n", "VERSION_ID=20"),
            ("ID=other\nVERSION_ID=\"25\"\n", "ID=other"),
            ("VERSION_ID=\"25\"\n", "缺少 ID 字段"),
            ("ID=deepin\n", "缺少 VERSION_ID 字段"),
            ("not a key value line\n", "格式无效"),
        ] {
            let report = assess_text(OS_RELEASE_PATH, text);
            assert!(!report.is_admitted(), "must reject {text:?}");
            let err = match connect_admitted_treeland(report).await {
                Ok(_) => panic!("rejected release facts must not assemble: {text:?}"),
                Err(err) => err,
            };
            let AgentShellError::UnsupportedDE(message) = &err else {
                panic!("expected UnsupportedDE, got {err:?}");
            };
            assert!(
                message.contains(crate::admission::REJECTION_MESSAGE),
                "got: {message}"
            );
            assert!(message.contains(needle), "got: {message}");
        }
    }

    #[cfg(feature = "dde-treeland")]
    #[tokio::test]
    async fn unreadable_release_facts_fail_before_treeland_assembly() {
        let missing = std::env::temp_dir().join(format!(
            "agent-shell-os-release-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let report = crate::admission::assess_file(&missing);
        assert!(!report.is_admitted());
        let err = match connect_admitted_treeland(report).await {
            Ok(_) => panic!("unreadable release facts must not assemble"),
            Err(err) => err,
        };
        let AgentShellError::UnsupportedDE(message) = &err else {
            panic!("expected UnsupportedDE, got {err:?}");
        };
        assert!(
            message.contains(crate::admission::REJECTION_MESSAGE),
            "got: {message}"
        );
        assert!(message.contains("无法读取"), "got: {message}");
    }

    #[cfg(feature = "dde-treeland")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn admitted_v25_without_wayland_endpoint_is_channel_failure() {
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _env = crate::test_support::EnvGuard::set(&[
            ("WAYLAND_DISPLAY", None),
            ("WAYLAND_SOCKET", None),
            ("XDG_RUNTIME_DIR", None),
        ]);
        let err = match connect_admitted_treeland(admitted_report()).await {
            Ok(_) => panic!("no wayland endpoint must fail channel assembly"),
            Err(err) => err,
        };
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "admitted session failure must be a channel error, got {err:?}"
        );
        assert!(
            !err.to_string()
                .contains(crate::admission::REJECTION_MESSAGE),
            "admitted v25 must not be reported as version rejection: {err}"
        );
    }

    #[cfg(feature = "dde-treeland")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn connect_rejects_unsupported_dde_wayland_before_protocol_detection() {
        // C-031：DDE Wayland 只要版本事实不合规就在装配前拒绝——即使端点
        // 公告的是 deepin-kwin（v20）协议而不是 treeland 协议。
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let endpoint =
            fake_wayland_endpoint(vec![("org_kde_plasma_window_management", 11)], vec![]);
        let rejected = std::env::temp_dir().join(format!(
            "agent-shell-os-release-connect-v20-{}.txt",
            std::process::id()
        ));
        std::fs::write(&rejected, "ID=deepin\nVERSION_ID=\"20\"\n").expect("write fixture");
        let rejected_path = rejected.to_string_lossy().into_owned();
        let endpoint_path = endpoint.path_string();
        let _env = crate::test_support::EnvGuard::set(&[
            (
                crate::admission::OS_RELEASE_PATH_ENV,
                Some(rejected_path.as_str()),
            ),
            ("WAYLAND_DISPLAY", Some(endpoint_path.as_str())),
            ("WAYLAND_SOCKET", None),
        ]);
        let err = match DdeCompositor::connect().await {
            Ok(_) => panic!("deepin v20 wayland must not assemble through connect()"),
            Err(err) => err,
        };
        let _ = std::fs::remove_file(&rejected);
        let AgentShellError::UnsupportedDE(message) = &err else {
            panic!("unsupported DDE Wayland must be UnsupportedDE, got {err:?}");
        };
        assert!(
            message.contains(crate::admission::REJECTION_MESSAGE),
            "got: {message}"
        );
        assert!(message.contains("VERSION_ID=20"), "got: {message}");
    }

    #[cfg(feature = "dde-treeland")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn connect_admitted_v25_keeps_missing_protocol_root_cause() {
        // C-031 / C-034：已准入会话缺 Treeland 窗口协议必须是通道故障并
        // 指出缺失的接口名，不能被折成「无可用合成器通道」。
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let endpoint = fake_wayland_endpoint(vec![("wl_seat", 1)], vec![]);
        let admitted = std::env::temp_dir().join(format!(
            "agent-shell-os-release-connect-v25-{}.txt",
            std::process::id()
        ));
        std::fs::write(&admitted, "ID=deepin\nVERSION_ID=\"25\"\n").expect("write fixture");
        let admitted_path = admitted.to_string_lossy().into_owned();
        let endpoint_path = endpoint.path_string();
        let _env = crate::test_support::EnvGuard::set(&[
            (
                crate::admission::OS_RELEASE_PATH_ENV,
                Some(admitted_path.as_str()),
            ),
            ("WAYLAND_DISPLAY", Some(endpoint_path.as_str())),
            ("WAYLAND_SOCKET", None),
        ]);
        let err = match DdeCompositor::connect().await {
            Ok(_) => panic!("missing foreign toplevel protocol must fail window channel"),
            Err(err) => err,
        };
        let _ = std::fs::remove_file(&admitted);
        let AgentShellError::BackendUnavailable(message) = &err else {
            panic!("expected BackendUnavailable, got {err:?}");
        };
        assert!(
            message.contains(crate::compositor::TREELAND_FOREIGN_TOPLEVEL),
            "missing protocol root cause must name the interface: {message}"
        );
        assert!(
            !message.contains(crate::admission::REJECTION_MESSAGE),
            "admitted v25 must not be reported as version rejection: {message}"
        );
    }

    #[cfg(feature = "dde-x11")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn x11_channel_ignores_release_facts_version() {
        // C-031：X11 不做运行时版本检查——即使发行事实会被 Wayland 拒绝，
        // X11 装配也不得报版本准入错误。
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let rejected = std::env::temp_dir().join(format!(
            "agent-shell-os-release-x11-{}.txt",
            std::process::id()
        ));
        std::fs::write(&rejected, "ID=other\nVERSION_ID=\"20\"\n").expect("write fixture");
        let rejected_path = rejected.to_string_lossy().into_owned();
        let _env = crate::test_support::EnvGuard::set(&[
            (
                crate::admission::OS_RELEASE_PATH_ENV,
                Some(rejected_path.as_str()),
            ),
            ("WAYLAND_DISPLAY", None),
            ("WAYLAND_SOCKET", None),
            // xvfb-run -a（覆盖率测试腿）占用 :99 起的小号显示，这里用一个必然
            // 无人监听的端口，确保装配在 X 连接阶段失败而不是连上测试夹具。
            ("DISPLAY", Some(":59535")),
        ]);
        let err = match DdeCompositor::connect().await {
            Ok(_) => panic!("unreachable X display must not assemble"),
            Err(err) => err,
        };
        let _ = std::fs::remove_file(&rejected);
        assert!(
            !matches!(err, AgentShellError::UnsupportedDE(_)),
            "X11 must not apply Wayland version admission: {err:?}"
        );
        assert!(
            !err.to_string()
                .contains(crate::admission::REJECTION_MESSAGE),
            "X11 must not surface release rejection: {err}"
        );
    }

    #[cfg(feature = "dde-x11")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn x11_channel_without_display_reports_missing_endpoint() {
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _env = crate::test_support::EnvGuard::set(&[
            ("DISPLAY", None),
            ("WAYLAND_DISPLAY", None),
            ("WAYLAND_SOCKET", None),
        ]);
        match DdeCompositor::connect().await {
            Err(AgentShellError::BackendUnavailable(message)) => {
                assert!(
                    message.contains("X11 session has no DISPLAY endpoint"),
                    "got: {message}"
                );
            }
            Err(other) => panic!("expected BackendUnavailable, got {other:?}"),
            Ok(_) => panic!("missing X11 endpoint must not assemble"),
        }
    }

    #[cfg(not(feature = "dde-treeland"))]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn compiled_out_treeland_feature_reports_rebuild_hint() {
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _env = crate::test_support::EnvGuard::set(&[
            ("WAYLAND_DISPLAY", Some("agent-shell-compiled-out")),
            ("WAYLAND_SOCKET", None),
        ]);
        let err = match DdeCompositor::connect().await {
            Ok(_) => panic!("compiled-out treeland must not assemble"),
            Err(err) => err,
        };
        let AgentShellError::UnsupportedDE(message) = &err else {
            panic!("expected UnsupportedDE, got {err:?}");
        };
        assert!(message.contains("'dde-treeland'"), "got: {message}");
        assert!(
            message.contains("--features dde-treeland"),
            "got: {message}"
        );
    }

    #[cfg(not(feature = "dde-x11"))]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn compiled_out_x11_feature_reports_rebuild_hint() {
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _env = crate::test_support::EnvGuard::set(&[
            ("WAYLAND_DISPLAY", None),
            ("WAYLAND_SOCKET", None),
        ]);
        let err = match DdeCompositor::connect().await {
            Ok(_) => panic!("compiled-out x11 must not assemble"),
            Err(err) => err,
        };
        let AgentShellError::UnsupportedDE(message) = &err else {
            panic!("expected UnsupportedDE, got {err:?}");
        };
        assert!(message.contains("'dde-x11'"), "got: {message}");
        assert!(message.contains("--features dde-x11"), "got: {message}");
    }
}
