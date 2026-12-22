//! SwayCompositor（设计 §3.3 继承层次、§11.1 兜底）。
//!
//! 继承层次：CompositorComponent → WaylandCompositor → WlrWaylandCompositor →
//! SwayCompositor——wlr 标准协议全部复用基类 [`WlrWaylandCompositor`]，本 crate 只
//! 叠加 Sway IPC：窗口列表/几何（GET_TREE）、dispatch（RUN_COMMAND）、工作区
//! （GET_WORKSPACES）、监视器（GET_OUTPUTS）、事件流（SUBSCRIBE 长连接，
//! [`crate::event`]）。非 Sway 会话 IPC 连接失败返回 BackendUnavailable。

mod event;
mod ipc;

pub use event::{parse_window_info, SharedWindowCache, SwayEventStream};
pub use ipc::{IpcCommand, SwayIpc};

use std::sync::Arc;

use agent_shell_compositor_wayland_core::WaylandCompositor;
use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    DesktopEnvironment, MonitorId, MonitorInfo, Rect, WindowId, WindowInfo, WorkspaceId,
    WorkspaceInfo,
};
use serde_json::Value;

/// Sway 合成器组件（§3.2 内部协议通道表：基础 wlr 标准协议 + 补充 Sway IPC）。
///
/// 「继承」表达同 fallback.md §11.1 子类模式：内嵌基类字段持有 wlr 完整实现，
/// IPC 仅作补充通道。构造要求 Wayland 与 IPC 双通道均可达——任一失败即
/// `BackendUnavailable`（sway 会话两条通道必然共存；半可用状态属于降级
/// 运行期故障，由 health 表达而非构造容忍）。
pub struct SwayCompositor {
    /// 基类：wlr 标准协议完整实现（foreign-toplevel / screencopy /
    /// virtual-pointer / ext-workspace 等）。
    base: WlrWaylandCompositor,
    /// 补充通道：i3 兼容 IPC（求值型命令即开即关）。
    ipc: SwayIpc,
    /// IPC 版本探测缓存（doctor 报告）。
    version: String,
    /// 构造时 IPC roundtrip 时延（doctor 报告）。
    ipc_rtt_ms: f64,
    /// 构造时窗口数快照（doctor 报告）。
    window_count: usize,
    /// 构造时工作区数快照（doctor 报告）。
    workspace_count: usize,
    /// 事件订阅句柄（懒启动；持有即维持长连接与缓存刷新任务存活）。
    event_stream: tokio::sync::Mutex<Option<Arc<SwayEventStream>>>,
}

impl std::fmt::Debug for SwayCompositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwayCompositor")
            .field("base", &self.base)
            .field("ipc", &self.ipc)
            .field("version", &self.version)
            .finish()
    }
}

impl SwayCompositor {
    /// 装配入口（§4.3 `SwayBackend::assemble` 对位签名）。
    ///
    /// 连接 `$WAYLAND_DISPLAY`（经基类绑定全部 wlr globals）+ `$SWAYSOCK`
    /// （GET_VERSION 探测）。任一通道不可用 → `BackendUnavailable`。
    pub async fn connect() -> Result<Self> {
        let base = WlrWaylandCompositor::connect()?;
        Self::with_base(base).await
    }
    /// 基于既有基类实例装配（测试注入 / 多会话场景）。
    pub async fn with_base(base: WlrWaylandCompositor) -> Result<Self> {
        let ipc = SwayIpc::from_env()?;
        Self::with_base_and_ipc(base, ipc).await
    }

    async fn with_base_and_ipc(base: WlrWaylandCompositor, ipc: SwayIpc) -> Result<Self> {
        // 版本探测与 roundtrip 时延一次往返取得（同一条 GET_VERSION）。
        let start = std::time::Instant::now();
        let version_reply = ipc.roundtrip(IpcCommand::GetVersion, "").await?;
        let ipc_rtt_ms = start.elapsed().as_secs_f64() * 1000.0;
        let version = version_reply
            .get("full_version")
            .or_else(|| version_reply.get("major"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        // 窗口/工作区计数快照（doctor 报告；失败时记 0，不阻断构造）。
        let window_count = match ipc.roundtrip(IpcCommand::GetTree, "").await {
            Ok(tree) => {
                let mut wins = Vec::new();
                collect_windows(&tree, 0, &mut wins);
                wins.len()
            }
            Err(e) => {
                tracing::warn!("sway doctor: GET_TREE snapshot failed: {e}");
                0
            }
        };
        let workspace_count = match ipc.roundtrip(IpcCommand::GetWorkspaces, "").await {
            Ok(arr) => arr.as_array().map(|a| a.len()).unwrap_or(0),
            Err(e) => {
                tracing::warn!("sway doctor: GET_WORKSPACES snapshot failed: {e}");
                0
            }
        };
        Ok(Self {
            base,
            ipc,
            version,
            ipc_rtt_ms,
            window_count,
            workspace_count,
            event_stream: tokio::sync::Mutex::new(None),
        })
    }

    /// 基类引用（wlr 协议操作通道）。
    pub fn base(&self) -> &WlrWaylandCompositor {
        &self.base
    }

    /// IPC 客户端引用。
    pub fn ipc(&self) -> &SwayIpc {
        &self.ipc
    }

    /// 探测到的 sway 版本（doctor 报告）。
    pub fn version(&self) -> &str {
        &self.version
    }

    // ───────────────────── IPC 查询 ─────────────────────

    /// 工作区列表（GET_WORKSPACES → WorkspaceInfo）。
    pub async fn query_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let arr = self
            .ipc
            .roundtrip(IpcCommand::GetWorkspaces, "")
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .iter()
            .filter_map(|ws| {
                Some(WorkspaceInfo {
                    id: WorkspaceId {
                        native_id: ws.get("name")?.as_str()?.to_string(),
                        de_type: DesktopEnvironment::Sway,
                    },
                    name: ws
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                    number: ws.get("num").and_then(Value::as_u64).unwrap_or(0) as u32,
                    is_active: ws.get("focused").and_then(Value::as_bool).unwrap_or(false),
                    monitor_ids: ws
                        .get("output")
                        .and_then(Value::as_str)
                        .map(|o| {
                            vec![MonitorId {
                                native_id: o.to_string(),
                                de_type: DesktopEnvironment::Sway,
                            }]
                        })
                        .unwrap_or_default(),
                    window_ids: Vec::new(),
                })
            })
            .collect())
    }

    /// 监视器列表（GET_OUTPUTS → MonitorInfo）。
    pub async fn query_monitors(&self) -> Result<Vec<MonitorInfo>> {
        let arr = self
            .ipc
            .roundtrip(IpcCommand::GetOutputs, "")
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(arr.iter().filter_map(parse_monitor).collect())
    }

    /// 窗口树全量拉取并展平为窗口列表（GET_TREE）。
    ///
    /// 树遍历只收集真实应用容器（`app_id` / X11 `window` 属性存在者）；
    /// stacking order 以遍历序近似（sway 树本身即焦点优先序）。
    pub async fn query_windows(&self) -> Result<Vec<WindowInfo>> {
        let tree = self.ipc.roundtrip(IpcCommand::GetTree, "").await?;
        let mut windows = Vec::new();
        collect_windows(&tree, 0, &mut windows);
        Ok(windows)
    }

    // ───────────────────── IPC dispatch ─────────────────────

    /// 按 `[con_id=N] <cmd>` 形态 dispatch（聚焦/移动等统一入口）。
    async fn dispatch(&self, selector: &str, cmd: &str) -> Result<()> {
        self.ipc
            .run_command(&format!("[con_id=\"{selector}\"] {cmd}"))
            .await
    }

    /// 确保事件泵在跑（subscribe 懒启动语义），返回缓存快照读取端。
    async fn ensure_event_stream(&self) -> Result<SharedWindowCache> {
        let mut guard = self.event_stream.lock().await;
        if guard.is_none() {
            let (stream, cache) = SwayEventStream::spawn(&self.ipc).await?;
            *guard = Some(Arc::new(stream));
            return Ok(cache);
        }
        Ok(guard.as_ref().expect("checked above").cache())
    }

    /// doctor 输出行（格式对照 Hyprland/WlrWayland 验证输出风格）。
    pub fn doctor_lines(&self) -> Vec<String> {
        let bound = self.base.bound_count();
        let detail = self
            .base
            .bind_failures()
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let failures = if detail.is_empty() {
            "all ok".to_string()
        } else {
            format!("failed: {detail}")
        };
        vec![
            format!(
                "{} Wayland 协议 : {}/7 globals bound ({failures})",
                if bound > 0 { "✓" } else { "⚠" },
                bound
            ),
            format!(
                "{} Sway IPC     : {} (SWAYSOCK, roundtrip {:.2}ms)",
                if self.version != "unknown" {
                    "✓"
                } else {
                    "⚠"
                },
                self.version,
                self.ipc_rtt_ms
            ),
            format!(
                "✓ 桌面状态     : {} 窗口 / {} 工作区",
                self.window_count, self.workspace_count
            ),
        ]
    }
}

/// 还原经 IPC 通道：sway 的 `scratchpad show` 是 toggle，对已 show 的窗口会
/// 再次隐藏，故先查 GET_TREE 判定目标是否仍藏在 scratchpad，已还原则返回
/// 空操作（幂等，与其余合成器的状态设置语义对齐）。
///
/// RUN_COMMAND 的回执即 sway 主循环同步执行完毕的确认（单线程事件循环，
/// 无排队滞后），无需额外回读校验。
async fn unminimize_via_ipc(ipc: &SwayIpc, native_id: &str) -> Result<()> {
    let tree = ipc.roundtrip(IpcCommand::GetTree, "").await?;
    if !scratchpad_hidden(&tree, native_id) {
        return Ok(());
    }
    ipc.run_command(&format!("[con_id=\"{native_id}\"] scratchpad show"))
        .await
}

/// 目标窗口是否仍藏在 scratchpad 中——sway 侧 `container_is_scratchpad_hidden`
/// 的树侧等价判定：隐藏的 scratchpad 容器挂在特殊工作区 `__i3_scratch`
/// （`__i3` 输出）下，`scratchpad show` 之后回到真实工作区。
fn scratchpad_hidden(tree: &Value, native_id: &str) -> bool {
    /// sway 用于收纳隐藏 scratchpad 容器的特殊工作区名（ipc-json 输出）。
    const SCRATCH_WORKSPACE: &str = "__i3_scratch";
    const MAX_DEPTH: usize = 64;

    fn walk(node: &Value, id: u64, in_scratch: bool, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        let in_scratch =
            in_scratch || node.get("name").and_then(Value::as_str) == Some(SCRATCH_WORKSPACE);
        let is_target = node.get("id").and_then(Value::as_u64) == Some(id);
        if in_scratch
            && is_target
            && node
                .get("scratchpad_state")
                .and_then(Value::as_str)
                .is_some_and(|s| s != "none")
        {
            return true;
        }
        ["nodes", "floating_nodes"].iter().any(|key| {
            node.get(key)
                .and_then(Value::as_array)
                .is_some_and(|children| children.iter().any(|c| walk(c, id, in_scratch, depth + 1)))
        })
    }

    // con_id 恒为数字；非数字 id 不可能命中任何容器。
    let Ok(id) = native_id.parse::<u64>() else {
        return false;
    };
    walk(tree, id, false, 0)
}

/// 原始 GET_TREE 中是否仍有该 con_id 的节点（含 `__i3_scratch` 下的隐藏窗口）。
///
/// 只按 con_id 查原始树，不经过 [`parse_window_info`] 的详情投影：投影失败或
/// 未订阅导致缓存漏项时，仍在树里的窗口不能被当成缺席。
fn tree_contains_con(tree: &Value, native_id: &str) -> bool {
    const MAX_DEPTH: usize = 64;

    fn walk(node: &Value, target: &str, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        if node
            .get("id")
            .and_then(Value::as_u64)
            .is_some_and(|id| id.to_string() == target)
        {
            return true;
        }
        ["nodes", "floating_nodes"].iter().any(|key| {
            node.get(key)
                .and_then(Value::as_array)
                .is_some_and(|children| children.iter().any(|c| walk(c, target, depth + 1)))
        })
    }

    walk(tree, native_id, 0)
}

/// GET_TREE 节点递归展平（深度上界防御异常环状树——sway 正常树深有限）。
fn collect_windows(node: &Value, depth: usize, out: &mut Vec<WindowInfo>) {
    const MAX_DEPTH: usize = 64;
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(w) = parse_window_info(node) {
        out.push(w);
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                collect_windows(child, depth + 1, out);
            }
        }
    }
}

/// output JSON → MonitorInfo（`current_workspace` 关联当前工作区）。
fn parse_monitor(o: &Value) -> Option<MonitorInfo> {
    let name = o.get("name")?.as_str()?.to_string();
    Some(MonitorInfo {
        id: MonitorId {
            native_id: name.clone(),
            de_type: DesktopEnvironment::Sway,
        },
        name,
        geometry: monitor_rect(o.get("rect")),
        physical_geometry: Rect {
            x: 0,
            y: 0,
            width: o
                .pointer("/current_mode/width")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            height: o
                .pointer("/current_mode/height")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
        },
        scale: o.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
        is_primary: o.get("primary").and_then(Value::as_bool).unwrap_or(false),
        workspace_id: o
            .get("current_workspace")
            .and_then(Value::as_str)
            .map(|n| WorkspaceId {
                native_id: n.to_string(),
                de_type: DesktopEnvironment::Sway,
            }),
    })
}

fn monitor_rect(v: Option<&Value>) -> Rect {
    let Some(v) = v else {
        return Rect::default();
    };
    Rect {
        x: v.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
        y: v.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
        width: v.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
        height: v.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
    }
}

impl WaylandCompositor for SwayCompositor {
    fn display_server(&self) -> &agent_shell_displayserver_wayland::WaylandDisplayServer {
        self.base.display_server()
    }
}

#[async_trait::async_trait]
impl DesktopComponent for SwayCompositor {
    fn name(&self) -> &'static str {
        "sway-compositor"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用；部分协议缺失由 health 表达
    }

    async fn health(&self) -> ComponentHealth {
        // IPC 可达性是 sway 特有通道的真实健康信号；wlr 绑定缺失走降级链
        // （portal / AT-SPI / Sway IPC 兜底，§5.4）。
        let failures = self.base.bind_failures();
        if self.base.bound_count() == 0 {
            ComponentHealth::Degraded("no wlr protocols; Sway IPC + portal/AT-SPI fallback".into())
        } else if failures.is_empty() {
            ComponentHealth::Healthy
        } else {
            ComponentHealth::Degraded("wlr protocols partial; IPC fallback".into())
        }
    }
}

/// 通道选择（§3.2 调用优先级）：窗口管理主路径复用基类 wlr 实现；
/// Sway IPC 承担精确几何、工作区切换与树查询。17 方法中基类尚未落地的
/// 部分（T3b foreign-toplevel 聚合前）由 IPC 全量兜底——这正是补充通道
/// 存在的意义，不返回 NotImplemented。
#[async_trait::async_trait]
impl CompositorComponent for SwayCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            window_management: true,
            workspace_management: true,
            monitor_layout: true,
            window_events: true,
            workspace_events: true,
            native_input: self.base.bindings().virtual_pointer.is_some(),
            native_capture: self.base.bindings().screencopy.is_some(),
            virtual_desktops: true,
            effects_control: false,
        }
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        // 缓存命中优先（事件驱动）；空缓存（未订阅）时直接 GET_TREE。
        if let Some(stream) = self
            .event_stream
            .try_lock()
            .ok()
            .as_ref()
            .and_then(|g| g.as_ref())
        {
            let cached = stream.cache().read().clone();
            if !cached.is_empty() {
                return Ok(cached);
            }
        }
        self.query_windows().await
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        Ok(self.query_windows().await?.into_iter().find(|w| {
            w.states
                .contains(&agent_shell_core::types::WindowState::Normal)
        }))
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        self.dispatch(&id.native_id, "focus").await
    }

    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        // floating 容器才接受绝对坐标；tiling 容器由 sway 自行布局拒绝
        // move position——调用方以 set_window_geometry（含 floating enable）
        // 表达精确几何意图。
        self.dispatch(&id.native_id, &format!("move position {x} {y}"))
            .await
    }

    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        self.dispatch(&id.native_id, &format!("resize set {w} {h}"))
            .await
    }

    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        self.dispatch(&id.native_id, "move to scratchpad").await
    }

    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        unminimize_via_ipc(&self.ipc, &id.native_id).await
    }

    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        self.dispatch(&id.native_id, "fullscreen enable").await
    }

    async fn close_window(&self, id: &WindowId) -> Result<()> {
        self.dispatch(&id.native_id, "kill").await
    }

    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        // 精确几何是 IPC 通道的存在理由（wlr foreign-toplevel 无 set_geometry）：
        // floating enable 后一次设定位置与尺寸。
        self.ipc
            .run_command(&format!(
                "[con_id=\"{}\"] floating enable, resize set {} {}, move position {} {}",
                id.native_id, geo.width, geo.height, geo.x, geo.y
            ))
            .await
    }

    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        self.query_windows()
            .await?
            .into_iter()
            .find(|w| w.id == *id)
            .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))
    }

    /// 原始 GET_TREE 是否仍含该 con_id（隐藏 scratchpad 容器也在树内）。
    ///
    /// 每次直接读树而不是读事件缓存：缓存漏项或投影失败都不能当作缺席，
    /// 关闭确认必须看到窗口真的从树里消失。
    async fn window_presence(&self, id: &WindowId) -> Result<Option<bool>> {
        let tree = self.ipc.roundtrip(IpcCommand::GetTree, "").await?;
        if !tree.is_object() {
            return Err(AgentShellError::BackendUnavailable(
                "sway GET_TREE: expected JSON object".into(),
            ));
        }
        Ok(Some(tree_contains_con(&tree, &id.native_id)))
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.query_workspaces().await
    }

    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        // 工作区名可能含特殊字符，按 i3 字符串字面量转义引号。
        let name = id.native_id.replace('\\', "\\\\").replace('"', "\\\"");
        self.ipc.run_command(&format!("workspace \"{name}\"")).await
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        let name = ws.native_id.replace('\\', "\\\\").replace('"', "\\\"");
        self.ipc
            .run_command(&format!(
                "[con_id=\"{}\"] move container to workspace \"{}\"",
                wid.native_id, name
            ))
            .await
    }

    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        self.query_monitors().await
    }

    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        let cache = self.ensure_event_stream().await?;
        // 订阅建立后立即做一次全量快照填充缓存（事件只推增量）。
        match self.query_windows().await {
            Ok(windows) => {
                *cache.write() = windows;
            }
            Err(e) => tracing::warn!("sway subscribe: initial snapshot failed: {e}"),
        }
        let stream = self
            .event_stream
            .lock()
            .await
            .as_ref()
            .map(|s| Arc::clone(s) as Arc<dyn EventStream>)
            .ok_or_else(|| AgentShellError::BackendUnavailable("sway event stream gone".into()))?;
        // Box<dyn EventStream> 需要所有权；SwayEventStream 本体在 Arc 后面，
        // 直接把共享实现包一层返回（Arc 内类型已实现 EventStream）。
        Ok(Box::new(ArcEventStream(stream)))
    }
}

/// `Arc<dyn EventStream>` → `Box<dyn EventStream>` 适配（共享底层连接）。
struct ArcEventStream(Arc<dyn EventStream>);

#[async_trait::async_trait]
impl EventStream for ArcEventStream {
    async fn next_event(&self) -> Option<agent_shell_core::event::DesktopEvent> {
        self.0.next_event().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_displayserver_wayland::WaylandDisplayServer;

    const TREE: &str = r#"{
        "id": 1, "layout": "splith", "type": "root", "name": "root",
        "nodes": [{
            "id": 2, "layout": "output", "type": "output", "name": "HEADLESS-1",
            "nodes": [{
                "id": 3, "layout": "splith", "type": "con",
                "nodes": [
                    {"id": 10, "app_id": "foot", "pid": 100, "name": "term",
                     "rect": {"x": 0, "y": 0, "width": 960, "height": 1080},
                     "geometry": {"x": 2, "y": 2, "width": 956, "height": 1076},
                     "workspace": "1"},
                    {"id": 11, "app_id": null, "window": 4194305, "pid": 200,
                     "name": "xeyes",
                     "window_properties": {"class": "XEye"},
                     "rect": {"x": 960, "y": 0, "width": 960, "height": 1080},
                     "geometry": {"x": 960, "y": 0, "width": 960, "height": 1080}}
                ],
                "floating_nodes": [
                    {"id": 12, "app_id": "calc", "pid": 300, "name": "calc",
                     "fullscreen_mode": 0,
                     "rect": {"x": 100, "y": 100, "width": 400, "height": 300},
                     "geometry": {"x": 100, "y": 100, "width": 400, "height": 300}}
                ]
            }]
        }],
        "floating_nodes": []
    }"#;

    #[test]
    fn tree_flattens_real_windows_only() {
        let tree: Value = serde_json::from_str(TREE).unwrap();
        let mut out = Vec::new();
        collect_windows(&tree, 0, &mut out);
        assert_eq!(out.len(), 3);
        let ids: Vec<&str> = out.iter().map(|w| w.id.native_id.as_str()).collect();
        assert_eq!(ids, ["10", "11", "12"]);
        // tiling + X11 (window_properties.class 回退) + floating 各一。
        assert_eq!(out[0].app_id, "foot");
        assert_eq!(out[1].app_id, "XEye");
        assert_eq!(out[2].app_id, "calc");
    }

    #[test]
    fn monitor_parse_maps_mode_and_workspace() {
        let m: Value = serde_json::from_str(
            r#"{"name": "HEADLESS-1", "primary": true, "scale": 1.5,
                "active": true,
                "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080},
                "current_mode": {"width": 1920, "height": 1080, "refresh": 60000},
                "current_workspace": "1"}"#,
        )
        .unwrap();
        let info = parse_monitor(&m).unwrap();
        assert_eq!(info.scale, 1.5);
        assert!(info.is_primary);
        assert_eq!(info.physical_geometry.width, 1920);
        assert_eq!(info.workspace_id.unwrap().native_id, "1");
    }

    #[test]
    fn inactive_output_is_skipped_by_caller_contract() {
        // parse_monitor 只对有 name 的输出生效；无 name（禁用输出占位）→ None。
        let m: Value = serde_json::from_str(r#"{"name": null}"#).unwrap();
        assert!(parse_monitor(&m).is_none());
    }

    #[tokio::test]
    async fn missing_swaysock_fails_with_backend_unavailable() {
        // 临时清除 SWAYSOCK，保证断言在任何 CI 环境下都执行（即便外部
        // 注入了该变量）。
        let prev = std::env::var_os("SWAYSOCK");
        std::env::remove_var("SWAYSOCK");
        // with_base 需要真实 Wayland 连接才能走到 IPC 探测；这里直接验证
        // from_env 的错误映射（connect() 的第一道闸门）。
        let err = SwayIpc::from_env().expect_err("must fail without SWAYSOCK");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        // 恢复以避免污染同进程后续测试。
        if let Some(v) = prev {
            std::env::set_var("SWAYSOCK", v);
        }
    }

    /// 含 scratchpad 三态的 GET_TREE 快照：普通窗口（10）、已 show 的
    /// scratchpad 窗口（20）、非当前工作区窗口（40）、仍藏在 `__i3_scratch`
    /// 下的 scratchpad 窗口（30）。
    const TREE_WITH_SCRATCHPAD: &str = r#"{
        "id": 1, "type": "root", "name": "root",
        "nodes": [
            {"id": 2, "type": "output", "name": "HEADLESS-1", "nodes": [
                {"id": 3, "type": "workspace", "name": "1", "floating_nodes": [
                    {"id": 20, "app_id": "calc", "pid": 300, "name": "calc",
                     "visible": true, "scratchpad_state": "fresh",
                     "type": "floating_con",
                     "rect": {"x": 100, "y": 100, "width": 400, "height": 300}}
                ], "nodes": [
                    {"id": 10, "app_id": "foot", "pid": 100, "name": "term",
                     "visible": true, "scratchpad_state": "none",
                     "rect": {"x": 0, "y": 0, "width": 800, "height": 600}}
                ]},
                {"id": 4, "type": "workspace", "name": "2", "floating_nodes": [],
                 "nodes": [
                    {"id": 40, "app_id": "vim", "pid": 400, "name": "vim",
                     "visible": false, "scratchpad_state": "none",
                     "rect": {"x": 0, "y": 0, "width": 800, "height": 600}}
                ]}
            ]},
            {"id": 5, "type": "output", "name": "__i3", "nodes": [
                {"id": 6, "type": "workspace", "name": "__i3_scratch", "nodes": [],
                 "floating_nodes": [
                    {"id": 30, "app_id": "htop", "pid": 500, "name": "htop",
                     "visible": false, "scratchpad_state": "fresh",
                     "type": "floating_con",
                     "rect": {"x": 0, "y": 0, "width": 800, "height": 600}}
                ]}
            ]}
        ],
        "floating_nodes": []
    }"#;

    #[test]
    fn scratchpad_hidden_matches_only_container_under_scratch_workspace() {
        let tree: Value = serde_json::from_str(TREE_WITH_SCRATCHPAD).unwrap();
        assert!(
            scratchpad_hidden(&tree, "30"),
            "container under __i3_scratch is hidden"
        );
        assert!(
            !scratchpad_hidden(&tree, "20"),
            "shown scratchpad container is back on a real workspace"
        );
        // 非当前工作区的窗口 visible=false，但不是 scratchpad 容器——
        // 误判会把它当隐藏窗口处理。
        assert!(!scratchpad_hidden(&tree, "40"), "plain window elsewhere");
        assert!(!scratchpad_hidden(&tree, "10"), "plain visible window");
        assert!(!scratchpad_hidden(&tree, "999"), "absent id");
        assert!(!scratchpad_hidden(&tree, "abc"), "non-numeric id");
    }

    /// 假 sway IPC 服务端：GET_TREE 回固定树，RUN_COMMAND 记录命令并回成功。
    /// 返回 (socket 路径, 已收命令)。
    async fn spawn_fake_sway(
        tree: &'static str,
    ) -> (std::path::PathBuf, Arc<parking_lot::Mutex<Vec<String>>>) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shell-sway-{}-{seq}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake sway socket");
        let commands: Arc<parking_lot::Mutex<Vec<String>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&commands);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let Ok((reply_type, body)) = crate::ipc::read_message(&mut stream).await else {
                    break;
                };
                // sway-ipc(7)：GET_TREE=4 求树，RUN_COMMAND=0 带命令文本。
                if reply_type == 4 {
                    let _ = crate::ipc::write_message(&mut stream, IpcCommand::GetTree, tree).await;
                } else {
                    recorded.lock().push(body);
                    let _ = crate::ipc::write_message(
                        &mut stream,
                        IpcCommand::RunCommand,
                        r#"[{"success": true}]"#,
                    )
                    .await;
                }
            }
        });
        (path, commands)
    }

    #[tokio::test]
    async fn unminimize_sends_scratchpad_show_only_for_hidden_container() {
        let (path, commands) = spawn_fake_sway(TREE_WITH_SCRATCHPAD).await;
        let ipc = SwayIpc::with_socket_path(path.clone());
        unminimize_via_ipc(&ipc, "30")
            .await
            .expect("hidden scratchpad window restores");
        assert_eq!(
            commands.lock().as_slice(),
            ["[con_id=\"30\"] scratchpad show".to_string()]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn unminimize_is_noop_for_already_visible_window() {
        // 回归：`scratchpad show` 是 toggle——对已还原（可见）的窗口重发会把
        // 它再次藏进 scratchpad，故已可见时必须完全不发命令。
        let (path, commands) = spawn_fake_sway(TREE_WITH_SCRATCHPAD).await;
        let ipc = SwayIpc::with_socket_path(path.clone());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            unminimize_via_ipc(&ipc, "20"),
        )
        .await
        .expect("no hang")
        .expect("already visible restore returns Ok");
        // 命令是同步 roundtrip，若发过必然已记录在案。
        assert!(
            commands.lock().is_empty(),
            "must not re-toggle an already visible scratchpad window"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_monitor_defaults_for_minimal_output() {
        let m: Value = serde_json::from_str(r#"{"name": "DP-9"}"#).unwrap();
        let info = parse_monitor(&m).expect("named output");
        assert_eq!(info.name, "DP-9");
        assert_eq!(info.scale, 1.0);
        assert!(!info.is_primary);
        assert_eq!(info.geometry, Rect::default());
        assert_eq!(info.physical_geometry, Rect::default());
        assert!(info.workspace_id.is_none());
    }

    #[test]
    fn monitor_rect_tolerates_missing_and_partial_fields() {
        assert_eq!(monitor_rect(None), Rect::default());
        let partial: Value = serde_json::from_str(r#"{"x": 5, "width": 7}"#).unwrap();
        assert_eq!(
            monitor_rect(Some(&partial)),
            Rect {
                x: 5,
                y: 0,
                width: 7,
                height: 0
            }
        );
    }

    #[test]
    fn collect_windows_stops_at_depth_guard() {
        // 叶子窗口埋在第 70 层，超过 MAX_DEPTH=64 → 不收集。
        let mut node = serde_json::json!({"id": 1, "app_id": "deep", "name": "deep"});
        for i in 0..70 {
            node = serde_json::json!({"id": 10_000 + i, "nodes": [node]});
        }
        let mut out = Vec::new();
        collect_windows(&node, 0, &mut out);
        assert!(out.is_empty(), "depth guard must cut the walk");
    }

    #[test]
    fn collect_windows_collects_shallow_floating_and_tiling_nodes() {
        let tree: Value = serde_json::from_str(
            r#"{"id": 1, "nodes": [
                {"id": 2, "nodes": [
                    {"id": 3, "app_id": "a", "name": "A"}
                ]},
                {"id": 4, "floating_nodes": [
                    {"id": 5, "app_id": "b", "name": "B"}
                ]}
            ]}"#,
        )
        .unwrap();
        let mut out = Vec::new();
        collect_windows(&tree, 0, &mut out);
        let ids: Vec<&str> = out.iter().map(|w| w.id.native_id.as_str()).collect();
        assert_eq!(ids, ["3", "5"]);
    }

    #[test]
    fn scratchpad_hidden_requires_non_none_scratchpad_state() {
        let tree: Value = serde_json::from_str(
            r#"{"id": 1, "name": "__i3_scratch", "nodes": [
                {"id": 9, "app_id": "x", "scratchpad_state": "none"}
            ]}"#,
        )
        .unwrap();
        assert!(
            !scratchpad_hidden(&tree, "9"),
            "state=none means the container is not stashed"
        );
    }

    #[test]
    fn scratchpad_hidden_stops_at_depth_guard() {
        let mut node = serde_json::json!({
            "id": 7,
            "app_id": "x",
            "scratchpad_state": "fresh"
        });
        for i in 0..70 {
            node = serde_json::json!({"id": 20_000 + i, "nodes": [node]});
        }
        let tree = serde_json::json!({"id": 1, "name": "__i3_scratch", "nodes": [node]});
        assert!(!scratchpad_hidden(&tree, "7"), "depth guard must apply");
    }

    #[test]
    fn tree_presence_uses_raw_con_ids_including_projection_omission() {
        let tree: Value = serde_json::from_str(TREE_WITH_SCRATCHPAD).unwrap();
        assert!(tree_contains_con(&tree, "10"), "visible window");
        assert!(tree_contains_con(&tree, "20"), "shown scratchpad window");
        assert!(
            tree_contains_con(&tree, "30"),
            "hidden scratchpad window is still in the tree"
        );
        assert!(
            tree_contains_con(&tree, "40"),
            "window on another workspace"
        );
        assert!(!tree_contains_con(&tree, "999"), "absent id");
        assert!(!tree_contains_con(&tree, "abc"), "non-numeric id");

        // 详情投影缺字段会从 list_windows 漏项，但节点仍在原始树里。
        let omitted: Value = serde_json::json!({
            "id": 1, "nodes": [{"id": 50, "name": "projection-less"}]
        });
        let mut projected = Vec::new();
        collect_windows(&omitted, 0, &mut projected);
        assert!(projected.is_empty(), "projection drops the node");
        assert!(
            tree_contains_con(&omitted, "50"),
            "raw tree presence must not treat a projection omission as absence"
        );
    }

    /// 裸 Wayland 服务端（只回应 `wl_display.sync`），给基类提供可装配连接。
    fn spawn_bare_wayland_socket() -> std::os::unix::net::UnixStream {
        use std::io::{Read as _, Write as _};
        let (server, client) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server.try_clone().expect("clone server"));
            let mut writer = server;
            loop {
                let mut header = [0u8; 8];
                if reader.read_exact(&mut header).is_err() {
                    break;
                }
                let object = u32::from_le_bytes(header[0..4].try_into().expect("object id"));
                let word = u32::from_le_bytes(header[4..8].try_into().expect("size/opcode"));
                let size = (word >> 16) as usize;
                let opcode = word & 0xffff;
                let mut body = vec![0u8; size.saturating_sub(8)];
                if reader.read_exact(&mut body).is_err() {
                    break;
                }
                if object == 1 && opcode == 0 && body.len() >= 4 {
                    let callback = u32::from_le_bytes(body[0..4].try_into().expect("new id"));
                    let mut out = Vec::with_capacity(24);
                    out.extend_from_slice(&callback.to_le_bytes());
                    out.extend_from_slice(&(12u32 << 16).to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&((12u32 << 16) | 1).to_le_bytes());
                    out.extend_from_slice(&callback.to_le_bytes());
                    if writer.write_all(&out).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            }
        });
        client
    }

    fn bare_base() -> WlrWaylandCompositor {
        let conn = wayland_client::Connection::from_socket(spawn_bare_wayland_socket())
            .expect("client connection");
        let ds = WaylandDisplayServer::connect_with(conn).expect("registry init");
        WlrWaylandCompositor::connect_with(ds).expect("assemble wlr base")
    }

    fn kill_con_id(command: &str) -> Option<u64> {
        if !command.ends_with(" kill") {
            return None;
        }
        let start = command.find("con_id=\"")? + "con_id=\"".len();
        let rest = &command[start..];
        let end = rest.find('"')?;
        rest[..end].parse().ok()
    }

    fn remove_con(node: &mut Value, target: u64) -> bool {
        for key in ["nodes", "floating_nodes"] {
            let Some(children) = node.get_mut(key).and_then(Value::as_array_mut) else {
                continue;
            };
            let before = children.len();
            children.retain(|c| c.get("id").and_then(Value::as_u64) != Some(target));
            if children.len() != before {
                return true;
            }
            if children.iter_mut().any(|c| remove_con(c, target)) {
                return true;
            }
        }
        false
    }

    /// 可变树的假 sway IPC：GET_TREE 读当前树；kill 命令把目标节点移出树。
    async fn spawn_fake_sway_dynamic(
        tree: Value,
    ) -> (
        std::path::PathBuf,
        Arc<parking_lot::Mutex<Value>>,
        Arc<parking_lot::Mutex<Vec<String>>>,
    ) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shell-sway-dyn-{}-{seq}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake sway socket");
        let tree = Arc::new(parking_lot::Mutex::new(tree));
        let shared = Arc::clone(&tree);
        let commands: Arc<parking_lot::Mutex<Vec<String>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&commands);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let Ok((reply_type, body)) = crate::ipc::read_message(&mut stream).await else {
                    break;
                };
                if reply_type == 4 {
                    let current = shared.lock().to_string();
                    let _ =
                        crate::ipc::write_message(&mut stream, IpcCommand::GetTree, &current).await;
                } else if reply_type == 1 {
                    let _ = crate::ipc::write_message(&mut stream, IpcCommand::GetWorkspaces, "[]")
                        .await;
                } else if body.is_empty() {
                    let _ = crate::ipc::write_message(
                        &mut stream,
                        IpcCommand::GetVersion,
                        r#"{"full_version":"1.9"}"#,
                    )
                    .await;
                } else {
                    recorded.lock().push(body.clone());
                    if let Some(con) = kill_con_id(&body) {
                        remove_con(&mut shared.lock(), con);
                    }
                    let _ = crate::ipc::write_message(
                        &mut stream,
                        IpcCommand::RunCommand,
                        r#"[{"success": true}]"#,
                    )
                    .await;
                }
            }
        });
        (path, tree, commands)
    }

    async fn sway_with_dynamic_tree(
        tree: Value,
    ) -> (
        SwayCompositor,
        std::path::PathBuf,
        Arc<parking_lot::Mutex<Value>>,
        Arc<parking_lot::Mutex<Vec<String>>>,
    ) {
        let (path, tree, commands) = spawn_fake_sway_dynamic(tree).await;
        let comp =
            SwayCompositor::with_base_and_ipc(bare_base(), SwayIpc::with_socket_path(path.clone()))
                .await
                .expect("assemble sway compositor");
        (comp, path, tree, commands)
    }

    fn sway_id(native: &str) -> WindowId {
        WindowId {
            native_id: native.to_string(),
            de_type: DesktopEnvironment::Sway,
        }
    }

    #[tokio::test]
    async fn close_landing_removes_target_from_presence_list_and_info() {
        let (comp, path, _tree, commands) =
            sway_with_dynamic_tree(serde_json::from_str(TREE_WITH_SCRATCHPAD).unwrap()).await;
        let target = sway_id("10");

        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(true)
        );
        assert_eq!(
            comp.window_presence(&sway_id("30"))
                .await
                .expect("hidden scratchpad presence"),
            Some(true),
            "hidden scratchpad window is still present"
        );
        assert_eq!(
            comp.window_presence(&sway_id("999"))
                .await
                .expect("absent presence"),
            Some(false)
        );

        comp.close_window(&target).await.expect("close");
        assert!(
            commands.lock().iter().any(|c| c == "[con_id=\"10\"] kill"),
            "close must dispatch kill for the target"
        );
        assert_eq!(
            comp.window_presence(&target).await.expect("presence"),
            Some(false),
            "closed window is absent from GET_TREE"
        );
        assert!(
            comp.list_windows()
                .await
                .expect("list")
                .iter()
                .all(|w| w.id.native_id != "10"),
            "list must not contain the closed target"
        );
        assert!(
            matches!(
                comp.get_window_info(&target).await,
                Err(AgentShellError::WindowNotFound(_))
            ),
            "info must not contain the closed target"
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn presence_keeps_projection_omission_and_read_failure_unknown() {
        let mut tree: Value = serde_json::from_str(TREE_WITH_SCRATCHPAD).unwrap();
        tree["nodes"][0]["nodes"][0]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id": 50, "name": "no-app-id"}));
        let (comp, path, _tree, _commands) = sway_with_dynamic_tree(tree).await;

        assert!(
            comp.list_windows()
                .await
                .expect("list")
                .iter()
                .all(|w| w.id.native_id != "50"),
            "detail projection omits the node without app_id/window"
        );
        assert_eq!(
            comp.window_presence(&sway_id("50"))
                .await
                .expect("presence"),
            Some(true),
            "a projection omission is still present in the raw tree"
        );

        let _ = std::fs::remove_file(&path);
        assert!(
            comp.window_presence(&sway_id("10")).await.is_err(),
            "GET_TREE read failure must not confirm absence"
        );
    }
}
