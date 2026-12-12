//! KWin Wayland 原生事件源（设计文档 §18.2，Wayland 会话的事件通道）。
//!
//! KWin 5.x Wayland 会话不注册 `/Scripting` 时，Scripting 长驻事件脚本
//! （`event_monitor.js` 经 `loadScript`）无法启动，`events subscribe` 失败。
//! 本模块改走 `org_kde_plasma_window_management` 协议事件：
//! - `window_with_uuid`（窗口映射）→ [`RawEvent::KWinWindowAdded`]；
//! - `org_kde_plasma_window.unmapped`（窗口卸载）→ [`RawEvent::KWinWindowRemoved`]。
//!
//! 事件队列由独立线程阻塞 dispatch（`blocking_dispatch`），与请求队列分离——
//! window_mgmt 在同一 Wayland 连接上做第二次绑定（「only one client」按
//! wl_client 计，同一客户端多绑定合法，KWin `bind_resource` 仅回发初始状态、
//! 不拒绝第二次绑定），事件流与 on-demand roundtrip 互不干扰。

use std::collections::HashMap;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::WindowId;
use agent_shell_core::DesktopEnvironment;
use async_trait::async_trait;
use event::{EventSource, RawEvent, RawSource};
use futures::stream::BoxStream;
use futures::StreamExt;
use std::sync::Mutex;
use tokio::sync::mpsc;
use wayland_client::globals::GlobalList;
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::OrgKdePlasmaWindow;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::OrgKdePlasmaWindowManagement;

/// window_management 绑定版本区间（get_window_by_uuid 需 v12）。
const WM_MIN: u32 = 12;
const WM_MAX: u32 = 18;

/// 原生事件派发状态：持事件发送端与窗口对象（保活以接收 unmapped）。
///
/// `manager` 保活 window_mgmt 代理——drop 后不再收到 window_with_uuid；
/// `windows` 保活逐窗 `org_kde_plasma_window` 代理——drop 后不再收到 unmapped。
struct WaylandEventState {
    tx: mpsc::UnboundedSender<RawEvent>,
    /// 保活 window_mgmt 代理——drop 后不再收到 window_with_uuid；事件处理走
    /// Dispatch 的 `proxy` 参数，故本字段仅持引用不读取。
    #[allow(dead_code)]
    manager: OrgKdePlasmaWindowManagement,
    windows: HashMap<String, OrgKdePlasmaWindow>,
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for WaylandEventState {
    fn event(
        state: &mut Self,
        manager: &OrgKdePlasmaWindowManagement,
        event: <OrgKdePlasmaWindowManagement as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::Event;
        if let Event::WindowWithUuid { uuid, .. } = event {
            // 建窗口对象以接收 unmapped；保活于 state.windows。
            let win = manager.get_window_by_uuid(uuid.clone(), qh, ());
            state.windows.insert(uuid.clone(), win);
            let _ = state.tx.send(RawEvent::KWinWindowAdded { id: uuid });
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, ()> for WaylandEventState {
    fn event(
        state: &mut Self,
        window: &OrgKdePlasmaWindow,
        event: <OrgKdePlasmaWindow as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::Event;
        if let Event::Unmapped = event {
            let target = window.id();
            let uuid = state
                .windows
                .iter()
                .find(|(_, w)| w.id() == target)
                .map(|(uuid, _)| uuid.clone());
            if let Some(uuid) = uuid {
                state.windows.remove(&uuid);
                let _ = state.tx.send(RawEvent::KWinWindowRemoved { id: uuid });
            }
        }
    }
}

/// 已启动的 Wayland 原生事件监视器：持接收端（一次性取走）与事件线程句柄。
///
/// 事件线程常驻组件生命周期，不设停止旗标——`blocking_dispatch` 阻塞读
/// socket，进程退出时随线程终止。`_thread` 仅用于保持句柄（drop 即 detach）。
pub struct WaylandEventMonitor {
    rx: Option<mpsc::UnboundedReceiver<RawEvent>>,
    _thread: std::thread::JoinHandle<()>,
}

impl WaylandEventMonitor {
    /// 取走一次性接收端（与 EWMH `take_rx` 同款语义）。
    pub(crate) fn take_rx(&mut self) -> Option<mpsc::UnboundedReceiver<RawEvent>> {
        self.rx.take()
    }
}

/// 启动 Wayland 原生事件监视器：绑定 window_mgmt，spawn 事件线程。
///
/// 绑定失败（window_mgmt 未公布 / 版本过低 / 已被其他客户端绑定）返回 Err，
/// 上层回退 Scripting。线程 spawn 后不可失败。
pub(crate) fn spawn_wayland_monitor(
    conn: &Connection,
    globals: &GlobalList,
) -> Result<WaylandEventMonitor> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut queue = conn.new_event_queue::<WaylandEventState>();
    let qh = queue.handle();
    let manager = globals
        .bind::<OrgKdePlasmaWindowManagement, WaylandEventState, ()>(&qh, WM_MIN..=WM_MAX, ())
        .map_err(|e| {
            AgentShellError::BackendUnavailable(format!(
                "wayland event monitor: window_mgmt bind failed: {e}"
            ))
        })?;

    let state = WaylandEventState {
        tx,
        manager,
        windows: HashMap::new(),
    };
    let thread = std::thread::spawn(move || {
        let mut state = state;
        loop {
            if queue.blocking_dispatch(&mut state).is_err() {
                break;
            }
        }
    });
    Ok(WaylandEventMonitor {
        rx: Some(rx),
        _thread: thread,
    })
}

/// KWin Wayland 原生事件的原始事件源（[`RawSource`] 的 Wayland 实现）。
pub struct WaylandRawSource {
    rx: Mutex<Option<mpsc::UnboundedReceiver<RawEvent>>>,
}

impl WaylandRawSource {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<RawEvent>) -> Self {
        Self {
            rx: Mutex::new(Some(rx)),
        }
    }
}

impl RawSource for WaylandRawSource {
    fn source_name(&self) -> &'static str {
        "kwin-wayland-native"
    }

    fn source_kind(&self) -> EventSource {
        EventSource::KWinWayland
    }

    fn events(&self) -> BoxStream<'static, RawEvent> {
        let rx = self
            .rx
            .lock()
            .expect("kwin wayland native raw source lock poisoned")
            .take();
        let Some(rx) = rx else {
            return futures::stream::empty().boxed();
        };
        futures::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|raw| (raw, rx)) },
        )
        .boxed()
    }
}

/// KWin Wayland 原生事件的近似映射流（core [`agent_shell_core::EventStream`]）。
///
/// `subscribe()` 的 Wayland 原生分支消费本流，映射语义与 EWMH/Scripting
/// 对齐：`WindowClosed`（仅需 id）忠实映射，`WindowOpened` 需完整
/// [`WindowInfo`]，本层无 resolver 拿不到，跳过而非伪报为 Closed。
pub struct WaylandEventStream {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<RawEvent>>,
}

impl WaylandEventStream {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<RawEvent>) -> Self {
        Self {
            rx: tokio::sync::Mutex::new(rx),
        }
    }
}

#[async_trait]
impl agent_shell_core::EventStream for WaylandEventStream {
    async fn next_event(&self) -> Option<agent_shell_core::event::DesktopEvent> {
        loop {
            let raw = self.rx.lock().await.recv().await?;
            if let Some(event) = map_raw_to_core(raw) {
                return Some(event);
            }
        }
    }
}

/// [`RawEvent`] → core [`DesktopEvent`]（近似映射，见 [`WaylandEventStream`]）。
///
/// `KWinWindowRemoved` 映射为 `WindowClosed`（仅需 id，可忠实表达）；
/// `KWinWindowAdded` 需要完整 [`WindowInfo`]，本流无 resolver，伪报为
/// `WindowClosed` 会误导消费方移除缓存——跳过。
fn map_raw_to_core(raw: RawEvent) -> Option<agent_shell_core::event::DesktopEvent> {
    let id = match raw {
        RawEvent::KWinWindowRemoved { id } => id,
        _ => return None,
    };
    Some(agent_shell_core::event::DesktopEvent::WindowClosed {
        id: WindowId {
            native_id: id,
            de_type: DesktopEnvironment::KDE,
        },
        source: agent_shell_core::event::EventSource::KWinWayland,
        occurred_at: std::time::Instant::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::event::DesktopEvent;
    use agent_shell_core::EventStream as _;

    /// window_mgmt 绑定版本契约：get_window_by_uuid 需 v12（v12 才可按 uuid
    /// 建窗口对象以接收 unmapped），生成接口上界 v18。二次绑定依赖「同一
    /// wl_client 可多队列绑定」（KWin bind_resource 仅回发初始状态不拒绝）——
    /// 该假设由本常量区间锁定，改窄会让 v16（kwin 5.27.2）枚举失效。
    #[test]
    fn wm_version_range_covers_v12_through_v18() {
        assert_eq!(WM_MIN, 12, "get_window_by_uuid requires v12");
        assert_eq!(WM_MAX, 18, "generated interface upper bound is v18");
        // v16（kwin 5.27.2 公布版本）落在区间内——否则二次绑定失败。
        assert!((WM_MIN..=WM_MAX).contains(&16));
    }

    /// `org_kde_plasma_window.unmapped` 事件映射为 `WindowClosed`（忠实映射：
    /// 该变体仅需 id，与 EWMH/Scripting 近似流口径一致）。
    #[test]
    fn map_window_removed_carries_kde_wayland_source() {
        let evt = map_raw_to_core(RawEvent::KWinWindowRemoved {
            id: "uuid-1".to_string(),
        })
        .expect("KWinWindowRemoved must map");
        match evt {
            DesktopEvent::WindowClosed { id, source, .. } => {
                assert_eq!(id.native_id, "uuid-1");
                assert_eq!(id.de_type, DesktopEnvironment::KDE);
                assert_eq!(source, agent_shell_core::event::EventSource::KWinWayland);
            }
            other => panic!("expected WindowClosed, got {other:?}"),
        }
    }

    /// `KWinWindowAdded` 跳过（需完整 WindowInfo，本流无 resolver，伪报为
    /// Closed 会误导消费方移除缓存）。
    #[test]
    fn map_window_added_is_skipped() {
        assert!(map_raw_to_core(RawEvent::KWinWindowAdded {
            id: "uuid-1".to_string()
        })
        .is_none());
    }

    struct NoopData;

    impl wayland_client::backend::ObjectData for NoopData {
        fn event(
            self: std::sync::Arc<Self>,
            _backend: &wayland_client::backend::Backend,
            _msg: wayland_client::backend::protocol::Message<
                wayland_client::backend::ObjectId,
                std::os::unix::io::OwnedFd,
            >,
        ) -> Option<std::sync::Arc<dyn wayland_client::backend::ObjectData>> {
            None
        }

        fn destroyed(&self, _id: wayland_client::backend::ObjectId) {}
    }

    /// socketpair 上的 window_mgmt 句柄（无需真实合成器）。
    fn fake_manager() -> (
        Connection,
        OrgKdePlasmaWindowManagement,
        QueueHandle<WaylandEventState>,
        wayland_client::EventQueue<WaylandEventState>,
    ) {
        let (client, server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        std::mem::forget(server);
        let conn = Connection::from_socket(client).expect("connection");
        let queue = conn.new_event_queue::<WaylandEventState>();
        let qh = queue.handle();
        let registry: wayland_client::protocol::wl_registry::WlRegistry = conn
            .display()
            .send_constructor(
                wayland_client::protocol::wl_display::Request::GetRegistry {},
                std::sync::Arc::new(NoopData),
            )
            .expect("registry");
        let manager =
            registry.bind::<OrgKdePlasmaWindowManagement, (), WaylandEventState>(1, 18, &qh, ());
        (conn, manager, qh, queue)
    }

    /// `window_with_uuid` → KWinWindowAdded 并保活窗口对象；窗口 `unmapped`
    /// → KWinWindowRemoved 并移除保活；未知窗口的 unmapped 不产出事件。
    #[test]
    fn dispatch_maps_window_lifecycle_events() {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::Event as WindowEvent;
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::Event as ManagerEvent;

        let (conn, manager, qh, _queue) = fake_manager();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = WaylandEventState {
            tx,
            manager: manager.clone(),
            windows: HashMap::new(),
        };

        <WaylandEventState as Dispatch<OrgKdePlasmaWindowManagement, ()>>::event(
            &mut state,
            &manager,
            ManagerEvent::WindowWithUuid {
                id: 7,
                uuid: "u-1".to_string(),
            },
            &(),
            &conn,
            &qh,
        );
        assert!(state.windows.contains_key("u-1"));
        match rx.try_recv().expect("window added event") {
            RawEvent::KWinWindowAdded { id } => assert_eq!(id, "u-1"),
            other => panic!("unexpected event: {other:?}"),
        }

        let window = state.windows.get("u-1").expect("window proxy").clone();
        <WaylandEventState as Dispatch<OrgKdePlasmaWindow, ()>>::event(
            &mut state,
            &window,
            WindowEvent::Unmapped,
            &(),
            &conn,
            &qh,
        );
        assert!(!state.windows.contains_key("u-1"));
        match rx.try_recv().expect("window removed event") {
            RawEvent::KWinWindowRemoved { id } => assert_eq!(id, "u-1"),
            other => panic!("unexpected event: {other:?}"),
        }

        // 已移除（未知）窗口的 unmapped：不产出重复移除事件。
        <WaylandEventState as Dispatch<OrgKdePlasmaWindow, ()>>::event(
            &mut state,
            &window,
            WindowEvent::Unmapped,
            &(),
            &conn,
            &qh,
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn raw_source_yields_once_then_empty() {
        use futures::StreamExt as _;

        let (tx, rx) = mpsc::unbounded_channel();
        let source = WaylandRawSource::new(rx);
        assert_eq!(source.source_name(), "kwin-wayland-native");
        assert_eq!(source.source_kind(), EventSource::KWinWayland);
        let mut events = source.events();
        tx.send(RawEvent::KWinWindowRemoved {
            id: "u-9".to_string(),
        })
        .expect("send");
        match events.next().await.expect("raw event") {
            RawEvent::KWinWindowRemoved { id } => assert_eq!(id, "u-9"),
            other => panic!("unexpected event: {other:?}"),
        }
        drop(tx);
        assert!(events.next().await.is_none());
        // 二次取流为空（一次性语义）。
        assert!(source.events().next().await.is_none());
    }

    #[tokio::test]
    async fn event_stream_skips_added_and_maps_removed() {
        let (tx, rx) = mpsc::unbounded_channel();
        let stream = WaylandEventStream::new(rx);
        tx.send(RawEvent::KWinWindowAdded {
            id: "u-1".to_string(),
        })
        .expect("send");
        tx.send(RawEvent::KWinWindowRemoved {
            id: "u-2".to_string(),
        })
        .expect("send");
        let evt = stream.next_event().await.expect("removed maps");
        match evt {
            DesktopEvent::WindowClosed { id, source, .. } => {
                assert_eq!(id.native_id, "u-2");
                assert_eq!(source, agent_shell_core::event::EventSource::KWinWayland);
            }
            other => panic!("expected WindowClosed, got {other:?}"),
        }
        drop(tx);
        assert!(stream.next_event().await.is_none());
    }

    #[test]
    fn monitor_take_rx_is_one_shot() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut monitor = WaylandEventMonitor {
            rx: Some(rx),
            _thread: std::thread::spawn(|| {}),
        };
        assert!(monitor.take_rx().is_some());
        assert!(monitor.take_rx().is_none());
        drop(tx);
    }
}
