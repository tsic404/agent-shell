//! uinput 直写后端（设计文档 §12.4 的替代路径）。
//!
//! 不依赖 ydotool 二进制/ydotoold：直接以 O_WRONLY 打开 `/dev/uinput`，用 ioctl
//! 注册一个虚拟输入设备，再向该 fd 写 `input_event` 完成键盘/鼠标/滚轮注入。
//! 能力与 ydotool 后端等价（key/type/move/click/scroll），用于 portal 缺
//! `ConnectToEIS` 且未安装 ydotool 时的降级。
//!
//! 权限模型（§20.3）：调用者需对 `/dev/uinput` 有写权限——由 udev 规则
//! `60-agent-shell-uinput.rules` 授予 `uinput` 组（与 ydotool 一致）。可写性在
//! 构造期探测，不可写即跳过候选（dispatcher 保存失败原因，整链空链时透出
//! `BackendUnavailable` 可诊断错误）。

use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use agent_shell_core::component::ComponentHealth;
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{DesktopLayout, KeyCombo, LayoutError, MouseButton, Rect};
use async_trait::async_trait;
use tokio::sync::Mutex;

use super::dispatcher::{InputService, Op, SetupFailure, INPUT_TIMEOUT};
use crate::keymap::{char_to_evdev, combo_to_press_sequence, evdev_mouse_button};

// ─── linux/uinput.h ioctl 请求码（_IOW/_IO 展开值，x86_64 ABI） ───
/// `UI_SET_EVBIT = _IOW('U', 100, int)`。
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
/// `UI_SET_KEYBIT = _IOW('U', 101, int)`。
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
/// `UI_SET_RELBIT = _IOW('U', 102, int)`。
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
/// `UI_SET_ABSBIT = _IOW('U', 103, int)`。
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
/// `UI_SET_PROPBIT = _IOW('U', 110, int)`。
const UI_SET_PROPBIT: libc::c_ulong = 0x4004_556e;
/// `UI_DEV_CREATE = _IO('U', 1)`。
const UI_DEV_CREATE: libc::c_ulong = 0x5501;

// ─── linux/input-event-codes.h ───
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
/// 设备绝对轴闭区间下界。
const ABS_RANGE_MIN: i32 = 0;
/// 左 Shift（临时 shift 合成大写/符号键用）。
const KEY_LEFTSHIFT: u16 = 42;
/// 虚拟输入设备 ABS 轴逻辑上限（min=0；合成器把 [0, max] 映射到整屏）。
const ABS_RANGE_MAX: i32 = 0x7fff;
/// `INPUT_PROP_POINTER`：设备带指针/光标，libinput 据此归类为 pointer，
/// 避免 ABS 轴设备被合成器启发式误判为 touch/tablet。
const INPUT_PROP_POINTER: u16 = 0x00;
/// `input_id.bustype`：BUS_VIRTUAL。
const BUS_VIRTUAL: u16 = 0x06;
/// `uinput_user_dev.name` 长度。
const UINPUT_MAX_NAME_SIZE: usize = 80;
/// `ABS_CNT = ABS_MAX(0x3f) + 1`。
const ABS_CNT: usize = 64;
/// 设备名。
const DEVICE_NAME: &[u8] = b"agent-shell virtual input";

/// 虚拟设备创建后等待合成器（libinput）打开新 evdev 节点的余量。
///
/// 实测：UI_DEV_CREATE 后立即注入的事件全部丢失，+100ms 起稳定送达。
const DEVICE_SETTLE_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// linux/input.h `struct input_event`（x86_64 ABI：time 16 字节 + 8 字节 type/code/value）。
#[repr(C)]
struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

/// linux/input.h `struct input_id`。
#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

/// linux/uinput.h `struct uinput_user_dev`。
#[repr(C)]
struct UinputUserDev {
    name: [u8; UINPUT_MAX_NAME_SIZE],
    id: InputId,
    ff_effects_max: u32,
    absmax: [i32; ABS_CNT],
    absmin: [i32; ABS_CNT],
    absfuzz: [i32; ABS_CNT],
    absflat: [i32; ABS_CNT],
}

/// 设备广告的键码范围：keymap 可能产出的全部键码 + 鼠标按键 BTN_*。
///
/// 与 `keymap` 产出保持一致——漏掉任一键码，对应键的注入会被内核静默丢弃
/// （错误极难在真机之外复现）。字母键码按物理键位分布（`q`=16…`p`=25、`a`=30…
/// `l`=38、`z`=44…`m`=50），不连续覆盖会漏键：`1..=88` 一次覆盖 Evdev 主键区
/// （Esc…F12），多声明无副作用。
const KEY_CODE_RANGES: &[std::ops::RangeInclusive<u32>] = &[
    1..=88, // Esc、数字/符号排、q..p、[ ] \、a..l、; ' `、Shift、z..m、, . /、Alt、Space、F1..F12
    102..=111, // Home..Delete
    125..=125, // Super
    139..=139, // Menu
    0x110..=0x116, // BTN_LEFT..BTN_BACK（含 BTN_SIDE/EXTRA）
];

/// 桌面布局来源：调用即重探 Mutter DisplayConfig 当前状态。
///
/// 入参为本次读取预算：生产实现把同一预算下到底层 D-Bus 方法超时，使阻塞
/// 线程在命令取消/预算耗尽后自行退出，而不是只取消外层等待。
/// 返回布局携带本次查询的配置序号；布局变化必须让本次映射失效，不得复用旧
/// 矩形。读取失败与布局无效以 [`LayoutError`] 分别归因。
pub type DesktopLayoutSource = std::sync::Arc<
    dyn Fn(std::time::Duration) -> std::result::Result<DesktopLayout, LayoutError> + Send + Sync,
>;

/// 外层等待给底层有界读取留的调度余量。
const QUERY_GRACE: std::time::Duration = std::time::Duration::from_millis(150);
/// 单次布局读取上限（与 Mutter 端 `LAYOUT_READ_BUDGET` 同口径）：即使操作
/// 剩余预算更多，一次 `GetCurrentState` 也只等这么久；阻塞池排队与读取共用
/// 同一绝对截止，不能排队后再按原时长重新计时。
const MAX_LAYOUT_READ: std::time::Duration = std::time::Duration::from_millis(800);

/// 合成器给出的桌面几何来源。
#[derive(Clone)]
pub enum DesktopGeometrySource {
    /// 旧有包围盒来源（KWin）：按包围盒原点换算，越界坐标钳到边缘。
    Bounds(std::sync::Arc<dyn Fn() -> Option<Rect> + Send + Sync>),
    /// GNOME Wayland：Mutter 布局（同一配置序号 + 并集命中 + 半开区间）。
    Layout(DesktopLayoutSource),
}

/// 旧有包围盒来源：调用即重探当前显示布局（`None` = 此刻给不出可信几何）。
///
/// 合成器侧是一次阻塞往返（只读 registry + roundtrip），与原生注入通道的协议
/// 往返同类；装配期快照会随显示布局变化过期（热插拔、改分辨率），注入前必须
/// 重取——按过期包围盒换算会把 `--at` 点到用户未指定的位置且 rc=0。
/// 来源本身是同步阻塞调用：只准在阻塞线程池上执行（见
/// [`DesktopGeometry::refresh_blocking`]）。
pub type BoundsSource = std::sync::Arc<dyn Fn() -> Option<Rect> + Send + Sync>;

enum GeometrySource {
    Bounds(BoundsSource),
    Layout(DesktopLayoutSource),
}

/// 绝对坐标换算所需的桌面几何：最近一次可信快照 + 可选重取来源。
///
/// 与设备句柄解耦（无 `/dev/uinput` 也能覆盖时效语义）。
#[derive(Default)]
struct DesktopGeometry {
    /// 最近一次可信包围盒（KWin 旧口径）。
    bounds: std::sync::RwLock<Option<Rect>>,
    /// 最近一次可信 Mutter 布局快照（含配置序号）。
    layout: std::sync::RwLock<Option<DesktopLayout>>,
    /// 重取来源；`None` 时快照即终值（定值形态，见 [`UinputInput::with_desktop`]）。
    source: Option<GeometrySource>,
}

impl DesktopGeometry {
    /// 定值几何（不重取）。
    fn fixed(desktop: Option<Rect>) -> Self {
        Self {
            bounds: std::sync::RwLock::new(valid(desktop)),
            layout: std::sync::RwLock::new(None),
            source: None,
        }
    }

    /// 可重取的包围盒几何：装配期先探一次作为初值。
    fn refreshed_bounds(source: BoundsSource) -> Self {
        Self {
            bounds: std::sync::RwLock::new(valid(source())),
            layout: std::sync::RwLock::new(None),
            source: Some(GeometrySource::Bounds(source)),
        }
    }

    /// 可重取的 Mutter 布局：装配期不做阻塞往返——布局由注入前按预算读取，
    /// 超时/失败经 `query_layout` 归因，不阻塞 daemon 装配。
    fn refreshed_layout(source: DesktopLayoutSource) -> Self {
        Self {
            bounds: std::sync::RwLock::new(None),
            layout: std::sync::RwLock::new(None),
            source: Some(GeometrySource::Layout(source)),
        }
    }

    fn get_bounds(&self) -> Option<Rect> {
        *self.bounds.read().unwrap_or_else(|p| p.into_inner())
    }

    fn get_layout(&self) -> Option<DesktopLayout> {
        self.layout
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn store_layout(&self, layout: Option<DesktopLayout>) {
        *self.layout.write().unwrap_or_else(|p| p.into_inner()) = layout;
    }

    /// 是否可能重取到几何（把「此刻没有」与「永远没有」分开：前者在建立期
    /// 确认才构成能力缺口，且缺口带具体原因）。
    fn refreshable(&self) -> bool {
        self.source.is_some()
    }

    /// 注入前重取（Bounds 来源）：给不出可信几何即能力缺口，不按过期快照注入。
    ///
    /// Layout 来源由 [`query_layout`] 单独重取（需要配置序号），不走本入口。
    fn refresh(&self) -> std::result::Result<(), SetupFailure> {
        let Some(GeometrySource::Bounds(source)) = self.source.as_ref() else {
            return Ok(());
        };
        match valid(source()) {
            Some(fresh) => {
                *self.bounds.write().unwrap_or_else(|p| p.into_inner()) = Some(fresh);
                Ok(())
            }
            None => {
                *self.bounds.write().unwrap_or_else(|p| p.into_inner()) = None;
                Err(SetupFailure::CapabilityGap(
                    "uinput: no trustworthy desktop geometry (display layout changed or not published)"
                        .into(),
                ))
            }
        }
    }

    /// 注入前重取（异步形态）：同步往返放阻塞线程池，并套 §19 输入预算。
    ///
    /// `refresh` 里的合成器往返是同步阻塞调用：直接放在 async 请求路径上会占住
    /// tokio worker，且 KWin 无应答时永不返回（`input.send` 既无退出码也无错误
    /// 信息——正是本单要消除的失败形态）。超时按**通道级失败**归因，不冒充能力
    /// 缺口：「探测没答」与「几何此刻不可信」是两类事实，混同会让 dispatcher
    /// 只跳过本次操作、而不是摘除已确认无应答的通道。
    async fn refresh_blocking(
        self: &std::sync::Arc<Self>,
        budget: std::time::Duration,
    ) -> std::result::Result<(), SetupFailure> {
        let geometry = std::sync::Arc::clone(self);
        let work = tokio::task::spawn_blocking(move || geometry.refresh());
        match tokio::time::timeout(budget, work).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_error)) => Err(SetupFailure::Unavailable(AgentShellError::Input(format!(
                "uinput: desktop geometry refresh task failed: {join_error}"
            )))),
            Err(_elapsed) => Err(SetupFailure::Unavailable(AgentShellError::Timeout(format!(
                "uinput: desktop geometry refresh did not complete within {}ms (compositor unresponsive)",
                budget.as_millis()
            )))),
        }
    }
}

fn layout_is_usable(layout: &DesktopLayout) -> bool {
    !layout.monitors.is_empty() && layout.bounds().is_some()
}

fn layout_failure(err: LayoutError) -> SetupFailure {
    match err {
        LayoutError::Read(msg) => SetupFailure::CapabilityGap(format!(
            "uinput: Mutter DisplayConfig layout read failed: {msg}"
        )),
        LayoutError::Invalid(msg) => {
            SetupFailure::CapabilityGap(format!("uinput: Mutter display layout invalid: {msg}"))
        }
    }
}

/// 读取一次布局并校验其可用性（阻塞往返 + 输入预算）。
async fn query_layout(
    source: &DesktopLayoutSource,
    budget: std::time::Duration,
) -> std::result::Result<DesktopLayout, SetupFailure> {
    query_layout_before(source, tokio::time::Instant::now() + budget).await
}

/// 在绝对截止前读取一次布局；阻塞池排队与线程启动耗时都计入同一截止，且
/// 单次读取不超过 `MAX_LAYOUT_READ`。返回时已逾期的成功结果一律拒绝（C-054）。
async fn query_layout_before(
    source: &DesktopLayoutSource,
    deadline: tokio::time::Instant,
) -> std::result::Result<DesktopLayout, SetupFailure> {
    let now = tokio::time::Instant::now();
    if deadline <= now {
        return Err(layout_read_exceeded_budget());
    }
    let read_deadline = deadline.min(now + MAX_LAYOUT_READ);
    let read_budget = read_deadline.saturating_duration_since(now);
    let source = std::sync::Arc::clone(source);
    let absolute = read_deadline.into_std();
    let work = tokio::task::spawn_blocking(move || {
        // 排队耗时在阻塞线程真正开始时才扣除：传给底层读取的只能是此刻的
        // 剩余时间，不能按调用时刻重新给一份原时长。
        let remaining = absolute.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(LayoutError::Read(format!(
                "GetCurrentState did not complete within {}ms",
                read_budget.as_millis()
            )));
        }
        source(remaining)
    });
    let layout = match tokio::time::timeout_at(read_deadline + QUERY_GRACE, work).await {
        Ok(Ok(Ok(layout))) => {
            if tokio::time::Instant::now() > read_deadline {
                return Err(SetupFailure::CapabilityGap(format!(
                    "uinput: Mutter DisplayConfig layout read completed after the {}ms deadline; result rejected",
                    read_budget.as_millis()
                )));
            }
            layout
        }
        Ok(Ok(Err(err))) => return Err(layout_failure(err)),
        Ok(Err(join_error)) => {
            return Err(SetupFailure::CapabilityGap(format!(
                "uinput: Mutter display layout read task failed: {join_error}"
            )))
        }
        Err(_elapsed) => {
            return Err(SetupFailure::CapabilityGap(format!(
                "uinput: Mutter DisplayConfig layout read timed out within {}ms",
                read_budget.as_millis()
            )))
        }
    };
    if !layout_is_usable(&layout) {
        return Err(SetupFailure::CapabilityGap(
            "uinput: Mutter display layout invalid: no active desktop rectangle".into(),
        ));
    }
    Ok(layout)
}

fn layout_read_exceeded_budget() -> SetupFailure {
    SetupFailure::CapabilityGap(
        "uinput: Mutter DisplayConfig layout read exceeded the remaining operation budget".into(),
    )
}

/// 在调用方给出的截止前读取布局；剩余预算不足时直接失败，不再启动新的阻塞
/// 读取。授权待确认让位后的后备必须按这条路径消耗剩余预算，否则外层超时会
/// 先返回通用超时并覆盖主回执。
async fn query_layout_until(
    source: &DesktopLayoutSource,
    deadline: Option<tokio::time::Instant>,
) -> std::result::Result<DesktopLayout, SetupFailure> {
    match deadline {
        Some(deadline) => query_layout_before(source, deadline).await,
        None => query_layout(source, INPUT_TIMEOUT).await,
    }
}

fn deadline_expired(deadline: Option<tokio::time::Instant>) -> bool {
    deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
}

fn setup_failure_message(failure: SetupFailure) -> String {
    match failure {
        SetupFailure::CapabilityGap(msg) => msg,
        SetupFailure::Pending(err) | SetupFailure::Unavailable(err) => err.to_string(),
    }
}

/// 丢弃尺寸非正的几何（零面积桌面无法把像素换算成设备轴值）。
fn valid(desktop: Option<Rect>) -> Option<Rect> {
    desktop.filter(|d| d.width > 0 && d.height > 0)
}

/// 布局坐标 → 设备绝对轴值（C-054）。
///
/// 目标必须落在活动矩形并集内（左/上含、右/下不含）；随后按全桌面外接矩形
/// 归一化到 `(X-left+0.5)/W`，再映射到设备轴闭区间 `[min,max]`（半整取大）。
/// 空隙与越界目标直接报错，不钳到最近屏幕。
fn map_layout_target(
    layout: &DesktopLayout,
    x: i32,
    y: i32,
) -> std::result::Result<(i32, i32), String> {
    map_layout_target_over(
        layout,
        x,
        y,
        (ABS_RANGE_MIN, ABS_RANGE_MAX),
        (ABS_RANGE_MIN, ABS_RANGE_MAX),
    )
}

fn map_layout_target_over(
    layout: &DesktopLayout,
    x: i32,
    y: i32,
    x_axis: (i32, i32),
    y_axis: (i32, i32),
) -> std::result::Result<(i32, i32), String> {
    let Some(bounds) = layout.bounds() else {
        return Err("uinput: Mutter display layout has no active desktop rectangle".into());
    };
    if !layout.contains(x, y) {
        return Err(format!(
            "uinput: target ({x},{y}) is outside the active desktop layout \
             (union {}x{} at {},{}); no event submitted",
            bounds.width, bounds.height, bounds.x, bounds.y
        ));
    }
    let norm_x = (f64::from(x) - f64::from(bounds.x) + 0.5) / f64::from(bounds.width);
    let norm_y = (f64::from(y) - f64::from(bounds.y) + 0.5) / f64::from(bounds.height);
    Ok((
        map_axis(norm_x, x_axis.0, x_axis.1),
        map_axis(norm_y, y_axis.0, y_axis.1),
    ))
}

fn map_axis(norm: f64, min: i32, max: i32) -> i32 {
    let span = i64::from(max) - i64::from(min);
    let scaled = (norm * span as f64 + 0.5).floor() as i64;
    (i64::from(min) + scaled).clamp(i64::from(min), i64::from(max)) as i32
}

/// 一次已校验的绝对定位（映射序号与设备轴值），由建立期准备、注入期提交。
#[derive(Clone, Copy)]
struct PreparedPointer {
    x: i32,
    y: i32,
    dev_x: i32,
    dev_y: i32,
    serial: u32,
}

/// `/dev/uinput` 写入句柄边界。
///
/// 生产路径直写设备节点；测试替身只替换内核 ioctl/写入，几何与能力判定仍走
/// 生产代码——建链期语义因此能在没有 `/dev/uinput` 的环境（CI 常态）实际执行
/// 断言，而不是以零断言的提前返回记账。
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecordedEntry {
    Input(u16, u16, i32),
    LayoutRead(u32),
}

#[cfg(test)]
pub(crate) type RecordedEvents = std::sync::Arc<std::sync::Mutex<Vec<RecordedEntry>>>;

enum Device {
    /// 已打开的 `/dev/uinput` 写句柄。
    Uinput(std::fs::File),
    /// 测试替身：登记与写入立即成功，不触碰内核。
    #[cfg(test)]
    Detached,
    /// 测试替身：记录写入事件，并可在第 N 次写入后注入失败。
    #[cfg(test)]
    Recording {
        events: RecordedEvents,
        fail_after: Option<usize>,
        writes: std::sync::atomic::AtomicUsize,
    },
}

impl Device {
    #[cfg(test)]
    fn recording(fail_after: Option<usize>) -> (Self, RecordedEvents) {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self::Recording {
                events: std::sync::Arc::clone(&events),
                fail_after,
                writes: std::sync::atomic::AtomicUsize::new(0),
            },
            events,
        )
    }

    /// 注册虚拟设备（ioctl 位设置 + legacy setup write + UI_DEV_CREATE）。
    fn register(&self) -> std::io::Result<()> {
        match self {
            Self::Uinput(file) => register_device(file),
            #[cfg(test)]
            Self::Detached | Self::Recording { .. } => Ok(()),
        }
    }

    /// 写一条 `input_event`（不含 SYN）。
    fn write(&self, type_: u16, code: u16, value: i32) -> std::io::Result<()> {
        match self {
            Self::Uinput(file) => write_event(file, type_, code, value),
            #[cfg(test)]
            Self::Detached => Ok(()),
            #[cfg(test)]
            Self::Recording {
                events,
                fail_after,
                writes,
            } => {
                let index = writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if fail_after.is_some_and(|limit| index >= limit) {
                    return Err(std::io::Error::other("injected write failure"));
                }
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(RecordedEntry::Input(type_, code, value));
                Ok(())
            }
        }
    }

    /// 帧尾 `SYN_REPORT`。
    fn sync(&self) -> std::io::Result<()> {
        match self {
            Self::Uinput(file) => sync(file),
            #[cfg(test)]
            Self::Detached => Ok(()),
            #[cfg(test)]
            Self::Recording { .. } => self.write(EV_SYN, SYN_REPORT, 0),
        }
    }
}

/// uinput 直写注入后端。
pub struct UinputInput {
    /// 设备写入边界（生产为 `/dev/uinput`，构造时探测可写性）。
    device: Device,
    /// 桌面逻辑几何；`None` 时绝对坐标无法换算成设备轴值。
    /// `Arc` 供重取经 `spawn_blocking` 移入阻塞线程（[`DesktopGeometry::refresh_blocking`]）。
    geometry: std::sync::Arc<DesktopGeometry>,
    /// 设备是否声明了绝对 X/Y 轴（可做全桌面定位的指针）。
    ///
    /// 只有声明绝对轴的设备才可对 `Move`/`ClickAt` 声明能力；仅能发按钮的
    /// 候选必须如实报能力缺口，不得把按钮写成绝对定位。
    absolute_axes: bool,
    /// 虚拟设备是否已创建（UI_DEV_CREATE 已调用）。
    created: Mutex<bool>,
    /// 建立期准备好的绝对定位（映射序号 + 设备轴值），供紧随其后的注入提交。
    prepared: std::sync::Mutex<Option<PreparedPointer>>,
    /// 串行化注入：单一 uinput fd 上多事件序列必须原子提交，否则并发调用会
    /// 交错 press/release 帧（type_text 字符间 sleep 是 await 点，最易触发）。
    /// 整 op（含 sleep 段）持 guard，故用 tokio Mutex（对齐 XTest 的 inject_lock）。
    inject_lock: Mutex<()>,
}

impl UinputInput {
    /// 构造候选实例。探测 `/dev/uinput` 可写（open O_WRONLY|O_NONBLOCK）；
    /// 不可写/权限不足返回 `Err`，由 dispatcher 跳过并记录失败原因。
    pub fn new() -> Result<Self> {
        Self::with_desktop(None)
    }

    /// 带定值桌面几何构造（绝对坐标定位用，快照不再重取）。
    ///
    /// 设备轴区间 `[0, ABS_RANGE_MAX]` 由合成器线性映射到整块桌面，故像素坐标
    /// 必须按桌面尺寸换算（见 [`pixel_to_abs`]）；装配层给不出几何时保持 `None`，
    /// 该候选对 `mouse_move` 声明能力缺口而不是注入到错误位置。
    pub fn with_desktop(desktop: Option<Rect>) -> Result<Self> {
        Self::open(DesktopGeometry::fixed(desktop))
    }

    /// 带几何来源构造：装配期探一次作初值，每次移动注入前重取。
    ///
    /// 显示布局在 daemon 生命周期内可能变化（常驻 `--socket` 形态尤其），按装配期
    /// 包围盒换算会让 `--at` 落到用户未指定的位置且 rc=0。重取仍给不出可信几何时
    /// 该候选声明能力缺口，交给 dispatcher 换候选或报可归因错误。
    pub fn with_geometry_source(source: DesktopGeometrySource) -> Result<Self> {
        let geometry = match source {
            DesktopGeometrySource::Bounds(source) => DesktopGeometry::refreshed_bounds(source),
            DesktopGeometrySource::Layout(source) => DesktopGeometry::refreshed_layout(source),
        };
        Self::open(geometry)
    }

    fn open(geometry: DesktopGeometry) -> Result<Self> {
        let device = open_uinput().map_err(|e| {
            // 按 errno 区分诊断：节点缺失（ENOENT/ENODEV）与权限不足（EACCES/EPERM）
            // 是两种不同的环境故障，混用「not writable」会误导排障。
            let reason = match e.raw_os_error() {
                Some(libc::ENOENT) | Some(libc::ENODEV) => "/dev/uinput not present".to_string(),
                Some(libc::EACCES) | Some(libc::EPERM) => {
                    format!("/dev/uinput not writable: {e}")
                }
                _ => format!("/dev/uinput open failed: {e}"),
            };
            AgentShellError::BackendUnavailable(reason)
        })?;
        Ok(Self::assemble(Device::Uinput(device), geometry))
    }

    /// 生产句柄与测试替身共用的装配路径。
    fn assemble(device: Device, geometry: DesktopGeometry) -> Self {
        Self {
            device,
            geometry: std::sync::Arc::new(geometry),
            absolute_axes: true,
            created: Mutex::new(false),
            prepared: std::sync::Mutex::new(None),
            inject_lock: Mutex::new(()),
        }
    }

    /// 测试用：设备替身 + 常规几何来源构造，建链期语义不依赖 `/dev/uinput`。
    #[cfg(test)]
    fn detached(source: DesktopGeometrySource) -> Self {
        let geometry = match source {
            DesktopGeometrySource::Bounds(source) => DesktopGeometry::refreshed_bounds(source),
            DesktopGeometrySource::Layout(source) => DesktopGeometry::refreshed_layout(source),
        };
        Self::assemble(Device::Detached, geometry)
    }

    /// 测试用：仅记录写入事件的设备 + 给定几何。
    #[cfg(test)]
    fn recording(geometry: DesktopGeometry, fail_after: Option<usize>) -> (Self, RecordedEvents) {
        let (device, events) = Device::recording(fail_after);
        (Self::assemble(device, geometry), events)
    }

    /// 测试用：与调用方共享同一事件日志，便于把布局读取序号与设备事件排在同一条时间线。
    #[cfg(test)]
    fn recording_with_log(
        geometry: DesktopGeometry,
        fail_after: Option<usize>,
        events: RecordedEvents,
    ) -> Self {
        let device = Device::Recording {
            events,
            fail_after,
            writes: std::sync::atomic::AtomicUsize::new(0),
        };
        Self::assemble(device, geometry)
    }

    /// 测试用：只声明按钮、不声明绝对轴的候选（C-054 门控）。
    #[cfg(test)]
    fn detached_buttons_only(source: DesktopLayoutSource) -> Self {
        let mut input = Self::assemble(Device::Detached, DesktopGeometry::refreshed_layout(source));
        input.absolute_axes = false;
        input
    }

    /// 测试用：只声明按钮的记录型候选（断言被门控拒绝时没有写入任何事件）。
    #[cfg(test)]
    fn recording_buttons_only(source: DesktopLayoutSource) -> (Self, RecordedEvents) {
        let (device, events) = Device::recording(None);
        let mut input = Self::assemble(device, DesktopGeometry::refreshed_layout(source));
        input.absolute_axes = false;
        (input, events)
    }

    /// 测试用：设备替身 + 定值几何（无重取来源），即 `with_desktop(None)` 的装配形态。
    #[cfg(test)]
    fn detached_fixed(desktop: Option<Rect>) -> Self {
        Self::assemble(Device::Detached, DesktopGeometry::fixed(desktop))
    }

    /// 续结当前布局来源（仅 Layout 模式有）。
    fn layout_source(&self) -> Option<DesktopLayoutSource> {
        match self.geometry.source.as_ref() {
            Some(GeometrySource::Layout(source)) => Some(std::sync::Arc::clone(source)),
            _ => None,
        }
    }

    fn set_prepared(&self, prepared: Option<PreparedPointer>) {
        *self.prepared.lock().unwrap_or_else(|p| p.into_inner()) = prepared;
    }

    fn take_prepared(&self) -> Option<PreparedPointer> {
        self.prepared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 建立期准备：校验绝对轴、读取布局并映射目标、核对移动前配置序号。
    ///
    /// 不写入任何事件，失败可安全让位（C-055）；准备好的映射交给紧随其后的
    /// 注入提交。
    async fn prepare_pointer_until(
        &self,
        x: i32,
        y: i32,
        deadline: Option<tokio::time::Instant>,
    ) -> std::result::Result<Option<PreparedPointer>, SetupFailure> {
        match self.geometry.source.as_ref() {
            Some(GeometrySource::Layout(source)) => {
                if !self.absolute_axes {
                    return Err(SetupFailure::CapabilityGap(
                        "uinput: device does not declare absolute X/Y axes; absolute pointer unavailable"
                            .into(),
                    ));
                }
                let source = std::sync::Arc::clone(source);
                let mapped = query_layout_until(&source, deadline).await?;
                let (dev_x, dev_y) =
                    map_layout_target(&mapped, x, y).map_err(SetupFailure::CapabilityGap)?;
                let check = query_layout_until(&source, deadline).await?;
                if check.serial != mapped.serial {
                    self.geometry.store_layout(None);
                    return Err(SetupFailure::CapabilityGap(format!(
                        "uinput: Mutter display layout changed before move (serial {} -> {}); no frame submitted",
                        mapped.serial, check.serial
                    )));
                }
                self.geometry.store_layout(Some(mapped.clone()));
                Ok(Some(PreparedPointer {
                    x,
                    y,
                    dev_x,
                    dev_y,
                    serial: mapped.serial,
                }))
            }
            Some(GeometrySource::Bounds(_)) => {
                let budget = match deadline {
                    Some(deadline) => {
                        deadline.saturating_duration_since(tokio::time::Instant::now())
                    }
                    None => INPUT_TIMEOUT,
                };
                if budget.is_zero() {
                    return Err(SetupFailure::CapabilityGap(
                        "uinput: desktop geometry refresh exceeded the remaining operation budget"
                            .into(),
                    ));
                }
                self.geometry.refresh_blocking(budget).await?;
                if self.geometry.get_bounds().is_none() {
                    return Err(SetupFailure::CapabilityGap(
                        "uinput: no desktop geometry; absolute pointer unavailable".into(),
                    ));
                }
                Ok(None)
            }
            None => {
                if self.geometry.get_bounds().is_none() && self.geometry.get_layout().is_none() {
                    return Err(SetupFailure::CapabilityGap(
                        "uinput: no desktop geometry; absolute pointer unavailable".into(),
                    ));
                }
                Ok(None)
            }
        }
    }

    /// 旧口径（KWin 包围盒）下的像素 → 设备轴换算。
    fn legacy_axis_coords(&self, x: i32, y: i32) -> Result<(i32, i32)> {
        let desktop = self.geometry.get_bounds().ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "uinput: no desktop geometry; absolute pointer unavailable".into(),
            )
        })?;
        Ok((
            pixel_to_abs(x, desktop.x, desktop.width),
            pixel_to_abs(y, desktop.y, desktop.height),
        ))
    }

    /// 提交完整绝对移动帧（ABS X/Y + 帧尾 SYN_REPORT）。
    async fn write_move_frame(&self, dev_x: i32, dev_y: i32) -> Result<()> {
        self.emit(EV_ABS, ABS_X, dev_x)?;
        self.emit(EV_ABS, ABS_Y, dev_y)?;
        self.sync()
    }

    /// 依序同步提交按钮按下与释放（各自以 SYN_REPORT 结束）。
    async fn write_button(&self, button: MouseButton) -> Result<()> {
        let code = evdev_mouse_button(button) as u16;
        self.emit(EV_KEY, code, 1)?;
        self.sync()?;
        self.emit(EV_KEY, code, 0)?;
        self.sync()
    }

    /// 写一条 `input_event`（不含 SYN）；失败按注入期错误归因。
    fn emit(&self, type_: u16, code: u16, value: i32) -> Result<()> {
        self.device.write(type_, code, value).map_err(input_err)
    }

    /// 帧尾 `SYN_REPORT`。
    fn sync(&self) -> Result<()> {
        self.device.sync().map_err(input_err)
    }

    /// 首次注入时注册虚拟设备（ioctl 位设置 + UI_DEV_CREATE），跨调用复用。
    async fn ensure_created(&self) -> Result<()> {
        let mut created = self.created.lock().await;
        if *created {
            return Ok(());
        }
        self.device.register().map_err(|e| {
            AgentShellError::BackendUnavailable(format!("uinput device setup failed: {e}"))
        })?;
        // UI_DEV_CREATE 返回只代表内核已注册设备：合成器的 libinput 尚未打开新的
        // evdev 节点，此刻写入的事件没有任何读者，会被**静默丢弃**（CLI 每次调用
        // 都是新 daemon + 新设备，故表现为「uinput 后端恒无效果且 rc=0」）。
        // 实测（KDE Plasma 6.7.5 + KWin/libinput）：创建后立即注入 0 送达，
        // +100ms 起全部送达——取 200ms 留余量，一次性成本。
        tokio::time::sleep(DEVICE_SETTLE_DELAY).await;
        *created = true;
        Ok(())
    }

    async fn ensure_ready_until(
        &self,
        op: Op<'_>,
        deadline: Option<tokio::time::Instant>,
    ) -> std::result::Result<(), SetupFailure> {
        self.set_prepared(None);
        // 设备注册/稳定等待发生在任何注入之前——dispatcher 据此安全降级重放。
        if let Some(deadline) = deadline {
            match tokio::time::timeout_at(deadline, self.ensure_created()).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(SetupFailure::CapabilityGap(
                        "uinput: device creation settle exceeded the remaining operation budget"
                            .into(),
                    ))
                }
            }
        } else {
            self.ensure_created().await?;
        }
        match op {
            // 移动前完成布局映射与序号核对：失败尚未注入任何事件，可安全让位。
            Op::Move(x, y) | Op::ClickAt(x, y, _) => {
                let prepared = self.prepare_pointer_until(x, y, deadline).await?;
                self.set_prepared(prepared);
            }
            _ => {}
        }
        Ok(())
    }

    async fn mouse_move_until(
        &self,
        x: i32,
        y: i32,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        if self.layout_source().is_some() {
            let prepared = match self.take_prepared() {
                Some(p) if p.x == x && p.y == y => p,
                _ => self
                    .prepare_pointer_until(x, y, deadline)
                    .await
                    .map_err(setup_failure_into_error)?
                    .ok_or_else(|| {
                        AgentShellError::BackendUnavailable(
                            "uinput: layout mapping required for absolute move".into(),
                        )
                    })?,
            };
            if deadline_expired(deadline) {
                return Err(AgentShellError::Timeout(
                    "uinput: absolute move deadline expired before move frame; no event submitted"
                        .into(),
                ));
            }
            return self.write_move_frame(prepared.dev_x, prepared.dev_y).await;
        }
        let (dev_x, dev_y) = self.legacy_axis_coords(x, y)?;
        if deadline_expired(deadline) {
            return Err(AgentShellError::Timeout(
                "uinput: absolute move deadline expired before move frame; no event submitted"
                    .into(),
            ));
        }
        self.write_move_frame(dev_x, dev_y).await
    }

    async fn mouse_click_at_until(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        let Some(source) = self.layout_source() else {
            let (dev_x, dev_y) = self.legacy_axis_coords(x, y)?;
            if deadline_expired(deadline) {
                return Err(AgentShellError::Timeout(
                    "uinput: absolute click deadline expired before move frame; no event submitted"
                        .into(),
                ));
            }
            self.write_move_frame(dev_x, dev_y).await?;
            if deadline_expired(deadline) {
                return Err(AgentShellError::Input(
                    "uinput: operation budget expired before button; button not submitted after move"
                        .into(),
                ));
            }
            return self.write_button(button).await;
        };
        let prepared = match self.take_prepared() {
            Some(p) if p.x == x && p.y == y => p,
            _ => self
                .prepare_pointer_until(x, y, deadline)
                .await
                .map_err(setup_failure_into_error)?
                .ok_or_else(|| {
                    AgentShellError::BackendUnavailable(
                        "uinput: layout mapping required for absolute click".into(),
                    )
                })?,
        };
        if deadline_expired(deadline) {
            return Err(AgentShellError::Timeout(
                "uinput: absolute click deadline expired before move frame; no event submitted"
                    .into(),
            ));
        }
        // 1. 完整提交绝对移动帧（ABS X/Y + SYN_REPORT）。
        self.write_move_frame(prepared.dev_x, prepared.dev_y)
            .await?;
        // 2. 移动后再核对配置序号：布局变化或不可读时不送按钮（注入已开始，
        //    不重放、不延迟补发）。
        let check = match query_layout_until(&source, deadline).await {
            Ok(layout) => layout,
            Err(failure) => {
                self.geometry.store_layout(None);
                return Err(AgentShellError::Input(format!(
                    "{}; button not submitted after move",
                    setup_failure_message(failure)
                )));
            }
        };
        if check.serial != prepared.serial {
            self.geometry.store_layout(None);
            return Err(AgentShellError::Input(format!(
                "uinput: Mutter display layout changed after move (serial {} -> {}); button not submitted",
                prepared.serial, check.serial
            )));
        }
        if deadline_expired(deadline) {
            self.geometry.store_layout(None);
            return Err(AgentShellError::Input(
                "uinput: operation budget expired before button; button not submitted after move"
                    .into(),
            ));
        }
        self.geometry.store_layout(Some(check));
        // 3. 序号一致才依序同步提交按钮按下与释放。
        self.write_button(button).await
    }
}

#[cfg(test)]
impl UinputInput {
    /// 跨模块测试用：真实 uinput 布局换算与写入顺序 + 记录型设备替身。
    pub(crate) fn test_recording_with_layout(
        source: DesktopLayoutSource,
    ) -> (Self, RecordedEvents) {
        Self::recording(DesktopGeometry::refreshed_layout(source), None)
    }

    pub(crate) fn test_recorded_inputs(events: &RecordedEvents) -> Vec<(u16, u16, i32)> {
        events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|entry| match entry {
                RecordedEntry::Input(kind, code, value) => Some((*kind, *code, *value)),
                RecordedEntry::LayoutRead(_) => None,
            })
            .collect()
    }
}

fn setup_failure_into_error(failure: SetupFailure) -> AgentShellError {
    match failure {
        SetupFailure::CapabilityGap(msg) => AgentShellError::BackendUnavailable(msg),
        SetupFailure::Pending(err) | SetupFailure::Unavailable(err) => err,
    }
}

/// 打开 `/dev/uinput`（O_WRONLY | O_NONBLOCK）。
fn open_uinput() -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/uinput")
}

/// 注册虚拟设备：事件类型位、键位、相对/绝对位、legacy setup write、UI_DEV_CREATE。
///
/// 顺序不可颠倒：`UI_DEV_CREATE` 是「提交」而非「构造」。内核
/// `uinput_create_device` 对 `state != UIST_SETUP_COMPLETE` 的 udev 直接
/// `-EINVAL`（无 dmesg），而 state 只有先 `write` 完整 `uinput_user_dev`
/// （`uinput_setup_device_legacy`）才置位。
fn register_device(file: &std::fs::File) -> std::io::Result<()> {
    let fd = file.as_raw_fd();
    set_bit(fd, UI_SET_EVBIT, EV_KEY)?;
    set_bit(fd, UI_SET_EVBIT, EV_REL)?;
    set_bit(fd, UI_SET_EVBIT, EV_ABS)?;
    for range in KEY_CODE_RANGES {
        for code in range.clone() {
            set_bit(fd, UI_SET_KEYBIT, code as u16)?;
        }
    }
    set_bit(fd, UI_SET_RELBIT, REL_WHEEL)?;
    set_bit(fd, UI_SET_RELBIT, REL_HWHEEL)?;
    set_bit(fd, UI_SET_ABSBIT, ABS_X)?;
    set_bit(fd, UI_SET_ABSBIT, ABS_Y)?;
    // 显式声明 pointer：ABS 轴 + BTN_LEFT 组合在部分合成器下依赖启发式归类，
    // 标 INPUT_PROP_POINTER 使其确定性地被 libinput 当作指针（带光标）。
    set_bit(fd, UI_SET_PROPBIT, INPUT_PROP_POINTER)?;

    // Legacy uinput 路径：一次性 write 完整 struct uinput_user_dev（内核要求
    // 单次 write 的 count == sizeof(struct)），随后 UI_DEV_CREATE（无参数）。
    write_all_once(file, pod_bytes(&new_user_dev()))?;
    let ret = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 构造 legacy `uinput_user_dev` 设备描述（name/id/ABS 范围）。
fn new_user_dev() -> UinputUserDev {
    let mut dev = UinputUserDev {
        name: [0u8; UINPUT_MAX_NAME_SIZE],
        id: InputId {
            bustype: BUS_VIRTUAL,
            vendor: 0,
            product: 0,
            version: 0,
        },
        ff_effects_max: 0,
        absmax: [0; ABS_CNT],
        absmin: [0; ABS_CNT],
        absfuzz: [0; ABS_CNT],
        absflat: [0; ABS_CNT],
    };
    dev.name[..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME);
    dev.absmax[ABS_X as usize] = ABS_RANGE_MAX;
    dev.absmax[ABS_Y as usize] = ABS_RANGE_MAX;
    dev
}

/// `UI_SET_*_BIT` ioctl：第三个参数为位索引（int）。
fn set_bit(fd: RawFd, request: libc::c_ulong, code: u16) -> std::io::Result<()> {
    let ret = unsafe { libc::ioctl(fd, request, code as libc::c_int) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// repr(C) POD 的字节视图（用于单次 write 到 uinput fd）。
fn pod_bytes<T>(value: &T) -> &[u8] {
    // SAFETY: 调用方仅传 repr(C) 且无内部指针的 POD；切片生命周期绑定入参。
    unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) }
}

/// 单次 `write` 全量字节到 uinput fd；短写视为错误。
///
/// 刻意不用 `Write::write_all`：legacy setup 要求**一次** write 提交完整
/// `uinput_user_dev`，内核按 `count != sizeof(struct)` 拒绝分片。
fn write_all_once(file: &std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    // SAFETY: bytes 是有效切片，len 为其真实字节长度；uinput 是字符设备，
    // write 语义与文件一致。
    let written = unsafe {
        libc::write(
            file.as_raw_fd(),
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
        )
    };
    if written < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if written as usize != bytes.len() {
        return Err(std::io::Error::other(format!(
            "short write to uinput: {written}/{} bytes",
            bytes.len()
        )));
    }
    Ok(())
}

/// 写一条 input_event（不含 SYN）。
fn write_event(file: &std::fs::File, type_: u16, code: u16, value: i32) -> std::io::Result<()> {
    let ev = InputEvent {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_,
        code,
        value,
    };
    write_all_once(file, pod_bytes(&ev))
}

/// 帧尾 SYN_REPORT：告知合成器上一帧事件已完整，可立即消费。
fn sync(file: &std::fs::File) -> std::io::Result<()> {
    write_event(file, EV_SYN, SYN_REPORT, 0)
}

/// 桌面像素坐标 → 设备绝对轴值（`[0, ABS_RANGE_MAX]`）。
///
/// 合成器把设备轴区间线性映射到整块桌面逻辑几何（KWin 按
/// `libinput_event_pointer_get_absolute_x_transformed(event, workspace.width)` 折算），
/// 故换算必须按桌面尺寸而非设备单位：`origin` 为桌面几何左上角（输出包围盒
/// 原点），`span` 为对应轴的逻辑像素数。区间取整误差 ≤1px，由「点击目标为
/// 元素中心」的吸收能力覆盖；越界坐标夹取到桌面边缘。
fn pixel_to_abs(pixel: i32, origin: i32, span: i32) -> i32 {
    if span <= 0 {
        return 0;
    }
    let rel = i64::from(pixel - origin).clamp(0, i64::from(span - 1));
    let max = i64::from(ABS_RANGE_MAX);
    ((rel * max + i64::from(span) / 2) / i64::from(span)) as i32
}

#[async_trait]
impl InputService for UinputInput {
    fn name(&self) -> &'static str {
        "uinput"
    }

    async fn is_available(&self) -> bool {
        // 构造期已验证 /dev/uinput 可写；设备创建延迟到首次注入。
        true
    }

    async fn health(&self) -> ComponentHealth {
        match *self.created.lock().await {
            true => ComponentHealth::Healthy,
            false => ComponentHealth::Degraded("uinput device not yet created (lazy)".into()),
        }
    }

    async fn ensure_ready(&self, op: Op<'_>) -> Result<(), super::dispatcher::SetupFailure> {
        self.ensure_ready_until(op, None).await
    }

    async fn ensure_ready_within(
        &self,
        op: Op<'_>,
        budget: std::time::Duration,
    ) -> Result<(), super::dispatcher::SetupFailure> {
        self.ensure_ready_until(op, Some(tokio::time::Instant::now() + budget))
            .await
    }

    fn supports(&self, op: Op<'_>) -> bool {
        // 绝对定位须同时满足：设备声明绝对 X/Y 轴（会话可识别为全桌面指针）
        // 与可取得桌面映射。缺任一即声明能力缺口，不做「看起来成功、实际点错
        // 位置」的注入；有重取来源时把判定推到建立期，缺口原因更具体。
        match op {
            Op::Move(..) | Op::ClickAt(..) => {
                self.absolute_axes
                    && (self.geometry.get_bounds().is_some()
                        || self.geometry.get_layout().is_some()
                        || self.geometry.refreshable())
            }
            _ => true,
        }
    }

    fn gnome_absolute_pointer_eligible(&self) -> bool {
        true
    }

    async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        // combo_to_press_sequence 的 bool 是 is_temp_shift 标记，非 down 状态；
        // press 阶段统一置 1，逆序释放置 0（临时 shift 在其实体键后弹起）。
        let order = combo_to_press_sequence(combo).map_err(AgentShellError::Input)?;
        for (code, _) in &order {
            self.emit(EV_KEY, *code as u16, 1)?;
            self.sync()?;
        }
        for (code, _) in order.iter().rev() {
            self.emit(EV_KEY, *code as u16, 0)?;
            self.sync()?;
        }
        Ok(())
    }

    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        // 整 op 持锁（含字符间 sleep）：并发调用不得交错字符序列。
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        for c in text.chars() {
            let (code, shift) = char_to_evdev(c)
                .ok_or_else(|| AgentShellError::Input(format!("cannot type character {c:?}")))?;
            if shift {
                self.emit(EV_KEY, KEY_LEFTSHIFT, 1)?;
                self.sync()?;
            }
            self.emit(EV_KEY, code as u16, 1)?;
            self.sync()?;
            self.emit(EV_KEY, code as u16, 0)?;
            self.sync()?;
            if shift {
                self.emit(EV_KEY, KEY_LEFTSHIFT, 0)?;
                self.sync()?;
            }
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(u64::from(delay_ms))).await;
            }
        }
        Ok(())
    }

    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.mouse_move_until(x, y, None).await
    }

    async fn mouse_move_within(&self, x: i32, y: i32, budget: std::time::Duration) -> Result<()> {
        self.mouse_move_until(x, y, Some(tokio::time::Instant::now() + budget))
            .await
    }

    async fn mouse_click_at(&self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.mouse_click_at_until(x, y, button, None).await
    }

    async fn mouse_click_at_within(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        budget: std::time::Duration,
    ) -> Result<()> {
        self.mouse_click_at_until(x, y, button, Some(tokio::time::Instant::now() + budget))
            .await
    }

    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        self.write_button(button).await
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.ensure_created().await?;
        if dy != 0 {
            // 契约 dy>0=向下；evdev REL_WHEEL 正值=向上（=X11 button 4），故取反。
            self.emit(EV_REL, REL_WHEEL, rel_wheel_value(dy))?;
            self.sync()?;
        }
        if dx != 0 {
            // REL_HWHEEL 正值=向右，与契约 dx>0=向右一致，原样写入。
            self.emit(EV_REL, REL_HWHEEL, dx)?;
            self.sync()?;
        }
        Ok(())
    }
}

fn input_err(e: std::io::Error) -> AgentShellError {
    AgentShellError::Input(format!("uinput write: {e}"))
}

/// 垂直滚轮值：契约 dy>0=向下，evdev REL_WHEEL 正值=向上（=X11 button 4），故取反。
fn rel_wheel_value(dy: i32) -> i32 {
    -dy
}

/// 键码是否在设备的 KEYBIT 使能集合内（keymap 产出 + 鼠标按键）。
#[cfg(test)]
fn key_bit_enabled(code: u32) -> bool {
    KEY_CODE_RANGES.iter().any(|r| r.contains(&code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{char_to_evdev, named_to_evdev};
    use agent_shell_core::types::{KeyName, LayoutMode};

    fn rect(width: i32, height: i32) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn desktop_layout(serial: u32, monitors: Vec<Rect>) -> DesktopLayout {
        DesktopLayout {
            serial,
            mode: LayoutMode::Logical,
            monitors,
        }
    }

    fn criteria_layout(serial: u32) -> DesktopLayout {
        desktop_layout(
            serial,
            vec![
                Rect {
                    x: -1280,
                    y: -80,
                    width: 1280,
                    height: 720,
                },
                Rect {
                    x: 0,
                    y: 40,
                    width: 1600,
                    height: 900,
                },
            ],
        )
    }

    fn scripted_layout(
        initial: Vec<std::result::Result<DesktopLayout, LayoutError>>,
        fallback: DesktopLayout,
    ) -> DesktopLayoutSource {
        let queue = std::sync::Mutex::new(std::collections::VecDeque::from(initial));
        std::sync::Arc::new(move |_| {
            queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front()
                .unwrap_or_else(|| Ok(fallback.clone()))
        })
    }

    fn recorded(events: &RecordedEvents) -> Vec<(u16, u16, i32)> {
        timeline(events)
            .into_iter()
            .filter_map(|entry| match entry {
                RecordedEntry::Input(t, c, v) => Some((t, c, v)),
                RecordedEntry::LayoutRead(_) => None,
            })
            .collect()
    }

    fn timeline(events: &RecordedEvents) -> Vec<RecordedEntry> {
        events.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn clear(events: &RecordedEvents) {
        events.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    fn record_layout_read(events: &RecordedEvents, serial: u32) {
        events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(RecordedEntry::LayoutRead(serial));
    }

    #[test]
    fn geometry_refresh_follows_display_layout_changes() {
        use std::sync::atomic::{AtomicI32, Ordering};
        // 定值快照（夹具/`with_desktop` 形态）：无重取来源，refresh 是空操作。
        let fixed = DesktopGeometry::fixed(Some(rect(1920, 1080)));
        fixed.refresh().expect("定值形态没有可失败的重取");
        assert_eq!(fixed.get_bounds().map(|d| d.width), Some(1920));

        // 可重取来源：装配期探一次，之后每次 refresh 取当前显示布局——常驻 daemon
        // 下热插拔/改分辨率后不得再按旧包围盒换算（那会把 --at 点到别处且 rc=0）。
        let width = std::sync::Arc::new(AtomicI32::new(1920));
        let live = std::sync::Arc::clone(&width);
        let geo = DesktopGeometry::refreshed_bounds(std::sync::Arc::new(move || {
            Some(rect(live.load(Ordering::SeqCst), 1080))
        }));
        assert_eq!(
            geo.get_bounds().map(|d| d.width),
            Some(1920),
            "装配期先探一次"
        );
        width.store(3840, Ordering::SeqCst);
        geo.refresh().expect("重取成功");
        assert_eq!(
            geo.get_bounds().map(|d| d.width),
            Some(3840),
            "重取后按新布局换算"
        );
    }

    #[test]
    fn geometry_refresh_gaps_instead_of_reusing_stale_layout() {
        // 来源给不出可信几何 → 能力缺口；快照保持「无」，不回落到过期包围盒。
        let gone = DesktopGeometry::refreshed_bounds(std::sync::Arc::new(|| None));
        assert_eq!(gone.get_bounds(), None, "首次探测不可信即无快照");
        assert!(matches!(
            gone.refresh(),
            Err(SetupFailure::CapabilityGap(_))
        ));
        assert_eq!(gone.get_bounds(), None);

        // 尺寸非正（合成器未公布逻辑尺寸）同样不可信。
        let zero = DesktopGeometry::refreshed_bounds(std::sync::Arc::new(|| Some(rect(0, 0))));
        assert_eq!(zero.get_bounds(), None);
        assert!(matches!(
            zero.refresh(),
            Err(SetupFailure::CapabilityGap(_))
        ));

        // 布局从「未公布」翻转为「已公布」：下一次重取必须拿到几何——缺口只对本次
        // 重取成立，不把「此刻没有」固化成永久缺口。
        let published = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live = std::sync::Arc::clone(&published);
        let geo = DesktopGeometry::refreshed_bounds(std::sync::Arc::new(move || {
            live.load(std::sync::atomic::Ordering::SeqCst)
                .then(|| rect(1920, 1080))
        }));
        assert_eq!(geo.get_bounds(), None);
        published.store(true, std::sync::atomic::Ordering::SeqCst);
        geo.refresh().expect("来源恢复后重取成功");
        assert_eq!(geo.get_bounds().map(|d| d.width), Some(1920));

        // 有来源时能力判定推到建立期（此刻没有 ≠ 稍后没有）；定值形态无该弹性。
        assert!(geo.refreshable());
        assert!(!DesktopGeometry::fixed(None).refreshable());
    }

    #[tokio::test]
    async fn move_setup_reports_geometry_gap_device_independently() {
        // 设备替身覆盖「几何重取失败在建链期报 CapabilityGap」（C-055），不依赖
        // /dev/uinput 可写（CI 常态不可用）。
        let gone =
            UinputInput::detached(DesktopGeometrySource::Bounds(std::sync::Arc::new(|| None)));
        assert!(
            matches!(
                gone.ensure_ready(Op::Move(10, 10)).await,
                Err(SetupFailure::CapabilityGap(_))
            ),
            "几何来源失效必须在建链期报能力缺口"
        );

        let live =
            UinputInput::detached(DesktopGeometrySource::Bounds(std::sync::Arc::new(|| {
                Some(rect(1920, 1080))
            })));
        live.ensure_ready(Op::Move(10, 10))
            .await
            .expect("重取成功即建链就绪");
        assert_eq!(live.geometry.get_bounds().map(|d| d.width), Some(1920));

        // 非移动操作不触发重取：几何来源失效不影响键盘/点击建链。
        assert!(gone
            .ensure_ready(Op::Click(MouseButton::Left))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn geometry_refresh_runs_off_the_async_worker() {
        // 合成器往返是同步阻塞调用：必须在阻塞线程池上执行，否则 KWin 无应答时
        // 占住的 tokio worker 永不返回（`input.send` 既无退出码也无错误信息）。
        let caller = std::thread::current().id();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&seen);
        let geometry = std::sync::Arc::new(DesktopGeometry::refreshed_bounds(std::sync::Arc::new(
            move || {
                record
                    .lock()
                    .expect("record lock")
                    .push(std::thread::current().id());
                Some(rect(1920, 1080))
            },
        )));
        geometry
            .refresh_blocking(INPUT_TIMEOUT)
            .await
            .expect("重取成功");
        let seen = seen.lock().expect("record lock").clone();
        assert_eq!(seen.len(), 2, "装配期首探一次 + 本次重取一次");
        assert_eq!(seen[0], caller, "装配期首探在调用线程");
        assert_ne!(seen[1], caller, "重取必须在阻塞线程池上执行");
    }

    #[tokio::test]
    async fn geometry_refresh_timeout_is_channel_failure_not_capability_gap() {
        // 超时按通道级失败归因：「探测没答」与「几何此刻不可信」是两类事实，
        // 混同会让 dispatcher 只跳过本次操作，而不是摘除已确认无应答的通道。
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = std::sync::Mutex::new(rx);
        let geometry = std::sync::Arc::new(DesktopGeometry::refreshed_bounds(std::sync::Arc::new(
            move || {
                // 装配期首探立即返回；之后的重取卡在无应答的往返上。
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Some(rect(1920, 1080));
                }
                let _ = rx.lock().expect("rx lock").recv();
                Some(rect(1920, 1080))
            },
        )));
        let err = geometry
            .refresh_blocking(std::time::Duration::from_millis(50))
            .await
            .expect_err("无应答的往返必须在预算内超时");
        assert!(
            matches!(err, SetupFailure::Unavailable(_)),
            "超时是通道级失败，不是能力缺口: {err:?}"
        );
        drop(tx); // 放行卡住的阻塞线程，不在用例结束后留悬挂任务
    }

    #[tokio::test]
    async fn geometry_source_refreshes_before_move_injection() {
        use std::sync::atomic::{AtomicI32, Ordering};
        // 设备替身：几何与能力判定走生产代码，内核 ioctl/写入被替换——本用例在
        // 没有 /dev/uinput 的环境（CI 常态）也实际执行全部断言，不提前返回。
        let width = std::sync::Arc::new(AtomicI32::new(1920));
        let source = {
            let width = std::sync::Arc::clone(&width);
            std::sync::Arc::new(move || Some(rect(width.load(Ordering::SeqCst), 1080)))
        };
        let input = UinputInput::detached(DesktopGeometrySource::Bounds(source));
        assert_eq!(
            input.geometry.get_bounds().map(|d| d.width),
            Some(1920),
            "装配期首探"
        );
        // 装配后显示布局变化：按过期包围盒换算会把 --at 点到用户未指定的位置。
        width.store(2560, Ordering::SeqCst);
        input
            .ensure_ready(Op::Move(100, 100))
            .await
            .expect("重取成功即建链就绪");
        assert_eq!(
            input.geometry.get_bounds().map(|d| d.width),
            Some(2560),
            "移动注入前必须重取几何"
        );
        // 非移动操作不触发重取：几何变化不影响键盘/点击建链。
        width.store(1280, Ordering::SeqCst);
        input
            .ensure_ready(Op::Click(MouseButton::Left))
            .await
            .expect("非移动操作不依赖几何");
        assert_eq!(
            input.geometry.get_bounds().map(|d| d.width),
            Some(2560),
            "非移动操作不得触发重取"
        );

        // 重取失败在建链期确认：能力缺口（不摘除候选、不按过期几何注入）。
        let gone =
            UinputInput::detached(DesktopGeometrySource::Bounds(std::sync::Arc::new(|| None)));
        assert!(
            matches!(
                gone.ensure_ready(Op::Move(100, 100)).await,
                Err(SetupFailure::CapabilityGap(_))
            ),
            "几何来源失效必须在建立期报能力缺口"
        );
        assert!(
            gone.supports(Op::Move(100, 100)),
            "有重取来源时不得提前宣告缺口"
        );
        assert!(
            gone.supports(Op::Click(MouseButton::Left)),
            "非移动操作与几何无关"
        );
    }

    #[test]
    fn supports_gates_move_without_refreshable_geometry() {
        // 定值形态无重取来源：`detached` 替身的 `refreshable()` 恒 true，覆盖不到这条分支。
        let absent = UinputInput::detached_fixed(None);
        assert!(
            !absent.supports(Op::Move(100, 100)),
            "无几何且不可重取时移动必须报能力缺口"
        );
        assert!(
            absent.supports(Op::Click(MouseButton::Left)),
            "非移动操作与几何无关"
        );

        let present = UinputInput::detached_fixed(Some(rect(1920, 1080)));
        assert!(
            present.supports(Op::Move(100, 100)),
            "定值几何存在时移动可注入"
        );
    }

    #[test]
    fn layout_mapping_matches_criteria_sample() {
        // TC-input-03 逻辑模式样例：A(-1280,-80 1280×720) + B(0,40 1600×900)，
        // 外接矩形 2880×1020，目标 (800,420) 落在 B。
        let layout = criteria_layout(7);
        assert_eq!(
            map_layout_target_over(&layout, 800, 420, (0, 5760), (0, 2040)),
            Ok((4161, 1001)),
            "global normalization over the full desktop bounding box"
        );
        assert_eq!(
            map_layout_target_over(&layout, 800, 420, (10, 5770), (0, 2040)),
            Ok((4171, 1001)),
            "device axis minimum offsets the mapped value"
        );
    }

    #[test]
    fn layout_mapping_rejects_gaps_and_keeps_intervals_half_open() {
        let layout = criteria_layout(7);
        assert!(
            map_layout_target(&layout, -640, 800).is_err(),
            "gap between outputs"
        );
        assert!(
            map_layout_target(&layout, 1600, 420).is_err(),
            "right edge is exclusive"
        );
        assert!(
            map_layout_target(&layout, 0, 39).is_err(),
            "above B is outside"
        );
        assert!(
            map_layout_target(&layout, 0, 940).is_err(),
            "bottom edge is exclusive"
        );
        assert!(
            map_layout_target(&layout, -1280, -80).is_ok(),
            "top-left is inclusive"
        );
        assert!(
            map_layout_target(&layout, 0, 40).is_ok(),
            "B top-left is inclusive"
        );
        assert!(
            map_layout_target(&layout, 1599, 939).is_ok(),
            "last interior pixel"
        );
    }

    #[test]
    fn layout_mapping_rounds_half_up() {
        let layout = desktop_layout(1, vec![rect(4, 4)]);
        // norm = 0.5/4 = 0.125；span 4 → 0.5，半整取大得 1。
        assert_eq!(
            map_layout_target_over(&layout, 0, 0, (0, 4), (0, 4)),
            Ok((1, 1))
        );
        // norm = 2.5/4 = 0.625；span 4 → 2.5，半整取大得 3。
        assert_eq!(
            map_layout_target_over(&layout, 2, 2, (0, 4), (0, 4)),
            Ok((3, 3))
        );
    }

    #[test]
    fn layout_mapping_rejects_empty_layout() {
        let empty = DesktopLayout::default();
        assert!(map_layout_target(&empty, 0, 0).is_err());
    }

    #[tokio::test]
    async fn uinput_declares_absolute_pointer_only_with_absolute_axes() {
        let source = || -> DesktopLayoutSource { std::sync::Arc::new(|_| Ok(criteria_layout(7))) };
        let detached = UinputInput::detached_buttons_only(source());
        assert!(!detached.supports(Op::Move(800, 420)));
        assert!(!detached.supports(Op::ClickAt(800, 420, MouseButton::Left)));
        assert!(detached.supports(Op::Click(MouseButton::Left)));

        let (buttons_only, events) = UinputInput::recording_buttons_only(source());
        let err = buttons_only
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m) if m.contains("absolute X/Y axes")),
            "buttons-only device must not claim absolute pointer: {err:?}"
        );
        assert!(
            recorded(&events).is_empty(),
            "no event written on a gated candidate"
        );

        let (full, _) = UinputInput::recording(DesktopGeometry::refreshed_layout(source()), None);
        assert!(full.supports(Op::Move(800, 420)));
        assert!(full.supports(Op::ClickAt(800, 420, MouseButton::Left)));
        assert!(full.gnome_absolute_pointer_eligible());

        // 布局初始读取失败仍保留来源：建立期才报具体原因，不提前摘掉候选。
        let failing =
            UinputInput::detached(DesktopGeometrySource::Layout(std::sync::Arc::new(|_| {
                Err(LayoutError::Read("session bus unreachable".into()))
            })));
        assert!(failing.supports(Op::Move(800, 420)));
        let err = failing.ensure_ready(Op::Move(800, 420)).await.unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m) if m.contains("read failed")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn layout_click_commits_move_frame_before_button() {
        let (input, events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(std::sync::Arc::new(|_| Ok(criteria_layout(7)))),
            None,
        );
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .expect("layout-backed uinput is ready");
        input
            .mouse_click_at(800, 420, MouseButton::Left)
            .await
            .expect("complete move and button submission");

        let left = evdev_mouse_button(MouseButton::Left) as u16;
        assert_eq!(
            recorded(&events),
            vec![
                (EV_ABS, ABS_X, 23671),
                (EV_ABS, ABS_Y, 16078),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, left, 1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, left, 0),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "complete absolute move frame must precede button press/release"
        );

        clear(&events);
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Right))
            .await
            .expect("ready");
        input
            .mouse_click_at(800, 420, MouseButton::Right)
            .await
            .expect("right button submission");
        let right = evdev_mouse_button(MouseButton::Right) as u16;
        assert_eq!(
            recorded(&events),
            vec![
                (EV_ABS, ABS_X, 23671),
                (EV_ABS, ABS_Y, 16078),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, right, 1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, right, 0),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "specified button must be honoured"
        );
    }

    #[tokio::test]
    async fn layout_click_preflight_failure_submits_no_frame() {
        let (read_failure, read_events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(std::sync::Arc::new(|_| {
                Err(LayoutError::Read("session bus unreachable".into()))
            })),
            None,
        );
        let err = read_failure
            .ensure_ready(Op::ClickAt(0, 0, MouseButton::Left))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m) if m.contains("read failed")),
            "got: {err:?}"
        );
        assert!(recorded(&read_events).is_empty());

        let (invalid, invalid_events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(std::sync::Arc::new(|_| {
                Err(LayoutError::Invalid("unknown layout-mode 9".into()))
            })),
            None,
        );
        let err = invalid
            .ensure_ready(Op::ClickAt(0, 0, MouseButton::Left))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m) if m.contains("invalid")),
            "got: {err:?}"
        );
        assert!(recorded(&invalid_events).is_empty());

        let l7 = criteria_layout(7);
        let l8 = criteria_layout(8);
        let (changed, changed_events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(scripted_layout(
                vec![Ok(l7.clone()), Ok(l8.clone())],
                l8,
            )),
            None,
        );
        let err = changed
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m)
                if m.contains("changed before move") && m.contains("serial 7 -> 8")),
            "got: {err:?}"
        );
        assert!(
            recorded(&changed_events).is_empty(),
            "no frame may be submitted when serial changed before move"
        );
    }

    #[tokio::test]
    async fn layout_read_timeout_reports_capability_gap_without_residual_read() {
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let source: DesktopLayoutSource = {
            let in_flight = std::sync::Arc::clone(&in_flight);
            std::sync::Arc::new(move |budget| {
                in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(budget);
                in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                Err(LayoutError::Read(format!(
                    "GetCurrentState timed out within {}ms",
                    budget.as_millis()
                )))
            })
        };
        let err = query_layout(&source, std::time::Duration::from_millis(30))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m)
                if m.contains("read failed") && m.contains("timed out")),
            "got: {err:?}"
        );
        assert!(
            !in_flight.load(std::sync::atomic::Ordering::SeqCst),
            "the bounded read must finish before the request returns"
        );
    }

    #[tokio::test]
    async fn cancelled_layout_click_releases_read_and_submits_no_late_event() {
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let source: DesktopLayoutSource = {
            let in_flight = std::sync::Arc::clone(&in_flight);
            std::sync::Arc::new(move |budget| {
                in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(budget);
                in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                Ok(criteria_layout(7))
            })
        };
        let (input, events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(source), None);
        // 设备登记与稳定等待不属于读取：先完成它，才能证明取消确实发生在
        // 读取启动之后，而不是在 200ms settle 里提前取消了整个操作。
        input.ensure_created().await.expect("device created");

        let task = tokio::spawn(async move {
            input
                .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
                .await
        });
        let started = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !in_flight.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < started,
                "the layout read must start before the command is cancelled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        task.abort();
        assert!(
            task.await.expect_err("aborted task").is_cancelled(),
            "request is cancelled only after the bounded layout read is in flight"
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while in_flight.load(std::sync::atomic::Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !in_flight.load(std::sync::atomic::Ordering::SeqCst),
            "the underlying blocking read must release its thread once its budget expires"
        );
        assert!(
            recorded(&events).is_empty(),
            "a late layout reply must not submit any late input event"
        );
    }

    #[tokio::test]
    async fn remaining_budget_exhaustion_before_and_after_move_submits_no_button() {
        // 移动前：布局读取耗尽剩余预算 → 能力缺口、零事件。
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let before_source: DesktopLayoutSource = {
            let in_flight = std::sync::Arc::clone(&in_flight);
            std::sync::Arc::new(move |budget| {
                in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(budget);
                in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                Err(LayoutError::Read(format!(
                    "GetCurrentState did not complete within {}ms",
                    budget.as_millis()
                )))
            })
        };
        let (before_input, before_events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(before_source), None);
        before_input.ensure_created().await.expect("device created");
        let err = before_input
            .ensure_ready_within(
                Op::ClickAt(800, 420, MouseButton::Left),
                std::time::Duration::from_millis(40),
            )
            .await
            .expect_err("layout read must exhaust the remaining budget before move");
        assert!(
            matches!(err, SetupFailure::CapabilityGap(ref m) if m.contains("read failed")),
            "got: {err:?}"
        );
        assert!(
            recorded(&before_events).is_empty(),
            "no frame may be submitted when the layout read exhausts the budget"
        );
        assert!(
            !in_flight.load(std::sync::atomic::Ordering::SeqCst),
            "the pre-move read must finish before the budgeted wait returns"
        );

        // 移动后：移动帧已完整提交，但移动后核对耗尽剩余预算 → 不送按钮，
        // 且迟到回复不得在之后补发按钮。
        let after_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let after_in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let after_source: DesktopLayoutSource = {
            let after_reads = std::sync::Arc::clone(&after_reads);
            let after_in_flight = std::sync::Arc::clone(&after_in_flight);
            std::sync::Arc::new(move |budget| {
                if after_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                    return Ok(criteria_layout(7));
                }
                after_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(budget);
                after_in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                Err(LayoutError::Read(format!(
                    "GetCurrentState did not complete within {}ms",
                    budget.as_millis()
                )))
            })
        };
        let (after_input, after_events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(after_source), None);
        after_input.ensure_created().await.expect("device created");
        after_input
            .ensure_ready_within(
                Op::ClickAt(800, 420, MouseButton::Left),
                std::time::Duration::from_millis(500),
            )
            .await
            .expect("prepare within budget");
        let err = after_input
            .mouse_click_at_within(
                800,
                420,
                MouseButton::Left,
                std::time::Duration::from_millis(40),
            )
            .await
            .expect_err("post-move read must exhaust the remaining budget");
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("button not submitted after move")),
            "got: {err:?}"
        );
        assert_eq!(
            recorded(&after_events),
            vec![
                (EV_ABS, ABS_X, 23671),
                (EV_ABS, ABS_Y, 16078),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "complete move frame may be submitted, but no button when the post-move check runs out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            recorded(&after_events)
                .iter()
                .all(|(kind, _, _)| *kind != EV_KEY),
            "a late layout reply must not submit a late button"
        );
        assert!(
            !after_in_flight.load(std::sync::atomic::Ordering::SeqCst),
            "the post-move read must release its thread before the request returns"
        );
    }

    #[test]
    fn layout_read_deducts_queue_time_and_caps_single_read() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            use std::sync::atomic::{AtomicBool, Ordering};
            // 占住唯一阻塞线程，制造排队；读取真正启动时剩余预算必须已扣除排队耗时。
            let started = std::sync::Arc::new(AtomicBool::new(false));
            let started_flag = std::sync::Arc::clone(&started);
            let blocker = tokio::task::spawn_blocking(move || {
                started_flag.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(60));
            });
            while !started.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = std::sync::Arc::clone(&received);
            let source: DesktopLayoutSource = std::sync::Arc::new(move |budget| {
                recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(budget);
                Ok(criteria_layout(7))
            });
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
            query_layout_until(&source, Some(deadline))
                .await
                .expect("read within deadline");
            blocker.await.expect("blocker");
            let budgets = received.lock().unwrap_or_else(|p| p.into_inner()).clone();
            assert_eq!(budgets.len(), 1);
            assert!(
                budgets[0] <= std::time::Duration::from_millis(175),
                "queue time must be deducted from the read budget: {:?}",
                budgets[0]
            );
            assert!(
                budgets[0] > std::time::Duration::from_millis(60),
                "remaining budget should reflect the 200ms deadline minus the queue: {:?}",
                budgets[0]
            );

            // 单次读取封顶：即使外部截止还有 3s，一次读取也只拿 800ms。
            let cap_received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let cap_recorded = std::sync::Arc::clone(&cap_received);
            let cap_source: DesktopLayoutSource = std::sync::Arc::new(move |budget| {
                cap_recorded
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(budget);
                Ok(criteria_layout(7))
            });
            let long_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            query_layout_until(&cap_source, Some(long_deadline))
                .await
                .expect("read within single-read cap");
            let cap_budgets = cap_received
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            assert_eq!(cap_budgets.len(), 1);
            assert!(
                cap_budgets[0] <= MAX_LAYOUT_READ,
                "single read must be capped at 800ms: {:?}",
                cap_budgets[0]
            );
            assert!(
                cap_budgets[0] > std::time::Duration::from_millis(700),
                "capped read should get most of the 800ms budget: {:?}",
                cap_budgets[0]
            );
        });
    }

    #[tokio::test]
    async fn late_post_move_layout_same_serial_submits_move_only_without_replay() {
        // 按时成功的对照：移动后核对在预算内返回同序号 → 按钮提交。
        let on_time_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let on_time_source: DesktopLayoutSource = {
            let reads = std::sync::Arc::clone(&on_time_reads);
            std::sync::Arc::new(move |_budget| {
                if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(criteria_layout(7))
            })
        };
        let (on_time_input, on_time_events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(on_time_source), None);
        on_time_input
            .ensure_created()
            .await
            .expect("device created");
        on_time_input
            .ensure_ready_within(
                Op::ClickAt(800, 420, MouseButton::Left),
                std::time::Duration::from_millis(500),
            )
            .await
            .expect("prepare within budget");
        on_time_input
            .mouse_click_at_within(
                800,
                420,
                MouseButton::Left,
                std::time::Duration::from_millis(200),
            )
            .await
            .expect("on-time post-move check submits the button");
        assert!(
            recorded(&on_time_events)
                .iter()
                .any(|(kind, _, _)| *kind == EV_KEY),
            "on-time control must submit the button"
        );

        // 移动后核对返回同序号的 Ok，但已越过绝对截止：只提交移动帧，无按钮、不重放。
        let late_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let late_source: DesktopLayoutSource = {
            let reads = std::sync::Arc::clone(&late_reads);
            std::sync::Arc::new(move |budget| {
                if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                    return Ok(criteria_layout(7));
                }
                std::thread::sleep(budget + std::time::Duration::from_millis(60));
                Ok(criteria_layout(7))
            })
        };
        let (late_input, late_events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(late_source), None);
        late_input.ensure_created().await.expect("device created");
        late_input
            .ensure_ready_within(
                Op::ClickAt(800, 420, MouseButton::Left),
                std::time::Duration::from_millis(500),
            )
            .await
            .expect("prepare within budget");
        let err = late_input
            .mouse_click_at_within(
                800,
                420,
                MouseButton::Left,
                std::time::Duration::from_millis(100),
            )
            .await
            .expect_err("late post-move reply must not submit the button");
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("button not submitted after move")),
            "got: {err:?}"
        );
        let move_only = vec![
            (EV_ABS, ABS_X, 23671),
            (EV_ABS, ABS_Y, 16078),
            (EV_SYN, SYN_REPORT, 0),
        ];
        assert_eq!(
            recorded(&late_events),
            move_only,
            "only the complete move frame may be submitted; no button"
        );
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            recorded(&late_events),
            move_only,
            "a late same-serial reply must not trigger a deferred button or replayed move"
        );
    }

    #[tokio::test]
    async fn layout_click_reads_last_serial_after_move_syn_and_before_button() {
        let log: RecordedEvents = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let layout = criteria_layout(7);
        let source_log = std::sync::Arc::clone(&log);
        let source: DesktopLayoutSource = std::sync::Arc::new(move |_| {
            record_layout_read(&source_log, layout.serial);
            Ok(layout.clone())
        });
        let input = UinputInput::recording_with_log(
            DesktopGeometry::refreshed_layout(source),
            None,
            std::sync::Arc::clone(&log),
        );
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .expect("ready");
        input
            .mouse_click_at(800, 420, MouseButton::Left)
            .await
            .expect("click");
        let left = evdev_mouse_button(MouseButton::Left) as u16;
        assert_eq!(
            timeline(&log),
            vec![
                RecordedEntry::LayoutRead(7),
                RecordedEntry::LayoutRead(7),
                RecordedEntry::Input(EV_ABS, ABS_X, 23671),
                RecordedEntry::Input(EV_ABS, ABS_Y, 16078),
                RecordedEntry::Input(EV_SYN, SYN_REPORT, 0),
                RecordedEntry::LayoutRead(7),
                RecordedEntry::Input(EV_KEY, left, 1),
                RecordedEntry::Input(EV_SYN, SYN_REPORT, 0),
                RecordedEntry::Input(EV_KEY, left, 0),
                RecordedEntry::Input(EV_SYN, SYN_REPORT, 0),
            ],
            "the post-move serial read must follow the move SYN_REPORT and precede the first button event"
        );
    }

    #[tokio::test]
    async fn layout_click_write_failure_submits_no_button() {
        let layout = criteria_layout(7);
        let source: DesktopLayoutSource = std::sync::Arc::new(move |_| Ok(layout.clone()));
        for (fail_after, expected) in [
            (0usize, vec![]),
            (1, vec![(EV_ABS, ABS_X, 23671)]),
            (2, vec![(EV_ABS, ABS_X, 23671), (EV_ABS, ABS_Y, 16078)]),
        ] {
            let (input, events) = UinputInput::recording(
                DesktopGeometry::refreshed_layout(std::sync::Arc::clone(&source)),
                Some(fail_after),
            );
            input
                .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
                .await
                .expect("ready");
            let err = input
                .mouse_click_at(800, 420, MouseButton::Left)
                .await
                .unwrap_err();
            assert!(
                matches!(err, AgentShellError::Input(ref m) if m.contains("uinput write")),
                "got: {err:?}"
            );
            let seen = recorded(&events);
            assert_eq!(
                seen, expected,
                "incomplete move frame must not submit a button (fail_after={fail_after})"
            );
            assert!(seen.iter().all(|(kind, _, _)| *kind != EV_KEY));
        }
    }

    #[tokio::test]
    async fn layout_click_serial_change_after_move_submits_no_button_and_retries_on_next_request() {
        let l7 = criteria_layout(7);
        let l8 = desktop_layout(8, vec![rect(1000, 1000)]);
        let (input, events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(scripted_layout(
                // 映射、移动前核对都看到序列号 7；移动后变成 8。
                vec![Ok(l7.clone()), Ok(l7.clone()), Ok(l8.clone())],
                l8,
            )),
            None,
        );
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .expect("ready");
        let err = input
            .mouse_click_at(800, 420, MouseButton::Left)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AgentShellError::Input(ref m)
                if m.contains("changed after move") && m.contains("button not submitted")),
            "got: {err:?}"
        );
        assert_eq!(
            recorded(&events),
            vec![
                (EV_ABS, ABS_X, 23671),
                (EV_ABS, ABS_Y, 16078),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "move frame was committed, but no button may follow the serial change"
        );

        // 恢复后下一次请求重新探测布局，并按新映射提交完整点击。
        clear(&events);
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .expect("ready on new layout");
        input
            .mouse_click_at(800, 420, MouseButton::Left)
            .await
            .expect("click on new layout");
        let left = evdev_mouse_button(MouseButton::Left) as u16;
        assert_eq!(
            recorded(&events),
            vec![
                (EV_ABS, ABS_X, 26230),
                (EV_ABS, ABS_Y, 13779),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, left, 1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, left, 0),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "next request must use the new layout"
        );
    }

    #[tokio::test]
    async fn layout_click_read_failure_after_move_submits_no_button() {
        let l7 = criteria_layout(7);
        let (input, events) = UinputInput::recording(
            DesktopGeometry::refreshed_layout(scripted_layout(
                vec![
                    Ok(l7.clone()),
                    Ok(l7.clone()),
                    Err(LayoutError::Read("session bus vanished".into())),
                ],
                criteria_layout(9),
            )),
            None,
        );
        input
            .ensure_ready(Op::ClickAt(800, 420, MouseButton::Left))
            .await
            .expect("ready");
        let err = input
            .mouse_click_at(800, 420, MouseButton::Left)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AgentShellError::Input(ref m)
                if m.contains("read failed") && m.contains("button not submitted")),
            "got: {err:?}"
        );
        let seen = recorded(&events);
        assert_eq!(seen.len(), 3, "only the move frame was committed: {seen:?}");
        assert!(seen.iter().all(|(kind, _, _)| *kind != EV_KEY));
    }

    #[tokio::test]
    async fn plain_click_does_not_require_layout_or_absolute_axes() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source: DesktopLayoutSource = {
            let calls = std::sync::Arc::clone(&calls);
            std::sync::Arc::new(move |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(criteria_layout(7))
            })
        };
        let (input, events) =
            UinputInput::recording(DesktopGeometry::refreshed_layout(source), None);
        input
            .ensure_ready(Op::Click(MouseButton::Left))
            .await
            .expect("plain click ready");
        input
            .mouse_click(MouseButton::Left)
            .await
            .expect("plain click");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "plain click must not query layout after assembly"
        );
        let left = evdev_mouse_button(MouseButton::Left) as u16;
        assert_eq!(
            recorded(&events),
            vec![
                (EV_KEY, left, 1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, left, 0),
                (EV_SYN, SYN_REPORT, 0),
            ]
        );
    }

    #[test]
    fn input_event_layout_matches_kernel_abi() {
        // 布局错误（如 timeval 长度/对齐不符）会导致真机注入静默失效，
        // 离线无法复现——用字节偏移锚定内核 ABI。
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);
        let ev = InputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_KEY,
            code: 30,
            value: 1,
        };
        let bytes = pod_bytes(&ev);
        assert_eq!(bytes.len(), 24);
        assert_eq!(&bytes[16..18], &[0x01, 0x00], "type (EV_KEY)");
        assert_eq!(&bytes[18..20], &[0x1e, 0x00], "code (KEY_A)");
        assert_eq!(&bytes[20..24], &[0x01, 0x00, 0x00, 0x00], "value (press)");
    }

    #[test]
    fn user_dev_layout_matches_kernel_abi() {
        // legacy setup 要求单次 write 的 count == sizeof(struct uinput_user_dev)；
        // 布局偏差（如 ABS_CNT 或对齐不符）会让内核直接 -EINVAL，离线不可复现。
        assert_eq!(std::mem::size_of::<UinputUserDev>(), 1116);
        let dev = new_user_dev();
        // 内核 uinput_setup_device_legacy 拒绝空 name。
        assert_ne!(dev.name[0], 0, "device name must be non-empty");
        assert_eq!(&dev.name[..DEVICE_NAME.len()], DEVICE_NAME);
        assert_eq!(
            dev.name[DEVICE_NAME.len()],
            0,
            "name must be NUL-terminated"
        );
        assert_eq!(dev.id.bustype, BUS_VIRTUAL);
        assert_eq!(dev.absmin[ABS_X as usize], 0);
        assert_eq!(dev.absmax[ABS_X as usize], ABS_RANGE_MAX);
        assert_eq!(dev.absmin[ABS_Y as usize], 0);
        assert_eq!(dev.absmax[ABS_Y as usize], ABS_RANGE_MAX);
    }

    #[tokio::test]
    async fn device_creation_succeeds_with_writable_uinput() {
        // 构造路径端到端回归：legacy write(struct uinput_user_dev) → UI_DEV_CREATE。
        // 缺 write 时内核 uinput_create_device 恒 -EINVAL（QA 已复现的真实缺陷）。
        // 两种环境各断言一条真实分支：可写时跑内核登记路径；不可写（CI 常态）时
        // 断言候选摘除所依赖的可归因失败，不以零断言的提前返回记账。
        let input = match UinputInput::new() {
            Ok(i) => i,
            Err(e) => {
                assert!(
                    matches!(e, AgentShellError::BackendUnavailable(_)),
                    "设备节点缺失或不可写必须报后端不可用: {e:?}"
                );
                eprintln!("device registration not executed (no writable /dev/uinput): {e}");
                return;
            }
        };
        input
            .ensure_ready(Op::Scroll(0, 0))
            .await
            .expect("uinput device creation (legacy write + UI_DEV_CREATE) must succeed");
        // ioctl 返回 0 不足以证明设备真被注册——内核 input 设备表里应出现设备名。
        let devices = std::fs::read_to_string("/proc/bus/input/devices")
            .expect("/proc/bus/input/devices readable");
        let block = devices
            .split("\n\n")
            .find(|b| b.contains("agent-shell virtual input"))
            .expect("created device must be registered with the kernel");
        // INPUT_PROP_POINTER 必须真的落到设备位图上：请求码错值（如 UI_SET_LEDBIT
        // 0x40045569）同样返回 0，但位图不变——合成器归类随之退化为启发式。
        let prop = block
            .lines()
            .find_map(|l| l.strip_prefix("B: PROP="))
            .expect("PROP bitmask line for created device");
        let prop = u32::from_str_radix(prop.trim(), 16).expect("hex PROP bitmask");
        assert_eq!(prop & 1, 1, "INPUT_PROP_POINTER (bit 0) must be set");
    }

    #[test]
    fn scroll_sign_matches_backend_contract() {
        // 契约（dispatcher trait 文档 + XTest/xdotool/ydotool 三后端）：dy>0=向下、
        // dy<0=向上。evdev REL_WHEEL 正值=向上（=X11 button 4），故取反。
        assert_eq!(rel_wheel_value(2), -2, "向下（dy>0）须映射为负 REL_WHEEL");
        assert_eq!(rel_wheel_value(-3), 3, "向上（dy<0）须映射为正 REL_WHEEL");
    }

    #[test]
    fn pixel_to_abs_maps_desktop_span_onto_device_range() {
        // 1920×1080 桌面：像素坐标须按桌面尺寸换算（此前直接当设备轴写，
        // 点击落在屏幕左上角附近——桌面无效果、rc=0 的静默 no-op）。
        const SPAN: i32 = 1920;
        assert_eq!(pixel_to_abs(0, 0, SPAN), 0);
        assert_eq!(
            pixel_to_abs(960, 0, SPAN),
            16_384,
            "桌面中点 → 设备区间中点"
        );
        assert_eq!(
            pixel_to_abs(SPAN - 1, 0, SPAN),
            32_750,
            "右下角像素贴近区间上界（不越界）"
        );
        // 单调不减：位移与像素同向（换算错误会在这里先失败）。
        let mut previous = -1;
        for pixel in [0, 1, 100, 500, 1000, 1919] {
            let mapped = pixel_to_abs(pixel, 0, SPAN);
            assert!(mapped > previous, "pixel {pixel} → {mapped}");
            previous = mapped;
        }
    }

    #[test]
    fn pixel_to_abs_clamps_to_desktop_and_honours_origin() {
        // 越界坐标夹取到桌面边缘（与原生通道交给合成器夹取同口径）。
        assert_eq!(pixel_to_abs(-500, 0, 1920), 0);
        assert_eq!(pixel_to_abs(5000, 0, 1920), pixel_to_abs(1919, 0, 1920));
        // 输出包围盒原点非零时按相对坐标换算。
        assert_eq!(pixel_to_abs(100, 100, 800), 0);
        assert_eq!(
            pixel_to_abs(0, 0, 0),
            0,
            "degenerate span must not divide by zero"
        );
    }

    #[test]
    fn key_bit_ranges_cover_all_keymap_outputs() {
        for n in [
            KeyName::Return,
            KeyName::Escape,
            KeyName::BackSpace,
            KeyName::Tab,
            KeyName::Space,
            KeyName::Left,
            KeyName::Right,
            KeyName::Up,
            KeyName::Down,
            KeyName::Home,
            KeyName::End,
            KeyName::PageUp,
            KeyName::PageDown,
            KeyName::Insert,
            KeyName::Delete,
            KeyName::Menu,
            KeyName::F1,
            KeyName::F2,
            KeyName::F3,
            KeyName::F4,
            KeyName::F5,
            KeyName::F6,
            KeyName::F7,
            KeyName::F8,
            KeyName::F9,
            KeyName::F10,
            KeyName::F11,
            KeyName::F12,
        ] {
            let code = named_to_evdev(n).expect("named key mapped");
            assert!(key_bit_enabled(code), "{n:?} -> {code} not in KEYBIT set");
        }
        for c in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 !@#$%^&*()_+-=[]{}|;:'\",.<>/?`~\\\t\n".chars() {
            if let Some((code, _)) = char_to_evdev(c) {
                assert!(key_bit_enabled(code), "char {c:?} -> {code} not in KEYBIT set");
            }
        }
        for code in [29u32, 56, 42, 125, 0x110, 0x111, 0x112, 0x115, 0x116] {
            assert!(key_bit_enabled(code), "code {code} not in KEYBIT set");
        }
    }

    #[tokio::test]
    async fn detached_injection_covers_every_operation() {
        use agent_shell_core::types::{Key, ModifierMask};
        let input = UinputInput::detached_fixed(Some(rect(1920, 1080)));
        assert_eq!(input.name(), "uinput");
        assert!(input.is_available().await);
        assert!(
            matches!(&input.health().await, ComponentHealth::Degraded(m) if m.contains("not yet created")),
            "device creation is lazy"
        );
        assert!(
            input.supports(Op::Move(1, 1)),
            "fixed geometry enables moves"
        );

        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::CTRL,
        };
        // 首次操作触发 Detached 注册与设备稳定等待，后续操作复用已创建设备。
        input
            .send_key(&combo)
            .await
            .expect("detached key injection");
        assert!(
            matches!(input.health().await, ComponentHealth::Healthy),
            "registered device is healthy"
        );
        input.type_text("A", 0).await.expect("detached text");
        input.mouse_move(960, 540).await.expect("detached move");
        input
            .mouse_click(MouseButton::Left)
            .await
            .expect("detached click");
        input.mouse_scroll(0, -1).await.expect("vertical scroll");
        input.mouse_scroll(2, 0).await.expect("horizontal scroll");
        input
            .mouse_scroll(0, 0)
            .await
            .expect("zero scroll is a no-op");
        input
            .ensure_ready(Op::Click(MouseButton::Left))
            .await
            .expect("detached channel is ready");
    }

    #[tokio::test]
    async fn detached_move_without_geometry_reports_backend_unavailable() {
        let input = UinputInput::detached_fixed(None);
        let err = input.mouse_move(10, 20).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("no desktop geometry")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn detached_injection_rejects_unmapped_characters() {
        use agent_shell_core::types::{Key, ModifierMask};
        let input = UinputInput::detached_fixed(Some(rect(1920, 1080)));
        let err = input.type_text("€", 0).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("cannot type character")),
            "got: {err:?}"
        );
        let combo = KeyCombo {
            keys: vec![Key::Char('€')],
            modifiers: ModifierMask::NONE,
        };
        let err = input.send_key(&combo).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("cannot inject character")),
            "got: {err:?}"
        );
    }

    #[test]
    fn file_backed_device_persists_input_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("uinput.bin");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create event sink");
        write_all_once(&file, b"abc").expect("single write");
        write_event(&file, EV_KEY, 30, 1).expect("key event");
        sync(&file).expect("sync event");
        drop(file);

        let bytes = std::fs::read(&path).expect("read events");
        assert_eq!(bytes.len(), 3 + 24 + 24);
        assert_eq!(&bytes[..3], b"abc");
        assert_eq!(&bytes[3 + 16..3 + 18], &EV_KEY.to_ne_bytes(), "type");
        assert_eq!(&bytes[3 + 18..3 + 20], &30u16.to_ne_bytes(), "code");
        assert_eq!(&bytes[3 + 20..3 + 24], &1i32.to_ne_bytes(), "value");
        assert_eq!(&bytes[27 + 16..27 + 18], &EV_SYN.to_ne_bytes(), "syn type");
        assert_eq!(
            &bytes[27 + 18..27 + 20],
            &SYN_REPORT.to_ne_bytes(),
            "syn code"
        );
    }

    #[test]
    fn write_and_sync_errors_map_to_input_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("read-only.bin");
        std::fs::write(&path, b"").expect("seed file");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .open(&path)
            .expect("open read-only");
        let input = UinputInput::assemble(
            Device::Uinput(file),
            DesktopGeometry::fixed(Some(rect(1920, 1080))),
        );
        let err = input.emit(EV_KEY, 30, 1).unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("uinput write:")),
            "got: {err:?}"
        );
        let err = input.sync().unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("uinput write:")),
            "got: {err:?}"
        );
    }

    #[test]
    fn register_device_on_non_uinput_file_fails_with_ioctl_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("not-uinput");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create regular file");
        let err = register_device(&file).expect_err("regular files reject uinput ioctls");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ENOTTY),
            "first UI_SET_* ioctl must fail on a regular file"
        );
    }

    #[test]
    fn write_all_once_reports_short_write() {
        use std::os::fd::FromRawFd as _;

        let mut fds = [0i32; 2];
        // SAFETY: fds 是长度 2 的有效数组；pipe2 写入两个 fd。
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) },
            0
        );
        // SAFETY: pipe2 成功返回的两个 fd 各自所有权移入 File。
        let write_file = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let _read_file = unsafe { std::fs::File::from_raw_fd(fds[0]) };

        // 空管道 + 超过管道容量的单次写入：非阻塞 write 只接收可容纳的字节，
        // 即返回短写（内核管道容量上限远小于 8 MiB）。
        let payload = vec![0u8; 8 * 1024 * 1024];
        let err = write_all_once(&write_file, &payload).expect_err("short write must fail");
        assert!(
            err.to_string().contains("short write to uinput"),
            "got: {err}"
        );
    }
}
