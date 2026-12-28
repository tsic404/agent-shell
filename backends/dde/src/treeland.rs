//! Treeland Wayland 协议客户端（C-035 / C-036）。
//!
//! DDE v25 Wayland 的唯一支持通道。`treeland_foreign_toplevel_manager_v1`
//! （v2）承载窗口列举、聚焦、最小化、还原、最大化与关闭；`wl_seat` 仅用于
//! 聚焦；`treeland_window_management_v1`（v1）是桌面显隐辅助协议，不是窗口
//! 通道就绪前提。协议事件（pid/title/app_id/identifier/state）按 `done`
//! 原子提交到共享缓存，窗口操作以状态读回或窗口消失判成功。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::{DesktopEvent, EventSource, EventStream};
use agent_shell_core::types::{
    DesktopEnvironment, Rect, WindowId, WindowInfo, WindowState, WindowType,
};
use agent_shell_displayserver_wayland::WaylandDisplayServer;

use crate::protocol_gen::client::treeland_foreign_toplevel_handle_v1::{
    Event as ToplevelEvent, TreelandForeignToplevelHandleV1,
};
use crate::protocol_gen::client::treeland_foreign_toplevel_manager_v1::{
    Event as ManagerEvent, TreelandForeignToplevelManagerV1, EVT_TOPLEVEL_OPCODE,
};
use crate::protocol_gen::client::treeland_window_management_v1::{
    Event as WindowManagementEvent, TreelandWindowManagementV1,
};

/// treeland_foreign_toplevel_handle_v1 State 枚举的语义重导出别名。
pub use crate::protocol_gen::client::treeland_foreign_toplevel_handle_v1::State as ToplevelState;

/// 必需窗口通道协议（C-035）。
pub const FOREIGN_TOPLEVEL_INTERFACE: &str = "treeland_foreign_toplevel_manager_v1";
/// 辅助桌面显隐协议（C-036）。
pub const WINDOW_MANAGEMENT_INTERFACE: &str = "treeland_window_management_v1";
/// 聚焦所需 seat 接口。
pub const SEAT_INTERFACE: &str = "wl_seat";

/// Treeland 窗口通道的协议版本区间（C-036：最低 2、最高 2）。
const FOREIGN_TOPLEVEL_VERSION: u32 = 2;
/// 辅助桌面显隐协议版本（C-036：最低 1、最高 1）。
const WINDOW_MANAGEMENT_VERSION: u32 = 1;
/// wl_seat 仅作 activate 参数，绑最低 v1。
const SEAT_VERSION: u32 = 1;

/// 单个 toplevel 的已提交信息（`done` 后对外可见）。
#[derive(Clone, Debug, Default)]
pub struct ToplevelInfo {
    pub(crate) title: String,
    pub(crate) app_id: String,
    pub(crate) pid: Option<u32>,
    pub(crate) identifier: Option<u32>,
    /// state 事件原始 u8 数组（对应 State 枚举值）。
    pub(crate) state_bytes: Vec<u8>,
    /// wayland 对象 id（identifier 缺失时的稳定后备标识）。
    object_id: String,
    /// 是否已收到首个 `done`（未 done 的初始状态不对外列出）。
    announced: bool,
}

impl ToplevelInfo {
    pub(crate) fn is_maximized(&self) -> bool {
        self.state_bytes.contains(&(ToplevelState::Maximized as u8))
    }
    pub(crate) fn is_minimized(&self) -> bool {
        self.state_bytes.contains(&(ToplevelState::Minimized as u8))
    }
    pub(crate) fn is_activated(&self) -> bool {
        self.state_bytes.contains(&(ToplevelState::Activated as u8))
    }
    fn is_fullscreen(&self) -> bool {
        self.state_bytes
            .contains(&(ToplevelState::Fullscreen as u8))
    }
    fn native_id(&self) -> String {
        self.identifier
            .map(|id| id.to_string())
            .unwrap_or_else(|| self.object_id.clone())
    }
}

/// `done` 前暂存的属性更新（同一 handle 的多条事件原子提交）。
#[derive(Clone, Debug, Default)]
struct PendingToplevel {
    title: Option<String>,
    app_id: Option<String>,
    pid: Option<u32>,
    identifier: Option<u32>,
    state_bytes: Option<Vec<u8>>,
}

type ToplevelCache = Arc<Mutex<HashMap<u32, (TreelandForeignToplevelHandleV1, ToplevelInfo)>>>;
type PendingCache = Arc<Mutex<HashMap<u32, PendingToplevel>>>;

/// Treeland 派发状态：聚合 toplevel 事件到共享缓存。
///
/// 字段全为 Arc，clone 为浅拷贝——队列派发与组件读取指向同一份缓存。
#[derive(Clone, Debug)]
pub struct TreelandState {
    toplevels: ToplevelCache,
    pending: PendingCache,
}

impl TreelandState {
    fn new() -> Self {
        Self {
            toplevels: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn snapshot(&self) -> Vec<(TreelandForeignToplevelHandleV1, ToplevelInfo)> {
        let cache = self.toplevels.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<_> = cache
            .values()
            .filter(|(_, info)| info.announced)
            .map(|(handle, info)| (handle.clone(), info.clone()))
            .collect();
        out.sort_by_key(|(_, info)| info.object_id.clone());
        out
    }

    fn find_handle(&self, native_id: &str) -> Option<TreelandForeignToplevelHandleV1> {
        self.toplevels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .find(|(_, info)| {
                info.announced && (info.native_id() == native_id || info.object_id == native_id)
            })
            .map(|(handle, _)| handle.clone())
    }

    fn find_info(&self, native_id: &str) -> Option<ToplevelInfo> {
        self.toplevels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .find(|(_, info)| {
                info.announced && (info.native_id() == native_id || info.object_id == native_id)
            })
            .map(|(_, info)| info.clone())
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for TreelandState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for TreelandState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<TreelandWindowManagementV1, ()> for TreelandState {
    fn event(
        _: &mut Self,
        _: &TreelandWindowManagementV1,
        _: WindowManagementEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<TreelandForeignToplevelManagerV1, ()> for TreelandState {
    event_created_child!(TreelandState, TreelandForeignToplevelManagerV1, [
        EVT_TOPLEVEL_OPCODE => (TreelandForeignToplevelHandleV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &TreelandForeignToplevelManagerV1,
        event: ManagerEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ManagerEvent::Toplevel { toplevel } => {
                let id = toplevel.id();
                let numeric_id = id.protocol_id();
                let object_id = format!("toplevel-{numeric_id}");
                state
                    .toplevels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(
                        numeric_id,
                        (
                            toplevel,
                            ToplevelInfo {
                                object_id,
                                ..Default::default()
                            },
                        ),
                    );
            }
            ManagerEvent::Finished => {
                state
                    .toplevels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
            }
        }
    }
}

impl Dispatch<TreelandForeignToplevelHandleV1, ()> for TreelandState {
    fn event(
        state: &mut Self,
        handle: &TreelandForeignToplevelHandleV1,
        event: ToplevelEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let numeric_id = handle.id().protocol_id();
        match event {
            ToplevelEvent::Pid { pid } => {
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(numeric_id)
                    .or_default()
                    .pid = Some(pid);
            }
            ToplevelEvent::Title { title } => {
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(numeric_id)
                    .or_default()
                    .title = Some(title);
            }
            ToplevelEvent::AppId { app_id } => {
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(numeric_id)
                    .or_default()
                    .app_id = Some(app_id);
            }
            ToplevelEvent::Identifier { identifier } => {
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(numeric_id)
                    .or_default()
                    .identifier = Some(identifier);
            }
            ToplevelEvent::State { state: bytes } => {
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(numeric_id)
                    .or_default()
                    .state_bytes = Some(bytes);
            }
            ToplevelEvent::Done => {
                let pending = state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&numeric_id);
                if let Some(pending) = pending {
                    let mut cache = state.toplevels.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some((_, info)) = cache.get_mut(&numeric_id) {
                        if let Some(title) = pending.title {
                            info.title = title;
                        }
                        if let Some(app_id) = pending.app_id {
                            info.app_id = app_id;
                        }
                        if let Some(pid) = pending.pid {
                            info.pid = Some(pid);
                        }
                        if let Some(identifier) = pending.identifier {
                            info.identifier = Some(identifier);
                        }
                        if let Some(state_bytes) = pending.state_bytes {
                            info.state_bytes = state_bytes;
                        }
                        info.announced = true;
                    }
                }
            }
            ToplevelEvent::Closed => {
                state
                    .toplevels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&numeric_id);
                state
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&numeric_id);
                handle.destroy();
            }
            ToplevelEvent::OutputEnter { .. }
            | ToplevelEvent::OutputLeave { .. }
            | ToplevelEvent::Parent { .. } => {}
        }
    }
}

/// Treeland 协议绑定集合（C-036）。
///
/// 必需窗口通道、seat 与辅助桌面显隐协议各自记录绑定失败；窗口通道是否就绪
/// 只由 [`foreign_toplevel`](Self::foreign_toplevel) 决定。
#[derive(Clone)]
pub struct TreelandBindings {
    queue: Arc<Mutex<Option<EventQueue<TreelandState>>>>,
    state: TreelandState,
    /// 外部窗口管理（必需窗口通道）。
    pub foreign_toplevel: Option<TreelandForeignToplevelManagerV1>,
    /// 桌面显隐控制（辅助协议，不是窗口槽就绪前提）。
    pub window_management: Option<TreelandWindowManagementV1>,
    /// 聚焦所需同一会话 seat。
    pub seat: Option<WlSeat>,
    bind_failures: Vec<(&'static str, String)>,
}

impl std::fmt::Debug for TreelandBindings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreelandBindings")
            .field("foreign_toplevel", &self.foreign_toplevel.is_some())
            .field("window_management", &self.window_management.is_some())
            .field("seat", &self.seat.is_some())
            .field("bind_failures", &self.bind_failures)
            .finish()
    }
}

impl TreelandBindings {
    /// 测试专用构造（doctor_line 格式测试用）。
    #[cfg(test)]
    fn for_doctor_test(failures: Vec<(&'static str, String)>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(None)),
            state: TreelandState::new(),
            foreign_toplevel: None,
            window_management: None,
            seat: None,
            bind_failures: failures,
        }
    }

    /// 按接口名与版本区间绑定 Treeland 通道；绑定失败不抛异常，记入失败列表。
    pub fn probe(wl: &WaylandDisplayServer) -> Result<Self> {
        let globals = wl.globals();
        let state = TreelandState::new();
        let mut dispatch = state.clone();
        let mut queue = wl.connection().new_event_queue::<TreelandState>();
        let qh = &queue.handle();

        let mut bind_failures: Vec<(&'static str, String)> = Vec::new();

        let foreign_toplevel = match globals.bind::<TreelandForeignToplevelManagerV1, _, _>(
            qh,
            FOREIGN_TOPLEVEL_VERSION..=FOREIGN_TOPLEVEL_VERSION,
            (),
        ) {
            Ok(manager) => Some(manager),
            Err(e) => {
                tracing::info!("treeland foreign-toplevel not bound: {e}");
                bind_failures.push((FOREIGN_TOPLEVEL_INTERFACE, e.to_string()));
                None
            }
        };
        let window_management = match globals.bind::<TreelandWindowManagementV1, _, _>(
            qh,
            WINDOW_MANAGEMENT_VERSION..=WINDOW_MANAGEMENT_VERSION,
            (),
        ) {
            Ok(manager) => Some(manager),
            Err(e) => {
                tracing::info!("treeland window-management not bound: {e}");
                bind_failures.push((WINDOW_MANAGEMENT_INTERFACE, e.to_string()));
                None
            }
        };
        let seat = match globals.bind::<WlSeat, _, _>(qh, SEAT_VERSION..=SEAT_VERSION, ()) {
            Ok(seat) => Some(seat),
            Err(e) => {
                tracing::info!("treeland wl_seat not bound: {e}");
                bind_failures.push((SEAT_INTERFACE, e.to_string()));
                None
            }
        };

        // 两次 roundtrip：第一次确认 bind，第二次收集初始 toplevel 事件。
        queue
            .roundtrip(&mut dispatch)
            .map_err(|e| AgentShellError::BackendUnavailable(format!("treeland roundtrip: {e}")))?;
        queue
            .roundtrip(&mut dispatch)
            .map_err(|e| AgentShellError::BackendUnavailable(format!("treeland roundtrip: {e}")))?;

        Ok(Self {
            queue: Arc::new(Mutex::new(Some(queue))),
            state,
            foreign_toplevel,
            window_management,
            seat,
            bind_failures,
        })
    }

    /// 刷新事件缓存（roundtrip 收集 toplevel state/done 事件）。
    ///
    /// roundtrip 是阻塞 IO，移入阻塞线程避免卡住 async worker。
    pub async fn refresh(&self) -> Result<()> {
        let queue = Arc::clone(&self.queue);
        let mut dispatch = self.state.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
            let Some(queue) = guard.as_mut() else {
                return Ok(());
            };
            queue.roundtrip(&mut dispatch).map_err(|e| {
                AgentShellError::BackendUnavailable(format!("treeland roundtrip: {e}"))
            })?;
            Ok(())
        })
        .await
        .map_err(|e| {
            AgentShellError::Other(format!("treeland refresh blocking task join: {e}").into())
        })?
    }

    /// 同步 roundtrip（请求发送后的即时读回，测试与内部复用）。
    pub fn flush_queue(&self) -> Result<()> {
        let mut guard = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        let Some(queue) = guard.as_mut() else {
            return Ok(());
        };
        let mut dispatch = self.state.clone();
        queue
            .roundtrip(&mut dispatch)
            .map_err(|e| AgentShellError::BackendUnavailable(format!("treeland roundtrip: {e}")))?;
        Ok(())
    }

    /// 当前已提交的 toplevel 快照（按对象 id 稳定排序）。
    pub fn snapshot(&self) -> Vec<(TreelandForeignToplevelHandleV1, ToplevelInfo)> {
        self.state.snapshot()
    }

    /// 按 native_id 查找 handle（写操作用）。
    pub fn find_handle(&self, native_id: &str) -> Option<TreelandForeignToplevelHandleV1> {
        self.state.find_handle(native_id)
    }

    /// 按 native_id 读取已提交信息（状态读回用）。
    pub fn find_info(&self, native_id: &str) -> Option<ToplevelInfo> {
        self.state.find_info(native_id)
    }

    /// 绑定失败明细（doctor 报告）。
    pub fn bind_failures(&self) -> &[(&'static str, String)] {
        &self.bind_failures
    }

    /// 已绑定 Treeland 协议计数（doctor「N/2」）。
    pub fn bound_count(&self) -> usize {
        usize::from(self.foreign_toplevel.is_some()) + usize::from(self.window_management.is_some())
    }

    /// 必需窗口通道协议失败根因（含接口名）。
    pub fn required_protocol_failure(&self) -> String {
        self.failure_for(FOREIGN_TOPLEVEL_INTERFACE)
            .unwrap_or_else(|| format!("{FOREIGN_TOPLEVEL_INTERFACE}: not bound"))
    }

    /// `wl_seat` 绑定失败根因。
    pub fn seat_failure(&self) -> Option<String> {
        self.failure_for(SEAT_INTERFACE)
    }

    /// 辅助桌面显隐协议绑定失败根因。
    pub fn auxiliary_failure(&self) -> Option<String> {
        self.failure_for(WINDOW_MANAGEMENT_INTERFACE)
    }

    fn failure_for(&self, interface: &str) -> Option<String> {
        self.bind_failures
            .iter()
            .find(|(name, _)| *name == interface)
            .map(|(name, error)| format!("{name}: {error}"))
    }

    /// 窗口通道是否就绪（仅由必需协议决定）。
    pub fn window_channel_ready(&self) -> bool {
        self.foreign_toplevel.is_some()
    }

    /// 健康诊断列表（空 = Healthy）。
    pub fn degraded_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if !self.window_channel_ready() {
            reasons.push(format!(
                "treeland window channel unavailable: {}",
                self.required_protocol_failure()
            ));
            return reasons;
        }
        if self.seat.is_none() {
            reasons.push(format!(
                "focus unavailable: {}",
                self.seat_failure()
                    .unwrap_or_else(|| format!("{SEAT_INTERFACE}: not bound"))
            ));
        }
        if self.window_management.is_none() {
            reasons.push(format!(
                "auxiliary {WINDOW_MANAGEMENT_INTERFACE} unavailable: {}",
                self.auxiliary_failure()
                    .unwrap_or_else(|| format!("{WINDOW_MANAGEMENT_INTERFACE}: not bound"))
            ));
        }
        reasons
    }
}

/// 窗口操作集（对指定 toplevel handle 发请求）。
pub struct ToplevelOps<'a> {
    handle: &'a TreelandForeignToplevelHandleV1,
}

impl<'a> ToplevelOps<'a> {
    /// 由既有 handle 构造。
    pub fn new(handle: &'a TreelandForeignToplevelHandleV1) -> Self {
        Self { handle }
    }

    /// 聚焦窗口（activate(seat)）。
    pub fn activate(&self, seat: &WlSeat) {
        self.handle.activate(seat);
    }

    /// 关闭窗口。
    pub fn close(&self) {
        self.handle.close();
    }

    /// 最大化(true)/还原(false)。
    pub fn set_maximized(&self, maximized: bool) {
        if maximized {
            self.handle.set_maximized();
        } else {
            self.handle.unset_maximized();
        }
    }

    /// 最小化(true)/还原(false)。
    pub fn set_minimized(&self, minimized: bool) {
        if minimized {
            self.handle.set_minimized();
        } else {
            self.handle.unset_minimized();
        }
    }

    /// 全屏(true)/还原(false)；output 传 None 由 compositor 决定。
    pub fn set_fullscreen(
        &self,
        fullscreen: bool,
        output: Option<&wayland_client::protocol::wl_output::WlOutput>,
    ) {
        if fullscreen {
            self.handle.set_fullscreen(output);
        } else {
            self.handle.unset_fullscreen();
        }
    }
}

/// 将已提交的 Treeland toplevel 投影为 [`WindowInfo`]（C-010 / C-035）。
///
/// 协议未提供的几何、工作区、层叠序、窗口类型与置顶字段保持占位默认值，
/// 由 daemon 按窗口列表投影置为 `null`；进程字段直接透传协议 `pid`，
/// 协议未提供时为 `None`（输出 `null`），不得用 `0` 伪造（C-010/C-035）。
pub(crate) fn to_window_info(info: &ToplevelInfo, stacking_order: u32) -> WindowInfo {
    let mut states = Vec::new();
    if info.is_minimized() {
        states.push(WindowState::Minimized);
    }
    if info.is_maximized() {
        states.push(WindowState::Maximized);
    }
    if info.is_fullscreen() {
        states.push(WindowState::FullScreen);
    }
    if states.is_empty() {
        states.push(WindowState::Normal);
    }

    WindowInfo {
        id: WindowId {
            native_id: info.native_id(),
            de_type: DesktopEnvironment::DDE,
        },
        title: info.title.clone(),
        app_id: info.app_id.clone(),
        pid: info.pid,
        geometry: Rect::default(),
        frame_geometry: Rect::default(),
        states,
        workspace_id: None,
        monitor_id: None,
        stacking_order,
        desktop_file: None,
        window_type: WindowType::Normal,
        icon_geometry: None,
        keep_above: false,
    }
}

/// Treeland 事件流：每次读取做一次 roundtrip，把缓存差异归一化为 [`DesktopEvent`]。
pub struct TreelandEventStream {
    bindings: TreelandBindings,
    seen: Mutex<HashMap<String, ToplevelInfo>>,
}

impl TreelandEventStream {
    pub(crate) fn new(bindings: TreelandBindings) -> Self {
        let mut seen = HashMap::new();
        for (_, info) in bindings.snapshot() {
            seen.insert(info.native_id(), info);
        }
        Self {
            bindings,
            seen: Mutex::new(seen),
        }
    }
}

#[async_trait::async_trait]
impl EventStream for TreelandEventStream {
    async fn next_event(&self) -> Option<DesktopEvent> {
        self.bindings.refresh().await.ok()?;
        let snapshot = self.bindings.snapshot();
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let mut current: HashMap<String, ToplevelInfo> = HashMap::new();
        for (_, info) in &snapshot {
            current.insert(info.native_id(), info.clone());
        }

        // 关闭优先：缓存中消失的窗口发 WindowClosed。
        let closed: Vec<String> = seen
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect();
        if let Some(id) = closed.into_iter().next() {
            seen.remove(&id);
            return Some(DesktopEvent::WindowClosed {
                id: WindowId {
                    native_id: id,
                    de_type: DesktopEnvironment::DDE,
                },
                source: EventSource::Treeland,
                occurred_at: Instant::now(),
            });
        }

        // 新增窗口：WindowOpened。
        if let Some((id, info)) = current
            .iter()
            .find(|(id, _)| !seen.contains_key(*id))
            .map(|(id, info)| (id.clone(), info.clone()))
        {
            let event = DesktopEvent::WindowOpened {
                info: to_window_info(&info, 0),
                source: EventSource::Treeland,
                occurred_at: Instant::now(),
            };
            seen.insert(id, info);
            return Some(event);
        }

        // 属性/状态变化：先元数据后状态。
        for (id, info) in &current {
            let Some(previous) = seen.get(id) else {
                continue;
            };
            if previous.title != info.title || previous.app_id != info.app_id {
                let title = (previous.title != info.title).then(|| info.title.clone());
                let app_id = (previous.app_id != info.app_id).then(|| info.app_id.clone());
                if let Some(entry) = seen.get_mut(id) {
                    entry.title = info.title.clone();
                    entry.app_id = info.app_id.clone();
                }
                return Some(DesktopEvent::WindowMetadataChanged {
                    id: WindowId {
                        native_id: id.clone(),
                        de_type: DesktopEnvironment::DDE,
                    },
                    title,
                    app_id,
                    source: EventSource::Treeland,
                    occurred_at: Instant::now(),
                });
            }
            if previous.state_bytes != info.state_bytes {
                let states = to_window_info(info, 0).states;
                if let Some(entry) = seen.get_mut(id) {
                    entry.state_bytes = info.state_bytes.clone();
                }
                return Some(DesktopEvent::WindowStateChanged {
                    id: WindowId {
                        native_id: id.clone(),
                        de_type: DesktopEnvironment::DDE,
                    },
                    states,
                    source: EventSource::Treeland,
                    occurred_at: Instant::now(),
                });
            }
        }
        None
    }
}

/// doctor 输出：treeland 通道摘要行（绑定计数 + seat + 失败明细）。
pub fn doctor_line(bindings: &TreelandBindings) -> String {
    let icon = if bindings.window_channel_ready()
        && bindings.window_management.is_some()
        && bindings.seat.is_some()
        && bindings.bind_failures.is_empty()
    {
        "✓"
    } else if bindings.window_channel_ready() {
        "⚠"
    } else {
        "✗"
    };
    format!(
        "{icon} Treeland 协议 : {}/2 globals bound{} {}",
        bindings.bound_count(),
        if bindings.seat.is_some() {
            "(seat ✓)"
        } else {
            "(seat ✗)"
        },
        if bindings.bind_failures.is_empty() {
            String::new()
        } else {
            format!(
                "({})",
                bindings
                    .bind_failures
                    .iter()
                    .map(|(n, e)| format!("{n}: {e}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        }
    )
    .trim_end()
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fake_treeland, FakeToplevel};

    fn full_globals() -> Vec<(&'static str, u32)> {
        vec![
            (FOREIGN_TOPLEVEL_INTERFACE, 2),
            (WINDOW_MANAGEMENT_INTERFACE, 1),
            (SEAT_INTERFACE, 1),
        ]
    }

    mod probe {
        use super::*;

        #[test]
        fn collects_initial_toplevels_after_done() {
            let seeds = vec![
                FakeToplevel {
                    identifier: Some(7),
                    title: "Terminal".to_string(),
                    app_id: "deepin-terminal".to_string(),
                    pid: Some(4242),
                    states: vec![1],
                },
                FakeToplevel {
                    identifier: None,
                    title: "Untitled".to_string(),
                    app_id: "demo".to_string(),
                    pid: None,
                    states: vec![],
                },
            ];
            let (display, _controller) = fake_treeland(full_globals(), seeds);
            let bindings = TreelandBindings::probe(&display).expect("probe binds");

            assert!(bindings.window_channel_ready());
            assert!(bindings.bind_failures().is_empty());
            assert_eq!(bindings.bound_count(), 2);

            let snapshot = bindings.snapshot();
            assert_eq!(snapshot.len(), 2, "both seeds announced after done");
            let by_id = |id: &str| {
                snapshot
                    .iter()
                    .find(|(_, info)| info.native_id() == id)
                    .map(|(_, info)| info)
                    .unwrap_or_else(|| panic!("missing toplevel {id}"))
            };

            let identified = by_id("7");
            assert_eq!(identified.title, "Terminal");
            assert_eq!(identified.app_id, "deepin-terminal");
            assert_eq!(identified.pid, Some(4242));
            assert!(identified.is_minimized());
            assert!(!identified.is_activated());

            let fallback = by_id("toplevel-4278190081");
            assert_eq!(fallback.title, "Untitled");
            assert_eq!(fallback.app_id, "demo");
            assert_eq!(fallback.pid, None);
            assert!(!fallback.is_minimized());
        }

        #[test]
        fn records_missing_foreign_toplevel_as_required_failure() {
            let globals = vec![(WINDOW_MANAGEMENT_INTERFACE, 1), (SEAT_INTERFACE, 1)];
            let (display, _controller) = fake_treeland(globals, Vec::new());
            let bindings = TreelandBindings::probe(&display).expect("probe records failures");

            assert!(!bindings.window_channel_ready());
            assert_eq!(bindings.bound_count(), 1);
            assert!(bindings.seat.is_some());
            let failure = bindings.required_protocol_failure();
            assert!(
                failure.contains(FOREIGN_TOPLEVEL_INTERFACE),
                "root cause must name the protocol: {failure}"
            );
            assert!(bindings
                .bind_failures()
                .iter()
                .any(|(name, _)| *name == FOREIGN_TOPLEVEL_INTERFACE));
        }

        #[test]
        fn records_version_mismatch_as_bind_failure() {
            let globals = vec![(FOREIGN_TOPLEVEL_INTERFACE, 1)];
            let (display, _controller) = fake_treeland(globals, Vec::new());
            let bindings = TreelandBindings::probe(&display).expect("probe records failures");

            assert!(!bindings.window_channel_ready());
            assert_eq!(bindings.bound_count(), 0);
            let failure = bindings.required_protocol_failure();
            assert!(
                failure.contains(FOREIGN_TOPLEVEL_INTERFACE),
                "version mismatch must name the protocol: {failure}"
            );
        }

        #[test]
        fn records_missing_seat_without_blocking_window_channel() {
            let globals = vec![
                (FOREIGN_TOPLEVEL_INTERFACE, 2),
                (WINDOW_MANAGEMENT_INTERFACE, 1),
            ];
            let (display, _controller) = fake_treeland(globals, Vec::new());
            let bindings = TreelandBindings::probe(&display).expect("probe binds");

            assert!(bindings.window_channel_ready());
            let failure = bindings.seat_failure().expect("seat failure recorded");
            assert!(failure.contains(SEAT_INTERFACE), "got: {failure}");
            let reasons = bindings.degraded_reasons();
            assert_eq!(reasons.len(), 1, "only seat degraded: {reasons:?}");
            assert!(reasons[0].contains("focus unavailable"), "{reasons:?}");
        }

        #[test]
        fn records_missing_auxiliary_without_blocking_window_channel() {
            let globals = vec![(FOREIGN_TOPLEVEL_INTERFACE, 2), (SEAT_INTERFACE, 1)];
            let (display, _controller) = fake_treeland(globals, Vec::new());
            let bindings = TreelandBindings::probe(&display).expect("probe binds");

            assert!(bindings.window_channel_ready());
            assert_eq!(bindings.bound_count(), 1);
            let failure = bindings.auxiliary_failure().expect("aux failure recorded");
            assert!(
                failure.contains(WINDOW_MANAGEMENT_INTERFACE),
                "got: {failure}"
            );
            let reasons = bindings.degraded_reasons();
            assert_eq!(reasons.len(), 1, "only auxiliary degraded: {reasons:?}");
            assert!(
                reasons[0].contains(WINDOW_MANAGEMENT_INTERFACE),
                "{reasons:?}"
            );
        }
    }

    mod doctor_line_format {
        use super::*;

        #[test]
        fn none_bound_clean_renders_cross() {
            let b = TreelandBindings::for_doctor_test(vec![]);
            let line = doctor_line(&b);
            assert!(line.starts_with("✗"), "got: {line}");
            assert!(line.contains("0/2 globals bound"), "got: {line}");
            assert!(line.contains("(seat ✗)"), "got: {line}");
            assert!(!line.contains(";"), "clean state lists no failures: {line}");
        }

        #[test]
        fn failures_are_listed_in_parens() {
            let b = TreelandBindings::for_doctor_test(vec![
                (
                    "treeland_foreign_toplevel_manager_v1",
                    "global not advertised".to_string(),
                ),
                (
                    "treeland_window_management_v1",
                    "version below minimum".to_string(),
                ),
            ]);
            let line = doctor_line(&b);
            assert!(line.starts_with("✗"), "0 bound stays ✗: {line}");
            assert!(
                line.contains(
                    "(treeland_foreign_toplevel_manager_v1: global not advertised; \
                     treeland_window_management_v1: version below minimum)"
                ),
                "failure details must be preserved in order: {line}"
            );
        }

        #[test]
        fn single_failure_renders_without_separator() {
            let b = TreelandBindings::for_doctor_test(vec![(
                "treeland_window_management_v1",
                "bind failed".to_string(),
            )]);
            let line = doctor_line(&b);
            assert!(line.contains("(treeland_window_management_v1: bind failed)"));
            assert!(
                !line.contains(';'),
                "single failure needs no separator: {line}"
            );
        }
    }
}
