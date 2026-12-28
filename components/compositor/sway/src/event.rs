//! Sway IPC 事件订阅（`event.rs`）。
//!
//! SUBSCRIBE 长连接订阅 `workspace` / `window` 事件：sway 逐条推送 i3 IPC 帧
//! （payload 为 `{"change": ...}` JSON），本层按报文头 `reply_type` 逐帧映射到统一
//! [`DesktopEvent`]（workspace::init/focus → WorkspaceChanged，workspace::empty →
//! WorkspaceListChanged，window::new/close/focus/move/title → WindowOpened/Closed/
//! Focused/Moved/MetadataChanged）。读错误即流结束、不重连；未识别事件跳过不阻塞流。

//! 维护 `Arc<RwLock<Vec<WindowInfo>>>`；GET_TREE 全量快照在 `window::new`
//! / `close` 时刷新（sway 事件载荷只含受影响容器，增量重建树成本高于
//! 直接拉取）。查询优先读缓存。

use std::sync::Arc;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::{DesktopEvent, EventSource, EventStream};
use agent_shell_core::types::{
    DesktopEnvironment, Rect, WindowId, WindowInfo, WindowState, WindowType, WorkspaceId,
};
use parking_lot::RwLock;

use crate::ipc::read_message;

/// 订阅的事件类型（SUBSCRIBE payload）。
pub const SUBSCRIBED_EVENTS: &str = r#"["workspace","window"]"#;

/// 共享窗口缓存（hyprland.md cache.rs 模式）。
pub type SharedWindowCache = Arc<RwLock<Vec<WindowInfo>>>;

/// Sway 事件订阅句柄。
///
/// [`SwayEventStream::spawn`] 建立长连接并返回读取端；缓存引用与流共享，
/// 查询方（compositor）读缓存即可获得事件驱动刷新的窗口列表。
pub struct SwayEventStream {
    rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<DesktopEvent>>,
    /// 事件任务持有的窗口缓存（与 compositor 共享）。
    cache: SharedWindowCache,
}

impl SwayEventStream {
    /// 建立 SUBSCRIBE 长连接，启动事件泵任务。
    ///
    /// 连接失败 → `BackendUnavailable`（sway 已退出 / socket 失效）；
    /// 泵任务随 socket 关闭自然退出，读取端随后返回 None。
    pub async fn spawn(ipc: &crate::ipc::SwayIpc) -> Result<(Self, SharedWindowCache)> {
        let mut stream = ipc.connect_stream().await?;
        crate::ipc::write_message(
            &mut stream,
            crate::ipc::IpcCommand::Subscribe,
            SUBSCRIBED_EVENTS,
        )
        .await?;
        // SUBSCRIBE 的回执是普通 REPLY 帧（success 标记），先消费掉再进入事件循环。
        let (_ty, body) = read_message(&mut stream).await?;
        let ok = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("success").and_then(serde_json::Value::as_bool))
            .unwrap_or(false);
        if !ok {
            return Err(AgentShellError::BackendUnavailable(format!(
                "sway ipc subscribe rejected: {body}"
            )));
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        // 泵任务独占长连接；每帧解析 → 映射 → 推送 + 刷新缓存。解析失败的
        // 帧记日志后丢弃——单帧损坏不应终止整条事件流。
        let pump_cache = Arc::clone(&cache);
        tokio::spawn(async move {
            loop {
                match read_message(&mut stream).await {
                    Ok((reply_type, body)) => {
                        match serde_json::from_str::<serde_json::Value>(&body) {
                            Ok(event) => pump_frame(reply_type, &event, &pump_cache, &tx),
                            Err(e) => tracing::warn!("sway event: bad JSON frame: {e}"),
                        }
                    }
                    Err(e) => {
                        tracing::info!("sway event stream closed: {e}");
                        break;
                    }
                }
            }
        });
        Ok((
            Self {
                rx: tokio::sync::Mutex::new(rx),
                cache: Arc::clone(&cache),
            },
            cache,
        ))
    }

    /// 窗口缓存只读视图（compositor 查询路径）。
    pub fn cache(&self) -> SharedWindowCache {
        Arc::clone(&self.cache)
    }
}

#[async_trait::async_trait]
impl EventStream for SwayEventStream {
    async fn next_event(&self) -> Option<DesktopEvent> {
        self.rx.lock().await.recv().await
    }
}
/// 处理一帧事件：按 i3 IPC 报文头 `reply_type` 分发（sway 事件 payload 无
/// `type` 字段，分发必须依据报文头而非 payload）。
///
/// - `EVENT_WORKSPACE` (0x80000000|0) → workspace::init/focus/empty
/// - `EVENT_WINDOW`   (0x80000000|3) → window::new/close/focus/move/title/...
fn pump_frame(
    reply_type: u32,
    event: &serde_json::Value,
    cache: &SharedWindowCache,
    tx: &tokio::sync::mpsc::UnboundedSender<DesktopEvent>,
) {
    use crate::ipc::{EVENT_MASK, EVENT_WINDOW, EVENT_WORKSPACE};
    if reply_type & EVENT_MASK == 0 {
        return; // 非事件帧（SUBSCRIBE 回执等）——不应进入泵循环，忽略。
    }
    let source = EventSource::Sway;
    let occurred_at = std::time::Instant::now();
    let change = event.get("change").and_then(serde_json::Value::as_str);
    match (reply_type, change) {
        (EVENT_WORKSPACE, Some("init" | "focus")) => {
            if let Some(info) = parse_workspace_info(event) {
                send(
                    tx,
                    DesktopEvent::WorkspaceChanged {
                        info,
                        source,
                        occurred_at,
                    },
                );
            }
        }
        (EVENT_WORKSPACE, Some("empty")) => {
            // 工作区被清空回收：以全量 GET_WORKSPACES 快照刷新列表语义。
            // 事件本身不含完整列表，此处只发占位信号（空列表），T3b
            // 归一化管线可按需重查。
            send(
                tx,
                DesktopEvent::WorkspaceListChanged {
                    workspaces: Vec::new(),
                    source,
                    occurred_at,
                },
            );
        }
        (EVENT_WINDOW, change) => {
            handle_window_event(change, event, cache, tx, source, occurred_at);
        }
        _ => {}
    }
}

/// window::* 事件分发。
fn handle_window_event(
    change: Option<&str>,
    event: &serde_json::Value,
    cache: &SharedWindowCache,
    tx: &tokio::sync::mpsc::UnboundedSender<DesktopEvent>,
    source: EventSource,
    occurred_at: std::time::Instant,
) {
    let Some(container) = event.get("container") else {
        return;
    };
    let native_id = container
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .map(|id| id.to_string());
    let id = native_id.map(|native_id| WindowId {
        native_id,
        de_type: DesktopEnvironment::Sway,
    });
    let Some(id) = id else { return };

    match change {
        Some("new") => {
            if let Some(info) = parse_window_info(container) {
                cache.write().push(info.clone());
                send(
                    tx,
                    DesktopEvent::WindowOpened {
                        info,
                        source,
                        occurred_at,
                    },
                );
            }
        }
        Some("close") => {
            cache.write().retain(|w| w.id != id);
            send(
                tx,
                DesktopEvent::WindowClosed {
                    id,
                    source,
                    occurred_at,
                },
            );
        }
        Some("focus") => {
            set_focused(cache, &id);
            if let Some(info) = current_window(cache, &id) {
                send(
                    tx,
                    DesktopEvent::WindowFocused {
                        info,
                        source,
                        occurred_at,
                    },
                );
            }
        }
        Some("move") => {
            refresh_from_container(cache, container);
            let geometry = container_geometry(container);
            send(
                tx,
                DesktopEvent::WindowMoved {
                    id,
                    geometry,
                    source,
                    occurred_at,
                },
            );
        }
        Some("title") => {
            refresh_from_container(cache, container);
            send(
                tx,
                DesktopEvent::WindowMetadataChanged {
                    id,
                    title: container
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    app_id: container
                        .get("app_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    source,
                    occurred_at,
                },
            );
        }
        Some("floating_node" | "fullscreen_mode" | "mark") => {
            // 几何/状态扰动：刷新缓存但不产生独立事件变体（状态变化由
            // T3b 归一化统一推导）。
            refresh_from_container(cache, container);
        }
        _ => {}
    }
}

/// 缓存内标记唯一焦点窗口。
fn set_focused(cache: &SharedWindowCache, focused: &WindowId) {
    let mut windows = cache.write();
    for w in windows.iter_mut() {
        w.states.retain(|s| *s != WindowState::Hidden);
        if w.id == *focused && !w.states.contains(&WindowState::Normal) {
            w.states.push(WindowState::Normal);
        }
    }
}

/// 从事件容器刷新缓存中的既有窗口（找不到则忽略——close 已先行清理）。
fn refresh_from_container(cache: &SharedWindowCache, container: &serde_json::Value) {
    let Some(native) = container.get("id").and_then(serde_json::Value::as_u64) else {
        return;
    };
    let mut windows = cache.write();
    for w in windows.iter_mut() {
        if w.id.native_id == native.to_string() {
            let geo = container_geometry(container);
            w.geometry = geo;
            w.frame_geometry = container.get("deco_rect").map(|_| geo).unwrap_or(geo);
            if let Some(title) = container.get("name").and_then(serde_json::Value::as_str) {
                w.title = title.to_string();
            }
        }
    }
}

fn current_window(cache: &SharedWindowCache, id: &WindowId) -> Option<WindowInfo> {
    cache.read().iter().find(|w| &w.id == id).cloned()
}

fn send(tx: &tokio::sync::mpsc::UnboundedSender<DesktopEvent>, event: DesktopEvent) {
    // 无订阅者时发送失败属正常（fan-out 未建立），静默丢弃。
    let _ = tx.send(event);
}

/// 容器 geometry 字段 → [`Rect`]。
fn container_geometry(container: &serde_json::Value) -> Rect {
    rect_of(container.get("geometry"))
}

/// workspace 事件顶层字段 → [`agent_shell_core::types::WorkspaceInfo`] 最小形。
fn parse_workspace_info(
    event: &serde_json::Value,
) -> Option<agent_shell_core::types::WorkspaceInfo> {
    let name = event
        .get("current")
        .and_then(|c| c.get("name"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| event.get("name").and_then(serde_json::Value::as_str))?
        .to_string();
    Some(agent_shell_core::types::WorkspaceInfo {
        id: WorkspaceId {
            native_id: name.clone(),
            de_type: DesktopEnvironment::Sway,
        },
        number: event
            .get("current")
            .and_then(|c| c.get("num"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32,
        name,
        // 必设 focused=true，empty/move 等非激活语义事件下为 false 或缺省。
        is_active: event
            .get("current")
            .and_then(|c| c.get("focused"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        monitor_ids: Vec::new(),
        window_ids: Vec::new(),
    })
}

/// tiling/floating 容器 JSON → [`WindowInfo`]。
///
/// 仅处理真实应用窗口（`app_id` 或 `window` 属性存在）；纯容器节点
/// （split 构造、workspace 节点）跳过。
pub fn parse_window_info(container: &serde_json::Value) -> Option<WindowInfo> {
    let is_window = container.get("app_id").is_some() || container.get("window").is_some();
    if !is_window {
        return None;
    }
    let frame = rect_of(container.get("rect"));
    let geometry = container_geometry(container);
    let states = states_of(container);
    let id = container.get("id").and_then(serde_json::Value::as_u64)?;
    Some(WindowInfo {
        id: WindowId {
            native_id: id.to_string(),
            de_type: DesktopEnvironment::Sway,
        },
        title: container
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        app_id: container
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                container
                    .get("window_properties")
                    .and_then(|p| p.get("class"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or_default()
            .to_string(),
        geometry,
        frame_geometry: frame,
        pid: container
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .map(|p| p as u32),
        states,
        workspace_id: container
            .get("workspace")
            .and_then(|w| {
                w.as_str()
                    .or_else(|| w.get("name").and_then(serde_json::Value::as_str))
            })
            .map(|n| WorkspaceId {
                native_id: n.to_string(),
                de_type: DesktopEnvironment::Sway,
            }),
        monitor_id: container
            .get("output")
            .and_then(serde_json::Value::as_str)
            .map(|n| agent_shell_core::types::MonitorId {
                native_id: n.to_string(),
                de_type: DesktopEnvironment::Sway,
            }),
        stacking_order: container
            .get("focus")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.len() as u32)
            .unwrap_or(0),
        desktop_file: None,
        window_type: WindowType::Normal,
        icon_geometry: None,
        keep_above: false,
    })
}

/// x/y/width/height 形状的对象 → [`Rect`]。
fn rect_of(v: Option<&serde_json::Value>) -> Rect {
    let Some(v) = v else {
        return Rect::default();
    };
    Rect {
        x: num_i32(v.get("x")),
        y: num_i32(v.get("y")),
        width: num_i32(v.get("width")),
        height: num_i32(v.get("height")),
    }
}

/// 容器几何优先级：rect（含装饰外框）为主，geometry 为内容区域。
/// 本层统一取 rect 作为 frame、geometry 作为内容；无 decoration 时两者一致。
fn states_of(container: &serde_json::Value) -> Vec<WindowState> {
    let mut states = Vec::new();
    if container
        .get("visible")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        states.push(WindowState::Hidden);
    }
    if container
        .get("focused")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        // sway `focused==true` 是焦点窗口的唯一可靠标记；映射为 Normal
        // 态供 get_active_window 在 GET_TREE 快照路径上筛选（事件路径下
        // set_focused 同样产 Normal，语义一致）。
        states.push(WindowState::Normal);
    }
    for (key, state) in [
        ("fullscreen_mode", WindowState::FullScreen),
        ("maximized", WindowState::Maximized),
    ] {
        let on = match container.get(key).and_then(serde_json::Value::as_i64) {
            Some(n) => n > 0,
            None => container
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        };
        if on {
            states.push(state);
        }
    }
    states
}

fn num_i32(v: Option<&serde_json::Value>) -> i32 {
    v.and_then(serde_json::Value::as_i64).unwrap_or(0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW_CONTAINER: &str = r#"{
        "id": 42,
        "name": "Editor — main.rs",
        "app_id": "org.gnome.TextEditor",
        "pid": 1234,
        "focused": false,
        "visible": true,
        "fullscreen_mode": 0,
        "layout": "con",
        "workspace": "2",
        "output": "HEADLESS-1",
        "rect": {"x": 10, "y": 20, "width": 800, "height": 600},
        "geometry": {"x": 12, "y": 22, "width": 796, "height": 596}
    }"#;

    #[test]
    fn parses_real_window_container() {
        let c: serde_json::Value = serde_json::from_str(WINDOW_CONTAINER).unwrap();
        let w = parse_window_info(&c).expect("window");
        assert_eq!(w.id.native_id, "42");
        assert_eq!(w.app_id, "org.gnome.TextEditor");
        assert_eq!(w.frame_geometry.width, 800); // rect = 含装饰外框
        assert_eq!(w.geometry.width, 796); // geometry = 内容区域
        assert_eq!(w.pid, Some(1234));
        assert_eq!(w.workspace_id.as_ref().unwrap().native_id, "2");
    }

    #[test]
    fn skips_pure_container_nodes() {
        let split: serde_json::Value =
            serde_json::from_str(r#"{"id": 1, "layout": "splith"}"#).unwrap();
        assert!(parse_window_info(&split).is_none());
    }

    #[test]
    fn fullscreen_state_parsed_from_numeric_field() {
        let c: serde_json::Value = serde_json::from_str(WINDOW_CONTAINER).unwrap();
        let mut c = c;
        c["fullscreen_mode"] = serde_json::json!(1);
        let w = parse_window_info(&c).unwrap();
        assert!(w.states.contains(&WindowState::FullScreen));
    }

    #[test]
    fn window_close_event_removes_from_cache() {
        // 真实 sway 帧：payload 无 `type` 字段，分发依据报文头 reply_type
        // （EVENT_WINDOW = 0x80000003）。
        let cache: SharedWindowCache = Arc::new(RwLock::new(vec![]));
        let c: serde_json::Value = serde_json::from_str(WINDOW_CONTAINER).unwrap();
        cache.write().push(parse_window_info(&c).unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let frame: serde_json::Value =
            serde_json::from_str(r#"{"change": "close", "container": {"id": 42}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        assert!(cache.read().is_empty());
    }

    #[test]
    fn window_new_event_appends_to_cache_and_emits() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(vec![]));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value = serde_json::from_str(&format!(
            r#"{{"change": "new", "container": {WINDOW_CONTAINER}}}"#
        ))
        .unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        assert_eq!(cache.read().len(), 1);
        assert!(matches!(
            rx.try_recv().unwrap(),
            DesktopEvent::WindowOpened { .. }
        ));
    }

    #[test]
    fn non_event_frame_is_ignored() {
        // 报文头不带 EVENT_MASK（如 SUBSCRIBE 回执 reply_type=0）应被忽略。
        let cache: SharedWindowCache = Arc::new(RwLock::new(vec![]));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value = serde_json::from_str(r#"{"success": true}"#).unwrap();
        pump_frame(0, &frame, &cache, &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn workspace_init_event_emits_workspace_changed() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(vec![]));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value = serde_json::from_str(
            r#"{"change": "init", "current": {"name": "3", "num": 3, "focused": true}}"#,
        )
        .unwrap();
        pump_frame(crate::ipc::EVENT_WORKSPACE, &frame, &cache, &tx);
        assert!(matches!(
            rx.try_recv().unwrap(),
            DesktopEvent::WorkspaceChanged { .. }
        ));
    }
    fn window_container(id: u64) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": "win",
            "app_id": "app",
            "pid": 77,
            "visible": true,
            "rect": {"x": 1, "y": 2, "width": 3, "height": 4},
            "geometry": {"x": 1, "y": 2, "width": 3, "height": 4}
        })
    }

    fn cache_with(id: u64) -> SharedWindowCache {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        cache
            .write()
            .push(parse_window_info(&window_container(id)).unwrap());
        cache
    }

    #[test]
    fn parse_window_info_falls_back_to_x11_class_and_object_workspace() {
        let c: serde_json::Value = serde_json::from_str(
            r#"{"id": 7, "app_id": null, "window": 99, "pid": 12,
                "name": "xterm",
                "window_properties": {"class": "XTerm"},
                "workspace": {"name": "3"},
                "output": "DP-1",
                "focus": ["a", "b", "c"],
                "rect": {"x": 5, "y": 6, "width": 700, "height": 500}}"#,
        )
        .unwrap();
        let w = parse_window_info(&c).expect("X11 window");
        assert_eq!(w.app_id, "XTerm");
        assert_eq!(w.pid, Some(12));
        assert_eq!(w.workspace_id.unwrap().native_id, "3");
        assert_eq!(w.monitor_id.unwrap().native_id, "DP-1");
        assert_eq!(w.stacking_order, 3);
        assert_eq!(w.frame_geometry.width, 700);
        // 无 geometry 字段时内容几何归零（rect 仅作外框）。
        assert_eq!(w.geometry, Rect::default());
    }

    #[test]
    fn parse_window_info_requires_numeric_id_even_with_app_id() {
        let c: serde_json::Value =
            serde_json::from_str(r#"{"app_id": "foot", "name": "no id"}"#).unwrap();
        assert!(parse_window_info(&c).is_none());
    }

    #[test]
    fn states_of_maps_visibility_focus_and_maximize_flags() {
        let hidden: serde_json::Value = serde_json::from_str(
            r#"{"id": 1, "app_id": "a", "visible": false, "focused": true,
                "fullscreen_mode": 2, "maximized": true}"#,
        )
        .unwrap();
        let states = states_of(&hidden);
        assert!(states.contains(&WindowState::Hidden));
        assert!(states.contains(&WindowState::Normal));
        assert!(states.contains(&WindowState::FullScreen));
        assert!(states.contains(&WindowState::Maximized));

        // maximized 用数值 0 表示未最大化；fullscreen_mode 0 同理。
        let plain: serde_json::Value =
            serde_json::from_str(r#"{"maximized": 0, "fullscreen_mode": 0}"#).unwrap();
        assert!(states_of(&plain).is_empty());
    }

    #[test]
    fn parse_workspace_info_prefers_current_object() {
        let ev: serde_json::Value = serde_json::from_str(
            r#"{"change": "focus",
                "current": {"name": "5", "num": 5, "focused": false},
                "name": "ignored"}"#,
        )
        .unwrap();
        let info = parse_workspace_info(&ev).expect("workspace");
        assert_eq!(info.id.native_id, "5");
        assert_eq!(info.name, "5");
        assert_eq!(info.number, 5);
        assert!(!info.is_active);
    }

    #[test]
    fn parse_workspace_info_falls_back_to_top_level_name_and_defaults() {
        let ev: serde_json::Value = serde_json::from_str(r#"{"name": "scratch"}"#).unwrap();
        let info = parse_workspace_info(&ev).expect("fallback name");
        assert_eq!(info.id.native_id, "scratch");
        assert_eq!(info.number, 0);
        assert!(info.is_active, "missing focused defaults to active");
    }

    #[test]
    fn parse_workspace_info_without_any_name_is_none() {
        let ev: serde_json::Value = serde_json::from_str(r#"{"change": "focus"}"#).unwrap();
        assert!(parse_workspace_info(&ev).is_none());
    }

    #[test]
    fn workspace_empty_event_emits_empty_list_changed() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value =
            serde_json::from_str(r#"{"change": "empty", "current": {"name": "2"}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WORKSPACE, &frame, &cache, &tx);
        match rx.try_recv().expect("event") {
            DesktopEvent::WorkspaceListChanged { workspaces, .. } => {
                assert!(workspaces.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn workspace_unknown_change_and_window_without_change_are_ignored() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ws: serde_json::Value =
            serde_json::from_str(r#"{"change": "move", "current": {"name": "1"}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WORKSPACE, &ws, &cache, &tx);
        let win: serde_json::Value =
            serde_json::from_str(r#"{"container": {"id": 1, "app_id": "a"}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &win, &cache, &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn window_new_without_usable_container_is_ignored() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // 缺 id → 无法定位；缺 app_id/window → 纯容器节点。
        let no_id: serde_json::Value =
            serde_json::from_str(r#"{"change": "new", "container": {"app_id": "a"}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &no_id, &cache, &tx);
        let split: serde_json::Value =
            serde_json::from_str(r#"{"change": "new", "container": {"id": 2}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &split, &cache, &tx);
        assert!(cache.read().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn focus_event_clears_hidden_and_emits_focused_window() {
        let cache = cache_with(42);
        cache.write()[0].states = vec![WindowState::Hidden];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value =
            serde_json::from_str(r#"{"change": "focus", "container": {"id": 42}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        let states = &cache.read()[0].states;
        assert!(!states.contains(&WindowState::Hidden));
        assert!(states.contains(&WindowState::Normal));
        match rx.try_recv().expect("event") {
            DesktopEvent::WindowFocused { info, .. } => {
                assert_eq!(info.id.native_id, "42");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn focus_event_for_uncached_window_emits_nothing() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value =
            serde_json::from_str(r#"{"change": "focus", "container": {"id": 1234}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        assert!(rx.try_recv().is_err());
        assert!(cache.read().is_empty());
    }

    #[test]
    fn move_event_refreshes_geometry_and_emits_moved() {
        let cache = cache_with(42);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value = serde_json::from_str(
            r#"{"change": "move", "container": {"id": 42, "name": "moved",
                "geometry": {"x": 30, "y": 40, "width": 500, "height": 400}}}"#,
        )
        .unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        let cached = cache.read()[0].clone();
        assert_eq!(
            cached.geometry,
            Rect {
                x: 30,
                y: 40,
                width: 500,
                height: 400
            }
        );
        assert_eq!(cached.title, "moved");
        match rx.try_recv().expect("event") {
            DesktopEvent::WindowMoved { id, geometry, .. } => {
                assert_eq!(id.native_id, "42");
                assert_eq!(geometry.width, 500);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn title_event_emits_metadata_with_new_title_and_app_id() {
        let cache = cache_with(42);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value = serde_json::from_str(
            r#"{"change": "title", "container": {"id": 42, "name": "renamed", "app_id": "editor"}}"#,
        )
        .unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        assert_eq!(cache.read()[0].title, "renamed");
        match rx.try_recv().expect("event") {
            DesktopEvent::WindowMetadataChanged {
                id, title, app_id, ..
            } => {
                assert_eq!(id.native_id, "42");
                assert_eq!(title.as_deref(), Some("renamed"));
                assert_eq!(app_id.as_deref(), Some("editor"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn state_only_changes_refresh_cache_without_emitting_event() {
        let cache = cache_with(42);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for change in ["floating_node", "fullscreen_mode", "mark"] {
            let frame: serde_json::Value = serde_json::from_str(&format!(
                r#"{{"change": "{change}", "container": {{"id": 42, "name": "{change}",
                    "geometry": {{"x": 1, "y": 1, "width": 2, "height": 2}}}}}}"#
            ))
            .unwrap();
            pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        }
        assert_eq!(cache.read()[0].title, "mark", "last refresh wins");
        assert!(rx.try_recv().is_err(), "no standalone event variant");
    }

    #[test]
    fn close_event_for_absent_window_still_emits_closed() {
        let cache: SharedWindowCache = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame: serde_json::Value =
            serde_json::from_str(r#"{"change": "close", "container": {"id": 555}}"#).unwrap();
        pump_frame(crate::ipc::EVENT_WINDOW, &frame, &cache, &tx);
        match rx.try_recv().expect("event") {
            DesktopEvent::WindowClosed { id, .. } => assert_eq!(id.native_id, "555"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn refresh_from_container_ignores_missing_id_and_absent_entries() {
        let cache = cache_with(42);
        let no_id: serde_json::Value = serde_json::from_str(r#"{"name": "x"}"#).unwrap();
        refresh_from_container(&cache, &no_id);
        let other: serde_json::Value = serde_json::from_str(r#"{"id": 99, "name": "y"}"#).unwrap();
        refresh_from_container(&cache, &other);
        assert_eq!(cache.read()[0].title, "win");
    }

    #[test]
    fn current_window_returns_clone_for_known_id_only() {
        let cache = cache_with(42);
        let known = WindowId {
            native_id: "42".into(),
            de_type: DesktopEnvironment::Sway,
        };
        let unknown = WindowId {
            native_id: "43".into(),
            de_type: DesktopEnvironment::Sway,
        };
        assert_eq!(current_window(&cache, &known).unwrap().title, "win");
        assert!(current_window(&cache, &unknown).is_none());
    }

    /// 假事件服务端：接受一条 SUBSCRIBE，回执后按序推送事件帧，最后断开。
    async fn spawn_event_server(
        accept_body: &'static str,
        frames: Vec<(u32, &'static str)>,
    ) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shell-sway-events-{}-{seq}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind fake event socket");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept subscribe");
            let (ty, body) = crate::ipc::read_message(&mut stream)
                .await
                .expect("subscribe request");
            assert_eq!(ty, 100, "SUBSCRIBE request type");
            assert_eq!(body, SUBSCRIBED_EVENTS);
            crate::ipc::write_message(&mut stream, crate::ipc::IpcCommand::Subscribe, accept_body)
                .await
                .expect("write subscribe reply");
            for (reply_type, body) in frames {
                let mut frame = Vec::new();
                frame.extend_from_slice(b"i3-ipc");
                frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
                frame.extend_from_slice(&reply_type.to_le_bytes());
                frame.extend_from_slice(body.as_bytes());
                tokio::io::AsyncWriteExt::write_all(&mut stream, &frame)
                    .await
                    .expect("write event frame");
            }
            drop(stream);
        });
        path
    }

    #[tokio::test]
    async fn spawn_streams_frames_into_events_and_cache() {
        let path = spawn_event_server(
            r#"{"success": true}"#,
            vec![
                (
                    crate::ipc::EVENT_WINDOW,
                    r#"{"change":"new","container":{"id":7,"app_id":"foot","name":"term","rect":{"x":0,"y":0,"width":10,"height":10}}}"#,
                ),
                (
                    crate::ipc::EVENT_WORKSPACE,
                    r#"{"change":"focus","current":{"name":"2","num":2,"focused":true}}"#,
                ),
            ],
        )
        .await;
        let ipc = crate::ipc::SwayIpc::with_socket_path(&path);
        let (stream, cache) = SwayEventStream::spawn(&ipc)
            .await
            .expect("spawn event stream");

        let first = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("no hang")
            .expect("first event");
        match first {
            DesktopEvent::WindowOpened { info, .. } => {
                assert_eq!(info.id.native_id, "7");
                assert_eq!(info.app_id, "foot");
            }
            other => panic!("unexpected {other:?}"),
        }
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next_event())
            .await
            .expect("no hang")
            .expect("second event");
        match second {
            DesktopEvent::WorkspaceChanged { info, .. } => {
                assert_eq!(info.id.native_id, "2");
                assert_eq!(info.number, 2);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            cache.read().len(),
            1,
            "new-window frame updates shared cache"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn spawn_rejects_subscription_that_reports_failure() {
        let path = spawn_event_server(r#"{"success": false}"#, Vec::new()).await;
        let ipc = crate::ipc::SwayIpc::with_socket_path(&path);
        let err = match SwayEventStream::spawn(&ipc).await {
            Ok(_) => panic!("rejected subscription must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn spawn_without_server_maps_connect_error() {
        let path = std::env::temp_dir().join("agent-shell-sway-events-missing.sock");
        let _ = std::fs::remove_file(&path);
        let ipc = crate::ipc::SwayIpc::with_socket_path(&path);
        let err = match SwayEventStream::spawn(&ipc).await {
            Ok(_) => panic!("no server must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }
}
