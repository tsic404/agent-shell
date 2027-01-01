//! HyprlandCompositor：Hyprland 合成器组件（设计文档 §9.5，`mod.rs` 职责）。
//!
//! 组合装配（§3.3 / fallback.md §11.1 基类复用）：
//!
//! ```text
//! pub struct HyprlandCompositor {
//!     base: WlrWaylandCompositor,   // 继承 wlr 完整实现
//!     hyprctl: Hyprctl,             // + hyprland 专有通道
//! }
//! ```
//!
//! 操作选择矩阵（§9.5）落地策略：
//! - **窗口列表** = clients -j（含 geometry）与缓存合并——快照校准缓存，
//!   查询零 IPC 优先读缓存；
//! - **聚焦/关闭**：wlr foreign-toplevel 为首选，但 toplevel 聚合归 T3b；
//!   T3b 前直接走 hyprctl dispatch（明确的可用通道优于 NotImplemented）；
//! - **移动/缩放**：协议不支持 → hyprctl movewindowpixel/resizewindowpixel；
//! - **工作区列表/激活**：ext-workspace 协议聚合同样归 T3b，先走
//!   workspaces -j / dispatch workspace；
//! - **截图**：hyprland_toplevel_export（私有协议绑定就绪即上报能力）。

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use crate::cache::WindowCache;
use crate::event_socket::{spawn_event_task, EventTaskHandle};
use crate::hyprctl::Hyprctl;
use crate::wayland::HyprlandBindings;
use agent_shell_compositor_wayland_core::WaylandCompositor;
use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    MonitorId, MonitorInfo, Rect, WindowId, WindowInfo, WindowState, WorkspaceId, WorkspaceInfo,
};
use agent_shell_core::wayland_session;
use agent_shell_core::DesktopEnvironment;
use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// C-032 重建提示中的专用 IPC 特性名。
pub const IPC_FEATURE: &str = "hyprland-ipc";

/// Hyprland 专用 IPC（hyprctl）是否已编入本构建（ADR-002）。
pub fn ipc_compiled() -> bool {
    cfg!(feature = "hyprland-ipc")
}

/// Hyprland 合成器组件（§9.5 核心结构体）。
pub struct HyprlandCompositor {
    /// 基类：wlr 标准协议完整实现（继承表达：内嵌基类型）。
    base: WlrWaylandCompositor,
    /// hyprland_* 私有协议绑定（叠加在基类同一 wl_display 上）。
    bindings: Option<HyprlandBindings>,
    /// hyprctl socket IPC（降级 + 扩展能力）。
    hyprctl: Hyprctl,
    /// 窗口缓存（事件流持续更新，查询优先读取）。
    window_cache: WindowCache,
    /// 当前焦点窗口地址（activewindowv2 维护；fullscreen 广播消费）。
    focused_address: Arc<AsyncMutex<String>>,
    /// 事件任务句柄（懒启动；drop 即停止）。
    ///
    /// 只存句柄不存 Receiver——事件任务内部用 try_send 丢弃满载事件，
    /// 避免通道满后死锁（Radian 审查 #4）。
    event: RwLock<Option<EventTaskHandle>>,
}

impl std::fmt::Debug for HyprlandCompositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyprlandCompositor")
            .field("base", &self.base)
            .field("bindings", &self.bindings)
            .field("hyprctl", &self.hyprctl)
            .field("window_cache", &self.window_cache)
            .finish()
    }
}

impl HyprlandCompositor {
    /// 全自动装配：wlr 基类连接 → 私有协议探测 → hyprctl 会话校验。
    ///
    /// 非 Hyprland 会话（无 HYPRLAND_INSTANCE_SIGNATURE）返回
    /// `BackendUnavailable`。私有协议全缺不致命（回退 hyprctl）；hyprctl
    /// socket 不存在则视为会话不可达。
    #[cfg(feature = "hyprland-ipc")]
    pub fn connect() -> Result<Self> {
        Self::connect_until(Instant::now() + wayland_session::ASSEMBLY_BUDGET)
    }

    /// 与 [`connect`](Self::connect) 相同，但建连、基类绑定与私有协议探测共享截止时间。
    #[cfg(feature = "hyprland-ipc")]
    pub fn connect_until(deadline: Instant) -> Result<Self> {
        let ds = WaylandDisplayServer::connect_until(deadline)?;
        Self::connect_with_until(ds, deadline)
    }

    /// C-032：专用 IPC 未编入时报缺失特性与重建提示。
    #[cfg(not(feature = "hyprland-ipc"))]
    pub fn connect() -> Result<Self> {
        Err(AgentShellError::UnsupportedDE(
            "backend feature 'hyprland-ipc' not compiled in; rebuild with --features hyprland-ipc"
                .into(),
        ))
    }

    /// 基于既有显示服务器装配（子类叠加路径）。
    #[cfg(feature = "hyprland-ipc")]
    pub fn connect_with(ds: WaylandDisplayServer) -> Result<Self> {
        Self::connect_with_until(ds, Instant::now() + wayland_session::ASSEMBLY_BUDGET)
    }

    #[cfg(feature = "hyprland-ipc")]
    pub fn connect_with_until(ds: WaylandDisplayServer, deadline: Instant) -> Result<Self> {
        Self::assemble_until(ds, Hyprctl::new()?, deadline)
    }

    #[cfg(not(feature = "hyprland-ipc"))]
    pub fn connect_with(_ds: WaylandDisplayServer) -> Result<Self> {
        Self::connect()
    }

    /// 专用 IPC 连通性探测：daemon 装配期据此判断原生通道是否可达（C-035）。
    pub async fn verify_ipc(&self) -> Result<()> {
        self.hyprctl.ping_ms().await.map(|_| ())
    }

    #[cfg(feature = "hyprland-ipc")]
    fn assemble_until(
        ds: WaylandDisplayServer,
        hyprctl: Hyprctl,
        deadline: Instant,
    ) -> Result<Self> {
        // 共享绑定失败不阻断 hyprctl 原生 IPC（C-036）；根因保留在基类健康/doctor。
        let (base, shared_failure) =
            WlrWaylandCompositor::connect_with_until_degraded(ds, deadline);
        // 私有协议探测失败不阻断装配——hyprctl 是完整后备通道。
        let bindings = if shared_failure.is_some() {
            None
        } else {
            match HyprlandBindings::probe_until(base.display_server(), deadline) {
                Ok(b) => Some(b),
                Err(e) => {
                    tracing::info!("hyprland_* private protocols unavailable: {e}");
                    None
                }
            }
        };
        Ok(Self {
            base,
            bindings,
            hyprctl,
            window_cache: WindowCache::default(),
            focused_address: Arc::new(AsyncMutex::new(String::new())),
            event: RwLock::new(None),
        })
    }

    /// wlr 基类引用（doctor / 输入注入等上层使用）。
    pub fn base(&self) -> &WlrWaylandCompositor {
        &self.base
    }

    /// hyprctl 通道引用（dispatch exec 等扩展能力入口）。
    pub fn hyprctl(&self) -> &Hyprctl {
        &self.hyprctl
    }

    /// hyprland_* 私有协议绑定集合。
    pub fn bindings(&self) -> Option<&HyprlandBindings> {
        self.bindings.as_ref()
    }

    /// 窗口缓存句柄（事件 task 与外部查询共享）。
    pub fn window_cache(&self) -> &WindowCache {
        &self.window_cache
    }

    /// 确保 socket2 事件任务在跑（幂等；懒启动语义与 KWin 一致）。
    ///
    /// 只存 EventTaskHandle，不存 Receiver——事件任务用 try_send
    /// 在通道满时丢弃事件而非阻塞，避免无人消费时死锁。
    async fn ensure_event_task(&self) {
        let mut guard = self.event.write().await;
        if guard.is_none() {
            let (_rx, task) = spawn_event_task(
                self.hyprctl.event_socket_path().to_path_buf(),
                self.window_cache.clone(),
                self.focused_address.clone(),
            );
            *guard = Some(task);
        }
    }

    /// `clients -j` 快照解析为 [`WindowInfo`] 并整体校准缓存。
    async fn refresh_cache_from_clients(&self) -> Result<Vec<WindowInfo>> {
        let v = self.hyprctl.clients().await?;
        if v.as_array().is_none() {
            return Err(AgentShellError::BackendUnavailable(
                "hyprctl clients -j: expected JSON array".into(),
            ));
        }
        let windows = parse_clients(&v);
        self.window_cache.replace_all(windows.clone());
        Ok(windows)
    }

    /// doctor 输出（§9.5 验证输出格式）。
    ///
    /// 同步方法：只读已缓存的构造期事实（HIS、协议绑定计数）；hyprctl
    /// 连通性与事件流状态需要异步探测，由 [`Self::doctor_lines_async`]
    /// 补充。
    pub fn doctor_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!(
            "✓ Hyprland 会话  : HYPRLAND_INSTANCE_SIGNATURE={}",
            self.hyprctl.instance_signature()
        ));

        // Wayland 协议行：wlr 基类 7 个 + 私有 4 个 globals。
        let wlr_bound = self.base.bound_count();
        let private_bound = self.bindings.as_ref().map(|b| b.bound_count()).unwrap_or(0);
        let total = wlr_bound + private_bound;
        let mut detail = Vec::new();
        if self.base.bindings().foreign_toplevel.is_some() {
            detail.push("foreign-toplevel v3".to_string());
        }
        if self.base.bindings().virtual_pointer.is_some() {
            detail.push("virtual-pointer v2".to_string());
        }
        if let Some(b) = &self.bindings {
            if b.toplevel_export.is_some() {
                detail.push("hyprland-export v2".to_string());
            }
        }
        lines.push(format!(
            "{} Wayland 协议   : {}/11 globals bound ({})",
            if total > 0 { "✓" } else { "⚠" },
            total,
            if detail.is_empty() {
                "none".to_string()
            } else {
                detail.join(", ")
            }
        ));
        if let Some(reason) = self.base.window_channel_failure() {
            lines.push(format!("⚠ 共享窗口通道   : {reason}"));
        }
        lines
    }

    /// doctor 异步补充行：hyprctl 连通性 + 事件流状态（§9.5 示例后两行）。
    pub async fn doctor_lines_async(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.hyprctl.ping_ms().await {
            Ok(ms) => {
                // 探测顺带刷新一次快照，使窗口计数真实。
                let windows = self
                    .refresh_cache_from_clients()
                    .await
                    .ok()
                    .map(|w| w.len());
                let monitors = self
                    .hyprctl
                    .monitors()
                    .await
                    .ok()
                    .and_then(|m| m.as_array().cloned())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let workspaces = self
                    .hyprctl
                    .workspaces()
                    .await
                    .ok()
                    .and_then(|m| m.as_array().cloned())
                    .map(|a| a.len())
                    .unwrap_or(0);
                lines.push(format!(
                    "✓ hyprctl socket : OK (<{ms:.1}ms, {windows} windows, \
                     {monitors} monitors, {workspaces} workspaces)",
                    windows = windows.map(|n| n.to_string()).unwrap_or_else(|| "?".into()),
                ));
            }
            Err(e) => lines.push(format!("⚠ hyprctl socket : {e}")),
        }
        let events_running = self.event.try_read().map(|g| g.is_some()).unwrap_or(false);
        lines.push(event_stream_doctor_line(events_running));
        lines
    }
}

/// 事件流 doctor 行：事件任务在跑（`subscribe()` 已触发）报 connected，
/// 否则如实标注为可选（T3b 待办）而非「未接线」缺口。
fn event_stream_doctor_line(events_running: bool) -> String {
    if events_running {
        "✓ 事件流        : connected (openwindow, closewindow, activewindow, workspacev2)"
            .to_string()
    } else {
        "⚠ 事件流        : 可选（T3b 待办；daemon 未装配事件归一化管线，subscribe 未接线）"
            .to_string()
    }
}

/// `clients -j` 数组解析为 WindowInfo（地址去 0x 前缀作 native_id）。
fn parse_clients(v: &Value) -> Vec<WindowInfo> {
    let empty = Vec::new();
    let arr = v.as_array().unwrap_or(&empty);
    arr.iter()
        .enumerate()
        .map(|(i, c)| {
            // Hyprland clients -j: "at" and "size" are JSON arrays [x, y] / [w, h].
            let arr_idx = |c: &Value, field: &str, idx: usize| -> i32 {
                c.get(field)
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(idx))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32
            };
            let addr = c
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches("0x")
                .to_string();
            let geo = Rect {
                x: arr_idx(c, "at", 0),
                y: arr_idx(c, "at", 1),
                width: arr_idx(c, "size", 0),
                height: arr_idx(c, "size", 1),
            };
            let mut states = Vec::new();
            // Hyprland fullscreen: 0=None, 1=Maximized, 2=Fullscreen, 3=Maximized+Fullscreen.
            // Only >= 2 is true fullscreen.
            if c.get("fullscreen").and_then(Value::as_i64).unwrap_or(0) >= 2 {
                states.push(WindowState::FullScreen);
            }
            if c.get("mapped").and_then(Value::as_bool) == Some(false) {
                states.push(WindowState::Hidden);
            }
            let workspace_id = c
                .get("workspace")
                .and_then(|w| w.get("id"))
                .and_then(Value::as_u64);
            WindowInfo {
                id: WindowId {
                    native_id: addr,
                    de_type: DesktopEnvironment::Hyprland,
                },
                title: c
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                app_id: c
                    .get("class")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                pid: c.get("pid").and_then(Value::as_u64).map(|p| p as u32),
                geometry: geo,
                frame_geometry: geo,
                states,
                workspace_id: workspace_id.map(|id| WorkspaceId {
                    native_id: id.to_string(),
                    de_type: DesktopEnvironment::Hyprland,
                }),
                monitor_id: c
                    .get("monitor")
                    .and_then(Value::as_u64)
                    .map(|id| MonitorId {
                        native_id: id.to_string(),
                        de_type: DesktopEnvironment::Hyprland,
                    }),
                stacking_order: i as u32,
                desktop_file: c
                    .get("initialClass")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string()),
                window_type: agent_shell_core::types::WindowType::Normal,
                icon_geometry: None,
                keep_above: c.get("pinned").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .collect()
}

impl WaylandCompositor for HyprlandCompositor {
    fn display_server(&self) -> &WaylandDisplayServer {
        self.base.display_server()
    }
}

#[async_trait]
impl DesktopComponent for HyprlandCompositor {
    fn name(&self) -> &'static str {
        "hyprland-compositor"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用；通道缺失由 health 表达
    }

    async fn health(&self) -> ComponentHealth {
        let private_ok = self
            .bindings
            .as_ref()
            .map(|b| b.bound_count() > 0)
            .unwrap_or(false);
        match (self.base.bound_count(), private_ok) {
            (w, p) if w > 0 && p => ComponentHealth::Healthy,
            (_, true) => {
                ComponentHealth::Degraded("wlr protocols partial; hyprland private OK".into())
            }
            (0, false) => ComponentHealth::Degraded(format!(
                "{}; full portal fallback",
                self.base
                    .window_channel_failure()
                    .unwrap_or_else(|| "no wayland protocols".into())
            )),
            _ => ComponentHealth::Degraded("private protocols unbound; hyprctl fallback".into()),
        }
    }
}

#[async_trait]
impl CompositorComponent for HyprlandCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            window_management: true,
            workspace_management: true,
            monitor_layout: true,
            window_events: false, // T3b 归一化前不承诺 DesktopEvent 全集
            workspace_events: false,
            native_input: self.base.bindings().virtual_pointer.is_some(),
            native_capture: true, // hyprland_toplevel_export / wlr-screencopy
            virtual_desktops: true,
            effects_control: false,
        }
    }

    /// 窗口列表：clients -j 快照校准缓存后返回缓存内容（§9.5「合并」行）。
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        match self.refresh_cache_from_clients().await {
            Ok(windows) => Ok(windows),
            // hyprctl 不可用时降级读缓存（事件流可能仍在维护）。
            Err(e) => {
                let cached = self.window_cache.snapshot();
                if cached.is_empty() {
                    Err(e)
                } else {
                    Ok(cached)
                }
            }
        }
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        self.ensure_event_task().await;
        // activewindow -j 是权威来源且比事件等待便宜。
        let v = self.hyprctl.request("activewindow -j").await?;
        if v.is_null() || v.as_object().is_none() {
            return Ok(None);
        }
        let arr = vec![v];
        let parsed = parse_clients(&Value::Array(arr));
        Ok(parsed.into_iter().next())
    }

    /// 聚焦：矩阵首选 Wayland foreign-toplevel.activate，T3b 前走
    /// hyprctl focuswindow（明确可用通道优先于占位错误）。
    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        self.hyprctl.focus_window(&id.native_id).await
    }

    /// 移动：协议不支持 → hyprctl movewindowpixel（§9.5 矩阵）。
    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        self.hyprctl.move_window(&id.native_id, x, y).await
    }

    /// 缩放：协议不支持 → hyprctl resizewindowpixel。
    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        self.hyprctl.resize_window(&id.native_id, w, h).await
    }

    async fn minimize_window(&self, _id: &WindowId) -> Result<()> {
        // Hyprland 无最小化概念（tiling 合成器）；显式拒绝优于静默成功。
        Err(AgentShellError::NotImplemented(
            "Hyprland has no minimize concept; use workspace switching".into(),
        ))
    }

    async fn unminimize_window(&self, _id: &WindowId) -> Result<()> {
        Err(AgentShellError::NotImplemented(
            "unminimize lands with T3b aggregation".into(),
        ))
    }

    /// 最大化：dispatch fullscreen 1（Hyprland maximize 模式 = fullscreen 1）
    /// ——精确 maximize/unmaximize 区分依赖 foreign-toplevel 聚合（T3b）。
    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        self.hyprctl
            .dispatch(&format!("fullscreen 1,address:0x{}", id.native_id))
            .await
    }

    /// 关闭：矩阵首选 foreign-toplevel.close，T3b 前走 hyprctl closewindow。
    async fn close_window(&self, id: &WindowId) -> Result<()> {
        self.hyprctl.close_window(&id.native_id).await
    }

    /// 精确几何设置：movewindowpixel + resizewindowpixel 组合（§9.4「协议
    /// 覆盖不了的操作走它」）。
    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        let addr = &id.native_id;
        self.hyprctl
            .dispatch(&format!("setfloating address:0x{addr}"))
            .await?;
        self.hyprctl
            .dispatch(&format!(
                "movewindowpixel exact {} {},address:0x{addr}",
                geo.x, geo.y
            ))
            .await?;
        self.hyprctl
            .dispatch(&format!(
                "resizewindowpixel exact {} {},address:0x{addr}",
                geo.width, geo.height
            ))
            .await
    }

    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        if let Some(w) = self.window_cache.get(id) {
            return Ok(w);
        }
        let windows = self.list_windows().await?;
        windows
            .into_iter()
            .find(|w| w.id == *id)
            .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))
    }

    /// 原始 `clients -j` 枚举是否仍含目标地址。
    ///
    /// 不读事件缓存：缓存可能尚未收到 closed 事件而仍含目标，也不知道未订阅
    /// 时的漏项。`clients -j` 才是权威原始枚举，顺带校准缓存，避免确认缺席
    /// 后单窗查询仍命中旧缓存。
    async fn window_presence(&self, id: &WindowId) -> Result<Option<bool>> {
        let windows = self.refresh_cache_from_clients().await?;
        let target = id.native_id.trim_start_matches("0x");
        Ok(Some(windows.iter().any(|w| w.id.native_id == target)))
    }

    /// 工作区列表：ext-workspace 聚合归 T3b，先走 workspaces -j。
    ///
    /// `is_active` 通过 `activeworkspace -j` 的 `id` 字段匹配——
    /// Hyprland `workspaces -j` 无 `focused` 字段（Radian 审查 #3）。
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let v = self.hyprctl.workspaces().await?;
        // Fetch active workspace id to set is_active.
        let active_id = self
            .hyprctl
            .request("activeworkspace -j")
            .await
            .ok()
            .and_then(|aw| aw.get("id").and_then(Value::as_u64));
        let empty = Vec::new();
        let arr = v.as_array().unwrap_or(&empty);
        Ok(arr
            .iter()
            .map(|w| {
                let ws_id = w.get("id").and_then(Value::as_u64).unwrap_or(0);
                WorkspaceInfo {
                    id: WorkspaceId {
                        native_id: ws_id.to_string(),
                        de_type: DesktopEnvironment::Hyprland,
                    },
                    name: w
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    number: ws_id as u32,
                    is_active: active_id == Some(ws_id),
                    monitor_ids: w
                        .get("monitorID")
                        .and_then(Value::as_u64)
                        .map(|m| {
                            vec![MonitorId {
                                native_id: m.to_string(),
                                de_type: DesktopEnvironment::Hyprland,
                            }]
                        })
                        .unwrap_or_default(),
                    window_ids: Vec::new(),
                }
            })
            .collect())
    }

    /// 激活工作区：ext-workspace 首选（T3b），当前 dispatch workspace。
    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        let numeric: i32 = id.native_id.parse().unwrap_or(1);
        self.hyprctl.activate_workspace(numeric).await
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        self.hyprctl
            .dispatch(&format!(
                "movetoworkspacesilent {},address:0x{}",
                ws.native_id, wid.native_id
            ))
            .await
    }

    /// 监视器列表：monitors -j。
    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        let v = self.hyprctl.monitors().await?;
        let empty = Vec::new();
        let arr = v.as_array().unwrap_or(&empty);
        Ok(arr
            .iter()
            .map(|m| {
                let mx = m.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                let my = m.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                let mw = m.get("width").and_then(Value::as_i64).unwrap_or(0) as i32;
                let mh = m.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
                // availableArea 相对位置 → 物理几何取整屏。
                MonitorInfo {
                    id: MonitorId {
                        native_id: m.get("id").and_then(Value::as_u64).unwrap_or(0).to_string(),
                        de_type: DesktopEnvironment::Hyprland,
                    },
                    name: m
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    geometry: Rect {
                        x: mx,
                        y: my,
                        width: mw,
                        height: mh,
                    },
                    physical_geometry: Rect {
                        x: mx,
                        y: my,
                        width: mw,
                        height: mh,
                    },
                    scale: m.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
                    // Hyprland has no "primary" concept; use "focused" as closest equivalent.
                    is_primary: m.get("focused").and_then(Value::as_bool).unwrap_or(false),
                    workspace_id: m
                        .get("activeWorkspace")
                        .and_then(|w| w.get("id"))
                        .and_then(Value::as_u64)
                        .map(|id| WorkspaceId {
                            native_id: id.to_string(),
                            de_type: DesktopEnvironment::Hyprland,
                        }),
                }
            })
            .collect())
    }

    /// 订阅事件流：懒启动 socket2 任务，返回归一化原始流。
    ///
    /// 与 KWin 同款语义：capabilities 的 window_events=false 表示 T3b
    /// 归一化未落地；本流已按 §9.5 映射核心四事件，调用方可消费。
    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        // Stop old task if any, then spawn a fresh one for this subscriber.
        let mut guard = self.event.write().await;
        if let Some(handle) = guard.take() {
            handle.stop();
        }
        let (rx, task) = spawn_event_task(
            self.hyprctl.event_socket_path().to_path_buf(),
            self.window_cache.clone(),
            self.focused_address.clone(),
        );
        *guard = Some(task);
        drop(guard);
        Ok(Box::new(HyprlandEventStream {
            rx: AsyncMutex::new(rx),
        }))
    }
}

/// 事件流读取端（[`CompositorComponent::subscribe`] 返回值）。
struct HyprlandEventStream {
    rx: AsyncMutex<tokio::sync::mpsc::Receiver<agent_shell_core::event::DesktopEvent>>,
}

#[async_trait]
impl EventStream for HyprlandEventStream {
    async fn next_event(&self) -> Option<agent_shell_core::event::DesktopEvent> {
        self.rx.lock().await.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "hyprland-ipc"))]
    #[test]
    fn compiled_out_ipc_reports_rebuild_hint() {
        let err = HyprlandCompositor::connect().unwrap_err();
        let AgentShellError::UnsupportedDE(message) = err else {
            panic!("expected UnsupportedDE, got {err:?}");
        };
        assert!(message.contains("rebuild"), "{message}");
        assert!(message.contains("'hyprland-ipc'"), "{message}");
        assert!(message.contains("--features hyprland-ipc"), "{message}");
    }
    use serde_json::json;

    /// 典型 clients -j JSON：at/size 数组、fullscreen=2、workspace 对象。
    #[test]
    fn parse_clients_extracts_geometry_and_states() {
        let v = json!([{
            "address": "0xabc123",
            "title": "terminal",
            "class": "foot",
            "initialClass": "foot",
            "pid": 1234,
            "at": [100, 200],
            "size": [800, 600],
            "workspace": {"id": 2, "name": "web"},
            "monitor": 0,
            "fullscreen": 2,
            "floating": false,
            "mapped": true,
            "pinned": false
        }]);
        let windows = parse_clients(&v);
        assert_eq!(windows.len(), 1);
        let w = &windows[0];
        assert_eq!(w.id.native_id, "abc123");
        assert_eq!(w.title, "terminal");
        assert_eq!(w.app_id, "foot");
        assert_eq!(w.pid, Some(1234));
        assert_eq!(w.geometry.x, 100);
        assert_eq!(w.geometry.y, 200);
        assert_eq!(w.geometry.width, 800);
        assert_eq!(w.geometry.height, 600);
        assert!(w.states.contains(&WindowState::FullScreen));
        assert!(!w.states.contains(&WindowState::Hidden));
        assert_eq!(w.workspace_id.as_ref().unwrap().native_id, "2");
    }

    /// fullscreen=1 (Maximized) 不应映射为 FullScreen（Radian 审查 #2）。
    #[test]
    fn parse_clients_maximized_not_fullscreen() {
        let v = json!([{
            "address": "0x1",
            "at": [0, 0],
            "size": [1920, 1080],
            "fullscreen": 1,
            "mapped": true
        }]);
        let w = &parse_clients(&v)[0];
        assert!(!w.states.contains(&WindowState::FullScreen));
    }

    /// 缺字段容错：at/size 缺失时几何归零不 panic。
    #[test]
    fn parse_clients_missing_fields_default_zero() {
        let v = json!([{"address": "0x2", "mapped": true}]);
        let w = &parse_clients(&v)[0];
        assert_eq!(w.geometry, Rect::default());
        assert_eq!(w.pid, None);
        assert!(w.states.is_empty());
    }

    /// unmapped 窗口标记 Hidden。
    #[test]
    fn parse_clients_unmapped_is_hidden() {
        let v = json!([{
            "address": "0x3",
            "at": [10, 20],
            "size": [100, 100],
            "mapped": false,
            "fullscreen": 0
        }]);
        let w = &parse_clients(&v)[0];
        assert!(w.states.contains(&WindowState::Hidden));
    }

    /// 多窗口 stacking_order 递增。
    #[test]
    fn parse_clients_stacking_order_increments() {
        let v = json!([
            {"address": "0xa", "at": [0, 0], "size": [10, 10], "mapped": true},
            {"address": "0xb", "at": [0, 0], "size": [10, 10], "mapped": true},
            {"address": "0xc", "at": [0, 0], "size": [10, 10], "mapped": true}
        ]);
        let windows = parse_clients(&v);
        assert_eq!(windows[0].stacking_order, 0);
        assert_eq!(windows[1].stacking_order, 1);
        assert_eq!(windows[2].stacking_order, 2);
    }

    /// 事件流 doctor 行如实标注为可选（T3b 待办），而非以「未接线」呈现为
    /// 待修复缺口。
    #[test]
    fn event_stream_doctor_line_marks_optional_when_not_running() {
        let line = event_stream_doctor_line(false);
        assert!(
            line.contains("⚠ 事件流") && line.contains("可选"),
            "event stream line must mark optional: {line}"
        );
    }

    /// 事件任务在跑时报 connected，而非可选待办。
    #[test]
    fn event_stream_doctor_line_reports_connected_when_running() {
        let line = event_stream_doctor_line(true);
        assert!(
            line.contains("✓ 事件流") && line.contains("connected"),
            "event stream line must report connected: {line}"
        );
    }

    #[test]
    fn parse_clients_non_array_root_yields_empty() {
        assert!(parse_clients(&json!({"address": "0x1"})).is_empty());
        assert!(parse_clients(&json!(null)).is_empty());
    }

    #[test]
    fn parse_clients_projects_monitor_desktop_file_and_pin() {
        let v = json!([{
            "address": "0xfe01",
            "title": "Editor",
            "class": "editor",
            "initialClass": "org.example.Editor",
            "at": [0, 0],
            "size": [100, 100],
            "monitor": 3,
            "pinned": true,
            "fullscreen": 3,
            "mapped": true
        }]);
        let w = &parse_clients(&v)[0];
        assert_eq!(w.monitor_id.as_ref().unwrap().native_id, "3");
        assert_eq!(w.desktop_file.as_deref(), Some("org.example.Editor"));
        assert!(w.keep_above);
        assert!(w.states.contains(&WindowState::FullScreen));
        assert!(w.workspace_id.is_none(), "no workspace object → None");
    }

    #[test]
    fn parse_clients_non_array_geometry_fields_default_to_zero() {
        let v = json!([{
            "address": "0x2",
            "at": "not-an-array",
            "size": {"width": 10},
            "mapped": true
        }]);
        let w = &parse_clients(&v)[0];
        assert_eq!(w.geometry, Rect::default());
    }

    /// 裸 socket 假合成器：只应答 `wl_display.sync`，不公布任何 global。
    fn spawn_bare_wayland_socket() -> std::os::unix::net::UnixStream {
        use std::io::{Read as _, Write as _};
        let (server, client) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server.try_clone().expect("clone"));
            let mut writer = server;
            loop {
                let mut header = [0u8; 8];
                if reader.read_exact(&mut header).is_err() {
                    break;
                }
                let object = u32::from_le_bytes(header[0..4].try_into().expect("object"));
                let word = u32::from_le_bytes(header[4..8].try_into().expect("word"));
                let size = (word >> 16) as usize;
                let opcode = word & 0xffff;
                let mut body = vec![0u8; size.saturating_sub(8)];
                if reader.read_exact(&mut body).is_err() {
                    break;
                }
                if object == 1 && opcode == 0 && body.len() >= 4 {
                    let callback = u32::from_le_bytes(body[0..4].try_into().expect("id"));
                    let mut out = Vec::with_capacity(24);
                    out.extend_from_slice(&callback.to_le_bytes());
                    out.extend_from_slice(&((12u32 << 16) | 0).to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&((12u32 << 16) | 1).to_le_bytes());
                    out.extend_from_slice(&callback.to_le_bytes());
                    if writer.write_all(&out).is_err() {
                        break;
                    }
                }
            }
        });
        client
    }

    fn send_wayland_message(
        sock: &mut std::os::unix::net::UnixStream,
        object_id: u32,
        opcode: u16,
        payload: &[u8],
    ) {
        use std::io::Write as _;
        let size = 8 + payload.len();
        let mut msg = Vec::with_capacity(size);
        msg.extend_from_slice(&object_id.to_le_bytes());
        msg.extend_from_slice(&(((size as u32) << 16) | u32::from(opcode)).to_le_bytes());
        msg.extend_from_slice(payload);
        sock.write_all(&msg).expect("write wayland message");
    }

    fn send_wayland_global(
        sock: &mut std::os::unix::net::UnixStream,
        registry_id: u32,
        name: u32,
        interface: &str,
        version: u32,
    ) {
        let mut payload = Vec::new();
        payload.extend_from_slice(&name.to_le_bytes());
        payload.extend_from_slice(&(interface.len() as u32 + 1).to_le_bytes());
        payload.extend_from_slice(interface.as_bytes());
        payload.push(0);
        while payload.len() % 4 != 0 {
            payload.push(0);
        }
        payload.extend_from_slice(&version.to_le_bytes());
        send_wayland_message(sock, registry_id, 0, &payload);
    }

    /// registry 两次同步正常、随后 wlr 绑定 roundtrip 静默的假端点。
    fn spawn_wlr_bind_timeout_socket() -> std::os::unix::net::UnixStream {
        use std::io::{Read as _, Write as _};
        let (server, client) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server.try_clone().expect("clone"));
            let mut writer = server;
            let mut registry_syncs = 0usize;
            loop {
                let mut header = [0u8; 8];
                if reader.read_exact(&mut header).is_err() {
                    break;
                }
                let object = u32::from_le_bytes(header[0..4].try_into().expect("object"));
                let word = u32::from_le_bytes(header[4..8].try_into().expect("word"));
                let size = (word >> 16) as usize;
                let opcode = word & 0xffff;
                let mut body = vec![0u8; size.saturating_sub(8)];
                if reader.read_exact(&mut body).is_err() {
                    break;
                }
                match (object, opcode) {
                    (1, 1) => {
                        let registry_id =
                            u32::from_le_bytes(body[0..4].try_into().expect("registry id"));
                        let _ = send_wayland_global(
                            &mut writer,
                            registry_id,
                            1,
                            "zwlr_foreign_toplevel_manager_v1",
                            3,
                        );
                        let _ = send_wayland_global(&mut writer, registry_id, 2, "wl_seat", 9);
                    }
                    (1, 0) if body.len() >= 4 => {
                        if registry_syncs >= 2 {
                            continue;
                        }
                        registry_syncs += 1;
                        let callback = u32::from_le_bytes(body[0..4].try_into().expect("id"));
                        let mut out = Vec::with_capacity(24);
                        out.extend_from_slice(&callback.to_le_bytes());
                        out.extend_from_slice(&((12u32 << 16) | 0).to_le_bytes());
                        out.extend_from_slice(&1u32.to_le_bytes());
                        out.extend_from_slice(&1u32.to_le_bytes());
                        out.extend_from_slice(&((12u32 << 16) | 1).to_le_bytes());
                        out.extend_from_slice(&callback.to_le_bytes());
                        if writer.write_all(&out).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
        client
    }

    const CLIENTS_JSON: &str = r#"[{"address":"0xabc123","title":"Terminal","class":"foot","initialClass":"foot","pid":42,"at":[10,20],"size":[800,600],"workspace":{"id":2,"name":"web"},"monitor":0,"fullscreen":2,"mapped":true,"pinned":true}]"#;
    const ACTIVE_JSON: &str = r#"{"address":"0xabc123","title":"Terminal","class":"foot","pid":42,"at":[10,20],"size":[800,600],"workspace":{"id":2},"monitor":0,"fullscreen":0,"mapped":true}"#;
    const MONITORS_JSON: &str = r#"[{"id":0,"name":"eDP-1","x":0,"y":0,"width":1920,"height":1080,"scale":1.5,"focused":true,"activeWorkspace":{"id":2}}]"#;
    const WORKSPACES_JSON: &str =
        r#"[{"id":1,"name":"one","monitorID":0},{"id":2,"name":"web","monitorID":0}]"#;

    use std::sync::Mutex as StdMutex;

    /// 假 hyprctl 请求 socket：按命令文本回固定 JSON；假事件 socket 推送
    /// openwindow + workspacev2 两帧后保持连接。
    fn start_fake_hypr_sockets(base: &std::path::Path, his: &str) -> Arc<StdMutex<Vec<String>>> {
        let dir = base.join("hypr").join(his);
        std::fs::create_dir_all(&dir).expect("create instance dir");
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let listener = tokio::net::UnixListener::bind(dir.join(".socket.sock")).expect("bind ctl");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut command = String::new();
                if tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut command)
                    .await
                    .is_err()
                {
                    break;
                }
                recorded.lock().unwrap().push(command.clone());
                let reply = if command.starts_with("clients -j") {
                    CLIENTS_JSON
                } else if command.starts_with("activewindow -j") {
                    ACTIVE_JSON
                } else if command.starts_with("monitors -j") {
                    MONITORS_JSON
                } else if command.starts_with("workspaces -j") {
                    WORKSPACES_JSON
                } else if command.starts_with("activeworkspace -j") {
                    r#"{"id":2}"#
                } else if command.starts_with("version -j") {
                    r#"{"tag":"v"}"#
                } else {
                    "ok"
                };
                tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                    .await
                    .ok();
            }
        });
        let events = tokio::net::UnixListener::bind(dir.join(".socket2.sock")).expect("bind evt");
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let Ok((mut stream, _)) = events.accept().await else {
                    break;
                };
                tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"openwindow>>abc123,2,foot,Terminal\nworkspacev2>>2,web\n",
                )
                .await
                .ok();
                held.push(stream);
            }
        });
        requests
    }

    struct EnvGuard {
        his: Option<std::ffi::OsString>,
        runtime: Option<std::ffi::OsString>,
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.his.take() {
                Some(v) => std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", v),
                None => std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE"),
            }
            match self.runtime.take() {
                Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
    }

    #[tokio::test]
    #[cfg(feature = "hyprland-ipc")]
    async fn compositor_end_to_end_over_fake_hyprctl_sockets() {
        let base =
            std::env::temp_dir().join(format!("agent-shell-hypr-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let requests = start_fake_hypr_sockets(&base, "t1");
        let _guard = EnvGuard {
            his: std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
            runtime: std::env::var_os("XDG_RUNTIME_DIR"),
        };
        std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", "t1");
        std::env::set_var("XDG_RUNTIME_DIR", &base);

        let conn = wayland_client::Connection::from_socket(spawn_bare_wayland_socket())
            .expect("client connection");
        let ds = WaylandDisplayServer::connect_with(conn).expect("registry init");
        let comp = HyprlandCompositor::connect_with(ds).expect("assemble compositor");

        // 协议绑定全缺时的 doctor / health / capabilities。
        let lines = comp.doctor_lines();
        assert!(
            lines[0].contains("HYPRLAND_INSTANCE_SIGNATURE=t1"),
            "{lines:?}"
        );
        assert!(lines[1].contains("0/11 globals bound (none)"), "{lines:?}");
        assert!(matches!(comp.health().await, ComponentHealth::Degraded(_)));
        let caps = comp.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(caps.monitor_layout);
        assert!(!caps.window_events);
        assert!(!caps.native_input);
        assert!(caps.native_capture);
        assert!(caps.virtual_desktops);

        // 窗口列表：clients -j 快照校准缓存。
        let windows = comp.list_windows().await.expect("clients");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id.native_id, "abc123");
        assert_eq!(windows[0].geometry.width, 800);
        assert!(windows[0].states.contains(&WindowState::FullScreen));
        assert_eq!(comp.window_cache().len(), 1);

        // activewindow -j：权威焦点窗口。
        let active = comp
            .get_active_window()
            .await
            .expect("activewindow")
            .expect("one active window");
        assert_eq!(active.id.native_id, "abc123");

        // 缓存命中不产生 IPC；未知 id 回落快照后报 WindowNotFound。
        let cached_id = WindowId {
            native_id: "abc123".into(),
            de_type: DesktopEnvironment::Hyprland,
        };
        assert_eq!(
            comp.get_window_info(&cached_id).await.unwrap().title,
            "Terminal"
        );
        let missing = WindowId {
            native_id: "ffff".into(),
            de_type: DesktopEnvironment::Hyprland,
        };
        assert!(matches!(
            comp.get_window_info(&missing).await,
            Err(AgentShellError::WindowNotFound(_))
        ));

        // 窗口操作矩阵。
        comp.focus_window(&cached_id).await.expect("focus");
        comp.move_window(&cached_id, 10, 20).await.expect("move");
        comp.resize_window(&cached_id, 300, 200)
            .await
            .expect("resize");
        comp.maximize_window(&cached_id).await.expect("maximize");
        comp.close_window(&cached_id).await.expect("close");
        comp.set_window_geometry(
            &cached_id,
            Rect {
                x: 5,
                y: 6,
                width: 300,
                height: 200,
            },
        )
        .await
        .expect("set geometry");
        assert!(matches!(
            comp.minimize_window(&cached_id).await,
            Err(AgentShellError::NotImplemented(_))
        ));
        assert!(matches!(
            comp.unminimize_window(&cached_id).await,
            Err(AgentShellError::NotImplemented(_))
        ));

        // 工作区与监视器。
        let spaces = comp.list_workspaces().await.expect("workspaces");
        assert_eq!(spaces.len(), 2);
        assert_eq!(spaces[0].name, "one");
        assert!(!spaces[0].is_active);
        assert!(spaces[1].is_active, "activeworkspace id=2 marks second");
        comp.activate_workspace(&WorkspaceId {
            native_id: "3".into(),
            de_type: DesktopEnvironment::Hyprland,
        })
        .await
        .expect("activate numeric");
        comp.activate_workspace(&WorkspaceId {
            native_id: "web".into(),
            de_type: DesktopEnvironment::Hyprland,
        })
        .await
        .expect("non-numeric falls back to 1");
        comp.move_window_to_workspace(
            &cached_id,
            &WorkspaceId {
                native_id: "4".into(),
                de_type: DesktopEnvironment::Hyprland,
            },
        )
        .await
        .expect("move to workspace");

        let monitors = comp.list_monitors().await.expect("monitors");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "eDP-1");
        assert_eq!(monitors[0].scale, 1.5);
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[0].workspace_id.as_ref().unwrap().native_id, "2");

        // 事件流：socket2 帧映射为统一事件。
        let stream = comp.subscribe().await.expect("subscribe");
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("no hang")
            .expect("event");
        assert!(matches!(
            first,
            agent_shell_core::event::DesktopEvent::WindowOpened { .. }
        ));
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("no hang")
            .expect("event");
        match second {
            agent_shell_core::event::DesktopEvent::WorkspaceChanged { info, .. } => {
                assert_eq!(info.id.native_id, "2");
            }
            other => panic!("unexpected {other:?}"),
        }

        // 异步 doctor：hyprctl 连通性 + 事件流 connected。
        let async_lines = comp.doctor_lines_async().await;
        assert!(
            async_lines[0].contains("hyprctl socket : OK"),
            "{async_lines:?}"
        );
        assert!(
            async_lines[0].contains("1 windows, 1 monitors, 2 workspaces"),
            "{async_lines:?}"
        );
        assert!(
            async_lines[1].contains("事件流") && async_lines[1].contains("connected"),
            "{async_lines:?}"
        );

        // 命令序列逐条核对（hyprctl 线格式契约）。
        let recorded = requests.lock().unwrap();
        for expected in [
            "dispatch focuswindow address:0xabc123",
            "dispatch setfloating address:0xabc123",
            "dispatch movewindowpixel exact 10 20,address:0xabc123",
            "dispatch resizewindowpixel exact 300 200,address:0xabc123",
            "dispatch fullscreen 1,address:0xabc123",
            "dispatch closewindow address:0xabc123",
            "dispatch movewindowpixel exact 5 6,address:0xabc123",
            "dispatch workspace 3",
            "dispatch workspace 1",
            "dispatch movetoworkspacesilent 4,address:0xabc123",
            "monitors -j",
            "workspaces -j",
            "activeworkspace -j",
            "activewindow -j",
        ] {
            assert!(
                recorded.iter().any(|c| c == expected),
                "missing command {expected:?} in {recorded:?}"
            );
        }
        assert!(
            recorded.iter().filter(|c| *c == "clients -j").count() >= 2,
            "{recorded:?}"
        );
        drop(recorded);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    #[cfg(feature = "hyprland-ipc")]
    async fn shared_bind_failure_keeps_hyprctl_list_and_focus_available() {
        let base =
            std::env::temp_dir().join(format!("agent-shell-hypr-bindfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let requests = start_fake_hypr_sockets(&base, "bindfail");
        let instance = base.join("hypr").join("bindfail");
        let hyprctl = Hyprctl::with_paths(
            instance.join(".socket.sock"),
            instance.join(".socket2.sock"),
            "bindfail".into(),
        );
        let conn = wayland_client::Connection::from_socket(spawn_wlr_bind_timeout_socket())
            .expect("client connection");
        let ds = WaylandDisplayServer::connect_with(conn).expect("registry init");

        let started = Instant::now();
        let comp = HyprlandCompositor::assemble_until(
            ds,
            hyprctl,
            Instant::now() + wayland_session::ASSEMBLY_BUDGET,
        )
        .expect("shared bind failure must not abort hyprctl assembly");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_millis(800)
                && elapsed < std::time::Duration::from_millis(3000),
            "shared bind attempt must stay bounded: {elapsed:?}"
        );
        let lines = comp.doctor_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("共享窗口通道") && l.contains("wlr roundtrip timed out")),
            "doctor must preserve the shared bind root cause: {lines:?}"
        );
        assert!(matches!(comp.health().await, ComponentHealth::Degraded(_)));
        let windows = comp.list_windows().await.expect("list via hyprctl");
        assert!(
            windows.iter().any(|w| w.id.native_id == "abc123"),
            "{windows:?}"
        );
        comp.focus_window(&hypr_id("abc123"))
            .await
            .expect("focus via hyprctl");
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("dispatch focuswindow address:0xabc123")),
            "focus must dispatch through hyprctl: {:?}",
            requests.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 可变 clients 列表的假 hyprctl：`closewindow` 把目标地址移出列表，
    /// 可切换成非数组响应模拟坏载荷。
    struct MutableHyprctl {
        socket_path: std::path::PathBuf,
        event_socket_path: std::path::PathBuf,
        clients: Arc<StdMutex<Vec<Value>>>,
        requests: Arc<StdMutex<Vec<String>>>,
        malformed_clients: Arc<std::sync::atomic::AtomicBool>,
    }

    impl MutableHyprctl {
        fn start(clients: Vec<Value>) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "agent-shell-hypr-presence-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&base);
            let dir = base.join("hypr").join("presence");
            std::fs::create_dir_all(&dir).expect("create instance dir");
            let socket_path = dir.join(".socket.sock");
            let event_socket_path = dir.join(".socket2.sock");
            let clients = Arc::new(StdMutex::new(clients));
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let malformed_clients = Arc::new(std::sync::atomic::AtomicBool::new(false));

            let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake hyprctl");
            let shared_clients = Arc::clone(&clients);
            let recorded = Arc::clone(&requests);
            let malformed = Arc::clone(&malformed_clients);
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut command = String::new();
                    if tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut command)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    recorded.lock().unwrap().push(command.clone());
                    let reply = if command.starts_with("clients -j") {
                        if malformed.load(std::sync::atomic::Ordering::SeqCst) {
                            "{}".to_string()
                        } else {
                            serde_json::to_string(&*shared_clients.lock().unwrap())
                                .expect("serialize clients")
                        }
                    } else if let Some(addr) =
                        command.strip_prefix("dispatch closewindow address:0x")
                    {
                        shared_clients.lock().unwrap().retain(|c| {
                            c.get("address")
                                .and_then(Value::as_str)
                                .map(|a| a.trim_start_matches("0x") != addr)
                                .unwrap_or(true)
                        });
                        "ok".to_string()
                    } else {
                        "ok".to_string()
                    };
                    tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                        .await
                        .ok();
                }
            });
            let events =
                tokio::net::UnixListener::bind(&event_socket_path).expect("bind fake event socket");
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = events.accept().await {
                    held.push(stream);
                }
            });
            Self {
                socket_path,
                event_socket_path,
                clients,
                requests,
                malformed_clients,
            }
        }

        fn compositor(&self) -> HyprlandCompositor {
            let conn = wayland_client::Connection::from_socket(spawn_bare_wayland_socket())
                .expect("client connection");
            let ds = WaylandDisplayServer::connect_with(conn).expect("registry init");
            let hyprctl = Hyprctl::with_paths(
                self.socket_path.clone(),
                self.event_socket_path.clone(),
                "presence".into(),
            );
            HyprlandCompositor::assemble_until(
                ds,
                hyprctl,
                Instant::now() + wayland_session::ASSEMBLY_BUDGET,
            )
            .expect("assemble compositor")
        }
    }

    fn hypr_client(address: &str) -> Value {
        json!({
            "address": address,
            "title": "Terminal",
            "class": "foot",
            "at": [10, 20],
            "size": [800, 600],
            "workspace": {"id": 1, "name": "one"},
            "monitor": 0,
            "fullscreen": 0,
            "mapped": true
        })
    }

    fn hypr_id(native: &str) -> WindowId {
        WindowId {
            native_id: native.to_string(),
            de_type: DesktopEnvironment::Hyprland,
        }
    }

    #[tokio::test]
    async fn close_landing_removes_target_from_presence_list_and_info() {
        let fake = MutableHyprctl::start(vec![hypr_client("0xabc123")]);
        let comp = fake.compositor();
        let target = hypr_id("abc123");

        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(true)
        );
        assert_eq!(comp.list_windows().await.expect("list").len(), 1);

        comp.close_window(&target).await.expect("close");
        assert!(
            fake.requests
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "dispatch closewindow address:0xabc123"),
            "close must dispatch closewindow for the target"
        );
        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(false),
            "closed window is absent from raw clients"
        );
        assert!(
            comp.list_windows().await.expect("list").is_empty(),
            "list must not contain the closed target"
        );
        assert!(
            matches!(
                comp.get_window_info(&target).await,
                Err(AgentShellError::WindowNotFound(_))
            ),
            "info must not contain the closed target"
        );
    }

    #[tokio::test]
    async fn presence_uses_raw_clients_and_rejects_projection_omission_and_bad_payload() {
        let fake = MutableHyprctl::start(vec![hypr_client("0xabc123")]);
        let comp = fake.compositor();
        let target = hypr_id("abc123");

        // 缓存为空（未列过窗口）时 presence 仍读原始 clients，不把冷缓存当缺席。
        assert_eq!(comp.window_cache().len(), 0);
        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(true),
            "cold cache must not turn a present window into absence"
        );

        // 缓存仍含目标但原始枚举已无它：presence 必须报缺席。
        assert_eq!(comp.list_windows().await.expect("list").len(), 1);
        fake.clients.lock().unwrap().clear();
        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(false),
            "stale cache must not keep a closed window present"
        );

        // 坏载荷不是「空列表」：必须报错而不是确认缺席。
        fake.clients.lock().unwrap().push(hypr_client("0xabc123"));
        fake.malformed_clients
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            comp.window_presence(&target).await.is_err(),
            "malformed clients response must not confirm absence"
        );

        // 原始枚举读取失败同样不得确认缺席。
        fake.malformed_clients
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = std::fs::remove_file(&fake.socket_path);
        assert!(
            comp.window_presence(&target).await.is_err(),
            "hyprctl read failure must not confirm absence"
        );
    }
}
