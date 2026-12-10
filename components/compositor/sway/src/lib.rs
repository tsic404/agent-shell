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

    /// 假 sway IPC 服务端：按 i3 IPC 报文类型回固定载荷，并记录每条请求。
    /// 事件订阅连接在回执后立即推送预置事件帧再关闭（客户端按序读完即 EOF）。
    pub(crate) struct FakeSwayReplies {
        pub(crate) version: &'static str,
        pub(crate) tree: &'static str,
        pub(crate) workspaces: &'static str,
        pub(crate) outputs: &'static str,
        pub(crate) run: &'static str,
        pub(crate) subscribe_ack: &'static str,
        pub(crate) subscribe_events: Vec<(u32, &'static str)>,
    }

    impl Default for FakeSwayReplies {
        fn default() -> Self {
            Self {
                version: r#"{"major":1,"minor":9,"full_version":"1.9"}"#,
                tree: TREE,
                workspaces: "[]",
                outputs: "[]",
                run: r#"[{"success":true}]"#,
                subscribe_ack: r#"{"success":true}"#,
                subscribe_events: Vec::new(),
            }
        }
    }

    pub(crate) struct FakeSway {
        pub(crate) path: std::path::PathBuf,
        pub(crate) requests: Arc<parking_lot::Mutex<Vec<(u32, String)>>>,
    }

    impl FakeSway {
        pub(crate) fn ipc(&self) -> SwayIpc {
            SwayIpc::with_socket_path(self.path.clone())
        }

        /// 已收到的 RUN_COMMAND 命令文本（按到达顺序）。
        pub(crate) fn run_commands(&self) -> Vec<String> {
            self.requests
                .lock()
                .iter()
                .filter(|(ty, body)| *ty == 0 && !body.is_empty())
                .map(|(_, body)| body.clone())
                .collect()
        }
    }

    impl Drop for FakeSway {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// 编码一条 i3 IPC 帧（测试侧原始回包，类型不受 IpcCommand 枚举限制）。
    pub(crate) async fn write_frame(
        stream: &mut tokio::net::UnixStream,
        reply_type: u32,
        body: &str,
    ) {
        use tokio::io::AsyncWriteExt;
        let mut buf = Vec::with_capacity(14 + body.len());
        buf.extend_from_slice(b"i3-ipc");
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&reply_type.to_le_bytes());
        buf.extend_from_slice(body.as_bytes());
        let _ = stream.write_all(&buf).await;
        let _ = stream.flush().await;
    }

    pub(crate) async fn spawn_fake_sway(replies: FakeSwayReplies) -> FakeSway {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shell-sway-{}-{seq}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake sway socket");
        let requests: Arc<parking_lot::Mutex<Vec<(u32, String)>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let Ok((reply_type, body)) = crate::ipc::read_message(&mut stream).await else {
                    continue;
                };
                let empty_body = body.is_empty();
                recorded.lock().push((reply_type, body));
                match reply_type {
                    // SUBSCRIBE=100：回执 + 预置事件帧后断开。
                    100 => {
                        write_frame(&mut stream, 0, replies.subscribe_ack).await;
                        for (ty, event) in &replies.subscribe_events {
                            write_frame(&mut stream, *ty, event).await;
                        }
                    }
                    // GET_VERSION=0 与 RUN_COMMAND=0 共用类型，以空载荷区分。
                    0 if empty_body => {
                        write_frame(&mut stream, 0, replies.version).await;
                    }
                    0 => write_frame(&mut stream, 0, replies.run).await,
                    1 => write_frame(&mut stream, 1, replies.workspaces).await,
                    3 => write_frame(&mut stream, 3, replies.outputs).await,
                    4 => write_frame(&mut stream, 4, replies.tree).await,
                    _ => {}
                }
            }
        });
        FakeSway { path, requests }
    }

    /// 用 socketpair 起的裸 Wayland 服务端：无任何 global，只驱动 wl_display
    /// 的 sync 回调，使 `WaylandDisplayServer` / `WlrWaylandCompositor` 能完成
    /// registry 与协议绑定的 roundtrip。
    pub(crate) struct WaylandTestServer {
        done: Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl WaylandTestServer {
        pub(crate) fn start() -> (Self, wayland_client::Connection) {
            use std::os::unix::net::UnixStream;
            use std::sync::atomic::Ordering;
            use std::time::Duration;

            let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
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
            self.done.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    /// 构造一个 IPC 已注入的 SwayCompositor：Wayland 基类连接裸 socketpair
    /// 服务端（0 globals，全部 wlr 协议绑定失败但装配成功）。
    pub(crate) fn compositor_with(ipc: SwayIpc) -> (SwayCompositor, WaylandTestServer) {
        use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
        use agent_shell_displayserver_wayland::WaylandDisplayServer;

        let (server, conn) = WaylandTestServer::start();
        let ds = WaylandDisplayServer::connect_with(conn).expect("wayland core connect");
        let base = WlrWaylandCompositor::connect_with(ds).expect("wlr base connect");
        (
            SwayCompositor {
                base,
                ipc,
                version: "1.9".to_string(),
                ipc_rtt_ms: 0.42,
                window_count: 3,
                workspace_count: 2,
                event_stream: tokio::sync::Mutex::new(None),
            },
            server,
        )
    }

    const WORKSPACES_JSON: &str = r#"[
        {"name":"1","num":1,"focused":true,"output":"HEADLESS-1"},
        {"name":"2","num":2,"focused":false,"output":"HEADLESS-2"}
    ]"#;

    const OUTPUTS_JSON: &str = r#"[
        {"name":"HEADLESS-1","primary":true,"scale":1.5,
         "rect":{"x":0,"y":0,"width":1920,"height":1080},
         "current_mode":{"width":1920,"height":1080},
         "current_workspace":"1"},
        {"name":null},
        {"name":"HDMI-A-1","primary":false,"scale":1.0,
         "rect":{"x":1920,"y":0,"width":2560,"height":1440},
         "current_mode":{"width":2560,"height":1440}}
    ]"#;

    const ACTIVE_TREE: &str = r#"{
        "id": 1, "type": "root", "name": "root",
        "nodes": [{"id": 2, "type": "output", "name": "HEADLESS-1", "nodes": [
            {"id": 10, "app_id": "foot", "pid": 100, "name": "term",
             "focused": true, "visible": true,
             "rect": {"x": 0, "y": 0, "width": 800, "height": 600}}
        ]}],
        "floating_nodes": []
    }"#;

    #[tokio::test]
    async fn query_workspaces_maps_name_number_focus_and_output() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            workspaces: WORKSPACES_JSON,
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());

        let spaces = comp.query_workspaces().await.expect("workspaces");
        assert_eq!(spaces.len(), 2);
        assert_eq!(spaces[0].id.native_id, "1");
        assert_eq!(spaces[0].number, 1);
        assert!(spaces[0].is_active);
        assert_eq!(spaces[0].monitor_ids[0].native_id, "HEADLESS-1");
        assert_eq!(spaces[1].name, "2");
        assert!(!spaces[1].is_active);
        assert_eq!(spaces[1].monitor_ids[0].native_id, "HEADLESS-2");
    }

    #[tokio::test]
    async fn query_monitors_parses_geometry_mode_and_skips_nameless_outputs() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            outputs: OUTPUTS_JSON,
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());

        let monitors = comp.query_monitors().await.expect("outputs");
        assert_eq!(monitors.len(), 2, "output without name is skipped");
        assert_eq!(monitors[0].geometry.width, 1920);
        assert_eq!(monitors[0].physical_geometry.width, 1920);
        assert_eq!(monitors[0].scale, 1.5);
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[0].workspace_id.as_ref().unwrap().native_id, "1");
        assert_eq!(monitors[1].id.native_id, "HDMI-A-1");
        assert!(!monitors[1].is_primary);
        assert!(monitors[1].workspace_id.is_none());
    }

    #[tokio::test]
    async fn query_windows_flattens_ipc_tree() {
        let fake = spawn_fake_sway(FakeSwayReplies::default()).await;
        let (comp, _server) = compositor_with(fake.ipc());

        let windows = comp.query_windows().await.expect("tree");
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].app_id, "foot");
        assert_eq!(windows[1].app_id, "XEye");
        assert_eq!(windows[2].app_id, "calc");
    }

    #[tokio::test]
    async fn window_operations_dispatch_con_id_selectors() {
        let fake = spawn_fake_sway(FakeSwayReplies::default()).await;
        let (comp, _server) = compositor_with(fake.ipc());
        let id = WindowId {
            native_id: "10".into(),
            de_type: DesktopEnvironment::Sway,
        };

        comp.focus_window(&id).await.expect("focus");
        comp.move_window(&id, 5, 6).await.expect("move");
        comp.resize_window(&id, 400, 300).await.expect("resize");
        comp.minimize_window(&id).await.expect("minimize");
        comp.maximize_window(&id).await.expect("maximize");
        comp.close_window(&id).await.expect("close");
        comp.set_window_geometry(
            &id,
            Rect {
                x: 7,
                y: 8,
                width: 640,
                height: 480,
            },
        )
        .await
        .expect("set geometry");

        assert_eq!(
            fake.run_commands(),
            vec![
                "[con_id=\"10\"] focus".to_string(),
                "[con_id=\"10\"] move position 5 6".to_string(),
                "[con_id=\"10\"] resize set 400 300".to_string(),
                "[con_id=\"10\"] move to scratchpad".to_string(),
                "[con_id=\"10\"] fullscreen enable".to_string(),
                "[con_id=\"10\"] kill".to_string(),
                "[con_id=\"10\"] floating enable, resize set 640 480, move position 7 8"
                    .to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn workspace_commands_escape_quotes_and_backslashes() {
        let fake = spawn_fake_sway(FakeSwayReplies::default()).await;
        let (comp, _server) = compositor_with(fake.ipc());
        let ws = WorkspaceId {
            native_id: "a\"b\\c".into(),
            de_type: DesktopEnvironment::Sway,
        };
        let wid = WindowId {
            native_id: "10".into(),
            de_type: DesktopEnvironment::Sway,
        };

        comp.activate_workspace(&ws).await.expect("activate");
        comp.move_window_to_workspace(&wid, &ws)
            .await
            .expect("move to workspace");

        assert_eq!(
            fake.run_commands(),
            vec![
                "workspace \"a\\\"b\\\\c\"".to_string(),
                "[con_id=\"10\"] move container to workspace \"a\\\"b\\\\c\"".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn get_window_info_returns_cached_tree_entry_or_not_found() {
        let fake = spawn_fake_sway(FakeSwayReplies::default()).await;
        let (comp, _server) = compositor_with(fake.ipc());

        let found = comp
            .get_window_info(&WindowId {
                native_id: "11".into(),
                de_type: DesktopEnvironment::Sway,
            })
            .await
            .expect("window 11");
        assert_eq!(found.app_id, "XEye");
        assert_eq!(found.frame_geometry.width, 960);

        let err = comp
            .get_window_info(&WindowId {
                native_id: "999".into(),
                de_type: DesktopEnvironment::Sway,
            })
            .await
            .expect_err("absent window");
        assert!(matches!(err, AgentShellError::WindowNotFound(id) if id == "999"));
    }

    #[tokio::test]
    async fn active_window_requires_focused_state_and_lists_via_ipc() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            tree: ACTIVE_TREE,
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());

        let active = comp
            .get_active_window()
            .await
            .expect("active window query")
            .expect("focused window");
        assert_eq!(active.id.native_id, "10");
        assert_eq!(active.title, "term");

        let listed = comp.list_windows().await.expect("list windows");
        assert_eq!(listed.len(), 1);
        let spaces = comp.list_workspaces().await.expect("list workspaces");
        assert!(spaces.is_empty());
        let monitors = comp.list_monitors().await.expect("list monitors");
        assert!(monitors.is_empty());
    }

    #[tokio::test]
    async fn unminimize_through_compositor_only_targets_hidden_scratchpad_window() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            tree: TREE_WITH_SCRATCHPAD,
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());
        let hidden = WindowId {
            native_id: "30".into(),
            de_type: DesktopEnvironment::Sway,
        };
        let visible = WindowId {
            native_id: "20".into(),
            de_type: DesktopEnvironment::Sway,
        };

        comp.unminimize_window(&hidden).await.expect("restore");
        comp.unminimize_window(&visible).await.expect("noop");
        assert_eq!(
            fake.run_commands(),
            vec!["[con_id=\"30\"] scratchpad show".to_string()]
        );
    }

    #[tokio::test]
    async fn subscribe_fills_cache_and_maps_live_frames() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            subscribe_events: vec![
                (
                    crate::ipc::EVENT_WINDOW,
                    r#"{"change":"new","container":{"id":10,"app_id":"foot","name":"term","rect":{"x":0,"y":0,"width":800,"height":600}}}"#,
                ),
                (
                    crate::ipc::EVENT_WORKSPACE,
                    r#"{"change":"empty"}"#,
                ),
            ],
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());

        let stream = comp.subscribe().await.expect("subscribe");
        let cached = comp.list_windows().await.expect("cached windows");
        assert_eq!(cached.len(), 3, "initial GET_TREE snapshot fills the cache");

        let opened = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("open event in time")
            .expect("open event");
        assert!(matches!(
            opened,
            agent_shell_core::event::DesktopEvent::WindowOpened { .. }
        ));
        let emptied = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("workspace event in time")
            .expect("workspace event");
        assert!(matches!(
            emptied,
            agent_shell_core::event::DesktopEvent::WorkspaceListChanged { .. }
        ));
    }

    #[tokio::test]
    async fn subscribe_rejected_ack_maps_to_backend_unavailable() {
        let fake = spawn_fake_sway(FakeSwayReplies {
            subscribe_ack: r#"{"success":false}"#,
            ..Default::default()
        })
        .await;
        let (comp, _server) = compositor_with(fake.ipc());
        let err = match comp.subscribe().await {
            Ok(_) => panic!("rejected subscribe must not succeed"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("rejected")),
            "{err:?}"
        );
    }

    #[test]
    fn doctor_lines_report_protocol_bound_ipc_rtt_and_state_snapshot() {
        let fake = FakeSway {
            path: std::env::temp_dir().join("unused-sway-doctor.sock"),
            requests: Arc::new(parking_lot::Mutex::new(Vec::new())),
        };
        let (comp, _server) = compositor_with(fake.ipc());
        let lines = comp.doctor_lines();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].starts_with("⚠ Wayland 协议") && lines[0].contains("0/7 globals bound"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("✓ Sway IPC") && lines[1].contains("1.9"),
            "{}",
            lines[1]
        );
        assert!(lines[1].contains("0.42ms"), "{}", lines[1]);
        assert!(lines[2].contains("3 窗口 / 2 工作区"), "{}", lines[2]);
        assert_eq!(comp.version(), "1.9");
        assert_eq!(comp.base().bound_count(), 0);
        assert!(comp.is_available());
        assert_eq!(comp.name(), "sway-compositor");
        assert_eq!(comp.component_type(), ComponentType::Compositor);
        assert_eq!(comp.display_server().global_count(), 0);
        let caps = comp.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(!caps.native_input, "no wlr bindings in the bare server");
        assert!(!caps.native_capture);
        assert!(!caps.effects_control);
        let debug = format!("{comp:?}");
        assert!(
            debug.contains("SwayCompositor") && debug.contains("1.9"),
            "{debug}"
        );
    }

    #[tokio::test]
    async fn health_reports_degraded_without_wlr_protocols() {
        let fake = spawn_fake_sway(FakeSwayReplies::default()).await;
        let (comp, _server) = compositor_with(fake.ipc());
        match comp.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("no wlr protocols"), "{reason}");
                assert!(reason.contains("Sway IPC"), "{reason}");
            }
            other => panic!("unexpected health: {other:?}"),
        }
    }
}
