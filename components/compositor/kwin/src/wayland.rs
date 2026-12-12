//! Wayland 私有协议通道（设计文档 §7.6，`wayland.rs`）。
//!
//! 在共享的 [`WaylandDisplayServer`] 连接上绑定 KWin 私有协议族（窗口管理 / fake_input
//! / 虚拟桌面，版本上限见 §7.6）。任一协议缺失/版本过低/被占用不致命——对应字段为
//! `None`，上层按通道选择矩阵回退 Scripting。
//! 诊断要点：KWin 服务端始终创建这三个 global，但 `KWinDisplay::allowInterface` 会按
//! 客户端过滤 registry 广告（≤6.7.x 按 .desktop 的 `X-KDE-Wayland-Interfaces=` 声明，6.8+
//! 仅按沙箱 cgroup）——「global 缺失」≠「协议不存在」，优先怀疑过滤而非版本。

use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::Proxy as _;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_stacking_order::OrgKdePlasmaStackingOrder;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::OrgKdePlasmaWindow;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::{
    OrgKdePlasmaWindowManagement, State as PwmState, ShowDesktop,
};
use wayland_protocols_plasma::plasma_virtual_desktop::client::org_kde_plasma_virtual_desktop::OrgKdePlasmaVirtualDesktop;
use wayland_protocols_plasma::plasma_virtual_desktop::client::org_kde_plasma_virtual_desktop_management::OrgKdePlasmaVirtualDesktopManagement;

use crate::error::KWinError;
use agent_shell_core::error::Result;
use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// 各私有协议的最低可用版本与生成绑定版本上限（§7.6 版本表 × scanner 上界）。
///
/// 上界必须 ≤ 生成接口 version（`GlobalList::bind` 在取 min 前断言，
/// 越界 panic——见 wayland-client 0.31 globals.rs:167）。
pub mod min_versions {
    /// window_management：get_window_by_uuid 需 v12。
    pub const WINDOW_MANAGEMENT_MIN: u32 = 12;
    /// window_management 生成接口最高 v18。
    pub const WINDOW_MANAGEMENT_MAX: u32 = 18;
    /// fake_input：keyboard_key 需 v4。
    pub const FAKE_INPUT_MIN: u32 = 4;
    /// fake_input 生成接口最高 v5。
    pub const FAKE_INPUT_MAX: u32 = 5;
    /// virtual_desktop_management：基础能力 v1 即可。
    pub const VIRTUAL_DESKTOP_MIN: u32 = 1;
    /// virtual_desktop_management 生成接口最高 v2。
    pub const VIRTUAL_DESKTOP_MAX: u32 = 2;
}

/// 本 crate 的 registry 派发状态。
///
/// `stacking` 仅在 v17 `get_stacking_order` 的 roundtrip 窗口内为 `Some`；
/// `uuid_changed` 缓存 v12-16 `stacking_order_uuid_changed` 事件的最近一次
/// uuid 列表（bind 时与栈序变化时各推送一次）。窗口状态推送走 event_monitor.js
/// 长驻脚本或 `event_native` 原生事件源（§7.2「事件订阅」行）。
#[derive(Debug, Default)]
pub struct KWinWaylandState {
    /// v17 `get_stacking_order` 回包收集槽（roundtrip 窗口内 Some）。
    stacking: Option<Vec<String>>,
    /// v12-16 `stacking_order_uuid_changed` 的最近一次 uuid 列表。
    uuid_changed: Option<Vec<String>>,
}

macro_rules! inert_dispatch {
    ($ty:ty) => {
        impl Dispatch<$ty, ()> for KWinWaylandState {
            fn event(
                _: &mut Self,
                _: &$ty,
                _: <$ty as wayland_client::Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}

inert_dispatch!(OrgKdePlasmaWindow);
inert_dispatch!(OrgKdeKwinFakeInput);
inert_dispatch!(OrgKdePlasmaVirtualDesktopManagement);
inert_dispatch!(OrgKdePlasmaVirtualDesktop);

/// `org_kde_plasma_window_management` 事件：v12-16 的 `stacking_order_uuid_changed`
/// 缓存 uuid 列表（`;` 分隔），供 `stacking_order_uuids` 在 v17 以下枚举窗口。
/// 其余事件（show_desktop_changed / window_with_uuid / v17 stacking_order_changed_2）
/// 本层不消费——v17 栈序经 `get_stacking_order` 请求主动拉取。
impl Dispatch<OrgKdePlasmaWindowManagement, ()> for KWinWaylandState {
    fn event(
        state: &mut Self,
        _manager: &OrgKdePlasmaWindowManagement,
        event: <OrgKdePlasmaWindowManagement as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::Event;
        if let Event::StackingOrderUuidChanged { uuids } = event {
            state.uuid_changed = Some(split_uuid_list(&uuids));
        }
    }
}

/// `org_kde_plasma_stacking_order` 回包：`window(uuid)` × N → `done`。
///
/// 仅在 [`KWinProtocols::stacking_order_uuids`] 发起的 roundtrip 期间
/// 填充 `state.stacking`——其余时刻该字段为 `None`，事件本可忽略。
impl Dispatch<OrgKdePlasmaStackingOrder, ()> for KWinWaylandState {
    fn event(
        state: &mut Self,
        _: &OrgKdePlasmaStackingOrder,
        event: <OrgKdePlasmaStackingOrder as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_stacking_order::Event;
        match event {
            Event::Window { uuid } => {
                if let Some(stacking) = state.stacking.as_mut() {
                    stacking.push(uuid);
                }
            }
            Event::Done => {}
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, wayland_client::globals::GlobalListContents> for KWinWaylandState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// org_kde_* 私有协议绑定集合（§7.6）。
///
/// 全字段可选：`None` 表示该通道不可用，操作按矩阵回退 Scripting。
#[derive(Debug)]
pub struct KWinProtocols {
    /// 私有协议派发队列（probe 时创建，组件生命周期内保活）。
    ///
    /// 共享的 `wl_display` 由 `KWinCompositor` 的 `WaylandCompositor`
    /// 基类通道持有（`wayland_core` 字段）——本结构只叠加 org_kde_*
    /// 绑定，不拥有连接。
    queue: std::sync::Mutex<wayland_client::EventQueue<KWinWaylandState>>,
    /// 持久派发状态：缓存 v12-16 `stacking_order_uuid_changed` 的 uuid 列表，
    /// 供 `stacking_order_uuids` 在每次 roundtrip 间复用（bind 时只推一次，
    /// 丢失即无法在 v17 以下枚举窗口）。
    state: std::sync::Mutex<KWinWaylandState>,
    /// 窗口管理（**仅一个客户端可绑定**——短绑失败即回退 Scripting，D8）。
    pub window_mgmt: Option<WindowManagement>,
    /// 假输入注入（authenticate 后可用）。
    pub fake_input: Option<FakeInput>,
    /// 虚拟桌面管理。
    pub vd_mgmt: Option<VirtualDesktopManagement>,
    /// 绑定失败明细（doctor 报告 §7.7 验证输出）。
    bind_failures: Vec<(&'static str, String)>,
}

impl KWinProtocols {
    /// 在既有 WaylandDisplayServer 连接上探测并绑定全部 org_kde_* globals。
    /// 不返回错误：单协议失败记录进 `bind_failures` 并置对应字段 `None`
    /// （回退语义），只有 registry 初始化本身失败才报错。
    ///
    /// 借用基类通道而非持有 `Arc`——连接生命周期归
    /// `KWinCompositor::wayland_core`（WaylandCompositor 基类字段）所有。
    pub fn probe(wl: &WaylandDisplayServer) -> Result<Self> {
        let globals = wl.globals();

        // 独立派发队列：私有协议的事件本层不消费；EventQueue 由 probe
        // 持有到函数结束，绑定请求随队列建立发出（bind 失败即记录回退）。
        let queue = make_queue(wl.connection());
        let queue_handle = queue.handle();

        let mut bind_failures: Vec<(&'static str, String)> = Vec::new();

        let window_mgmt = WindowManagement::bind(globals, &queue_handle, &mut bind_failures);
        let fake_input = FakeInput::bind(globals, &queue_handle, &mut bind_failures);
        let vd_mgmt = VirtualDesktopManagement::bind(globals, &queue_handle, &mut bind_failures);

        Ok(Self {
            queue: std::sync::Mutex::new(queue),
            state: std::sync::Mutex::new(KWinWaylandState::default()),
            window_mgmt,
            fake_input,
            vd_mgmt,
            bind_failures,
        })
    }

    /// 私有协议队列句柄（请求发送用；QueueHandle 为轻量克隆）。
    pub fn queue_handle(&self) -> QueueHandle<KWinWaylandState> {
        self.queue.lock().expect("protocol queue poisoned").handle()
    }

    /// 冲刷请求队列（发出 set_state/close 等"发完即忘"的请求后调用）。
    ///
    /// 用持久 state 派发——roundtrip 顺带把 v12-16 的 `stacking_order_uuid_changed`
    /// 缓存进 state.uuid_changed（后续 `stacking_order_uuids` 复用）。
    /// 锁序：先 `state` 后 `queue`（与 `stacking_order_uuids` 一致的全局约定，
    /// 两处均跨阻塞 roundtrip 持锁，顺序不一即 AB-BA 死锁）。
    pub fn flush_queue(&self) -> Result<()> {
        let mut state = self.state.lock().expect("protocol state poisoned");
        self.queue
            .lock()
            .expect("protocol queue poisoned")
            .roundtrip(&mut state)
            .map_err(|e| KWinError::Scripting(format!("protocol roundtrip: {e}")))?;
        Ok(())
    }

    /// 绑定失败明细（doctor 报告）。
    pub fn bind_failures(&self) -> &[(&'static str, String)] {
        &self.bind_failures
    }

    /// 已绑定协议计数（doctor 报告「3/5 globals bound」）。
    pub fn bound_count(&self) -> usize {
        usize::from(self.window_mgmt.is_some())
            + usize::from(self.fake_input.is_some())
            + usize::from(self.vd_mgmt.is_some())
    }

    /// 枚举当前窗口 uuid 列表（栈底 → 栈顶）。
    ///
    /// 按 window_mgmt 公布版本分派：
    /// - v17+：`get_stacking_order` 请求 → roundtrip 收 `window(uuid)` × N + `done`；
    /// - v12-16：kwin 5.27 在 bind_resource 时推送 `stacking_order_uuid_changed`
    ///   （`;` 分隔 uuid 串），bind 后的 roundtrip 收集进 `state.uuid_changed` 缓存。
    ///
    /// window_mgmt 未绑定返回 `None`，上层回退 Scripting。roundtrip 是阻塞调用——
    /// 调用方（list_windows）在 async 上下文经 `spawn_blocking` 包裹，避免占用
    /// tokio worker（§19 审查项）。
    pub fn stacking_order_uuids(&self) -> Result<Option<Vec<String>>> {
        let wm = match self.window_mgmt.as_ref() {
            Some(wm) => wm,
            None => return Ok(None),
        };
        // 锁序约定：先 `state` 后 `queue`，与 `flush_queue` 一致——两处均跨
        // 阻塞 roundtrip 持锁，顺序不一致会构成 AB-BA 死锁（queue→state vs
        // state→queue）。
        let mut state = self.state.lock().expect("protocol state poisoned");
        let mut queue = self.queue.lock().expect("protocol queue poisoned");

        if wm.advertised_version >= 17 {
            let qh = queue.handle();
            let order = match wm.request_stacking_order(&qh) {
                Some(order) => order,
                None => return Ok(None),
            };
            state.stacking = Some(Vec::new());
            queue
                .roundtrip(&mut state)
                .map_err(|e| KWinError::Scripting(format!("stacking order roundtrip: {e}")))?;
            // order 代理在 roundtrip 收尾（done 为 destructor）后失效；保持到
            // 函数结束避免提前销毁。
            drop(order);
            return Ok(state.stacking.take());
        }

        // v12-16：bind 已推送 stacking_order_uuid_changed；roundtrip 把事件
        // 派发进 state.uuid_changed（首次调用时 bind 事件仍在 socket 缓冲，
        // 后续调用复用缓存——栈序变化会再推事件刷新）。
        queue
            .roundtrip(&mut state)
            .map_err(|e| KWinError::Scripting(format!("stacking order roundtrip: {e}")))?;
        Ok(state.uuid_changed.clone())
    }
}

/// `stacking_order_uuid_changed` 的 `;` 分隔 uuid 串 → `Vec<String>`（空段跳过）。
fn split_uuid_list(uuids: &str) -> Vec<String> {
    uuids
        .split(';')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 在共享连接上创建派发队列（私有协议事件本层不消费）。
fn make_queue(conn: &Connection) -> wayland_client::EventQueue<KWinWaylandState> {
    conn.new_event_queue()
}

/// 绑定失败原因分类（doctor 报告与诊断日志用）。
///
/// KWin ≤6.7.x 的 `interfacesBlackList` 过滤（见模块文档）会让未声明
/// `X-KDE-Wayland-Interfaces` 的客户端看到 `NotPresent`——这与「协议根本
/// 不存在」同形不同因，必须区分，否则会把权限过滤误诊为版本/环境缺失。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindFailureKind {
    /// registry 中无此 global：≤6.7.x 下最常见为黑名单过滤（缺 .desktop 声明）。
    NotAdvertised,
    /// global 存在但公布版本低于运行时最低要求（`min_versions`）。
    VersionTooLow,
}

impl BindFailureKind {
    /// 从 wayland-client 的 [`BindError`] 归类失败原因。
    fn of(e: wayland_client::globals::BindError) -> Self {
        use wayland_client::globals::BindError as E;
        match e {
            E::NotPresent => Self::NotAdvertised,
            E::UnsupportedVersion => Self::VersionTooLow,
        }
    }

    /// 人类可读描述（含对策提示）。
    pub fn describe(&self, interface: &str) -> String {
        match self {
            Self::NotAdvertised => format!(
                "{interface}: global not advertised — KWin ≤6.7 hides blacklisted \
                 interfaces (window_management/fake_input) from clients without an \
                 X-KDE-Wayland-Interfaces .desktop entry; not a missing protocol"
            ),
            Self::VersionTooLow => format!("{interface}: advertised version below runtime minimum"),
        }
    }
}

/// window_management 协议句柄（v12+；uuid 寻址窗口）。
#[derive(Debug)]
pub struct WindowManagement {
    manager: OrgKdePlasmaWindowManagement,
    /// 公布版本（决定可用请求集）。
    pub advertised_version: u32,
}

impl WindowManagement {
    fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<KWinWaylandState>,
        failures: &mut Vec<(&'static str, String)>,
    ) -> Option<Self> {
        match globals.bind::<OrgKdePlasmaWindowManagement, KWinWaylandState, _>(
            qh,
            min_versions::WINDOW_MANAGEMENT_MIN..=min_versions::WINDOW_MANAGEMENT_MAX,
            (),
        ) {
            Ok(manager) => {
                let advertised_version = manager.version();
                Some(Self {
                    manager,
                    advertised_version,
                })
            }
            Err(e) => {
                // 单客户端被占用（任务栏已绑）是最常见路径——降级而非报错（D8）。
                // NotPresent 在 ≤6.7.x 多为黑名单过滤而非协议缺失，分类记录。
                let kind = BindFailureKind::of(e);
                tracing::info!(
                    interface = "org_kde_plasma_window_management",
                    kind = ?kind,
                    "window management not bound, falling back to Scripting"
                );
                failures.push((
                    "org_kde_plasma_window_management",
                    kind.describe("org_kde_plasma_window_management"),
                ));
                None
            }
        }
    }

    /// 按 uuid 取窗口对象（协议 v12+）。
    ///
    /// new_id 请求直接返回代理对象；对象有效性由后续事件/请求体现，
    /// uuid 不存在时 compositor 静默忽略——上层以 Scripting 查询兜底。
    pub fn get_window_by_uuid(
        &self,
        qh: &QueueHandle<KWinWaylandState>,
        uuid: &str,
    ) -> OrgKdePlasmaWindow {
        self.manager.get_window_by_uuid(uuid.to_string(), qh, ())
    }

    /// 聚焦窗口：activate = set_state(active) 位。
    ///
    /// 注意：state 请求是「位域赋值」而非 toggle——flags 标明要改哪些位，
    /// state 给出这些位的目标值。聚焦 = 只动 active 位且置 1。
    pub fn activate(&self, window: &OrgKdePlasmaWindow) {
        window.set_state(PwmState::Active.into(), PwmState::Active.into());
    }

    /// 最小化(true)/还原(false)。
    pub fn set_minimized(&self, window: &OrgKdePlasmaWindow, minimized: bool) {
        if minimized {
            window.set_state(PwmState::Minimized.into(), PwmState::Minimized.into());
        } else {
            window.set_state(PwmState::Minimized.into(), 0u32);
        }
    }

    /// 关闭窗口。
    pub fn close(&self, window: &OrgKdePlasmaWindow) {
        window.close();
    }

    /// 显示桌面(true)/还原(false)。
    pub fn show_desktop(&self, enabled: bool) {
        self.manager.show_desktop(if enabled {
            ShowDesktop::Enabled as u32
        } else {
            ShowDesktop::Disabled as u32
        });
    }

    /// 发起 stacking order 请求（协议 v17+；旧版本返回 None）。uuid 回包由
    /// [`KWinProtocols::stacking_order_uuids`] 的 roundtrip 收集，不在此处读。
    pub fn request_stacking_order(
        &self,
        qh: &QueueHandle<KWinWaylandState>,
    ) -> Option<OrgKdePlasmaStackingOrder> {
        if self.advertised_version < 17 {
            return None;
        }
        Some(self.manager.get_stacking_order(qh, ()))
    }
}

/// fake_input 句柄：构造后必须先 [`FakeInput::authenticate`] 再注入。
///
/// 句柄可克隆（`OrgKdeKwinFakeInput` 是 wl_proxy 的轻量引用，认证状态共享
/// `Arc`）——输入组件把它作为链首注入候选持有，与 doctor/窗口管理共用同一协议
/// 对象；请求提交由持有者经 [`KWinProtocols::flush_queue`] 完成。
#[derive(Debug, Clone)]
pub struct FakeInput {
    input: OrgKdeKwinFakeInput,
    authenticated: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FakeInput {
    fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<KWinWaylandState>,
        failures: &mut Vec<(&'static str, String)>,
    ) -> Option<Self> {
        match globals.bind::<OrgKdeKwinFakeInput, KWinWaylandState, _>(
            qh,
            min_versions::FAKE_INPUT_MIN..=min_versions::FAKE_INPUT_MAX,
            (),
        ) {
            Ok(input) => Some(Self {
                input,
                authenticated: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            Err(e) => {
                // ≤6.7.x 黑名单同样过滤 fake_input——NotPresent ≠ 协议缺失。
                let kind = BindFailureKind::of(e);
                tracing::info!(interface = "org_kde_kwin_fake_input", kind = ?kind, "fake_input not bound");
                failures.push((
                    "org_kde_kwin_fake_input",
                    kind.describe("org_kde_kwin_fake_input"),
                ));
                None
            }
        }
    }

    /// 向 compositor **发送**注入用途声明（协议要求 authenticate 先于任何注入请求）。
    ///
    /// 幂等：已认证则直接返回，不重复发送。本方法不置位认证状态——请求是否被
    /// compositor 接受，由调用方在请求确认送达（协议队列 roundtrip 成功）后经
    /// [`FakeInput::confirm_authenticated`] 置位。否则「发送成功」会被当成
    /// 「认证成功」，注入请求被丢弃时调用方仍看到成功（假成功路径）。
    pub fn authenticate(&self, reason: &str) {
        use std::sync::atomic::Ordering;
        if self.authenticated.load(Ordering::Relaxed) {
            return;
        }
        self.input
            .authenticate("agent-shell".to_string(), reason.to_string());
    }

    /// 认证请求已确认送达 compositor（roundtrip 成功）——此后注入请求才可能
    /// 被接受，注入前的 `ensure_authenticated` 才放行。
    pub fn confirm_authenticated(&self) {
        self.authenticated
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// 是否已 authenticate。
    pub fn is_authenticated(&self) -> bool {
        self.authenticated
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 协商到的协议版本（`keyboard_key` 需 ≥4、`pointer_motion_absolute` 需 ≥3）。
    pub fn version(&self) -> u32 {
        use wayland_client::Proxy as _;
        self.input.version()
    }

    fn ensure_authenticated(&self) -> Result<()> {
        if self
            .authenticated
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            Ok(())
        } else {
            Err(KWinError::FakeInputNotAuthenticated.into())
        }
    }

    /// 滚轮/触摸板轴事件（`axis` 0=垂直、1=水平；`value` 为滚动量，正负表示方向）。
    pub fn axis(&self, axis: u32, value: f64) -> Result<()> {
        self.ensure_authenticated()?;
        self.input.axis(axis, value);
        Ok(())
    }

    /// 相对指针移动。
    pub fn pointer_motion(&self, dx: f64, dy: f64) -> Result<()> {
        self.ensure_authenticated()?;
        self.input.pointer_motion(dx, dy);
        Ok(())
    }

    /// 绝对指针移动（屏幕坐标）。
    pub fn pointer_move_absolute(&self, x: f64, y: f64) -> Result<()> {
        self.ensure_authenticated()?;
        self.input.pointer_motion_absolute(x, y);
        Ok(())
    }

    /// 指针按键（button 为 linux/input-event-codes.h 编码，state 1=按下 0=释放）。
    pub fn button(&self, button: u32, state: u32) -> Result<()> {
        self.ensure_authenticated()?;
        self.input.button(button, state);
        Ok(())
    }

    /// 键盘按键（key 为 linux keycode，state 1=按下 0=释放）。
    pub fn keyboard_key(&self, key: u32, state: u32) -> Result<()> {
        self.ensure_authenticated()?;
        self.input.keyboard_key(key, state);
        Ok(())
    }
}

/// 虚拟桌面管理句柄（v1+ 基础能力）。
#[derive(Debug)]
pub struct VirtualDesktopManagement {
    manager: OrgKdePlasmaVirtualDesktopManagement,
}

impl VirtualDesktopManagement {
    fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<KWinWaylandState>,
        failures: &mut Vec<(&'static str, String)>,
    ) -> Option<Self> {
        match globals.bind::<OrgKdePlasmaVirtualDesktopManagement, KWinWaylandState, _>(
            qh,
            min_versions::VIRTUAL_DESKTOP_MIN..=min_versions::VIRTUAL_DESKTOP_MAX,
            (),
        ) {
            Ok(manager) => Some(Self { manager }),
            Err(e) => {
                // 该协议从不在 KWin 黑名单中——NotPresent 在此即真缺失。
                let kind = BindFailureKind::of(e);
                tracing::info!(interface = "org_kde_plasma_virtual_desktop_management", kind = ?kind, "virtual desktop management not bound");
                failures.push((
                    "org_kde_plasma_virtual_desktop_management",
                    kind.describe("org_kde_plasma_virtual_desktop_management"),
                ));
                None
            }
        }
    }

    /// 按 id 取虚拟桌面对象。
    pub fn get_virtual_desktop(
        &self,
        qh: &QueueHandle<KWinWaylandState>,
        id: &str,
    ) -> OrgKdePlasmaVirtualDesktop {
        self.manager.get_virtual_desktop(id.to_string(), qh, ())
    }

    /// 创建虚拟桌面（position 为插入序号）。
    pub fn create_virtual_desktop(&self, name: &str, position: u32) {
        self.manager
            .request_create_virtual_desktop(name.to_string(), position);
    }

    /// 删除虚拟桌面。
    pub fn remove_virtual_desktop(&self, id: &str) {
        self.manager.request_remove_virtual_desktop(id.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wayland_client::globals::BindError;

    #[test]
    fn not_present_maps_to_not_advertised() {
        // KWin ≤6.7.x 黑名单过滤与真缺失同形——都走 BindError::NotPresent。
        assert_eq!(
            BindFailureKind::of(BindError::NotPresent),
            BindFailureKind::NotAdvertised
        );
    }

    #[test]
    fn unsupported_version_maps_to_version_too_low() {
        assert_eq!(
            BindFailureKind::of(BindError::UnsupportedVersion),
            BindFailureKind::VersionTooLow
        );
    }

    #[test]
    fn not_advertised_description_names_the_permission_filter() {
        let s = BindFailureKind::NotAdvertised.describe("org_kde_plasma_window_management");
        assert!(s.contains("org_kde_plasma_window_management"));
        assert!(s.contains("not advertised"), "got: {s}");
        assert!(
            s.contains("X-KDE-Wayland-Interfaces"),
            "diagnosis must point at the .desktop entitlement, got: {s}"
        );
    }

    #[test]
    fn version_too_low_description_does_not_mention_entitlement() {
        let s = BindFailureKind::VersionTooLow.describe("org_kde_kwin_fake_input");
        assert!(s.contains("below runtime minimum"), "got: {s}");
        assert!(!s.contains(".desktop"), "got: {s}");
    }

    /// v12-16 `stacking_order_uuid_changed` 的 `;` 分隔 uuid 串解析（bind 时
    /// kwin 5.27 推一次、栈序变化再推；空段跳过——旧实现用 get_stacking_order
    /// 在 v16 下恒 None，正是 TC-001/505/101 未修复的根因）。
    #[test]
    fn split_uuid_list_parses_semicolon_separated() {
        assert_eq!(
            split_uuid_list("a;b;c"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(split_uuid_list(""), Vec::<String>::new());
        assert_eq!(
            split_uuid_list(";a;;b;"),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(split_uuid_list("single"), vec!["single".to_string()]);
    }

    // ─────────── 无合成器也可构造的协议句柄（socketpair + registry.bind） ───────────

    struct NoopData;

    impl wayland_client::backend::ObjectData for NoopData {
        fn event(
            self: Arc<Self>,
            _backend: &wayland_client::backend::Backend,
            _msg: wayland_client::backend::protocol::Message<
                wayland_client::backend::ObjectId,
                std::os::unix::io::OwnedFd,
            >,
        ) -> Option<Arc<dyn wayland_client::backend::ObjectData>> {
            None
        }

        fn destroyed(&self, _id: wayland_client::backend::ObjectId) {}
    }

    fn fake_connection() -> Connection {
        let (client, server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        // 保持对端存活：请求写入 socketpair 缓冲区即可，无服务器读端也不 EPIPE。
        std::mem::forget(server);
        Connection::from_socket(client).expect("wayland connection from socketpair")
    }

    /// 在 socketpair 连接上直接 `registry.bind` 出三份协议句柄——
    /// 不需要真实合成器；绑定的版本即 `advertised_version`。
    fn fake_protocols(window_version: u32) -> (KWinProtocols, Connection) {
        let conn = fake_connection();
        let queue = make_queue(&conn);
        let qh = queue.handle();
        let registry: wayland_client::protocol::wl_registry::WlRegistry = conn
            .display()
            .send_constructor(
                wayland_client::protocol::wl_display::Request::GetRegistry {},
                Arc::new(NoopData),
            )
            .expect("create registry");
        let manager: OrgKdePlasmaWindowManagement = registry
            .bind::<OrgKdePlasmaWindowManagement, (), KWinWaylandState>(1, window_version, &qh, ());
        let input: OrgKdeKwinFakeInput = registry
            .bind::<OrgKdeKwinFakeInput, (), KWinWaylandState>(
                2,
                min_versions::FAKE_INPUT_MAX,
                &qh,
                (),
            );
        let vd: OrgKdePlasmaVirtualDesktopManagement = registry
            .bind::<OrgKdePlasmaVirtualDesktopManagement, (), KWinWaylandState>(
                3,
                min_versions::VIRTUAL_DESKTOP_MAX,
                &qh,
                (),
            );
        (
            KWinProtocols {
                queue: std::sync::Mutex::new(queue),
                state: std::sync::Mutex::new(KWinWaylandState::default()),
                window_mgmt: Some(WindowManagement {
                    manager,
                    advertised_version: window_version,
                }),
                fake_input: Some(FakeInput {
                    input,
                    authenticated: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                }),
                vd_mgmt: Some(VirtualDesktopManagement { manager: vd }),
                bind_failures: Vec::new(),
            },
            conn,
        )
    }

    #[test]
    fn bound_count_reports_each_bound_protocol() {
        let (mut protocols, _conn) = fake_protocols(18);
        assert_eq!(protocols.bound_count(), 3);
        assert!(protocols.bind_failures().is_empty());
        protocols.window_mgmt = None;
        assert_eq!(protocols.bound_count(), 2);
        protocols.fake_input = None;
        assert_eq!(protocols.bound_count(), 1);
        protocols.vd_mgmt = None;
        assert_eq!(protocols.bound_count(), 0);
    }

    /// fake_input 未认证时任何注入都必须 Permission；确认送达后同一组调用放行。
    #[test]
    fn fake_input_gates_injection_on_authentication() {
        let (protocols, _conn) = fake_protocols(18);
        let input = protocols.fake_input.as_ref().expect("fake input bound");
        assert_eq!(input.version(), min_versions::FAKE_INPUT_MAX);
        assert!(!input.is_authenticated());

        for result in [
            input.axis(0, 1.0),
            input.pointer_motion(1.0, 1.0),
            input.pointer_move_absolute(10.0, 20.0),
            input.button(0x110, 1),
            input.keyboard_key(30, 1),
        ] {
            assert!(
                matches!(
                    result,
                    Err(agent_shell_core::error::AgentShellError::Permission(_))
                ),
                "unauthenticated injection must be rejected: {result:?}"
            );
        }

        input.authenticate("test");
        assert!(!input.is_authenticated(), "send alone is not confirmation");
        input.confirm_authenticated();
        assert!(input.is_authenticated());
        // 已认证路径全部成功（请求仅入队，不依赖服务器回包）。
        input.axis(1, -2.0).expect("axis");
        input.pointer_motion(-1.0, 1.0).expect("motion");
        input.pointer_move_absolute(100.0, 200.0).expect("absolute");
        input.button(0x110, 0).expect("button");
        input.keyboard_key(30, 0).expect("key");
    }

    /// stacking order 请求按公布版本分派：v12 无请求（回退 uuid 缓存），
    /// v17+ 才发 `get_stacking_order`。
    #[test]
    fn stacking_order_request_is_version_gated() {
        let (v12, _conn) = fake_protocols(12);
        let wm12 = v12.window_mgmt.as_ref().expect("wm");
        let qh12 = v12.queue_handle();
        assert!(wm12.request_stacking_order(&qh12).is_none());

        let (v17, _conn) = fake_protocols(17);
        let wm17 = v17.window_mgmt.as_ref().expect("wm");
        let qh17 = v17.queue_handle();
        assert!(wm17.request_stacking_order(&qh17).is_some());
    }

    /// window_mgmt 未绑定：不做 roundtrip，直接返回 None（上层回退 Scripting）。
    #[test]
    fn stacking_order_uuids_without_window_management_is_none() {
        let (mut protocols, _conn) = fake_protocols(17);
        protocols.window_mgmt = None;
        assert_eq!(
            protocols
                .stacking_order_uuids()
                .expect("unbound is not an error"),
            None
        );
    }

    /// v12-16 的 `stacking_order_uuid_changed` 事件缓存进持久派发状态。
    #[test]
    fn stacking_order_uuid_changed_caches_uuid_list() {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::Event;

        let (protocols, conn) = fake_protocols(12);
        let wm = protocols.window_mgmt.as_ref().expect("wm");
        let qh = protocols.queue_handle();
        let mut state = KWinWaylandState::default();

        <KWinWaylandState as Dispatch<OrgKdePlasmaWindowManagement, ()>>::event(
            &mut state,
            &wm.manager,
            Event::StackingOrderUuidChanged {
                uuids: ";a;b;;c".to_string(),
            },
            &(),
            &conn,
            &qh,
        );
        assert_eq!(
            state.uuid_changed,
            Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
        );
    }

    /// v17 `window(uuid)` × N + `done` 回包按序收集进回包槽。
    #[test]
    fn stacking_order_window_events_collect_into_snapshot() {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_stacking_order::Event;

        let (protocols, conn) = fake_protocols(17);
        let wm = protocols.window_mgmt.as_ref().expect("wm");
        let qh = protocols.queue_handle();
        let order = wm
            .request_stacking_order(&qh)
            .expect("v17 stacking order proxy");
        let mut state = KWinWaylandState {
            stacking: Some(Vec::new()),
            uuid_changed: None,
        };
        for uuid in ["u-1", "u-2"] {
            <KWinWaylandState as Dispatch<OrgKdePlasmaStackingOrder, ()>>::event(
                &mut state,
                &order,
                Event::Window {
                    uuid: uuid.to_string(),
                },
                &(),
                &conn,
                &qh,
            );
        }
        <KWinWaylandState as Dispatch<OrgKdePlasmaStackingOrder, ()>>::event(
            &mut state,
            &order,
            Event::Done,
            &(),
            &conn,
            &qh,
        );
        assert_eq!(
            state.stacking,
            Some(vec!["u-1".to_string(), "u-2".to_string()])
        );
    }

    /// 按 uuid 取的窗口对象与按 id 取的虚拟桌面对象继承绑定版本——
    /// 上层可据此判断 `get_stacking_order`/桌面管理请求是否可用。
    #[test]
    fn child_proxies_inherit_bound_versions() {
        let (protocols, _conn) = fake_protocols(18);
        let qh = protocols.queue_handle();
        let wm = protocols.window_mgmt.as_ref().expect("window mgmt");
        let window = wm.get_window_by_uuid(&qh, "u-1");
        assert_eq!(window.version(), 18);

        let vd = protocols.vd_mgmt.as_ref().expect("vd mgmt");
        let desktop = vd.get_virtual_desktop(&qh, "d-1");
        assert_eq!(desktop.version(), min_versions::VIRTUAL_DESKTOP_MAX);
    }
}
