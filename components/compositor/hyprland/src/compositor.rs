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
use agent_shell_core::DesktopEnvironment;
use agent_shell_displayserver_wayland::WaylandDisplayServer;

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
    pub fn connect() -> Result<Self> {
        let ds = WaylandDisplayServer::connect()?;
        Self::connect_with(ds)
    }

    /// 基于既有显示服务器装配（子类叠加路径）。
    pub fn connect_with(ds: WaylandDisplayServer) -> Result<Self> {
        let base = WlrWaylandCompositor::connect_with(ds)?;
        let hyprctl = Hyprctl::new()?;
        // 私有协议探测失败不阻断装配——hyprctl 是完整后备通道。
        let bindings = match HyprlandBindings::probe(base.display_server()) {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::info!("hyprland_* private protocols unavailable: {e}");
                None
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
                pid: c.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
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
            (0, false) => {
                ComponentHealth::Degraded("no wayland protocols; full portal fallback".into())
            }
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
        assert_eq!(w.pid, 1234);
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
        assert_eq!(w.pid, 0);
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

    use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
    use agent_shell_displayserver_wayland::WaylandDisplayServer;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// socketpair 裸 Wayland 服务端（无 global；只驱动 wl_display sync 回调）。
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
            let conn = wayland_client::Connection::from_socket(client_stream).expect("connection");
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

    fn temp_dir_tag(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "agent-shell-hypr-comp-{tag}-{}",
            std::process::id()
        ))
    }

    async fn scripted_ctl(
        tag: &str,
        responses: Vec<&'static str>,
    ) -> (Hyprctl, PathBuf, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = temp_dir_tag(tag);
        let _ = std::fs::remove_dir_all(&dir);
        let ctl_dir = dir.join("hypr").join("t1");
        std::fs::create_dir_all(&ctl_dir).expect("temp dir");
        let sock = ctl_dir.join(".socket.sock");
        let listener = tokio::net::UnixListener::bind(&sock).expect("bind ctl socket");
        let join = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.expect("read request");
                requests.push(String::from_utf8(buf).expect("utf8 request"));
                stream.write_all(response.as_bytes()).await.ok();
                let _ = stream.shutdown().await;
            }
            requests
        });
        let ctl = Hyprctl::with_paths(
            sock.clone(),
            sock.with_file_name(".socket2.sock"),
            "t1".into(),
        );
        (ctl, dir, join)
    }

    fn compositor(ctl: Hyprctl) -> (HyprlandCompositor, WaylandTestServer) {
        let (server, conn) = WaylandTestServer::start();
        let ds = WaylandDisplayServer::connect_with(conn).expect("wayland core connect");
        let base = WlrWaylandCompositor::connect_with(ds).expect("wlr base connect");
        (
            HyprlandCompositor {
                base,
                bindings: None,
                hyprctl: ctl,
                window_cache: WindowCache::default(),
                focused_address: Arc::new(AsyncMutex::new(String::new())),
                event: RwLock::new(None),
            },
            server,
        )
    }

    #[test]
    fn parse_clients_handles_non_array_and_extra_client_fields() {
        let non_array = json!({"address": "0x1"});
        assert!(parse_clients(&non_array).is_empty());

        let pinned = json!([{
            "address": "0xdead", "title": "p", "class": "foot", "initialClass": "foot",
            "pid": 5, "at": [1, 2], "size": [3, 4],
            "workspace": {"id": 5}, "monitor": 2,
            "fullscreen": 3, "mapped": true, "pinned": true
        }]);
        let w = &parse_clients(&pinned)[0];
        assert_eq!(w.id.native_id, "dead");
        assert_eq!(w.desktop_file.as_deref(), Some("foot"));
        assert!(w.keep_above);
        assert!(w.states.contains(&WindowState::FullScreen));
        assert!(w.monitor_id.is_some());
        assert_eq!(w.monitor_id.as_ref().unwrap().native_id, "2");
        assert_eq!(w.workspace_id.as_ref().unwrap().native_id, "5");
    }

    #[test]
    fn parse_clients_skips_windows_without_address_fields() {
        let empty = json!([]);
        assert!(parse_clients(&empty).is_empty());
        let missing_everything = json!([{"title": "x"}]);
        let w = &parse_clients(&missing_everything)[0];
        assert_eq!(w.id.native_id, "");
        assert_eq!(w.title, "x");
        assert!(w.states.is_empty());
        assert!(w.workspace_id.is_none());
    }

    #[test]
    fn doctor_lines_report_session_and_protocol_totals() {
        let ctl = Hyprctl::with_paths(
            std::env::temp_dir().join("agent-shell-hypr-doctor.sock"),
            std::env::temp_dir().join("agent-shell-hypr-doctor2.sock"),
            "sig42".into(),
        );
        let (comp, _server) = compositor(ctl);
        let lines = comp.doctor_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("HYPRLAND_INSTANCE_SIGNATURE=sig42"));
        assert!(lines[1].starts_with("⚠ Wayland 协议") && lines[1].contains("0/11 globals bound"));
        assert!(lines[1].contains("(none)"));
    }

    #[tokio::test]
    async fn doctor_lines_async_reports_hyprctl_counts_and_event_state() {
        let (ctl, dir, server) = scripted_ctl(
            "doctor",
            vec![
                r#"{"id":1}"#,
                r#"[{"address":"0x1"},{"address":"0x2"}]"#,
                r#"[{"id":1}]"#,
                r#"[{"id":1},{"id":2}]"#,
            ],
        )
        .await;
        let (comp, _wl) = compositor(ctl);
        let lines = comp.doctor_lines_async().await;
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("✓ hyprctl socket : OK"), "{}", lines[0]);
        assert!(lines[0].contains("2 windows"), "{}", lines[0]);
        assert!(lines[0].contains("1 monitors"), "{}", lines[0]);
        assert!(lines[0].contains("2 workspaces"), "{}", lines[0]);
        assert!(lines[1].contains("⚠ 事件流"));
        assert_eq!(
            server.await.expect("server"),
            vec![
                "activewindow -j",
                "clients -j",
                "monitors -j",
                "workspaces -j"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn doctor_lines_async_reports_unreachable_hyprctl() {
        let (ctl, _dir, _server) = scripted_ctl("doctor-dead", vec![]).await;
        // 关闭监听后直接断开：脚本化服务端没有应答，ping 报 BackendUnavailable。
        let (comp, _wl) = compositor(ctl);
        let lines = comp.doctor_lines_async().await;
        assert!(lines[0].starts_with("⚠ hyprctl socket"), "{}", lines[0]);
    }

    #[tokio::test]
    async fn list_windows_refreshes_cache_from_clients_snapshot() {
        let clients = r#"[{"address":"0x1","title":"a","class":"a","mapped":true},
                          {"address":"0x2","title":"b","class":"b","mapped":true}]"#;
        let (ctl, dir, server) = scripted_ctl("list", vec![clients]).await;
        let (comp, _wl) = compositor(ctl);
        let windows = comp.list_windows().await.expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title, "a");
        assert_eq!(
            comp.window_cache().len(),
            2,
            "snapshot calibrates the cache"
        );
        assert_eq!(server.await.expect("server"), vec!["clients -j"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_windows_falls_back_to_cache_when_ipc_dies() {
        let dir = temp_dir_tag("cache-fallback");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ctl = Hyprctl::with_paths(
            dir.join("hypr").join("t1").join(".socket.sock"),
            dir.join("hypr").join("t1").join(".socket2.sock"),
            "t1".into(),
        );
        let (mut comp, _wl) = compositor(ctl);
        comp.window_cache()
            .upsert_minimal("cached", 1, "c", "Cached", 1);
        let windows = comp.list_windows().await.expect("cached fallback");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].title, "Cached");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_windows_errors_when_cache_is_empty_and_ipc_dies() {
        let dir = temp_dir_tag("cache-empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ctl = Hyprctl::with_paths(
            dir.join("hypr").join("t1").join(".socket.sock"),
            dir.join("hypr").join("t1").join(".socket2.sock"),
            "t1".into(),
        );
        let (comp, _wl) = compositor(ctl);
        assert!(comp.list_windows().await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn get_active_window_parses_object_or_null() {
        let (ctl, dir, server) = scripted_ctl(
            "active",
            vec![
                r#"{"address":"0x7","title":"a","class":"a","at":[0,0],"size":[10,10]}"#,
                "null",
            ],
        )
        .await;
        let (comp, _wl) = compositor(ctl);
        let active = comp
            .get_active_window()
            .await
            .expect("active")
            .expect("window");
        assert_eq!(active.id.native_id, "7");
        assert!(comp.get_active_window().await.expect("null").is_none());
        assert_eq!(
            server.await.expect("server"),
            vec!["activewindow -j", "activewindow -j"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn window_operations_dispatch_hyprctl_commands() {
        let (ctl, dir, server) = scripted_ctl("ops", vec!["ok"; 10]).await;
        let (comp, _wl) = compositor(ctl);
        let id = WindowId {
            native_id: "ab".into(),
            de_type: DesktopEnvironment::Hyprland,
        };
        comp.focus_window(&id).await.expect("focus");
        comp.move_window(&id, 1, 2).await.expect("move");
        comp.resize_window(&id, 100, 80).await.expect("resize");
        comp.maximize_window(&id).await.expect("maximize");
        comp.close_window(&id).await.expect("close");
        comp.set_window_geometry(
            &id,
            Rect {
                x: 3,
                y: 4,
                width: 640,
                height: 480,
            },
        )
        .await
        .expect("geometry");

        assert_eq!(
            server.await.expect("server"),
            vec![
                "dispatch focuswindow address:0xab",
                "dispatch setfloating address:0xab",
                "dispatch movewindowpixel exact 1 2,address:0xab",
                "dispatch setfloating address:0xab",
                "dispatch resizewindowpixel exact 100 80,address:0xab",
                "dispatch fullscreen 1,address:0xab",
                "dispatch closewindow address:0xab",
                "dispatch setfloating address:0xab",
                "dispatch movewindowpixel exact 3 4,address:0xab",
                "dispatch resizewindowpixel exact 640 480,address:0xab",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn minimize_and_unminimize_are_explicitly_not_implemented() {
        let ctl = Hyprctl::with_paths(
            std::env::temp_dir().join("agent-shell-hypr-min.sock"),
            std::env::temp_dir().join("agent-shell-hypr-min2.sock"),
            "t1".into(),
        );
        let (comp, _wl) = compositor(ctl);
        let id = WindowId {
            native_id: "ab".into(),
            de_type: DesktopEnvironment::Hyprland,
        };
        let err = comp
            .minimize_window(&id)
            .await
            .expect_err("minimize unsupported");
        assert!(
            matches!(&err, AgentShellError::NotImplemented(m) if m.contains("no minimize")),
            "{err:?}"
        );
        let err = comp
            .unminimize_window(&id)
            .await
            .expect_err("unminimize unsupported");
        assert!(
            matches!(&err, AgentShellError::NotImplemented(m) if m.contains("T3b")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn get_window_info_uses_cache_then_snapshot_then_errors() {
        let (ctl, dir, server) = scripted_ctl(
            "info",
            vec![
                r#"[{"address":"0x777","title":"snap","class":"snap"}]"#,
                r#"[{"address":"0x1","title":"other","class":"other"}]"#,
            ],
        )
        .await;
        let (mut comp, _wl) = compositor(ctl);
        comp.window_cache()
            .upsert_minimal("cached", 1, "c", "Cached", 1);

        let cached = comp
            .get_window_info(&WindowId {
                native_id: "cached".into(),
                de_type: DesktopEnvironment::Hyprland,
            })
            .await
            .expect("cache hit (no IPC)");
        assert_eq!(cached.title, "Cached");

        let snapped = comp
            .get_window_info(&WindowId {
                native_id: "777".into(),
                de_type: DesktopEnvironment::Hyprland,
            })
            .await
            .expect("snapshot hit");
        assert_eq!(snapped.title, "snap");

        let err = comp
            .get_window_info(&WindowId {
                native_id: "999".into(),
                de_type: DesktopEnvironment::Hyprland,
            })
            .await
            .expect_err("absent window");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)));
        assert_eq!(
            server.await.expect("server"),
            vec!["clients -j", "clients -j"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_workspaces_matches_active_id_and_monitor() {
        let (ctl, dir, server) = scripted_ctl(
            "workspaces",
            vec![
                r#"[{"id":1,"name":"one","monitorID":3},{"id":2,"name":"two"}]"#,
                r#"{"id":1}"#,
            ],
        )
        .await;
        let (comp, _wl) = compositor(ctl);
        let spaces = comp.list_workspaces().await.expect("workspaces");
        assert_eq!(spaces.len(), 2);
        assert_eq!(spaces[0].id.native_id, "1");
        assert_eq!(spaces[0].name, "one");
        assert!(spaces[0].is_active);
        assert_eq!(spaces[0].monitor_ids[0].native_id, "3");
        assert_eq!(spaces[1].name, "two");
        assert!(!spaces[1].is_active);
        assert!(spaces[1].monitor_ids.is_empty());
        assert_eq!(
            server.await.expect("server"),
            vec!["workspaces -j", "activeworkspace -j"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn activate_workspace_parses_numeric_id_with_one_fallback() {
        let (ctl, dir, server) = scripted_ctl("activate", vec!["ok"; 2]).await;
        let (comp, _wl) = compositor(ctl);
        comp.activate_workspace(&WorkspaceId {
            native_id: "3".into(),
            de_type: DesktopEnvironment::Hyprland,
        })
        .await
        .expect("numeric");
        comp.activate_workspace(&WorkspaceId {
            native_id: "name".into(),
            de_type: DesktopEnvironment::Hyprland,
        })
        .await
        .expect("fallback");
        assert_eq!(
            server.await.expect("server"),
            vec!["dispatch workspace 3", "dispatch workspace 1"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn move_window_to_workspace_dispatches_both_ids() {
        let (ctl, dir, server) = scripted_ctl("movews", vec!["ok"]).await;
        let (comp, _wl) = compositor(ctl);
        comp.move_window_to_workspace(
            &WindowId {
                native_id: "ab".into(),
                de_type: DesktopEnvironment::Hyprland,
            },
            &WorkspaceId {
                native_id: "2".into(),
                de_type: DesktopEnvironment::Hyprland,
            },
        )
        .await
        .expect("move");
        assert_eq!(
            server.await.expect("server"),
            vec!["dispatch movetoworkspacesilent 2,address:0xab"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_monitors_maps_geometry_scale_focused_and_workspace() {
        let (ctl, dir, server) = scripted_ctl(
            "monitors",
            vec![
                r#"[{"id":1,"name":"DP-1","x":10,"y":20,"width":1920,"height":1080,
                        "scale":1.5,"focused":true,"activeWorkspace":{"id":2}}]"#,
            ],
        )
        .await;
        let (comp, _wl) = compositor(ctl);
        let monitors = comp.list_monitors().await.expect("monitors");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(
            monitors[0].geometry,
            Rect {
                x: 10,
                y: 20,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(monitors[0].physical_geometry.x, 10);
        assert_eq!(monitors[0].scale, 1.5);
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[0].workspace_id.as_ref().unwrap().native_id, "2");
        assert_eq!(server.await.expect("server"), vec!["monitors -j"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subscribe_replaces_previous_task_and_reports_connected() {
        let (ctl, _dir, _server) = scripted_ctl("subscribe", vec![]).await;
        let (comp, _wl) = compositor(ctl);
        let first = comp.subscribe().await.expect("subscribe");
        let second = comp.subscribe().await.expect("resubscribe");
        assert!(comp.doctor_lines_async().await[1].contains("✓ 事件流"));
        // 旧任务句柄已 stop，新订阅任务接管。
        assert!(comp.doctor_lines_async().await[1].contains("✓ 事件流"));
        drop(first);
        drop(second);
    }

    #[tokio::test]
    async fn event_stream_reads_queued_events_then_ends() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let id = WindowId {
            native_id: "12".into(),
            de_type: DesktopEnvironment::Hyprland,
        };
        let event = agent_shell_core::event::DesktopEvent::WindowClosed {
            id: id.clone(),
            source: agent_shell_core::event::EventSource::Hyprland,
            occurred_at: std::time::Instant::now(),
        };
        tx.try_send(event.clone()).expect("queue");
        drop(tx);
        let stream = HyprlandEventStream {
            rx: AsyncMutex::new(rx),
        };
        let received = stream.next_event().await;
        match received {
            Some(agent_shell_core::event::DesktopEvent::WindowClosed { id: got, .. }) => {
                assert_eq!(got, id, "queued event is returned in order")
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            stream.next_event().await.is_none(),
            "closed channel ends the stream"
        );
    }

    #[tokio::test]
    async fn identity_capabilities_and_health_without_private_bindings() {
        let ctl = Hyprctl::with_paths(
            std::env::temp_dir().join("agent-shell-hypr-identity.sock"),
            std::env::temp_dir().join("agent-shell-hypr-identity2.sock"),
            "t1".into(),
        );
        let (comp, _wl) = compositor(ctl);
        assert_eq!(comp.name(), "hyprland-compositor");
        assert_eq!(comp.component_type(), ComponentType::Compositor);
        assert!(comp.is_available());
        assert!(comp.base().bound_count() == 0);
        assert!(comp.bindings().is_none());
        let caps = comp.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(caps.monitor_layout);
        assert!(!caps.window_events);
        assert!(!caps.workspace_events);
        assert!(!caps.native_input);
        assert!(caps.native_capture);
        let debug = format!("{comp:?}");
        assert!(debug.contains("HyprlandCompositor"), "{debug}");
        match comp.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("no wayland protocols"), "{reason}")
            }
            other => panic!("unexpected health: {other:?}"),
        }
    }
}
