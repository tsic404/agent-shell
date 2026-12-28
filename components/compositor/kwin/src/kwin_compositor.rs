//! KWinCompositor：KDE 合成器组件（设计文档 §7.7，`mod.rs` 职责）。
//!
//! 组合双通道并实现 [`CompositorComponent`] 全部 17 方法：
//! - Wayland 会话（[`SessionKind::Wayland`]）：`KWinProtocols`（org_kde_*，
//!   基础/首选）+ `KWinBridge`（补充）；
//! - X11 会话（[`SessionKind::X11`]）：无 Wayland 协议通道，窗口管理走
//!   `X11DisplayServer` EWMH/XTest（基础），Scripting 仍为共享补充。
//!
//! 选择逻辑（§7.2 矩阵）：列表/聚焦/最小化/关闭优先协议；移动/缩放/
//! 最大化协议不支持，始终走 Scripting。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;

use crate::dbus_bridge::{EventDeduper, EventDeduperHandle, KWinBridge, RegistrationOutcome};
use crate::desktop_geometry;
use crate::entitlement;
use crate::error::{KWinError, Result};
use crate::event_script::EventScriptHandle;
use crate::native::KWinNative;
use crate::scripts::ScriptTemplate;
use crate::version::{self, KWinVersion};
use crate::wayland::{FakeInput, KWinProtocols, WindowManagement};
use agent_shell_compositor_wayland_core::WaylandCompositor;
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::AgentShellError;
use agent_shell_core::types::{
    MonitorId, MonitorInfo, Rect, WindowId, WindowInfo, WindowState, WindowType, WorkspaceId,
    WorkspaceInfo,
};
use agent_shell_core::{DesktopEnvironment, EventStream};
use agent_shell_displayserver_wayland::WaylandDisplayServer;
use agent_shell_displayserver_x11::{EwmhAtoms, X11DisplayServer};

/// KWin 会话类型（构造时确定，决定基础通道形态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// Wayland 会话：org_kde_* 协议 + Scripting。
    Wayland,
    /// X11 会话：EWMH/XTest + org.kde.KWin D-Bus。
    X11,
}

/// KWin 合成器组件（§3.3：`KWinCompositor` 直接继承 `WaylandCompositor`）。
///
/// 继承表达：Wayland 会话下持有纯 core 的 [`WaylandDisplayServer`] 基类
/// 通道（`display_server()` 返回它），叠加 org_kde_* 私有协议
/// （[`KWinProtocols`]）；X11 会话下组合 [`X11DisplayServer`]（EWMH +
/// ICCCM + XTest），Scripting 仍为共享补充通道。
pub struct KWinCompositor {
    /// 基类协议通道（仅 Wayland 会话为 Some；私有协议叠加其上）。
    wayland_core: Option<WaylandDisplayServer>,
    /// org_kde_* 私有协议通道（仅 Wayland 会话为 Some，叠加在基类之上）。
    /// `Arc` 供 `list_windows` 的 stacking order roundtrip 经 `spawn_blocking`
    /// 移入阻塞线程（§19：同步段不得占 tokio worker）。
    protocols: Option<Arc<KWinProtocols>>,
    /// 桌面几何探测态（懒建立，跨调用复用 registry/队列/manager）。
    ///
    /// 不复用会累积对象：`wl_registry` 是 core 单例、只有 `bind` 请求而无析构
    /// 请求，每次重取都新建 registry 会让合成器侧 registry 资源数与重取次数
    /// 同阶（见 [`desktop_geometry::Probe`]）。
    geometry: std::sync::Mutex<Option<desktop_geometry::Probe>>,
    /// D-Bus / Scripting 补充通道（会话无关，共享）。
    bridge: KWinBridge,
    /// 事件推送去重器（组件级持有）：`EventDeduper` 判重状态从每连接的
    /// `ResponseService` 提升至此，生命周期与合成器（组件）一致而非与单条
    /// D-Bus 连接一致。
    ///
    /// 当前无桥接重建路径（`KWinBridge` 仅在 `new_wayland`/`new_x11` 各构造
    /// 一次，`ensure_event_pipeline` 重试复用同一桥接、不重建）：本字段为
    /// 前瞻性持有——未来引入桥接重建时须经 `KWinBridge::connect_with_dedup`/
    /// `with_dedup` 复用本句柄，判重历史才不归零。
    #[allow(dead_code)]
    event_dedup: EventDeduperHandle,
    /// KWin 原生 D-Bus 通道（`org.kde.KWin` `/KWin` + `/VirtualDesktopManager`，
    /// 会话无关）。Wayland 会话在 `/Scripting` 未注册时窗口/工作区枚举改走
    /// 本通道 + wl_registry stacking order（见 `list_windows` / `list_workspaces`）。
    native: KWinNative,
    /// X11 基础通道（仅 X11 会话为 Some）。窗口枚举/聚焦/移动/工作区/事件
    /// 走 EWMH（`_NET_CLIENT_LIST`、`_NET_ACTIVE_WINDOW`、
    /// `_NET_MOVERESIZE_WINDOW`、`_NET_NUMBER_OF_DESKTOPS` 等）而非 Scripting
    /// `/Scripting`——部分 KWin 5.x X11 会话不注册该对象路径，
    /// 窗口管理与工作区通道必须落在 X11 原生路径上。`Arc` 供 EWMH 事件线程
    /// 与同步操作并发共享同一连接（x11rb `RustConnection` 内部互斥 + Condvar，
    /// 多线程读写安全）。
    x11: Option<Arc<X11DisplayServer>>,
    /// 探测到的版本（决定脚本 API 形态）。
    version: KWinVersion,
    /// 长驻事件脚本句柄（懒启动；仅 Wayland 会话使用）。
    event_handle: AsyncMutex<Option<EventScriptHandle>>,
    /// 事件脚本信号注册状态（doctor_lines 同步读取）：None=未加载，
    /// `Some(Ok(()))`=注册成功，`Some(Err(msg))`=最近一次注册失败诊断。
    /// 独立 std Mutex 而非 AsyncMutex——doctor_lines(&self) 同步渲染。
    event_registration: std::sync::Mutex<Option<std::result::Result<(), String>>>,
    /// X11 会话的 EWMH 事件监视器（懒启动；订阅后事件线程常驻）。
    ewmh_monitor: AsyncMutex<Option<crate::event_ewmh::EwmhEventMonitor>>,
    /// Wayland 会话的原生事件监视器（懒启动；`/Scripting` 未注册时
    /// `subscribe`/`subscribe_raw` 改走 org_kde_plasma_window_management
    /// 协议事件）。
    wayland_monitor: AsyncMutex<Option<crate::event_native::WaylandEventMonitor>>,
    /// `/Scripting` 探测状态：0=未探测，1=瞬时失败，2=确证缺失，3=成功。
    /// 原子而非锁——doctor_lines(&self) 同步读取。
    scripting_probe: std::sync::atomic::AtomicU8,
    /// X11 阻塞通道的在途任务上限：x11rb 的同步 `reply()` 无法从外部取消，
    /// 超时返回后 `spawn_blocking` 任务仍在占用线程；不再接受新的排队任务，
    /// 防止 X server 持续不答时调用方反复超时累积工作。
    x11_blocking_permits: Arc<tokio::sync::Semaphore>,
}

/// `scripting_probe` 状态值。
///
/// 确证缺失与瞬时不可达分开缓存：两种失败态都不短路重试（仅 `PROBE_OK`
/// 短路）——KWin 重启/升级注册 `/Scripting` 后，长驻实例必须能自愈。
const PROBE_UNSET: u8 = 0;
const PROBE_FAIL_TRANSIENT: u8 = 1;
const PROBE_FAIL_PERMANENT: u8 = 2;
const PROBE_OK: u8 = 3;

/// 同一 X11 通道允许同时在途的阻塞任务数。已启动的任务无法因调用方超时
/// 而中止，因此用固定槽位把在途与积压限制在可预期范围内。
const X11_BLOCKING_LIMIT: usize = 4;

/// `/Scripting` 探测状态（缓存读端；见 [`Self::ensure_scripting_probe`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptingProbe {
    /// 尚未探测。
    Unset,
    /// 瞬时不可达（org.kde.KWin 不可达 / KWin 启动中），可自愈。
    FailTransient,
    /// 确证缺失（/Scripting 未注册 / 接口未广告），KWin 重启后可能自愈。
    FailPermanent,
    /// 已确认可用。
    Ok,
}

/// doctor 行渲染输入：把探测真值投影为纯数据，供渲染顺序与状态判定单测。
///
/// 真实 KWin 会话才能提供 Wayland 协议全局；渲染逻辑与探测解耦后，五条子行
/// 的完整性、顺序与就绪态可以在组件单测中直接证伪。
#[derive(Clone, Debug)]
struct DoctorInputs {
    /// Wayland 协议行；`None` = 本会话无协议通道（该行与输入注入行不渲染）。
    protocol: Option<ProtocolRow>,
    /// 探测到的 KWin 版本（`"unknown"` = 版本探测失败）。
    kwin_version: String,
    /// `/Scripting` 桥接探测态。
    scripting: ScriptingProbe,
    /// 输入注入行（仅 `protocol` 为 `Some` 时渲染）。
    input: InputRow,
    /// 事件脚本行。
    event: EventRow,
}

/// Wayland 协议行输入：已绑定全局数与逐协议明细。
#[derive(Clone, Debug)]
struct ProtocolRow {
    bound: usize,
    detail: String,
}

/// 输入注入行输入。
#[derive(Clone, Debug)]
enum InputRow {
    /// 原生注入已认证。
    Authenticated,
    /// 原生注入已绑定、首次注入时认证。
    Bound,
    /// 未绑定：给出可归因原因（含授权条目摘要）。
    Missing { reasons: Vec<String> },
}

/// 事件脚本行输入。
#[derive(Clone, Debug)]
enum EventRow {
    /// 本进程装配成功。
    Loaded,
    /// 本进程装配失败（诊断）。
    Failed(String),
    /// 外部实例已注册（本进程未加载）。
    ExternalReady,
    /// 外部实例注册失败。
    ExternalFailed(String),
    /// KWin 侧实例在运行、本进程未持有句柄。
    LoadedInKwin,
    /// 尚未装配（懒启动）。
    Unloaded,
}

/// 渲染 doctor 子行：顺序固定为 Wayland 协议、KWin 服务、D-Bus 桥接、
/// 输入注入、事件脚本（前两行仅在协议通道存在时渲染协议行与输入行）。
fn render_doctor_lines(inputs: &DoctorInputs) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(p) = &inputs.protocol {
        lines.push(format!(
            "{} Wayland 协议 : {}/3 globals bound ({})",
            if p.bound > 0 { "✓" } else { "⚠" },
            p.bound,
            p.detail
        ));
    }
    // 版本探测结果即 org.kde.KWin 可达性的真实证据（构造时已执行）。
    lines.push(format!(
        "{} KWin 服务   : org.kde.KWin {}",
        if inputs.kwin_version != "unknown" {
            "✓"
        } else {
            "⚠"
        },
        match inputs.kwin_version.as_str() {
            "unknown" => "version probe failed (supportInformation)".to_string(),
            v => format!("v{v}"),
        }
    ));
    // 桥接就绪以 /Scripting 探测为证据——不再无条件打 ✓。
    lines.push(match inputs.scripting {
        ScriptingProbe::Ok => "✓ D-Bus 桥接 : callDBus ready (14 templates, req-id routed; \
                       /Scripting introspected)"
            .to_string(),
        // 确证缺失与瞬时不可达分开呈现：两种失败态都允许重试（自愈），
        // 窗口/工作区枚举改走会话原生通道（Wayland: org.kde.KWin +
        // wl_registry；X11: EWMH）。
        ScriptingProbe::FailPermanent => "⚠ D-Bus 桥接 : /Scripting 未就绪（未注册/确证缺失）；\
                        窗口/工作区走会话原生通道，Scripting 按需重试"
            .to_string(),
        ScriptingProbe::FailTransient => "⚠ D-Bus 桥接 : /Scripting 未就绪（不可达/瞬时）；\
                        窗口/工作区走会话原生通道，Scripting 按需重试"
            .to_string(),
        ScriptingProbe::Unset => {
            "⚠ D-Bus 桥接 : 未探测（调用 ensure_scripting_probe 后更新）".to_string()
        }
    });
    if inputs.protocol.is_some() {
        // 注入路径在首次注入前 authenticate（`input.send` 不再依赖 doctor 先行
        // 认证），故「bound 未认证」是正常态而非告警；未绑定时 KDE Wayland 的
        // X11 注入候选已被排除（KWin 忽略 XWayland XTEST），链退到 libei 起的
        // 通用降级链。
        lines.push(match &inputs.input {
            InputRow::Authenticated => "✓ 输入注入   : fake_input authenticated ✓\
                 （原生通道不可用时降级 libei/ydotool/uinput）"
                .to_string(),
            InputRow::Bound => "✓ 输入注入   : fake_input bound（原生注入候选，首次注入时认证；\
                 原生通道不可用时降级 libei/ydotool/uinput）"
                .to_string(),
            // 未绑定必须可归因（装配不变量：空槽给具体原因）：给出 KWin 的绑定
            // 失败原因与授权条目状态——「无 fake_input」本身不区分缺条目、
            // Exec 不匹配与 KWin 未放行，三者修复动作不同。
            InputRow::Missing { reasons } => format!("⚠ 输入注入   : {}", reasons.join("；")),
        });
    }
    // 事件脚本是懒启动（subscribe 时才 load），未启动前如实报告；
    // 启动后以信号注册结果为准（成功 / 失败诊断），而非仅「loaded」。
    lines.push(match &inputs.event {
        EventRow::Loaded => {
            "✓ 事件脚本    : 已装配（QTimer 轮询 windowList 差分 + workspace 信号）".to_string()
        }
        EventRow::Failed(msg) => format!("✗ 事件脚本    : monitor failed to start: {msg}"),
        EventRow::ExternalReady => {
            "⚠ 事件脚本    : 检测到外部实例已注册（本组件未加载，疑似残留 event_monitor）"
                .to_string()
        }
        EventRow::ExternalFailed(msg) => {
            format!("✗ 事件脚本    : 外部实例信号注册失败: {msg}")
        }
        EventRow::LoadedInKwin => {
            "✓ 事件脚本    : 已装配（KWin 侧 event_monitor 实例在运行；本进程未持有句柄）"
                .to_string()
        }
        EventRow::Unloaded => {
            "⚠ 事件脚本    : 未加载（懒启动，首次 events subscribe 时装配）".to_string()
        }
    });
    lines
}

impl KWinCompositor {
    /// org_kde_* 私有协议通道引用（含派发队列）。
    fn protocols(&self) -> Option<&KWinProtocols> {
        self.protocols.as_ref().map(|p| p.as_ref())
    }
    /// WaylandCompositor 基类通道（§3.3：Wayland 系合成器共享的纯 core 层）。
    ///
    /// X11 会话无 Wayland 通道——此时合成器不经 `WaylandCompositor`
    /// 抽象使用（EWMH/ICCCM 基础通道为 `x11` 字段），与设计文档
    /// 「KWinCompositor 组合 WaylandDisplayServer + X11DisplayServer」一致。
    pub fn wayland_display_server(&self) -> Option<&WaylandDisplayServer> {
        self.wayland_core.as_ref()
    }

    /// 桌面逻辑几何（输出包围盒，原点 `(0,0)`；不确定时 `None`）。
    ///
    /// 输入组件把 `input click --at` 的像素坐标换算成 uinput 直写设备的绝对轴值时
    /// 需要它；走核心协议（[`desktop_geometry`]：`wl_output` + `zxdg_output_v1`），
    /// **不受 KWin 私有接口授权门控**——原生注入通道不可用时这是绝对坐标的落点。
    /// 每次调用都重新探测：显示布局可能在 daemon 生命周期内变化（输入链在移动
    /// 注入前重取，不复用装配期结果）。探测态（registry/队列/manager）懒建立后
    /// 常驻——见 [`desktop_geometry::Probe`]，重取期临时绑定的输出对象在读数后析构。
    pub fn desktop_geometry(&self) -> Option<Rect> {
        let connection = self.wayland_display_server()?.connection();
        let mut probe = self.geometry.lock().unwrap_or_else(|p| p.into_inner());
        if probe.is_none() {
            // 建立失败不下沉为永久缺口：留 `None` 供下次调用重试（如合成器启动
            // 早期未通告 xdg-output）。
            *probe = desktop_geometry::Probe::new(connection);
        }
        probe.as_mut()?.refresh()
    }

    /// fake_input 协议句柄（未绑定返回 `None`；可克隆，认证状态共享）。
    ///
    /// 输入组件据此构造链首原生注入候选：句柄在首次注入前
    /// [`FakeInput::authenticate`]（`input.send` 路径此前从不认证，导致协议绑定
    /// 却注入恒失败）。
    pub fn fake_input_handle(&self) -> Option<FakeInput> {
        self.protocols.as_ref()?.fake_input.clone()
    }

    /// org_kde_* 私有协议通道句柄（注入路径提交请求用）。
    ///
    /// 注入走 [`KWinProtocols::flush_queue`]（阻塞 roundtrip）而非裸 `flush`：
    /// 往返保证请求已被 compositor 处理，并让协议错误（如未授权、版本不符）
    /// 立刻以错误返回——"发完即忘 + 只 flush"会让被丢弃的注入看起来像成功，
    /// 正是 `input` 静默 no-op 的成因。
    pub fn protocols_handle(&self) -> Option<std::sync::Arc<KWinProtocols>> {
        self.protocols.clone()
    }

    /// Wayland 会话装配（`KdeBackend::assemble` 约定签名）。
    ///
    /// 连接 `$WAYLAND_DISPLAY`、绑定 org_kde_* globals、探测版本；
    /// 任一通道部分失败都保持可用（回退语义），只有两条通道全不可用才报错。
    pub async fn new_wayland() -> Result<Self> {
        let wl =
            WaylandDisplayServer::connect().map_err(|e| KWinError::Scripting(e.to_string()))?;
        let protocols = KWinProtocols::probe(&wl)?;
        let event_dedup = EventDeduper::new_shared();
        let bridge = KWinBridge::connect_with_dedup(Arc::clone(&event_dedup)).await?;
        let native = KWinNative::new(bridge.connection().clone()).await?;
        let version = version::detect_version(bridge.connection())
            .await
            .unwrap_or_else(|_| KWinVersion {
                full: "unknown".into(),
                major: crate::version::KWinMajor::V6,
            });
        Ok(Self {
            wayland_core: Some(wl),
            protocols: Some(Arc::new(protocols)),
            geometry: std::sync::Mutex::new(None),
            bridge,
            event_dedup,
            native,
            x11: None,
            version,
            event_registration: std::sync::Mutex::new(None),
            event_handle: AsyncMutex::new(None),
            ewmh_monitor: AsyncMutex::new(None),
            wayland_monitor: AsyncMutex::new(None),
            scripting_probe: std::sync::atomic::AtomicU8::new(PROBE_UNSET),
            x11_blocking_permits: Arc::new(tokio::sync::Semaphore::new(X11_BLOCKING_LIMIT)),
        })
    }

    /// X11 会话装配：连接 X server + D-Bus 桥接。
    pub async fn new_x11() -> Result<Self> {
        let x11 = X11DisplayServer::connect().map_err(|e| KWinError::Scripting(e.to_string()))?;
        let event_dedup = EventDeduper::new_shared();
        let bridge = KWinBridge::connect_with_dedup(Arc::clone(&event_dedup)).await?;
        let native = KWinNative::new(bridge.connection().clone()).await?;
        let version = version::detect_version(bridge.connection())
            .await
            .unwrap_or_else(|_| KWinVersion {
                full: "unknown".into(),
                major: crate::version::KWinMajor::V6,
            });
        Ok(Self {
            wayland_core: None,
            protocols: None,
            geometry: std::sync::Mutex::new(None),
            bridge,
            event_dedup,
            native,
            x11: Some(Arc::new(x11)),
            version,
            event_registration: std::sync::Mutex::new(None),
            event_handle: AsyncMutex::new(None),
            ewmh_monitor: AsyncMutex::new(None),
            wayland_monitor: AsyncMutex::new(None),
            scripting_probe: std::sync::atomic::AtomicU8::new(PROBE_UNSET),
            x11_blocking_permits: Arc::new(tokio::sync::Semaphore::new(X11_BLOCKING_LIMIT)),
        })
    }

    /// 测试注入点：跨 crate 测试绕过真实显示服务器/版本探测，构造最小实例。
    /// `probe` 表达 `/Scripting` 三态初值：`None`=未探测，`Some(false)`=最近失败，
    /// `Some(true)`=已确认可用；生产构造路径（`new_wayland` / `new_x11`）不受影响。
    ///
    /// `#[doc(hidden)]` 只隐藏文档不隐藏符号——DDE 集成测试需从 crate 外注入
    /// 最小实例（`Option<bool>` 表达三态），`#[cfg(test)]` 注入点对下游 crate
    /// 不可见；风险仅限误用构造器，不触及真实探测/构造路径。
    #[doc(hidden)]
    pub async fn for_test(bridge: KWinBridge, probe: Option<bool>) -> Self {
        use std::sync::atomic::AtomicU8;
        let event_dedup = bridge.dedup();
        let probe = match probe {
            Some(true) => PROBE_OK,
            // 注入的「最近失败」不区分瞬时/确证：两种失败态都允许重试，
            // 行为等价，取瞬时态作为缺省最近失败形态。
            Some(false) => PROBE_FAIL_TRANSIENT,
            None => PROBE_UNSET,
        };
        // 测试注入点不触碰真实显示服务器；native 通道仅测试时可能不可达，
        // 但必须可构造——用 bridge 的既有连接建 proxy（org.kde.KWin 不可达
        // 时 lazy 报错，构造本身不失败）。
        let native = KWinNative::new(bridge.connection().clone())
            .await
            .expect("KWinNative proxy on private bus must build");
        Self {
            wayland_core: None,
            protocols: None,
            geometry: std::sync::Mutex::new(None),
            bridge,
            event_dedup,
            native,
            x11: None,
            version: KWinVersion {
                full: "6.1.4".into(),
                major: crate::version::KWinMajor::V6,
            },
            event_registration: std::sync::Mutex::new(None),
            event_handle: AsyncMutex::new(None),
            ewmh_monitor: AsyncMutex::new(None),
            wayland_monitor: AsyncMutex::new(None),
            scripting_probe: AtomicU8::new(probe),
            x11_blocking_permits: Arc::new(tokio::sync::Semaphore::new(X11_BLOCKING_LIMIT)),
        }
    }

    /// 会话类型。
    pub fn session_kind(&self) -> SessionKind {
        if self.wayland_core.is_some() {
            SessionKind::Wayland
        } else {
            SessionKind::X11
        }
    }

    /// 探测到的 KWin 版本。
    pub fn kwin_version(&self) -> &KWinVersion {
        &self.version
    }

    /// doctor 输出（§7.7 验证输出格式）。
    ///
    /// 同步入口：KWin 侧脚本状态未知（按「未加载」渲染）。daemon doctor 走
    /// [`Self::doctor_lines_async`] 补齐该证据。
    pub fn doctor_lines(&self) -> Vec<String> {
        self.doctor_lines_with(false, None)
    }

    /// 输入注入行是否需要授权条目摘要（未绑定 `fake_input` 的会话才要归因）。
    ///
    /// 与渲染分支的判据同源：`protocols` 有值但 `fake_input` 未绑定。
    fn needs_entitlement_hint(&self) -> bool {
        self.protocols
            .as_ref()
            .is_some_and(|p| p.fake_input.is_none())
    }

    /// doctor 输出主体；`loaded_in_kwin` 为 KWin 侧事件脚本装载态（异步探测后
    /// 传入，见 [`Self::doctor_lines_async`]）；`entitlement_hint` 为 async 入口
    /// 在阻塞线程池上预先算好的授权条目摘要（`None` = 同步入口，渲染时就地生成，
    /// 见 [`Self::doctor_lines`]）。
    fn doctor_lines_with(
        &self,
        loaded_in_kwin: bool,
        entitlement_hint: Option<&str>,
    ) -> Vec<String> {
        let protocol = self.protocols.as_ref().map(|p| {
            let detail = [
                (
                    "window_mgmt",
                    p.window_mgmt
                        .as_ref()
                        .map(|w| format!("v{}", w.advertised_version)),
                ),
                ("fake_input", p.fake_input.as_ref().map(|_| "v5+".into())),
                ("vd_mgmt", p.vd_mgmt.as_ref().map(|_| "bound".into())),
            ]
            .into_iter()
            .filter_map(|(n, v)| v.map(|v| format!("{n} {v}")))
            .collect::<Vec<_>>()
            .join(", ");
            ProtocolRow {
                bound: p.bound_count(),
                detail,
            }
        });
        let input = match &self.protocols {
            Some(p) => match &p.fake_input {
                Some(fi) if fi.is_authenticated() => InputRow::Authenticated,
                Some(_) => InputRow::Bound,
                None => {
                    let mut reasons =
                        vec!["无 fake_input（降级 libei/ydotool/uinput）".to_string()];
                    reasons.extend(
                        p.bind_failures()
                            .iter()
                            .filter(|(name, _)| *name == "org_kde_kwin_fake_input")
                            .map(|(_, reason)| reason.clone()),
                    );
                    // 授权条目摘要：async 入口已预计算（见 `doctor_lines_async`）；
                    // 同步入口未预计算，就地生成。
                    reasons.push(match entitlement_hint {
                        Some(hint) => hint.to_string(),
                        None => entitlement::hint(),
                    });
                    InputRow::Missing { reasons }
                }
            },
            // 无协议通道时输入注入行不渲染；占位值不被使用。
            None => InputRow::Missing {
                reasons: Vec::new(),
            },
        };
        let event = match self
            .event_registration
            .try_lock()
            .map(|s| s.clone())
            .unwrap_or(None)
        {
            Some(Ok(())) => EventRow::Loaded,
            Some(Err(msg)) => EventRow::Failed(msg),
            // 本组件未加载：若残留/外部实例曾发出注册标记（无等待者被记录），
            // 据此区分「加载后零注册」与真正的「未加载」。
            None => match self.bridge.late_registration() {
                Some(RegistrationOutcome::Ready) => EventRow::ExternalReady,
                Some(RegistrationOutcome::Failed(msg)) => EventRow::ExternalFailed(msg),
                // 本进程未加载但 KWin 侧实例仍在：本会话已订阅过事件
                //（脚本不随瞬态 daemon 退出卸载），如实报「已装配」。
                None if loaded_in_kwin => EventRow::LoadedInKwin,
                None => EventRow::Unloaded,
            },
        };
        render_doctor_lines(&DoctorInputs {
            protocol,
            kwin_version: self.version.full.clone(),
            scripting: self.scripting_probe_state(),
            input,
            event,
        })
    }

    /// doctor 输出的异步版本：在渲染桥接行前触发一次 `/Scripting` 探测
    /// （懒探测缓存，成功后升级为确认态）。
    ///
    /// doctor 路径从不调用 [`Self::ensure_scripting_probe`]，
    /// 导致 D-Bus 桥接行恒为「未探测」——尽管 `org.kde.KWin` 的
    /// `/Scripting` 实际可达。同步版本 [`Self::doctor_lines`] 保留给
    /// 内部状态渲染；daemon doctor 走本方法补齐证据后渲染。
    pub async fn doctor_lines_async(&self) -> Vec<String> {
        let scripting_ok = if self.scripting_probe_state() != ScriptingProbe::Ok {
            self.ensure_scripting_probe().await.is_ok()
        } else {
            true
        };
        // 事件脚本活在 KWin 内、不随瞬态 daemon 退出消失，故「已装配」必须问
        // KWin（`isScriptLoaded`）而不是只看本进程句柄——CLI 每条命令一个
        // daemon，只看句柄会把订阅过的会话误报为「未加载（懒启动）」。
        let loaded_in_kwin = if scripting_ok {
            crate::dbus_bridge::event_monitor_loaded(
                self.bridge.connection(),
                crate::event_script::EVENT_MONITOR_PLUGIN,
            )
            .await
            .unwrap_or(false)
        } else {
            false
        };
        // 未绑定 fake_input 时输入注入行要附授权条目摘要，而摘要是同步扫描 XDG
        // `applications/`（文件 I/O）——doctor 处在 async 路径上，放阻塞线程池执行
        // （与输入注入路径同一口径：同步段不占 tokio worker）。阻塞任务异常退出
        // （理论上不发生）时就地生成兜底，doctor 输出不因探测失败缺口。
        let entitlement_hint = if self.needs_entitlement_hint() {
            Some(
                tokio::task::spawn_blocking(entitlement::hint)
                    .await
                    .unwrap_or_else(|_| entitlement::hint()),
            )
        } else {
            None
        };
        self.doctor_lines_with(loaded_in_kwin, entitlement_hint.as_deref())
    }

    /// 探测并缓存 `/Scripting` 可用性。
    ///
    /// doctor 与降级链的证据来源：成功后 `doctor_lines` 的桥接行升级为
    /// 确认态；失败按形态写入 `PROBE_FAIL_TRANSIENT`（瞬时不可达）或
    /// `PROBE_FAIL_PERMANENT`（确证缺失），doctor 区分呈现，但两种失败态
    /// 都不阻止下次调用重试——KWin 启动早期未就绪与 KWin 重启注册
    /// `/Scripting` 都属时序现象，可自愈。
    pub async fn ensure_scripting_probe(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        // 仅 PROBE_OK 短路；UNSET 与两种失败态都重新探测——确证缺失也可能
        // 随时间恢复（KWin 重启/升级注册 /Scripting），长驻实例不能缓存死。
        if self.scripting_probe.load(Ordering::Relaxed) == PROBE_OK {
            return Ok(());
        }
        let result = crate::dbus_bridge::probe_scripting(self.bridge.connection()).await;
        let state = match &result {
            Ok(()) => PROBE_OK,
            Err(KWinError::ScriptingUnavailable(_)) => PROBE_FAIL_PERMANENT,
            Err(_) => PROBE_FAIL_TRANSIENT,
        };
        // try_update 的 CAS 防 lost update：并发探测已把状态推进到 PROBE_OK
        // 后，本探测的旧结果（可能失败）不得覆写确认态——仅当当前态仍非
        // PROBE_OK 时才写回。
        let _ = self
            .scripting_probe
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                if cur == PROBE_OK {
                    None
                } else {
                    Some(state)
                }
            });
        result
    }

    /// 探测状态读取端（doctor_lines 用）。
    fn scripting_probe_state(&self) -> ScriptingProbe {
        use std::sync::atomic::Ordering;
        match self.scripting_probe.load(Ordering::Relaxed) {
            PROBE_OK => ScriptingProbe::Ok,
            PROBE_FAIL_TRANSIENT => ScriptingProbe::FailTransient,
            PROBE_FAIL_PERMANENT => ScriptingProbe::FailPermanent,
            _ => ScriptingProbe::Unset,
        }
    }

    // ───────────────────────── 内部辅助 ─────────────────────────

    /// window_management 短绑引用。
    fn window_mgmt(&self) -> Option<&WindowManagement> {
        self.protocols.as_ref()?.window_mgmt.as_ref()
    }

    /// Scripting 查询封装：渲染模板 → run → 解析 JSON。
    async fn query(&self, tpl: ScriptTemplate, args: &[(&str, Value)]) -> Result<Value> {
        self.bridge
            .run_template(tpl, self.version.is_v6(), args)
            .await
    }

    /// 把 Scripting 返回的窗口 JSON 归一化为 core `WindowInfo`。
    fn parse_window(v: &Value, stacking_order: u32) -> Option<WindowInfo> {
        let id_str = v.get("id")?.as_str()?.to_string();
        let rect = |key: &str| {
            let g = v.get(key).cloned().unwrap_or(Value::Null);
            Rect {
                x: g.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
                y: g.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
                width: g.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
                height: g.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
            }
        };
        let mut states = Vec::new();
        if v.get("minimized").and_then(Value::as_bool).unwrap_or(false) {
            states.push(WindowState::Minimized);
        }
        if v.get("maximized").and_then(Value::as_bool).unwrap_or(false) {
            states.push(WindowState::Maximized);
        }
        if v.get("fullscreen")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            states.push(WindowState::FullScreen);
        }
        if states.is_empty() {
            states.push(WindowState::Normal);
        }
        let workspace_id = match v.get("desktop").and_then(Value::as_i64) {
            Some(d) if d >= 0 => Some(WorkspaceId {
                native_id: d.to_string(),
                de_type: DesktopEnvironment::KDE,
            }),
            _ => None,
        };
        Some(WindowInfo {
            id: WindowId {
                native_id: id_str,
                de_type: DesktopEnvironment::KDE,
            },
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            app_id: v
                .get("appId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
            geometry: rect("geometry"),
            frame_geometry: rect("frameGeometry"),
            states,
            workspace_id,
            monitor_id: None,
            stacking_order,
            desktop_file: v
                .get("desktopFile")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            window_type: parse_window_type(v.get("windowType")),
            icon_geometry: None,
            keep_above: v.get("keepAbove").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Scripting 操作结果 `{success: bool, error?}` 校验。
    fn check_op(v: &Value) -> Result<()> {
        if v.get("success").and_then(Value::as_bool).unwrap_or(false) {
            Ok(())
        } else {
            Err(KWinError::Scripting(format!(
                "op failed: {}",
                v.get("error").and_then(Value::as_str).unwrap_or("unknown")
            )))
        }
    }

    /// 回读校验重试等待：KWin 对 width/height 的 `w.frameGeometry` 赋值
    /// 异步生效（下一帧 commit 才落到几何），立即回读会拿到陈旧几何。
    /// 覆盖一帧周期（60Hz ≈ 16ms）并留调度余量。
    const READBACK_RETRY_DELAY: Duration = Duration::from_millis(50);
    /// 回读校验最大重试次数（首读不等待，随后最多重试 N 次）。
    const READBACK_RETRIES: u32 = 3;

    /// 读回窗口屏幕矩形：`frame_geometry` 优先，未知（default 全零）回退
    /// `geometry`。字段选择抽成纯函数 [`window_rect`] 便于单测。
    async fn read_window_rect(&self, id: &WindowId) -> Result<Rect> {
        let info = self.get_window_info(id).await.map_err(KWinError::from)?;
        Ok(window_rect(&info))
    }

    /// 回读校验：Scripting 几何变更后读回窗口几何，检测静默 no-op。
    ///
    /// `w.frameGeometry = {...}` 对 x/y 同步生效、对 width/height 异步生效
    /// （下一帧 commit 才落地），因此首读可能抓到陈旧几何。首读不等待
    /// （避免无谓延迟），随后按 [`Self::collect_window_rects`] 的预算短重试；
    /// 读错误按「本轮未命中」计入预算而非立即中断，重试耗尽相关维度仍无
    /// 变化才报 no-op（或报最后一轮的读错误）。
    async fn verify_window_geometry(
        &self,
        id: &WindowId,
        before: Rect,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<i32>,
        h: Option<i32>,
    ) -> Result<()> {
        let readouts = self
            .collect_window_rects(id, |after| readback_ok(before, after, x, y, w, h))
            .await;
        settle_readback(readouts, before, x, y, w, h)
    }

    /// move 落点回读：请求的 x/y 都命中才算落地（判定见
    /// [`settle_window_position`]），命中几何交 [`Self::verify_move_on_screen`]。
    async fn verify_window_position(
        &self,
        id: &WindowId,
        before: Rect,
        x: i32,
        y: i32,
    ) -> Result<Rect> {
        let readouts = self
            .collect_window_rects(id, |after| {
                rect_matches(after, Some(x), Some(y), None, None)
            })
            .await;
        settle_window_position(readouts, before, x, y)
    }

    /// 回读重试：读窗口几何直到 `hit` 命中或重试预算耗尽，返回按时间序的全部
    /// 读数（含读错误），交各语义的 settle 纯函数裁定。
    async fn collect_window_rects(
        &self,
        id: &WindowId,
        hit: impl Fn(Rect) -> bool,
    ) -> Vec<Result<Rect>> {
        let mut readouts: Vec<Result<Rect>> =
            Vec::with_capacity(Self::READBACK_RETRIES as usize + 1);
        for attempt in 0..=Self::READBACK_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(Self::READBACK_RETRY_DELAY).await;
            }
            let r = self.read_window_rect(id).await;
            let hit_now = r.as_ref().is_ok_and(|after| hit(*after));
            readouts.push(r);
            if hit_now {
                break;
            }
        }
        readouts
    }

    /// 落点范围校验：移动落地后比对显示器布局，检测「完全落在屏幕外」。
    ///
    /// KWin 对越界坐标不做钳制（`99999999` 原样落地），这类落点不能静默
    /// 返回成功——与 resize 的显式 no-op 报错对齐。显示器布局读不到时跳过
    /// 校验并留痕：附加保障不得把可用的移动操作变成失败。
    async fn verify_move_on_screen(&self, rect: Rect) -> Result<()> {
        let monitors = match self.list_monitors().await {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                tracing::warn!("kwin reported no monitors; skipping off-screen move validation");
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "kwin monitor layout unavailable; skipping off-screen move validation"
                );
                return Ok(());
            }
        };
        if is_rect_on_screen(rect, &monitors) {
            return Ok(());
        }
        Err(off_screen_move_error(rect, &monitors))
    }

    /// 最小化(true)/还原(false)：协议 `set_state` 优先（发请求 → 冲刷队列 →
    /// 回读 `states`），协议通道未确认变更时按降级链回退 Scripting，两通道
    /// 都未生效才报错——「请求没生效」不再被当作成功吞掉。
    async fn set_minimized(&self, id: &WindowId, minimized: bool) -> Result<()> {
        if let Some(p) = self.protocols.clone() {
            if let Some(wm) = p.window_mgmt.as_ref() {
                match self.protocol_set_minimized(&p, wm, id, minimized).await {
                    Ok(()) => return Ok(()),
                    Err(e) => tracing::warn!(
                        error = %e,
                        minimized,
                        "kwin window_mgmt set_state unconfirmed; falling back to Scripting"
                    ),
                }
            }
        }
        let v = self
            .query(
                ScriptTemplate::MinimizeWindow,
                &[
                    ("ID", json!(id.native_id)),
                    ("NUM", json!(u8::from(minimized))),
                ],
            )
            .await?;
        Self::check_op(&v)?;
        self.verify_window_minimized(id, minimized).await
    }

    /// 协议通道最小化/还原：`set_state` 是「发完即忘」请求，而私有协议队列
    /// 没有派发线程——不冲刷则请求留在客户端缓冲里，compositor 从未收到
    /// （表现为 exit 0 的静默 no-op），故发完立即冲刷（阻塞 roundtrip，
    /// 返回即代表 compositor 已处理该请求）再做状态回读校验。
    async fn protocol_set_minimized(
        &self,
        protocols: &Arc<KWinProtocols>,
        wm: &WindowManagement,
        id: &WindowId,
        minimized: bool,
    ) -> Result<()> {
        // 作用域块：`win` 代理在此结束（drop 入队 `destroy` 请求），
        // 一次冲刷把 get_window_by_uuid + set_state + destroy 全部发出。
        {
            let qh = protocols.queue_handle();
            let win = wm.get_window_by_uuid(&qh, &id.native_id);
            wm.set_minimized(&win, minimized);
        }
        Self::flush_protocols(protocols)
            .await
            .map_err(KWinError::from)?;
        self.verify_window_minimized(id, minimized).await
    }

    /// 冲刷私有协议队列：roundtrip 是同步阻塞调用，经 `spawn_blocking` 移出
    /// tokio worker（§19）。队列无独立派发线程，`set_state` 这类「发完即忘」
    /// 请求只有冲刷后才会离开客户端缓冲。
    ///
    /// 返回 core 错误类型（与 [`KWinProtocols::flush_queue`] 一致），调用方按
    /// 本 crate 的 `Result` 归一。
    async fn flush_protocols(
        protocols: &Arc<KWinProtocols>,
    ) -> agent_shell_core::error::Result<()> {
        let p = Arc::clone(protocols);
        tokio::task::spawn_blocking(move || p.flush_queue())
            .await
            .map_err(|e| AgentShellError::Other(format!("kwin protocol flush join: {e}").into()))?
    }

    /// 读回窗口状态集合（`states` 多状态可共存）。
    async fn read_window_states(&self, id: &WindowId) -> Result<Vec<WindowState>> {
        let info = self.get_window_info(id).await.map_err(KWinError::from)?;
        Ok(info.states)
    }

    /// 回读校验：最小化/还原后读回 `states`，检测「请求已送达但窗口状态
    /// 未变」的静默 no-op。
    ///
    /// KWin 在合成器主线程执行 minimize/unminimize，状态下一轮事件循环才
    /// 更新——立即回读可能拿到旧状态，故按 [`Self::READBACK_RETRY_DELAY`]
    /// 短重试；读错误按「本轮未命中」计入预算，重试耗尽仍未达目标态才报错
    /// （或报最后一轮的读错误）。
    async fn verify_window_minimized(&self, id: &WindowId, minimized: bool) -> Result<()> {
        let mut readouts: Vec<Result<Vec<WindowState>>> =
            Vec::with_capacity(Self::READBACK_RETRIES as usize + 1);
        for attempt in 0..=Self::READBACK_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(Self::READBACK_RETRY_DELAY).await;
            }
            let r = self.read_window_states(id).await;
            let hit = r
                .as_ref()
                .is_ok_and(|states| state_matches(states, minimized));
            readouts.push(r);
            if hit {
                break;
            }
        }
        settle_state_readback(readouts, minimized)
    }

    // ───────────────────────── X11 EWMH 枚举 ─────────────────────────

    /// `_NET_CLIENT_LIST_STACKING`（缺失回退 `_NET_CLIENT_LIST`）。
    ///
    /// KWin 是 EWMH 合规 WM，两条列表都返回受管顶层窗口；`_STACKING` 额外给
    /// 层叠顺序（从底到顶），故优先。
    fn x11_stacking_list(x11: &X11DisplayServer) -> agent_shell_core::error::Result<Vec<u32>> {
        let stacking = x11.get_client_list_stacking()?;
        Ok(if stacking.is_empty() {
            x11.get_client_list()?
        } else {
            stacking
        })
    }

    /// X11 会话的窗口列表。窗口 id 输出十进制字符串——与 Scripting
    /// `internalId.toString()` 及 `screenshot --window` 的十进制解析口径一致，
    /// 保证 `windows list` 结果可直接喂给窗口直捕。
    ///
    /// 单窗查询失败（BadWindow：枚举中途窗口销毁）跳过而非中止整条列表——
    /// 与 Wayland 分支 `filter_map` 口径一致；列表读取失败仍经 `?` 传播。
    fn x11_list_windows(
        x11: &X11DisplayServer,
    ) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
        let windows = Self::x11_stacking_list(x11)?;
        // stacking order：从底到顶，索引越大越靠上。
        Ok(windows
            .iter()
            .enumerate()
            .filter_map(|(i, &w)| Self::x11_build_window_info(x11, w, i as u32).ok())
            .collect())
    }

    /// 把同步 X11 读取移出 tokio worker：x11rb 的 `reply()` 无超时，探针
    /// 总预算只能在异步 await 上抢占；留在 worker 内会让超时失效并占住
    /// daemon 状态锁，后续连接也无法在自身预算内应答。
    ///
    /// 槽位由阻塞任务自身持有到返回：调用方超时丢弃 `JoinHandle` 不会释放
    /// 槽位，也不会停止已经排入线程池的任务；槽位耗尽时直接拒绝新任务，
    /// 不形成无界积压。
    async fn x11_blocking<T, F>(&self, f: F) -> agent_shell_core::error::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> agent_shell_core::error::Result<T> + Send + 'static,
    {
        let permit = Arc::clone(&self.x11_blocking_permits)
            .try_acquire_owned()
            .map_err(|_| {
                AgentShellError::BackendUnavailable(format!(
                    "X11 blocking channel already has {X11_BLOCKING_LIMIT} tasks in flight; \
                     refusing to queue another"
                ))
            })?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|e| AgentShellError::Other(format!("kwin x11 blocking task join: {e}").into()))?
    }

    /// EWMH 单窗信息 → core `WindowInfo`（十进制 id + KDE 标签）。
    fn x11_build_window_info(
        x11: &X11DisplayServer,
        window: u32,
        stacking_order: u32,
    ) -> agent_shell_core::error::Result<WindowInfo> {
        let title = x11.get_window_name(window)?;
        let app_id = x11.get_wm_class(window)?.unwrap_or_else(|| title.clone());
        let pid = x11.get_window_pid(window)?;
        let geometry = x11.get_window_geometry(window)?;
        let frame_geometry = x11.get_window_frame_geometry(window)?;
        let desktop = x11.get_window_desktop(window)?;
        let states_atoms = x11.get_window_states(window)?;
        let states = Self::x11_states_from_atoms(&states_atoms, x11.atoms());

        let workspace_id = desktop.and_then(|d| {
            if d == u32::MAX {
                None // 所有工作区可见
            } else {
                Some(WorkspaceId {
                    native_id: d.to_string(),
                    de_type: DesktopEnvironment::KDE,
                })
            }
        });

        Ok(WindowInfo {
            id: WindowId {
                native_id: format!("{window}"),
                de_type: DesktopEnvironment::KDE,
            },
            title,
            app_id,
            pid,
            geometry,
            // 外框几何取根坐标（含 WM 装饰窗框平移），与内容几何（相对窗框）
            // 分开：WM 移动窗框时内容偏移可不变，根坐标才会反映位移。
            frame_geometry,
            states,
            workspace_id,
            monitor_id: None,
            stacking_order,
            desktop_file: None, // EWMH 无 desktop file 属性
            window_type: Self::x11_window_type(x11, window),
            icon_geometry: None,
            keep_above: states_atoms.contains(&x11.atoms()._NET_WM_STATE_ABOVE),
        })
    }

    /// EWMH `_NET_WM_STATE` 原子列表 → [`WindowState`] 归一化（纯函数，可单测）。
    fn x11_states_from_atoms(atoms: &[u32], ewmh: &EwmhAtoms) -> Vec<WindowState> {
        let mut states = Vec::new();
        if atoms.contains(&ewmh._NET_WM_STATE_HIDDEN) {
            states.push(WindowState::Minimized);
        }
        if atoms.contains(&ewmh._NET_WM_STATE_MAXIMIZED_VERT)
            || atoms.contains(&ewmh._NET_WM_STATE_MAXIMIZED_HORZ)
        {
            states.push(WindowState::Maximized);
        }
        if atoms.contains(&ewmh._NET_WM_STATE_FULLSCREEN) {
            states.push(WindowState::FullScreen);
        }
        if states.is_empty() {
            states.push(WindowState::Normal);
        }
        states
    }

    /// `_NET_WM_WINDOW_TYPE` 属性读取 + [`Self::x11_window_type_from_atoms`] 归一化。
    ///
    /// 读取用 type=0（AnyPropertyType）——`_NET_WM_WINDOW_TYPE` 属性类型为
    /// ATOM，零值让 x11rb 不校验实际类型直接取回。读取失败（BadWindow：窗口
    /// 已销毁）回 `Unknown`，与 Scripting `parse_window_type` 对缺失/无法解析
    /// 的回退一致；缺失属性（空列表）仍归 `Normal`（EWMH：未声明类型的顶层
    /// 窗口视为普通窗口）。
    fn x11_window_type(x11: &X11DisplayServer, window: u32) -> WindowType {
        let atoms = x11.atoms();
        let list = match x11.get_property_u32(window, atoms._NET_WM_WINDOW_TYPE, 0) {
            Ok(list) => list,
            Err(_) => return WindowType::Unknown,
        };
        Self::x11_window_type_from_atoms(&list, atoms)
    }

    /// `_NET_WM_WINDOW_TYPE` 原子列表 → [`WindowType`] 归一化（纯函数，可单测）。
    ///
    /// 属性缺失（空列表）归 `Normal`（EWMH：未声明窗口类型的顶层窗口视为
    /// 普通窗口）；属性存在但类型未识别归 `Unknown`。Utility/Notification
    /// 映射与 Scripting `parse_window_type` 对齐，保证同一 KWin 会话 X11/Wayland
    /// 回报一致的 window_type。
    fn x11_window_type_from_atoms(list: &[u32], atoms: &EwmhAtoms) -> WindowType {
        for a in list {
            if *a == atoms._NET_WM_WINDOW_TYPE_NORMAL {
                return WindowType::Normal;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_DIALOG {
                return WindowType::Dialog;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_DOCK {
                return WindowType::Dock;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_DESKTOP {
                return WindowType::Desktop;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_MENU {
                return WindowType::DropdownMenu;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_TOOLTIP {
                return WindowType::Tooltip;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_SPLASH {
                return WindowType::Splash;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_UTILITY {
                return WindowType::Utility;
            }
            if *a == atoms._NET_WM_WINDOW_TYPE_NOTIFICATION {
                return WindowType::Notification;
            }
        }
        if list.is_empty() {
            WindowType::Normal
        } else {
            WindowType::Unknown
        }
    }

    // ───────────────────── X11 EWMH 窗口管理 / 工作区 ─────────────────────

    /// 窗口 ID 字符串 → x11rb Window（u32，十进制）。
    ///
    /// EWMH 枚举输出十进制窗口 id，与 Scripting
    /// `internalId.toString()` 口径一致；此处按十进制回读，保证
    /// `windows list` → `windows focus/move` 的 id 往返自洽。
    fn x11_window_id(id: &WindowId) -> agent_shell_core::error::Result<u32> {
        id.native_id.parse::<u32>().map_err(|_| {
            AgentShellError::WindowNotFound(format!("invalid window id: {}", id.native_id))
        })
    }

    /// 工作区 ID 字符串 → `_NET_CURRENT_DESKTOP` 桌面索引（u32，十进制 0 基）。
    ///
    /// X11 会话 `x11_workspaces` 的 `native_id` 取 0 基索引，与
    /// `_NET_CURRENT_DESKTOP` 口径一致；`workspaces switch` 按十进制回读。
    fn x11_workspace_id(id: &WorkspaceId) -> agent_shell_core::error::Result<u32> {
        id.native_id.parse::<u32>().map_err(|_| {
            AgentShellError::Other(format!("invalid workspace id: {}", id.native_id).into())
        })
    }

    /// `_NET_DESKTOP_NAMES` → 工作区名称列表（NULL 分隔；缺失回空，调用方
    /// 按索引合成 `Desktop N` 兜底名）。
    fn x11_desktop_names(x11: &X11DisplayServer) -> Vec<String> {
        let atoms = x11.atoms();
        x11.get_property_string(
            x11.root_window(),
            atoms._NET_DESKTOP_NAMES,
            atoms.UTF8_STRING,
        )
        .ok()
        .flatten()
        .map(|s| {
            s.split('\0')
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    }

    /// 由 EWMH 计数/当前索引/名称列表构造 [`WorkspaceInfo`]（纯函数，可单测）。
    ///
    /// `native_id` 取 0 基索引——与 `_NET_WM_DESKTOP`（`x11_build_window_info`
    /// 的 `workspace_id.native_id` 同源）及 `_NET_CURRENT_DESKTOP` 口径一致；
    /// `number` 为 1 基人类可读编号。
    fn x11_workspaces(count: u32, current: u32, names: &[String]) -> Vec<WorkspaceInfo> {
        (0..count)
            .map(|i| WorkspaceInfo {
                id: WorkspaceId {
                    native_id: i.to_string(),
                    de_type: DesktopEnvironment::KDE,
                },
                name: names
                    .get(i as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("Desktop {}", i + 1)),
                number: i + 1,
                is_active: i == current,
                monitor_ids: Vec::new(),
                window_ids: Vec::new(),
            })
            .collect()
    }

    /// X11 会话的工作区列表：`_NET_NUMBER_OF_DESKTOPS` + `_NET_DESKTOP_NAMES`
    /// + `_NET_CURRENT_DESKTOP`（EWMH），无需 Scripting。
    fn x11_list_workspaces(
        x11: &X11DisplayServer,
    ) -> agent_shell_core::error::Result<Vec<WorkspaceInfo>> {
        let count = x11.get_number_of_desktops()?;
        let current = x11.get_current_desktop().unwrap_or(0);
        let names = Self::x11_desktop_names(x11);
        Ok(Self::x11_workspaces(count, current, &names))
    }

    /// 确保长驻事件脚本在跑（幂等；首次 subscribe/subscribe_raw 时加载）。
    ///
    /// 订阅前刷新 /Scripting 探测：启动早期未就绪时由
    /// `spawn_event_script` 内部的重试探测兜底，这里只做缓存预热。
    async fn ensure_event_monitor(&self) -> Result<()> {
        let _ = self.ensure_scripting_probe().await;
        let mut handle = self.event_handle.lock().await;
        if handle.is_none() {
            // 幂等启动；句柄（含 StagedScript 暂存文件）原样保存在组件内
            // 直到 stop/drop——不得重建副本，否则暂存文件被提前 Drop 删除。
            // spawn_event_monitor 内部校验信号注册：成功才落句柄；失败记录
            // 诊断供 doctor 可见，句柄保持 None 使下次 subscribe 可重试。
            match crate::event_script::spawn_event_monitor(&self.bridge, self.version.is_v6()).await
            {
                Ok(h) => {
                    *handle = Some(h);
                    *self.event_registration.lock().expect("not poisoned") = Some(Ok(()));
                }
                Err(e) => {
                    *self.event_registration.lock().expect("not poisoned") =
                        Some(Err(e.to_string()));
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// 订阅原始事件流（§18.2）：确保事件脚本在跑，返回其 [`RawSource`]
    /// 适配器，交由 daemon 的 `EventNormalizer` 归一化后 fan-out + 入 ring。
    ///
    /// 与 [`CompositorComponent::subscribe`] 共享同一底层队列，两者仅能成功
    /// 一次——daemon 侧装配归一化管线用本方法取原始事件源。
    pub async fn subscribe_raw(
        &self,
    ) -> agent_shell_core::error::Result<Box<dyn event::RawSource>> {
        // X11 会话走 EWMH 事件源（PropertyNotify 差分），不依赖 /Scripting；
        // Wayland 会话优先长驻事件脚本，/Scripting 未注册走原生协议事件。
        if let Some(x11) = self.x11.as_ref() {
            return self.subscribe_ewmh_raw(x11).await;
        }
        if self.ensure_scripting_probe().await.is_err() {
            return self.subscribe_wayland_native_raw().await;
        }
        // 先确保事件脚本在跑（幂等，内部自带 /Scripting 重试探测），成功后再
        // 取一次性接收端——若先取流后启动脚本，脚本启动失败（5s 探测窗口内
        // /Scripting 未就绪、或 D-Bus 调用失败）时接收端随栈销毁，一次性事件
        // 队列永久丢失，此后订阅只会命中「already subscribed」无法恢复。
        self.ensure_event_monitor().await?;
        let rx = self.bridge.take_raw_event_rx().await.ok_or_else(|| {
            AgentShellError::BackendUnavailable("kwin event stream already subscribed".to_string())
        })?;
        let kind = match self.session_kind() {
            SessionKind::X11 => event::EventSource::KWinX11,
            SessionKind::Wayland => event::EventSource::KWinWayland,
        };
        Ok(Box::new(crate::event_source::KWinRawSource::new(rx, kind)))
    }

    /// X11 会话原始事件源：懒启动 EWMH 监视器（幂等），取一次性接收端
    /// 包装为 [`RawSource`]（与 Scripting `take_raw_event_rx` 同款一次性语义）。
    async fn subscribe_ewmh_raw(
        &self,
        x11: &Arc<X11DisplayServer>,
    ) -> agent_shell_core::error::Result<Box<dyn event::RawSource>> {
        let rx = self.ewmh_take_rx(x11).await?.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "kwin ewmh event stream already subscribed".to_string(),
            )
        })?;
        Ok(Box::new(crate::event_ewmh::EwmhRawSource::new(rx)))
    }

    /// 懒启动 EWMH 监视器并取一次性接收端（`subscribe`/`subscribe_raw` 共享）。
    ///
    /// 监视器幂等启动；接收端仅其一可取走——近似映射流（`EwmhEventStream`）
    /// 与归一化流（`EwmhRawSource`）互斥，与 Scripting bridge 的一次性队列
    /// 语义一致。返回 `None` 表示已订阅过。
    async fn ewmh_take_rx(
        &self,
        x11: &Arc<X11DisplayServer>,
    ) -> agent_shell_core::error::Result<
        Option<tokio::sync::mpsc::UnboundedReceiver<event::RawEvent>>,
    > {
        let mut slot = self.ewmh_monitor.lock().await;
        if slot.is_none() {
            *slot = Some(crate::event_ewmh::spawn_ewmh_monitor(x11)?);
        }
        Ok(slot.as_mut().and_then(|m| m.take_rx()))
    }

    /// X11 会话近似事件流：懒启动 EWMH 监视器，取一次性接收端包装为
    /// core [`EventStream`]（与 Scripting `take_event_stream` 同款一次性语义）。
    async fn subscribe_ewmh(
        &self,
        x11: &Arc<X11DisplayServer>,
    ) -> agent_shell_core::error::Result<Box<dyn EventStream>> {
        let rx = self.ewmh_take_rx(x11).await?.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "kwin ewmh event stream already subscribed".to_string(),
            )
        })?;
        Ok(Box::new(crate::event_ewmh::EwmhEventStream::new(rx)))
    }

    /// 懒启动 Wayland 原生事件监视器并取一次性接收端（`subscribe`/
    /// `subscribe_raw` 共享）。`/Scripting` 未注册时的事件通道兜底：
    /// window_mgmt 协议事件线程常驻，接收端仅其一可取走。
    async fn wayland_take_rx(
        &self,
    ) -> agent_shell_core::error::Result<
        Option<tokio::sync::mpsc::UnboundedReceiver<event::RawEvent>>,
    > {
        let wl = self.wayland_core.as_ref().ok_or_else(|| {
            AgentShellError::BackendUnavailable("no wayland display (X11 session)".to_string())
        })?;
        let mut slot = self.wayland_monitor.lock().await;
        if slot.is_none() {
            *slot = Some(crate::event_native::spawn_wayland_monitor(
                wl.connection(),
                wl.globals(),
            )?);
        }
        Ok(slot.as_mut().and_then(|m| m.take_rx()))
    }

    /// Wayland 会话原始事件源（原生协议事件）：懒启动监视器，取一次性接收端。
    async fn subscribe_wayland_native_raw(
        &self,
    ) -> agent_shell_core::error::Result<Box<dyn event::RawSource>> {
        let rx = self.wayland_take_rx().await?.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "kwin native event stream already subscribed".to_string(),
            )
        })?;
        Ok(Box::new(crate::event_native::WaylandRawSource::new(rx)))
    }

    /// Wayland 会话近似事件流（原生协议事件）：懒启动监视器，取一次性接收端。
    async fn subscribe_wayland_native(
        &self,
    ) -> agent_shell_core::error::Result<Box<dyn EventStream>> {
        let rx = self.wayland_take_rx().await?.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "kwin native event stream already subscribed".to_string(),
            )
        })?;
        Ok(Box::new(crate::event_native::WaylandEventStream::new(rx)))
    }

    /// Scripting `list_windows.js`：一次 callDBus 批量取全量详情。
    async fn list_windows_scripting(&self) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
        let v = self.query(ScriptTemplate::ListWindows, &[]).await?;
        let arr = v.as_array().cloned().unwrap_or_default();
        Ok(arr
            .iter()
            .enumerate()
            .filter_map(|(i, w)| Self::parse_window(w, i as u32))
            .collect())
    }

    /// 原生通道窗口列表：wl_registry stacking order 枚举 uuid → `getWindowInfo`
    /// 逐窗回读（stacking order 从底到顶，索引越大越靠上，与 Scripting 口径一致）。
    async fn list_windows_native(&self) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
        let protocols = self.protocols.clone().ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "no wayland protocol channel (X11 session uses EWMH)".to_string(),
            )
        })?;
        // stacking order 的 roundtrip 是同步阻塞调用——经 spawn_blocking 移出
        // tokio worker（§19 审查项：同步段不得占执行器线程）。
        let uuids = tokio::task::spawn_blocking(move || protocols.stacking_order_uuids())
            .await
            .map_err(|e| {
                AgentShellError::Other(
                    format!("kwin stacking order blocking task join: {e}").into(),
                )
            })??;
        let uuids = uuids.ok_or_else(|| {
            AgentShellError::BackendUnavailable(
                "window_mgmt unbound or no stacking order snapshot (no enumeration)".to_string(),
            )
        })?;
        let mut windows = Vec::with_capacity(uuids.len());
        for (i, uuid) in uuids.iter().enumerate() {
            let map = self.native.window_info(uuid).await?;
            if let Some(w) = crate::native::parse_window(&map, i as u32) {
                windows.push(w);
            }
        }
        Ok(windows)
    }

    /// Scripting `list_workspaces.js`：一次 callDBus 批量取全量工作区。
    async fn list_workspaces_scripting(
        &self,
    ) -> agent_shell_core::error::Result<Vec<WorkspaceInfo>> {
        let v = self.query(ScriptTemplate::ListWorkspaces, &[]).await?;
        let arr = v.as_array().cloned().unwrap_or_default();
        Ok(arr
            .iter()
            .map(|d| WorkspaceInfo {
                id: WorkspaceId {
                    native_id: d
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    de_type: DesktopEnvironment::KDE,
                },
                name: d
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                number: d.get("number").and_then(Value::as_u64).unwrap_or(0) as u32,
                is_active: d.get("isActive").and_then(Value::as_bool).unwrap_or(false),
                monitor_ids: Vec::new(),
                window_ids: Vec::new(),
            })
            .collect())
    }
}

/// Scripting windowType 值归一化到 core WindowType。
fn parse_window_type(v: Option<&Value>) -> agent_shell_core::types::WindowType {
    use agent_shell_core::types::WindowType;
    match v.and_then(Value::as_str) {
        Some("normal") => WindowType::Normal,
        Some("dialog") => WindowType::Dialog,
        Some("dock") => WindowType::Dock,
        Some("desktop") => WindowType::Desktop,
        Some("dropdown_menu") | Some("menu") => WindowType::DropdownMenu,
        Some("tooltip") => WindowType::Tooltip,
        Some("notification") => WindowType::Notification,
        Some("splash") => WindowType::Splash,
        Some("utility") => WindowType::Utility,
        _ => WindowType::Unknown,
    }
}

/// 窗口屏幕矩形：`frame_geometry` 优先，未知（default 全零）回退 `geometry`。
fn window_rect(info: &WindowInfo) -> Rect {
    if info.frame_geometry != Rect::default() {
        info.frame_geometry
    } else {
        info.geometry
    }
}

/// 矩形与目标全等对比（`None` 维度跳过）。
fn rect_matches(
    rect: Rect,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
) -> bool {
    x.is_none_or(|v| rect.x == v)
        && y.is_none_or(|v| rect.y == v)
        && w.is_none_or(|v| rect.width == v)
        && h.is_none_or(|v| rect.height == v)
}

/// 矩形在相关维度上是否发生变化（`None` 维度不参与）。
fn rect_changed(
    before: Rect,
    after: Rect,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
) -> bool {
    (x.is_some() && before.x != after.x)
        || (y.is_some() && before.y != after.y)
        || (w.is_some() && before.width != after.width)
        || (h.is_some() && before.height != after.height)
}

/// 矩形几何的 X11 记法（`宽x高±X±Y`）：诊断消息里落点与显示器布局同口径。
///
/// 负坐标按 X11 惯例前置符号（`1920x1080-1920+0`），不用 `+-1920`；
/// 绝对值走 `unsigned_abs`，i32::MIN 不 panic。
fn format_rect(rect: Rect) -> String {
    let (sx, ax) = split_sign(rect.x);
    let (sy, ay) = split_sign(rect.y);
    format!("{}x{}{}{}{}{}", rect.width, rect.height, sx, ax, sy, ay)
}

/// 坐标 → (符号字符, 绝对值)：X11 记法的负号前置输出。
fn split_sign(v: i32) -> (char, u32) {
    if v < 0 {
        ('-', v.unsigned_abs())
    } else {
        ('+', v.unsigned_abs())
    }
}

/// 两矩形是否正面积重叠（纯函数）。
///
/// 走 i64 运算：坐标来自 CLI 的 i32 参数，i32 极值相加会溢出 panic（debug）
/// 或回绕（release），比对前先升位。
fn rects_overlap(a: Rect, b: Rect) -> bool {
    let (ax, ay, aw, ah) = (
        i64::from(a.x),
        i64::from(a.y),
        i64::from(a.width),
        i64::from(a.height),
    );
    let (bx, by, bw, bh) = (
        i64::from(b.x),
        i64::from(b.y),
        i64::from(b.width),
        i64::from(b.height),
    );
    aw > 0
        && ah > 0
        && bw > 0
        && bh > 0
        && ax < bx + bw
        && bx < ax + aw
        && ay < by + bh
        && by < ay + ah
}

/// 落点是否仍在屏上（纯函数）：与任一显示器正面积重叠即可见。
///
/// 部分越界（贴边只露一角、跨屏缝隙边缘）仍算可见——只有完全落在所有
/// 显示器之外才判屏外，避免把合法的边缘位置误报。
fn is_rect_on_screen(rect: Rect, monitors: &[MonitorInfo]) -> bool {
    monitors.iter().any(|m| rects_overlap(rect, m.geometry))
}

/// 屏外落点错误（纯函数）：消息带实际落点与显示器布局——RPC 边界只保留
/// 错误消息，调用方据此直接定位，无需回查。
fn off_screen_move_error(rect: Rect, monitors: &[MonitorInfo]) -> KWinError {
    let layout = monitors
        .iter()
        .map(|m| format!("{} {}", m.name, format_rect(m.geometry)))
        .collect::<Vec<_>>()
        .join(", ");
    KWinError::Scripting(format!(
        "move landed off-screen: window is at {} outside every monitor ({layout})",
        format_rect(rect)
    ))
}

/// 单次回读是否通过（纯函数）：`before` 与回读 `after` 对比目标。
///
/// 幂等请求（变更前已在目标）通过；否则相关维度必须发生变化——未变即
/// 静默 no-op。合法钳制（min/max size 约束）属于变化，不算失败。move 的
/// 落点判定走 [`settle_window_position`] 的精确命中，不套本容差。
fn readback_ok(
    before: Rect,
    after: Rect,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
) -> bool {
    rect_matches(before, x, y, w, h) || rect_changed(before, after, x, y, w, h)
}

/// 回读重试判定（纯函数）：按时间序给定各轮回读结果，裁定最终校验结果。
///
/// - `Ok(after)` 且 [`readback_ok`] → 立即通过（几何已落地）；
/// - `Ok(after)` 但未命中 → 陈旧读，继续下一轮；
/// - `Err(e)` → 本轮未命中（读通道瞬态失败），继续下一轮；
/// - 序列耗尽 → 最后一轮是读错误则报之，否则报几何未变 no-op。
fn settle_readback(
    readouts: impl IntoIterator<Item = Result<Rect>>,
    before: Rect,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
) -> Result<()> {
    let mut last_rect = before;
    let mut last_err = None;
    for r in readouts {
        match r {
            Ok(after) => {
                last_rect = after;
                last_err = None;
                if readback_ok(before, after, x, y, w, h) {
                    return Ok(());
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    Err(KWinError::Scripting(format!(
        "geometry readback mismatch: no change on requested dimensions; \
         requested x={x:?} y={y:?} w={w:?} h={h:?}, before={before:?} after={last_rect:?}"
    )))
}

/// 落点回读判定（纯函数）：按时间序给定各轮回读结果，裁定最终校验结果。
///
/// 复用 [`rect_matches`] 的逐维精确比对——请求的 x/y 都到位才通过并返回该轮
/// 几何。不套 [`readback_ok`] 的「相关维度有变化即通过」容差：那是给缩放钳制
/// 留的，移动用它会放行「只落地一个轴」的中间几何（竖排双屏假通过、对角双屏
/// 假拒绝——落点范围校验随后拿中间几何裁决）。
///
/// 序列耗尽：最后一轮是读错误则报之，否则报落点未达（带基准与末次几何）。
fn settle_window_position(
    readouts: impl IntoIterator<Item = Result<Rect>>,
    before: Rect,
    x: i32,
    y: i32,
) -> Result<Rect> {
    let mut last_rect = before;
    let mut last_err = None;
    for r in readouts {
        match r {
            Ok(after) => {
                last_rect = after;
                last_err = None;
                if rect_matches(after, Some(x), Some(y), None, None) {
                    return Ok(after);
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    Err(KWinError::Scripting(format!(
        "move readback mismatch: window did not reach requested position \
         x={x} y={y}; before={} last={}",
        format_rect(before),
        format_rect(last_rect)
    )))
}

/// 状态是否已达最小化目标（纯函数）：最小化要求 `Minimized` 在集合内，还原
/// 要求其不在；请求前已处目标态（幂等）同样通过。
fn state_matches(states: &[WindowState], minimized: bool) -> bool {
    states.contains(&WindowState::Minimized) == minimized
}

/// 状态回读重试判定（纯函数）：按时间序给定各轮回读结果，裁定最终校验结果。
///
/// - `Ok(states)` 已达目标态 → 立即通过；
/// - `Ok(states)` 未达目标 → 陈旧读，继续下一轮；
/// - `Err(e)` → 本轮未命中（读通道瞬态失败），继续下一轮；
/// - 序列耗尽 → 最后一轮是读错误则报之，否则报状态未变 no-op。
fn settle_state_readback(
    readouts: impl IntoIterator<Item = Result<Vec<WindowState>>>,
    minimized: bool,
) -> Result<()> {
    let mut last_states: Vec<WindowState> = Vec::new();
    let mut last_err = None;
    for r in readouts {
        match r {
            Ok(states) => {
                last_states = states;
                last_err = None;
                if state_matches(&last_states, minimized) {
                    return Ok(());
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    let want = if minimized {
        "Minimized present"
    } else {
        "Minimized absent"
    };
    Err(KWinError::Scripting(format!(
        "minimize readback mismatch: window did not reach the requested state \
         (expected {want}), last states={last_states:?}"
    )))
}

/// 协议通道的窗口列表：stacking order uuids → get_window_by_uuid → 事件聚合。
#[async_trait]
impl DesktopComponent for KWinCompositor {
    fn name(&self) -> &'static str {
        "kwin-compositor"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用（部分降级由 health 表达）
    }

    async fn health(&self) -> ComponentHealth {
        // 以 org_kde_* 私有协议通道（KWinProtocols）的真实绑定失败记录为准——
        // 基类通道 wayland_core 的 bind_failures 恒为空（纯 core 层无协议绑定）。
        match (self.protocols.as_ref(), self.window_mgmt()) {
            (Some(p), Some(_)) if p.bind_failures().is_empty() => ComponentHealth::Healthy,
            (Some(_), Some(_)) => {
                ComponentHealth::Degraded("protocol partial; scripting fallback active".into())
            }
            (Some(_), None) => {
                ComponentHealth::Degraded("window_mgmt unbound; scripting fallback".into())
            }
            (None, _) => ComponentHealth::Degraded("X11 session; EWMH/ICCCM + scripting".into()),
        }
    }
}

/// §3.3 继承层次落地：`KWinCompositor` 直接继承 `WaylandCompositor`
/// （组合 `WaylandDisplayServer`，叠加 org_kde_* 私有协议）。
///
/// 仅 Wayland 会话满足本抽象——X11 会话下合成器的基础通道是
/// `X11DisplayServer`（EWMH/ICCCM），不经 Wayland 系抽象使用。
impl WaylandCompositor for KWinCompositor {
    fn display_server(&self) -> &WaylandDisplayServer {
        self.wayland_core
            .as_ref()
            .expect("WaylandCompositor is only implemented for Wayland sessions; check session_kind() first")
    }
}

/// 通道间错误语义（§7.2 矩阵的显式化）：
///
/// | 操作 | 协议路径 | Scripting 路径 |
/// |------|---------|---------------|
/// | focus/close | 发完即 Ok（入队后由下一次协议 roundtrip 带出；uuid 不存在时静默忽略） | 窗口不存在报错 |
/// | minimize/unminimize | 冲刷队列 + 回读 `states`；未达目标态回退 Scripting | 窗口不存在报错；变更后回读 `states` 校验 |
/// | move/resize/set_geometry | 不可用（协议无 set_geometry），始终 Scripting | 窗口不存在报错；v6 Wayland 下回读几何校验（move 另校验落点仍在屏上） |
/// | maximize | 不可用，始终 Scripting | 窗口不存在报错 |
#[async_trait]
impl CompositorComponent for KWinCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            window_management: true, // 协议或 Scripting 至少其一
            workspace_management: true,
            monitor_layout: true,
            // 🔴3：event_monitor.js 已可启动并推送原始 JSON，但 DesktopEvent
            // 归一化在 T3b 落地——在此之前不声明该能力，避免调用方依赖
            // 一个语义未定的流。
            window_events: false,
            workspace_events: false, // T3b
            // 原生注入通道可用 = 协议已绑定即可（注入路径在首次注入前
            // authenticate），不再要求 doctor 先行认证。
            native_input: self
                .protocols
                .as_ref()
                .is_some_and(|p| p.fake_input.is_some()),
            native_capture: false, // kde-screencast 归 capture 组件（T2b）
            virtual_desktops: true,
            effects_control: false,
        }
    }

    /// 事件脚本懒启动（首次 `subscribe()` 才 load `event_monitor.js`），
    /// 因此 `window_events`/`workspace_events` 激活前为 false 而非永久不可用。
    fn lazy_capabilities(&self) -> &'static [&'static str] {
        &["window_events", "workspace_events"]
    }

    /// 窗口列表：X11 会话走 EWMH（`_NET_CLIENT_LIST_STACKING`）；Wayland 会话
    /// 优先 Scripting `list_windows.js`，`/Scripting` 未注册（KWin 5.x Wayland
    /// 实测）时降级原生通道——`org_kde_plasma_window_management` 的
    /// `get_stacking_order`（wl_registry 枚举 uuid）→ `org.kde.KWin`
    /// `getWindowInfo(uuid)` 逐窗回读详情。
    ///
    /// X11 分支优先于 Scripting——部分 KWin 5.x X11 会话不注册 `/Scripting`
    /// 且 EWMH 无需事件聚合即可给出完整 `WindowInfo`。
    async fn list_windows(&self) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
        if let Some(x11) = self.x11.clone() {
            return self
                .x11_blocking(move || Self::x11_list_windows(&x11))
                .await;
        }
        // Wayland：先探测 /Scripting。确证缺失（/Scripting 未注册）时原生通道
        // 是唯一枚举路径，不再回退 Scripting（同样缺省）；瞬时不可达时原生优先、
        // 失败回退 Scripting——启动早期 /Scripting 未注册属时序现象，可自愈。
        match self.ensure_scripting_probe().await {
            Ok(()) => return self.list_windows_scripting().await,
            Err(KWinError::ScriptingUnavailable(_)) => self.list_windows_native().await,
            Err(_) => match self.list_windows_native().await {
                Ok(windows) => Ok(windows),
                Err(_) => self.list_windows_scripting().await,
            },
        }
    }

    /// 当前活动窗口（可能为空——桌面无焦点）。X11 会话走 `_NET_ACTIVE_WINDOW`，
    /// Wayland 会话走 get_active_window.js。
    async fn get_active_window(&self) -> agent_shell_core::error::Result<Option<WindowInfo>> {
        if let Some(x11) = self.x11.clone() {
            return self
                .x11_blocking(move || {
                    let Some(w) = x11.get_active_window()? else {
                        return Ok(None);
                    };
                    // 活动窗口的 stacking_order 从 `_NET_CLIENT_LIST_STACKING` 查索引，
                    // 保持「越大越靠上」契约（与 list_windows 索引口径一致）；不在表内
                    // （枚举竞态）置 0。
                    let order = Self::x11_stacking_list(&x11)?
                        .iter()
                        .position(|&x| x == w)
                        .unwrap_or(0) as u32;
                    Ok(Some(Self::x11_build_window_info(&x11, w, order)?))
                })
                .await;
        }
        let v = self.query(ScriptTemplate::GetActiveWindow, &[]).await?;
        Ok(if v.is_null() {
            None
        } else {
            Self::parse_window(&v, 0)
        })
    }

    /// 聚焦：X11 会话走 EWMH `_NET_ACTIVE_WINDOW`（ClientMessage 写入 root +
    /// 回读确认——EWMH 无回执，WM 忽略请求时 send 仍成功）；Wayland 会话协议
    /// activate 优先（请求发出即成功——wayland 请求无回执），未短绑时回退
    /// focus_window.js。
    async fn focus_window(&self, id: &WindowId) -> agent_shell_core::error::Result<()> {
        if let Some(x11) = self.x11.as_ref() {
            let window = Self::x11_window_id(id)?;
            // 确认轮询含同步 sleep（最长 500ms），走 spawn_blocking 避免阻塞
            // tokio worker（§19 审查项：同步段不得占执行器线程）。
            let x11 = Arc::clone(x11);
            return self
                .x11_blocking(move || x11.activate_window_confirmed(window))
                .await;
        }
        if let Some(p) = self.protocols() {
            if let Some(wm) = p.window_mgmt.as_ref() {
                let qh = p.queue_handle();
                let win = wm.get_window_by_uuid(&qh, &id.native_id);
                wm.activate(&win);
                return Ok(());
            }
        }
        // window_mgmt 未短绑时回退 Scripting。Scripting 确证缺失且无
        // window_mgmt → 无聚焦通道，报 NotImplemented（同 move_window）；
        // 瞬时不可达传播原始 probe 错误（保留重试提示）。
        match self.ensure_scripting_probe().await {
            Ok(()) => {}
            Err(KWinError::ScriptingUnavailable(_)) => {
                return Err(AgentShellError::NotImplemented(
                    "kwin wayland without /Scripting and without window_mgmt has no native \
                     focus_window; window focus requires KWin Scripting or \
                     org_kde_plasma_window_management"
                        .to_string(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        let v = self
            .query(ScriptTemplate::FocusWindow, &[("ID", json!(id.native_id))])
            .await?;
        Self::check_op(&v).map_err(KWinError::into)
    }

    /// 移动：X11 会话走 EWMH `_NET_MOVERESIZE_WINDOW`（只设位置，尺寸字段
    /// 标志位为 0）；Wayland 会话协议无 set_geometry（§7.2），始终 Scripting——
    /// `/Scripting` 确证缺失（UnknownObject / 接口未广告）时报明确
    /// NotImplemented，瞬时不可达传播原始 probe 错误（保留重试提示）。
    ///
    /// 落地后回读几何：先要求 x/y 两个精确目标都到位（部分落地/静默 no-op
    /// 都报错），再校验落点仍在屏上（完全越界报错）。X11 回读是内容几何、
    /// 非根坐标，两项均不适用。
    async fn move_window(
        &self,
        id: &WindowId,
        x: i32,
        y: i32,
    ) -> agent_shell_core::error::Result<()> {
        if let Some(x11) = self.x11.as_ref() {
            let window = Self::x11_window_id(id)?;
            return x11.move_resize_window(window, Some(x), Some(y), None, None);
        }
        // Wayland：协议无 set_geometry（§7.2）。probe 失败分两类——/Scripting
        // 确证缺失才是能力缺失（NotImplemented）；瞬时不可达（KWin 启动中）
        // 属时序现象，传播原始错误并保留重试提示，不误报能力缺失。
        match self.ensure_scripting_probe().await {
            Ok(()) => {}
            Err(KWinError::ScriptingUnavailable(_)) => {
                return Err(AgentShellError::NotImplemented(
                    "kwin wayland without /Scripting has no native move_window; \
                     absolute window move requires KWin Scripting"
                        .to_string(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        // 变更前回读基准几何：既是落地回读的通道探针（读不到跳过校验、不阻断
        // 移动，同 resize/set_geometry），也为落点未达的报错提供基准；仅 v6
        // 有意义——v5 读写基准不一致（写 frameGeometry、读 geometry）。
        let before = if self.version.is_v6() {
            self.read_window_rect(id).await.ok()
        } else {
            None
        };
        let v = self
            .query(
                ScriptTemplate::MoveWindow,
                &[
                    ("ID", json!(id.native_id)),
                    ("X", json!(x)),
                    ("Y", json!(y)),
                ],
            )
            .await?;
        Self::check_op(&v).map_err(AgentShellError::from)?;
        if let Some(before) = before {
            let landed = self
                .verify_window_position(id, before, x, y)
                .await
                .map_err(AgentShellError::from)?;
            self.verify_move_on_screen(landed)
                .await
                .map_err(AgentShellError::from)?;
        }
        Ok(())
    }

    /// 缩放：协议无 set_geometry（§7.2），始终 Scripting——`/Scripting`
    /// 确证缺失时报 NotImplemented（同 move_window），瞬时不可达传播原始
    /// probe 错误（保留重试提示）。
    async fn resize_window(
        &self,
        id: &WindowId,
        w: i32,
        h: i32,
    ) -> agent_shell_core::error::Result<()> {
        match self.ensure_scripting_probe().await {
            Ok(()) => {}
            Err(KWinError::ScriptingUnavailable(_)) => {
                return Err(AgentShellError::NotImplemented(
                    "kwin without /Scripting has no native resize_window; \
                     window resize requires KWin Scripting"
                        .to_string(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        // 变更前回读基准几何；仅 v6 Wayland 有意义——v5 读写基准不一致、
        // X11 读回为内容几何（坐标相对 frame，非根坐标），均会误报。
        // 基准读不到时跳过校验，不阻断缩放。
        let before = if self.x11.is_none() && self.version.is_v6() {
            self.read_window_rect(id).await.ok()
        } else {
            None
        };
        let v = self
            .query(
                ScriptTemplate::ResizeWindow,
                &[
                    ("ID", json!(id.native_id)),
                    ("W", json!(w)),
                    ("H", json!(h)),
                ],
            )
            .await?;
        Self::check_op(&v).map_err(AgentShellError::from)?;
        if let Some(before) = before {
            self.verify_window_geometry(id, before, None, None, Some(w), Some(h))
                .await
                .map_err(AgentShellError::from)?;
        }
        Ok(())
    }

    /// 最小化：协议 `set_state` 优先，回读 `states` 确认变更；协议通道未
    /// 确认时回退 Scripting，两通道都未生效才报错（不静默成功）。
    async fn minimize_window(&self, id: &WindowId) -> agent_shell_core::error::Result<()> {
        self.set_minimized(id, true)
            .await
            .map_err(AgentShellError::from)
    }

    /// 还原（取消最小化）：同 [`Self::minimize_window`]。
    async fn unminimize_window(&self, id: &WindowId) -> agent_shell_core::error::Result<()> {
        self.set_minimized(id, false)
            .await
            .map_err(AgentShellError::from)
    }

    /// 最大化：协议不支持（§7.2），始终 Scripting。
    async fn maximize_window(&self, id: &WindowId) -> agent_shell_core::error::Result<()> {
        let v = self
            .query(
                ScriptTemplate::MaximizeWindow,
                &[("ID", json!(id.native_id)), ("NUM", json!(1))],
            )
            .await?;
        Self::check_op(&v).map_err(KWinError::into)
    }

    /// 关闭：协议 close 优先。
    async fn close_window(&self, id: &WindowId) -> agent_shell_core::error::Result<()> {
        if let Some(p) = self.protocols() {
            if let Some(wm) = p.window_mgmt.as_ref() {
                let qh = p.queue_handle();
                let win = wm.get_window_by_uuid(&qh, &id.native_id);
                wm.close(&win);
                return Ok(());
            }
        }
        let v = self
            .query(ScriptTemplate::CloseWindow, &[("ID", json!(id.native_id))])
            .await?;
        Self::check_op(&v).map_err(KWinError::into)
    }

    /// 几何一次设定：Scripting（协议无 set_geometry）。
    async fn set_window_geometry(
        &self,
        id: &WindowId,
        geo: Rect,
    ) -> agent_shell_core::error::Result<()> {
        // 变更前回读基准几何；仅 v6 Wayland 有意义（同 resize_window）。
        // 基准读不到时跳过校验，不阻断几何设定。
        let before = if self.x11.is_none() && self.version.is_v6() {
            self.read_window_rect(id).await.ok()
        } else {
            None
        };
        let v = self
            .query(
                ScriptTemplate::SetWindowGeometry,
                &[
                    ("ID", json!(id.native_id)),
                    ("X", json!(geo.x)),
                    ("Y", json!(geo.y)),
                    ("W", json!(geo.width)),
                    ("H", json!(geo.height)),
                ],
            )
            .await?;
        Self::check_op(&v).map_err(AgentShellError::from)?;
        if let Some(before) = before {
            self.verify_window_geometry(
                id,
                before,
                Some(geo.x),
                Some(geo.y),
                Some(geo.width),
                Some(geo.height),
            )
            .await
            .map_err(AgentShellError::from)?;
        }
        Ok(())
    }

    /// 单窗查询：X11 走原始 EWMH 枚举；Wayland 的列表是逐窗详情投影，
    /// 目标没出现不等于缺席——只有原始枚举明确否定才是 `WindowNotFound`。
    async fn get_window_info(&self, id: &WindowId) -> agent_shell_core::error::Result<WindowInfo> {
        // X11：先查原始 EWMH 枚举，命中后直接构建该窗详情——不能复用
        // `list_windows` 的投影结果，否则单个窗口的属性读取失败会被误报成
        // `WindowNotFound`（窗口仍在原始枚举中）。
        if let Some(x11) = self.x11.clone() {
            let window = Self::x11_window_id(id)?;
            let native_id = id.native_id.clone();
            return self
                .x11_blocking(move || {
                    let stacking = Self::x11_stacking_list(&x11)?;
                    let Some(order) = stacking.iter().position(|&w| w == window) else {
                        return Err(AgentShellError::WindowNotFound(native_id));
                    };
                    Self::x11_build_window_info(&x11, window, order as u32)
                })
                .await;
        }
        let windows = self.list_windows().await?;
        if let Some(window) = windows.into_iter().find(|w| w.id == *id) {
            return Ok(window);
        }
        match self.window_presence(id).await? {
            Some(false) => Err(AgentShellError::WindowNotFound(id.native_id.clone())),
            Some(true) => Err(AgentShellError::Other(
                format!(
                    "window {:?} is present in the compositor enumeration but its detail \
                     readback failed",
                    id.native_id
                )
                .into(),
            )),
            None => Err(AgentShellError::Other(
                format!(
                    "window {:?} presence could not be determined from the compositor \
                     enumeration",
                    id.native_id
                )
                .into(),
            )),
        }
    }

    /// 原始窗口枚举是否仍包含目标，不经过逐窗详情投影。
    ///
    /// X11 复用 `X11DisplayServer::client_list_presence`（校验属性类型/格式，
    /// 区分缺失/无效与有效空表，不能把无效枚举折叠成权威缺席）；Wayland 用
    /// Scripting 原始数组（未过滤缺 id 项）或原生通道的 UUID stacking 列表，
    /// 避免详情投影失败被当成缺席。
    async fn window_presence(
        &self,
        id: &WindowId,
    ) -> agent_shell_core::error::Result<Option<bool>> {
        if let Some(x11) = self.x11.clone() {
            let window = Self::x11_window_id(id)?;
            return self
                .x11_blocking(move || x11.client_list_presence(window))
                .await;
        }
        match self.ensure_scripting_probe().await {
            Ok(()) => scripting_window_presence(self, &id.native_id).await,
            Err(KWinError::ScriptingUnavailable(_)) => {
                native_window_presence(self, &id.native_id).await
            }
            Err(_) => match native_window_presence(self, &id.native_id).await {
                Ok(Some(found)) => Ok(Some(found)),
                Ok(None) => Ok(None),
                Err(_) => scripting_window_presence(self, &id.native_id).await,
            },
        }
    }

    /// 工作区列表：X11 会话走 EWMH（`_NET_NUMBER_OF_DESKTOPS` +
    /// `_NET_DESKTOP_NAMES` + `_NET_CURRENT_DESKTOP`）；Wayland 会话优先
    /// list_workspaces.js，`/Scripting` 未注册时走 `org.kde.KWin.VirtualDesktopManager`
    /// 的 `desktops` + `current` 属性。
    async fn list_workspaces(&self) -> agent_shell_core::error::Result<Vec<WorkspaceInfo>> {
        if let Some(x11) = self.x11.clone() {
            return self
                .x11_blocking(move || Self::x11_list_workspaces(&x11))
                .await;
        }
        // Wayland：Scripting 可用走 Scripting；确证缺失走 VirtualDesktopManager
        // （唯一路径，不再回退 Scripting）；瞬时不可达走 VirtualDesktopManager
        // 优先、失败回退 Scripting——启动早期属时序现象，可自愈。
        match self.ensure_scripting_probe().await {
            Ok(()) => return self.list_workspaces_scripting().await,
            Err(KWinError::ScriptingUnavailable(_)) => {
                self.native.workspaces().await.map_err(KWinError::into)
            }
            Err(_) => match self.native.workspaces().await {
                Ok(ws) => Ok(ws),
                Err(_) => self.list_workspaces_scripting().await,
            },
        }
    }

    /// 激活工作区：X11 会话走 EWMH `_NET_CURRENT_DESKTOP` ClientMessage（无需
    /// `/Scripting`——部分 KWin 5.x X11 会话不注册该对象路径）；Wayland 会话
    /// switch_workspace.js 优先，`/Scripting` 未注册时走
    /// `VirtualDesktopManager.current` 属性（数字 id 翻译为 UUID，未知 id
    /// 显式拒绝，避免 KWin D-Bus 对越界输入夹取/拒绝语义不一致）。
    async fn activate_workspace(&self, id: &WorkspaceId) -> agent_shell_core::error::Result<()> {
        if let Some(x11) = self.x11.as_ref() {
            return x11.set_current_desktop(Self::x11_workspace_id(id)?);
        }
        if self.ensure_scripting_probe().await.is_err() {
            return self
                .native
                .set_current_desktop(&id.native_id)
                .await
                .map_err(KWinError::into);
        }
        let v = self
            .query(
                ScriptTemplate::SwitchWorkspace,
                &[("WS", json!(id.native_id))],
            )
            .await?;
        Self::check_op(&v).map_err(KWinError::into)
    }

    /// 移动窗口到工作区：move_window_to_workspace.js。
    async fn move_window_to_workspace(
        &self,
        wid: &WindowId,
        ws: &WorkspaceId,
    ) -> agent_shell_core::error::Result<()> {
        let v = self
            .query(
                ScriptTemplate::MoveWindowToWorkspace,
                &[("ID", json!(wid.native_id)), ("WS", json!(ws.native_id))],
            )
            .await?;
        Self::check_op(&v).map_err(KWinError::into)
    }

    /// 显示器列表：list_monitors.js（workspace.screens）。
    async fn list_monitors(&self) -> agent_shell_core::error::Result<Vec<MonitorInfo>> {
        let v = self.query(ScriptTemplate::ListMonitors, &[]).await?;
        let arr = v.as_array().cloned().unwrap_or_default();
        Ok(arr
            .iter()
            .map(|m| {
                let g = m.get("geometry").cloned().unwrap_or(Value::Null);
                MonitorInfo {
                    id: MonitorId {
                        native_id: m
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        de_type: DesktopEnvironment::KDE,
                    },
                    name: m
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    geometry: Rect {
                        x: g.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
                        y: g.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
                        width: g.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
                        height: g.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
                    },
                    physical_geometry: Rect::default(),
                    scale: m.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
                    is_primary: m.get("isPrimary").and_then(Value::as_bool).unwrap_or(false),
                    workspace_id: None,
                }
            })
            .collect())
    }
    /// 订阅事件流：确保长驻 event_monitor.js 在跑，返回其读取端。
    ///
    /// 返回的是**近似映射流**（`KWinEventStream`）：每条为 event_monitor.js
    /// 的 sendResult JSON（`{"event": "windowOpened", "id": ...}`）按最小集
    /// 近似映射为 core `DesktopEvent`。daemon 侧归一化管线走
    /// [`subscribe_raw`](Self::subscribe_raw) 取原始事件源；本方法保留给
    /// 直接消费近似流的调用方（如 DDE deepin-kwin 委托）。
    async fn subscribe(&self) -> agent_shell_core::error::Result<Box<dyn EventStream>> {
        // X11 会话走 EWMH 近似映射流（`EwmhEventStream`），不依赖 /Scripting；
        // Wayland 会话优先长驻事件脚本，/Scripting 未注册走原生协议事件。
        if let Some(x11) = self.x11.as_ref() {
            return self.subscribe_ewmh(x11).await;
        }
        if self.ensure_scripting_probe().await.is_err() {
            return self.subscribe_wayland_native().await;
        }
        // 与 `subscribe_raw` 同款顺序：先确保事件脚本在跑，成功后再取一次性
        // 接收端，避免脚本启动失败时接收端随栈销毁、事件队列永久丢失。
        self.ensure_event_monitor().await?;
        let stream = self.bridge.take_event_stream().await.ok_or_else(|| {
            AgentShellError::BackendUnavailable("kwin event stream already subscribed".to_string())
        })?;
        Ok(Box::new(stream))
    }
}

/// Scripting 窗口列表的原始 id 集合：非数组结果没有可用的权威枚举。
async fn scripting_window_presence(
    comp: &KWinCompositor,
    native_id: &str,
) -> agent_shell_core::error::Result<Option<bool>> {
    let v = comp.query(ScriptTemplate::ListWindows, &[]).await?;
    let Some(arr) = v.as_array() else {
        return Ok(None);
    };
    Ok(Some(arr.iter().any(|w| {
        w.get("id").and_then(Value::as_str) == Some(native_id)
    })))
}

/// 原生通道的原始 UUID stacking 列表（未绑定或缺少快照时无权威枚举）。
async fn native_window_presence(
    comp: &KWinCompositor,
    native_id: &str,
) -> agent_shell_core::error::Result<Option<bool>> {
    let protocols = comp.protocols.clone().ok_or_else(|| {
        AgentShellError::BackendUnavailable(
            "no wayland protocol channel (X11 session uses EWMH)".to_string(),
        )
    })?;
    let uuids = tokio::task::spawn_blocking(move || protocols.stacking_order_uuids())
        .await
        .map_err(|e| {
            AgentShellError::Other(format!("kwin stacking order blocking task join: {e}").into())
        })??;
    Ok(uuids.map(|uuids| uuids.iter().any(|uuid| uuid == native_id)))
}

/// 测试与诊断：通道组合摘要 + `/Scripting` 探测三态迁移。
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// 独立私有 session bus（避免 `Connection::session()` 环境变量在并行
    /// 测试间竞争）。daemon 与桥接/被测对象共享同一地址。
    struct TestBus {
        addr: String,
        _child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            crate::dbus_bridge::tests::ensure_writable_tmpdir();
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for kwin probe tests");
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

    /// 逐字节读地址行：`dbus-daemon --print-address=1` 恰好一行，
    /// 不依赖 `read_line` 缓冲是否越界吞掉后续（daemon 无后续输出）。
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
    /// 注册 org.kde.KWin 的 /Scripting 单例（仅声明接口，供 introspect 判定）。
    #[derive(Clone, Copy)]
    struct KWinScripting;

    #[zbus::interface(name = "org.kde.kwin.Scripting")]
    impl KWinScripting {
        fn load_script(&self, _file_path: String, _plugin_name: String) -> i32 {
            0
        }
    }

    impl KWinScripting {
        fn new() -> Self {
            Self
        }
    }

    async fn spawn_fake_kwin(bus: &TestBus) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at("/Scripting", KWinScripting::new())
            .await
            .expect("register /Scripting");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.kde.KWin".to_string()).expect("valid bus name");
        conn.request_name(name).await.expect("claim org.kde.KWin");
        conn
    }

    /// 注册 org.kde.KWin 服务但不注册 `/Scripting` 对象——introspect 返回
    /// UnknownObject，模拟 deepin-kwin 5.x 禁用 scripting 的「确证缺失」形态。
    async fn spawn_kwin_without_scripting(bus: &TestBus) -> zbus::Connection {
        let conn = bus.connect().await;
        // 强制创建 ObjectServer（空根节点）：zbus 惰性创建，不触发则未注册
        // 路径无分发任务，调用方 introspect 会永久挂起而非收到 UnknownObject。
        let _ = conn.object_server();
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from("org.kde.KWin".to_string()).expect("valid bus name");
        conn.request_name(name).await.expect("claim org.kde.KWin");
        conn
    }

    async fn bridge(bus: &TestBus) -> KWinBridge {
        let conn = bus.connect().await;
        KWinBridge::with_connection(conn)
            .await
            .expect("build KWinBridge on private bus")
    }

    fn has_ready_bridge(lines: &[String]) -> bool {
        lines.iter().any(|l| l.contains("✓ D-Bus 桥接"))
    }

    fn has_not_ready_bridge(lines: &[String]) -> bool {
        lines.iter().any(|l| l.contains("未就绪"))
    }

    #[test]
    fn session_kind_names() {
        // 纯枚举稳定性检查（构造函数需要真实显示服务器，见集成测试）。
        assert_ne!(
            format!("{:?}", SessionKind::Wayland),
            format!("{:?}", SessionKind::X11)
        );
    }

    /// 手工构造的 EWMH 原子集（固定值，供纯函数单测；`atom_manager!` 无 Default）。
    fn test_ewmh_atoms() -> EwmhAtoms {
        EwmhAtoms {
            _NET_CLIENT_LIST: 1,
            _NET_CLIENT_LIST_STACKING: 2,
            _NET_ACTIVE_WINDOW: 3,
            _NET_CURRENT_DESKTOP: 4,
            _NET_NUMBER_OF_DESKTOPS: 5,
            _NET_DESKTOP_NAMES: 6,
            _NET_DESKTOP_GEOMETRY: 7,
            _NET_DESKTOP_VIEWPORT: 8,
            _NET_WORKAREA: 9,
            _NET_SUPPORTED: 10,
            _NET_SUPPORTING_WM_CHECK: 11,
            _NET_CLOSE_WINDOW: 12,
            _NET_MOVERESIZE_WINDOW: 13,
            _NET_WM_NAME: 14,
            _NET_WM_STATE: 15,
            _NET_WM_STATE_MAXIMIZED_VERT: 16,
            _NET_WM_STATE_MAXIMIZED_HORZ: 17,
            _NET_WM_STATE_HIDDEN: 18,
            _NET_WM_STATE_FULLSCREEN: 19,
            _NET_WM_STATE_ABOVE: 20,
            _NET_WM_DESKTOP: 21,
            _NET_WM_WINDOW_TYPE: 22,
            _NET_WM_WINDOW_TYPE_NORMAL: 23,
            _NET_WM_WINDOW_TYPE_DIALOG: 24,
            _NET_WM_WINDOW_TYPE_DOCK: 25,
            _NET_WM_WINDOW_TYPE_DESKTOP: 26,
            _NET_WM_WINDOW_TYPE_MENU: 27,
            _NET_WM_WINDOW_TYPE_TOOLTIP: 28,
            _NET_WM_WINDOW_TYPE_SPLASH: 29,
            _NET_WM_WINDOW_TYPE_UTILITY: 30,
            _NET_WM_WINDOW_TYPE_NOTIFICATION: 31,
            _NET_WM_PID: 32,
            UTF8_STRING: 33,
            WM_CLASS: 100,
        }
    }

    #[test]
    fn x11_states_from_atoms_maps_ewmh_states() {
        let atoms = test_ewmh_atoms();
        assert_eq!(
            KWinCompositor::x11_states_from_atoms(&[18], &atoms),
            vec![WindowState::Minimized]
        );
        assert_eq!(
            KWinCompositor::x11_states_from_atoms(&[17], &atoms),
            vec![WindowState::Maximized]
        );
        assert_eq!(
            KWinCompositor::x11_states_from_atoms(&[19], &atoms),
            vec![WindowState::FullScreen]
        );
        // 空状态 → Normal（无 _NET_WM_STATE 的普通窗口）。
        assert_eq!(
            KWinCompositor::x11_states_from_atoms(&[], &atoms),
            vec![WindowState::Normal]
        );
        // 多状态共存：minimized + maximized 两个都保留。
        let multi = KWinCompositor::x11_states_from_atoms(&[18, 16], &atoms);
        assert!(multi.contains(&WindowState::Minimized));
        assert!(multi.contains(&WindowState::Maximized));
    }

    #[test]
    fn x11_window_type_from_atoms_maps_known_and_unknown() {
        use WindowType::*;
        let atoms = test_ewmh_atoms();
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[23], &atoms),
            Normal
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[24], &atoms),
            Dialog
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[25], &atoms),
            Dock
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[26], &atoms),
            Desktop
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[27], &atoms),
            DropdownMenu
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[28], &atoms),
            Tooltip
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[29], &atoms),
            Splash
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[30], &atoms),
            Utility
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[31], &atoms),
            Notification
        );
        // 属性缺失（空列表）→ Normal；属性存在但类型未识别 → Unknown。
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[], &atoms),
            Normal
        );
        assert_eq!(
            KWinCompositor::x11_window_type_from_atoms(&[999], &atoms),
            Unknown
        );
    }

    #[test]
    fn x11_window_id_parses_decimal_and_rejects_non_numeric() {
        let win = |native_id: &str| WindowId {
            native_id: native_id.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        // 十进制往返：EWMH 枚举输出十进制 id，focus/move 按十进制回读。
        assert_eq!(KWinCompositor::x11_window_id(&win("1234")).unwrap(), 1234);
        assert_eq!(KWinCompositor::x11_window_id(&win("0")).unwrap(), 0);
        // 非十进制（hex 前缀 / 空 / 负数）→ WindowNotFound。
        assert!(matches!(
            KWinCompositor::x11_window_id(&win("0x1a0")),
            Err(AgentShellError::WindowNotFound(_))
        ));
        assert!(matches!(
            KWinCompositor::x11_window_id(&win("")),
            Err(AgentShellError::WindowNotFound(_))
        ));
    }

    #[test]
    fn x11_workspace_id_parses_decimal_and_rejects_non_numeric() {
        let ws = |native_id: &str| WorkspaceId {
            native_id: native_id.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        // 十进制往返：workspaces switch 按 0 基桌面索引回读。
        assert_eq!(KWinCompositor::x11_workspace_id(&ws("2")).unwrap(), 2);
        assert_eq!(KWinCompositor::x11_workspace_id(&ws("0")).unwrap(), 0);
        // 非十进制（hex 前缀 / 空 / 负数）→ Other。
        assert!(matches!(
            KWinCompositor::x11_workspace_id(&ws("0x1a0")),
            Err(AgentShellError::Other(_))
        ));
        assert!(matches!(
            KWinCompositor::x11_workspace_id(&ws("")),
            Err(AgentShellError::Other(_))
        ));
    }

    #[test]
    fn x11_workspaces_builds_indexed_workspaces() {
        // _NET_DESKTOP_NAMES 仅提供 2 个名称，第 3 个工作区靠索引合成兜底名。
        let names = vec!["Web".to_string(), "Code".to_string()];
        let ws = KWinCompositor::x11_workspaces(3, 1, &names);
        assert_eq!(ws.len(), 3);
        // native_id 取 0 基索引（与 _NET_WM_DESKTOP/_NET_CURRENT_DESKTOP 同源）。
        assert_eq!(ws[0].id.native_id, "0");
        assert_eq!(ws[0].number, 1);
        assert_eq!(ws[0].name, "Web");
        assert!(!ws[0].is_active);
        assert_eq!(ws[1].id.native_id, "1");
        assert_eq!(ws[1].number, 2);
        assert_eq!(ws[1].name, "Code");
        assert!(ws[1].is_active);
        // 名称缺失（索引越界）→ 合成 "Desktop N" 兜底。
        assert_eq!(ws[2].id.native_id, "2");
        assert_eq!(ws[2].number, 3);
        assert_eq!(ws[2].name, "Desktop 3");
        assert!(!ws[2].is_active);
    }

    #[test]
    fn x11_workspaces_missing_names_fall_back_to_synthetic() {
        let ws = KWinCompositor::x11_workspaces(2, 0, &[]);
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0].name, "Desktop 1");
        assert_eq!(ws[1].name, "Desktop 2");
        assert!(ws[0].is_active);
    }

    /// 懒启动能力声明：事件脚本首次 `subscribe()` 才 load，`capabilities()`
    /// 的 `window_events`/`workspace_events` false 非永久不可用。
    #[tokio::test]
    async fn lazy_capabilities_lists_event_streams() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        assert_eq!(
            comp.lazy_capabilities(),
            &["window_events", "workspace_events"]
        );
    }

    /// 组件与桥接共享同一去重句柄：经 `KWinBridge::with_dedup` 注入句柄装配
    /// 后，`for_test` 经 `bridge.dedup()` 同步的组件字段与注入句柄 Arc 相同——
    /// 验证装配路径真正接线（而非仅手工构造两个 `ResponseService` 共享句柄）。
    #[tokio::test]
    async fn compositor_and_bridge_share_event_dedup_handle() {
        let bus = TestBus::start().await;
        let dedup = EventDeduper::new_shared();
        let conn = bus.connect().await;
        let bridge = KWinBridge::with_dedup(conn, Arc::clone(&dedup))
            .await
            .expect("build KWinBridge with shared dedup");
        let comp = KWinCompositor::for_test(bridge, None).await;
        assert!(
            Arc::ptr_eq(&comp.event_dedup, &dedup),
            "compositor must share the injected dedup handle"
        );
    }

    /// 探测状态迁移：`None`（PROBE_UNSET）触发探测 → 成功升级为 Ok。
    #[tokio::test]
    async fn unset_probe_triggers_probe_and_becomes_ok() {
        let bus = TestBus::start().await;
        let _kwin = spawn_fake_kwin(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::Unset);
        let lines = comp.doctor_lines_async().await;

        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::Ok);
        assert!(has_ready_bridge(&lines));
    }

    /// `Some(false)`（最近失败）必须重试，不能把一次性失败固化为
    /// 永不重试的假阴性。
    #[tokio::test]
    async fn failed_probe_is_retried_and_becomes_ok() {
        let bus = TestBus::start().await;
        // 先建桥（无 org.kde.KWin 服务），在桥接上探测一次失败。
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        let _ = comp.ensure_scripting_probe().await;
        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::FailTransient);

        // 服务事后可达——旧失败必须被重试，升级为确认态。
        let _kwin = spawn_fake_kwin(&bus).await;
        let lines = comp.doctor_lines_async().await;

        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::Ok);
        assert!(has_ready_bridge(&lines));
    }

    /// 探测状态迁移：`Some(true)`（PROBE_OK）短路，不再发探测。
    #[tokio::test]
    async fn ok_probe_short_circuits_without_probing() {
        let bus = TestBus::start().await;
        // 不注册 org.kde.KWin：若短路失败，doctor_lines_async 会重测并
        // 把 PROBE_OK 覆写为失败态。
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(true)).await;

        let lines = comp.doctor_lines_async().await;

        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::Ok);
        assert!(has_ready_bridge(&lines));
    }

    /// 探测状态迁移：`Some(false)` 服务仍不可达 → 保持瞬时失败态，桥接行
    /// 报「未就绪」而非「未探测」。
    #[tokio::test]
    async fn failed_probe_remains_failed_when_still_unreachable() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;

        let lines = comp.doctor_lines_async().await;

        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::FailTransient);
        assert!(has_not_ready_bridge(&lines));
        assert!(!has_ready_bridge(&lines));
    }

    /// `/Scripting` 确证缺失（服务在、对象未注册 → UnknownObject）后，同一
    /// 长驻实例期间 KWin 注册 `/Scripting`（重启/加载 scripting 模块），探测
    /// 必须重试自愈——不能把确证缺失缓存为永久死态。
    #[tokio::test]
    async fn permanent_probe_failure_self_heals_when_scripting_registers() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        let kwin = spawn_kwin_without_scripting(&bus).await;

        // 第一阶段：确证缺失（服务在、/Scripting 未注册）。
        let _ = comp.ensure_scripting_probe().await;
        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::FailPermanent);

        // KWin 随后注册 /Scripting（同一连接，模拟重启/加载 scripting 模块）。
        kwin.object_server()
            .at("/Scripting", KWinScripting::new())
            .await
            .expect("register /Scripting");

        // 旧「确证缺失」必须被重试，升级为确认态——长驻实例自愈。
        let _ = comp.ensure_scripting_probe().await;
        assert_eq!(comp.scripting_probe_state(), ScriptingProbe::Ok);
    }

    /// move_window 在 Wayland 且 `/Scripting` 确证缺失（服务可达、对象未注册）
    /// 时报 NotImplemented，消息含关键诊断；瞬时不可达则传播原始错误。
    #[tokio::test]
    async fn move_window_without_scripting_reports_not_implemented() {
        let bus = TestBus::start().await;
        // 服务在、/Scripting 不在 → introspect 返回 UnknownObject → 能力缺失。
        let _kwin = spawn_kwin_without_scripting(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;
        let id = WindowId {
            native_id: "some-uuid".to_string(),
            de_type: DesktopEnvironment::KDE,
        };

        let err = comp
            .move_window(&id, 100, 100)
            .await
            .expect_err("move without /Scripting must fail");

        assert!(
            matches!(err, AgentShellError::NotImplemented(_)),
            "expected NotImplemented, got {err:?}"
        );
        // 诊断价值全在消息：RPC 边界折叠为 1005 + message，钉住关键语义。
        let msg = err.to_string();
        assert!(
            msg.contains("Scripting"),
            "message must name Scripting: {msg}"
        );
        assert!(msg.contains("wayland"), "message must name wayland: {msg}");
    }

    /// move_window 在 probe 瞬时不可达（org.kde.KWin 未启动）时传播原始错误
    /// （含重试提示），不误报 NotImplemented 能力缺失——与 ensure_scripting_probe
    /// 的可自愈契约一致。
    #[tokio::test]
    async fn move_window_transient_probe_failure_propagates_retry_hint() {
        let bus = TestBus::start().await;
        // 不注册 org.kde.KWin → introspect 返回 ServiceUnknown → 瞬时不可达。
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;
        let id = WindowId {
            native_id: "some-uuid".to_string(),
            de_type: DesktopEnvironment::KDE,
        };

        let err = comp
            .move_window(&id, 100, 100)
            .await
            .expect_err("move with unreachable KWin must fail");

        assert!(
            !matches!(err, AgentShellError::NotImplemented(_)),
            "transient failure must not be NotImplemented, got {err:?}"
        );
        assert!(
            err.to_string().contains("retry"),
            "transient failure must preserve retry hint: {err}"
        );
    }

    /// resize_window 与 move_window 同属「协议无 set_geometry，始终 Scripting」：
    /// `/Scripting` 确证缺失时报 NotImplemented；瞬时不可达传播原始错误
    /// （含重试提示），不误报能力缺失。
    #[tokio::test]
    async fn resize_window_without_scripting_reports_not_implemented() {
        let bus = TestBus::start().await;
        let _kwin = spawn_kwin_without_scripting(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;
        let id = WindowId {
            native_id: "some-uuid".to_string(),
            de_type: DesktopEnvironment::KDE,
        };

        let err = comp
            .resize_window(&id, 200, 200)
            .await
            .expect_err("resize without /Scripting must fail");

        assert!(
            matches!(err, AgentShellError::NotImplemented(_)),
            "expected NotImplemented, got {err:?}"
        );
        assert!(
            err.to_string().contains("Scripting"),
            "message must name Scripting: {err}"
        );
    }

    #[tokio::test]
    async fn resize_window_transient_probe_failure_propagates_retry_hint() {
        let bus = TestBus::start().await;
        // 不注册 org.kde.KWin → introspect 返回 ServiceUnknown → 瞬时不可达。
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;
        let id = WindowId {
            native_id: "some-uuid".to_string(),
            de_type: DesktopEnvironment::KDE,
        };

        let err = comp
            .resize_window(&id, 200, 200)
            .await
            .expect_err("resize with unreachable KWin must fail");

        assert!(
            !matches!(err, AgentShellError::NotImplemented(_)),
            "transient failure must not be NotImplemented, got {err:?}"
        );
        assert!(
            err.to_string().contains("retry"),
            "transient failure must preserve retry hint: {err}"
        );
    }

    /// focus_window 在 window_mgmt 未短绑（for_test 无协议通道）且 /Scripting
    /// 确证缺失时无聚焦通道，报 NotImplemented。
    #[tokio::test]
    async fn focus_window_without_scripting_reports_not_implemented() {
        let bus = TestBus::start().await;
        let _kwin = spawn_kwin_without_scripting(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(false)).await;
        let id = WindowId {
            native_id: "some-uuid".to_string(),
            de_type: DesktopEnvironment::KDE,
        };

        let err = comp
            .focus_window(&id)
            .await
            .expect_err("focus without /Scripting and window_mgmt must fail");

        assert!(
            matches!(err, AgentShellError::NotImplemented(_)),
            "expected NotImplemented, got {err:?}"
        );
        assert!(
            err.to_string().contains("Scripting"),
            "message must name Scripting: {err}"
        );
    }

    /// list_windows 在 /Scripting 确证缺失时走「原生通道唯一路径」：不重试
    /// Scripting（错误来自原生通道的 protocol 缺失，而非 loadScript）。
    #[tokio::test]
    async fn list_windows_permanent_missing_uses_native_only() {
        let bus = TestBus::start().await;
        let _kwin = spawn_kwin_without_scripting(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        let err = comp
            .list_windows()
            .await
            .expect_err("native channel absent must fail");

        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "permanent missing must take native-only path, got {err:?}"
        );
        assert!(
            !err.to_string().contains("loadScript"),
            "permanent missing must not retry scripting: {err}"
        );
    }

    /// list_windows 在 probe 瞬时不可达时原生优先、失败回退 Scripting：
    /// 最终错误来自 Scripting（loadScript），而非原生通道短路。
    #[tokio::test]
    async fn list_windows_transient_unreachable_retries_scripting() {
        let bus = TestBus::start().await;
        // 不注册 org.kde.KWin → 瞬时不可达。
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        let err = comp
            .list_windows()
            .await
            .expect_err("unreachable KWin must fail");

        assert!(
            err.to_string().contains("loadScript"),
            "transient must retry scripting (loadScript): {err}"
        );
    }

    /// list_workspaces 在 /Scripting 确证缺失时走「VirtualDesktopManager 唯一
    /// 路径」：不重试 Scripting（错误来自原生 VirtualDesktopManager，而非
    /// loadScript）。
    #[tokio::test]
    async fn list_workspaces_permanent_missing_uses_native_only() {
        let bus = TestBus::start().await;
        let _kwin = spawn_kwin_without_scripting(&bus).await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        let err = comp
            .list_workspaces()
            .await
            .expect_err("native channel absent must fail");

        assert!(
            err.to_string().contains("VirtualDesktopManager"),
            "permanent missing must take native-only path, got {err}"
        );
        assert!(
            !err.to_string().contains("loadScript"),
            "permanent missing must not retry scripting: {err}"
        );
    }

    /// list_workspaces 在 probe 瞬时不可达时原生优先、失败回退 Scripting：
    /// 最终错误来自 Scripting（loadScript），而非原生通道短路。
    #[tokio::test]
    async fn list_workspaces_transient_unreachable_retries_scripting() {
        let bus = TestBus::start().await;
        // 不注册 org.kde.KWin → 瞬时不可达。
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        let err = comp
            .list_workspaces()
            .await
            .expect_err("unreachable KWin must fail");

        assert!(
            err.to_string().contains("loadScript"),
            "transient must retry scripting (loadScript): {err}"
        );
    }

    /// doctor 事件脚本行如实标注为「未加载（懒启动）」，不再以「T3b 待办」
    /// 呈现（T3b 归一化管线已装配）。
    #[tokio::test]
    async fn doctor_event_script_line_marks_unloaded() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        let lines = comp.doctor_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("⚠ 事件脚本") && l.contains("未加载")),
            "event script line must mark unloaded: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("T3b")),
            "event script line must not mention T3b: {lines:#?}"
        );
    }

    /// 无等待者记录的 `__ready__`（残留/外部实例）须让 doctor 区分
    /// 「加载后零注册」与「未加载」——本组件未加载但已检测到外部注册。
    #[tokio::test]
    async fn doctor_event_script_line_reports_external_instance() {
        let bus = TestBus::start().await;
        let b = bridge(&bus).await;
        b.record_late_registration(RegistrationOutcome::Ready);
        let comp = KWinCompositor::for_test(b, None).await;
        let lines = comp.doctor_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("⚠ 事件脚本") && l.contains("外部实例已注册")),
            "doctor must report external instance registration: {lines:#?}"
        );
    }

    /// 无等待者记录的 `__error__` 须在 doctor 呈现失败诊断，而非静默丢弃
    /// 后显示「未加载」。
    #[tokio::test]
    async fn doctor_event_script_line_reports_external_failure() {
        let bus = TestBus::start().await;
        let b = bridge(&bus).await;
        b.record_late_registration(RegistrationOutcome::Failed("boom".to_string()));
        let comp = KWinCompositor::for_test(b, None).await;
        let lines = comp.doctor_lines();
        assert!(
            lines.iter().any(|l| {
                l.contains("✗ 事件脚本") && l.contains("外部实例信号注册失败: boom")
            }),
            "doctor must report external instance failure: {lines:#?}"
        );
    }

    /// 新探测（prepare_registration）开始须清除滞留的「外部实例」标记，
    /// doctor 恢复到「未加载」——残留实例停止/新一轮注册后不再永久误报。
    #[tokio::test]
    async fn doctor_event_script_line_restores_unloaded_after_new_probe() {
        let bus = TestBus::start().await;
        let b = bridge(&bus).await;
        b.record_late_registration(RegistrationOutcome::Ready);
        let comp = KWinCompositor::for_test(b, None).await;
        assert!(
            comp.doctor_lines()
                .iter()
                .any(|l| l.contains("外部实例已注册")),
            "external instance must be reported before a new probe"
        );

        drop(comp.bridge.prepare_registration().await);
        let lines = comp.doctor_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("⚠ 事件脚本") && l.contains("未加载")),
            "doctor must restore unloaded after a new probe: {lines:#?}"
        );
    }

    /// AC-02 生成侧：五条子行的完整性、固定顺序与逐行就绪态/原因。
    ///
    /// 渲染器与探测解耦后，任何一行缺失、顺序变化或状态映射错误都会让本测试
    /// 失败；`for_test` 的假 KWin bus 无法合成 org_kde_* Wayland 全局，故以
    /// 纯渲染输入覆盖生成逻辑，探测真值由本文件其余 `for_test` 用例覆盖。
    #[test]
    fn doctor_lines_render_five_rows_in_fixed_order_with_readiness() {
        let inputs = |event: EventRow| DoctorInputs {
            protocol: Some(ProtocolRow {
                bound: 3,
                detail: "window_mgmt v2, fake_input v5+, vd_mgmt bound".into(),
            }),
            kwin_version: "6.11.2".into(),
            scripting: ScriptingProbe::Ok,
            input: InputRow::Missing {
                reasons: vec![
                    "无 fake_input（降级 libei/ydotool/uinput）".into(),
                    "org_kde_kwin_fake_input 未绑定".into(),
                ],
            },
            event,
        };

        let lines = render_doctor_lines(&inputs(EventRow::Loaded));
        assert_eq!(
            lines.len(),
            5,
            "five sub-rows must always be rendered: {lines:#?}"
        );
        let names = [
            "Wayland 协议",
            "KWin 服务",
            "D-Bus 桥接",
            "输入注入",
            "事件脚本",
        ];
        for (row, name) in lines.iter().zip(names) {
            assert!(row.contains(name), "row must name {name}: {row}");
            assert!(
                ["✓", "⚠", "✗"].iter().any(|p| row.starts_with(p)),
                "row must carry a readiness prefix: {row}"
            );
        }
        assert!(lines[0].starts_with("✓ Wayland 协议"));
        assert!(lines[1].starts_with("✓ KWin 服务"));
        assert!(lines[2].starts_with("✓ D-Bus 桥接"));
        assert!(lines[3].starts_with("⚠ 输入注入"));
        assert!(lines[4].starts_with("✓ 事件脚本"));

        // 未加载/失败只翻转事件脚本行，其余四行与顺序保持不变。
        let unloaded = render_doctor_lines(&inputs(EventRow::Unloaded));
        assert_eq!(unloaded[..4], lines[..4]);
        assert!(unloaded[4].starts_with("⚠ 事件脚本") && unloaded[4].contains("懒启动"));
        let failed = render_doctor_lines(&inputs(EventRow::Failed("boom".into())));
        assert_eq!(failed[..4], lines[..4]);
        assert!(failed[4].starts_with("✗ 事件脚本") && failed[4].contains("boom"));

        // 版本/桥接/注入就绪态错误必须反映到对应行（不是恒 ✓）。
        let degraded = render_doctor_lines(&DoctorInputs {
            kwin_version: "unknown".into(),
            scripting: ScriptingProbe::FailTransient,
            input: InputRow::Bound,
            ..inputs(EventRow::Loaded)
        });
        assert!(
            degraded[1].starts_with("⚠ KWin 服务") && degraded[1].contains("version probe failed")
        );
        assert!(degraded[2].starts_with("⚠ D-Bus 桥接") && degraded[2].contains("未就绪"));
        assert!(degraded[3].starts_with("✓ 输入注入") && degraded[3].contains("bound"));

        // 无协议通道：不渲染协议行与输入注入行，其余三行顺序不变。
        let no_protocol = render_doctor_lines(&DoctorInputs {
            protocol: None,
            ..inputs(EventRow::Loaded)
        });
        assert_eq!(no_protocol.len(), 3, "{no_protocol:#?}");
        assert!(no_protocol[0].contains("KWin 服务"));
        assert!(no_protocol[1].contains("D-Bus 桥接"));
        assert!(no_protocol[2].contains("事件脚本"));
    }

    /// 输入注入三态都必须说明降级去向：KDE Wayland 的候选顺序为原生注入、
    /// libei、ydotool、uinput，原生通道已就绪或仅绑定未认证时，后续去向仍是
    /// libei 起的通用链。
    #[test]
    fn doctor_input_rows_state_degradation_for_every_state() {
        let inputs = |input: InputRow| DoctorInputs {
            protocol: Some(ProtocolRow {
                bound: 3,
                detail: "window_mgmt v2, fake_input v5+, vd_mgmt bound".into(),
            }),
            kwin_version: "6.11.2".into(),
            scripting: ScriptingProbe::Ok,
            input,
            event: EventRow::Loaded,
        };

        let authenticated = render_doctor_lines(&inputs(InputRow::Authenticated));
        assert!(
            authenticated[3].starts_with("✓ 输入注入")
                && authenticated[3].contains("authenticated")
                && authenticated[3].contains("降级 libei/ydotool/uinput"),
            "authenticated native input must state its fallback chain: {}",
            authenticated[3]
        );

        let bound = render_doctor_lines(&inputs(InputRow::Bound));
        assert!(
            bound[3].starts_with("✓ 输入注入")
                && bound[3].contains("bound")
                && bound[3].contains("降级 libei/ydotool/uinput"),
            "bound-but-unauthenticated native input must state its fallback chain: {}",
            bound[3]
        );

        let missing = render_doctor_lines(&inputs(InputRow::Missing {
            reasons: vec!["无 fake_input（降级 libei/ydotool/uinput）".into()],
        }));
        assert!(
            missing[3].contains("无 fake_input")
                && missing[3].contains("降级 libei/ydotool/uinput"),
            "missing native input must state its fallback chain: {}",
            missing[3]
        );
    }

    /// `rect_matches`：命中维度精确匹配，`None` 维度跳过——回读校验的
    /// 纯比较逻辑（move 只校验 x/y、resize 只校验 w/h、set_geometry 全量）。
    #[test]
    fn rect_matches_checks_only_requested_dimensions() {
        let rect = Rect {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        // 全量匹配。
        assert!(rect_matches(
            rect,
            Some(100),
            Some(50),
            Some(800),
            Some(600)
        ));
        // move：只校验 x/y，w/h 维度 None 跳过。
        assert!(rect_matches(rect, Some(100), Some(50), None, None));
        // resize：只校验 w/h。
        assert!(rect_matches(rect, None, None, Some(800), Some(600)));
        // 任一命中维度不匹配即失败（静默 no-op 场景：请求后几何未变）。
        assert!(!rect_matches(rect, Some(584), Some(453), None, None));
        assert!(!rect_matches(rect, None, None, Some(992), Some(533)));
        assert!(!rect_matches(rect, Some(100), Some(50), Some(1), Some(1)));
    }

    /// 最小 `WindowInfo`：只填几何相关字段，供 [`window_rect`] 字段选择测试。
    fn win_info(frame: Rect, content: Rect) -> WindowInfo {
        WindowInfo {
            id: WindowId {
                native_id: "w".into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: String::new(),
            app_id: String::new(),
            pid: None,
            geometry: content,
            frame_geometry: frame,
            states: vec![WindowState::Normal],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }
    }

    /// `window_rect`：`frame_geometry` 优先，default（全零，未知）回退 `geometry`。
    #[test]
    fn window_rect_prefers_frame_geometry_over_content() {
        let frame = Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 600,
        };
        let content = Rect {
            x: 12,
            y: 34,
            width: 796,
            height: 588,
        };
        assert_eq!(window_rect(&win_info(frame, content)), frame);
        // frame 未知（default）→ 回退 content。
        assert_eq!(window_rect(&win_info(Rect::default(), content)), content);
    }

    /// `rect_changed`：只检测请求维度变化，`None` 维度不参与。
    #[test]
    fn rect_changed_detects_only_requested_dimensions() {
        let before = Rect {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        let moved = Rect {
            x: 200,
            y: 50,
            width: 800,
            height: 600,
        };
        let resized = Rect {
            x: 100,
            y: 50,
            width: 900,
            height: 600,
        };
        // move 只看 x/y：x 变了。
        assert!(rect_changed(before, moved, Some(200), Some(50), None, None));
        // move 只看 x/y：两者都没变。
        assert!(!rect_changed(
            before,
            before,
            Some(200),
            Some(50),
            None,
            None
        ));
        // resize 只看 w/h：w 变了。
        assert!(rect_changed(
            before,
            resized,
            None,
            None,
            Some(900),
            Some(600)
        ));
        // resize 只看 w/h：w/h 都没变。
        assert!(!rect_changed(
            before,
            before,
            None,
            None,
            Some(900),
            Some(600)
        ));
    }

    /// `readback_ok`：命中 → true；钳制（变了但未达目标）→ true；静默
    /// no-op（未变且未达目标）→ false；幂等（已在目标）→ true。
    #[test]
    fn readback_ok_detects_noop_not_clamping() {
        let before = Rect {
            x: 584,
            y: 453,
            width: 992,
            height: 533,
        };
        // 命中：回读等于目标。
        let hit = Rect {
            x: 100,
            y: 50,
            width: 992,
            height: 533,
        };
        assert!(readback_ok(before, hit, Some(100), Some(50), None, None));
        // 钳制：变了但未达目标（合法 min/max size 约束，非 no-op）。
        let clamped = Rect {
            x: 584,
            y: 453,
            width: 1000,
            height: 500,
        };
        assert!(
            readback_ok(before, clamped, None, None, Some(100), Some(50)),
            "clamping is a change, not a no-op"
        );
        // 静默 no-op：回读与基准一致且未达目标。
        assert!(
            !readback_ok(before, before, Some(100), Some(50), None, None),
            "unchanged geometry must be reported as no-op"
        );
        // 幂等：请求前已处目标（move 到当前位置），跳过变化检测。
        let at_target = Rect {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        assert!(readback_ok(
            at_target,
            at_target,
            Some(100),
            Some(50),
            None,
            None
        ));
    }

    /// `settle_readback`：陈旧读→重试→命中 → Ok；预算耗尽仍陈旧 → Err；
    /// 读错误计入预算（陈旧→错误→命中 → Ok；持续错误 → Err）。
    #[test]
    fn settle_readback_retries_stale_then_hit_and_absorbs_read_errors() {
        let before = Rect {
            x: 584,
            y: 453,
            width: 992,
            height: 533,
        };
        // width/height 异步落地：回读最终等于目标（1234×777）。
        let hit = Rect {
            x: 584,
            y: 453,
            width: 1234,
            height: 777,
        };
        let stale = before;
        // 首读陈旧、次读命中 → Ok（QA 失败的异步落地路径）。
        assert!(settle_readback(
            vec![Ok(stale), Ok(hit)],
            before,
            None,
            None,
            Some(1234),
            Some(777)
        )
        .is_ok());
        // 预算耗尽（0..=RETRIES 共 4 轮）仍陈旧 → Err(no-op)。
        let all_stale: Vec<Result<Rect>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Ok(stale))
            .collect();
        let err = settle_readback(all_stale, before, None, None, Some(1234), Some(777))
            .expect_err("exhausted budget with unchanged geometry must fail");
        assert!(
            matches!(err, KWinError::Scripting(_)),
            "expected no-op mismatch, got {err:?}"
        );
        // 读错误计入预算：陈旧→读错误→命中 → Ok（瞬态往返失败被吸收）。
        assert!(
            settle_readback(
                vec![
                    Ok(stale),
                    Err(KWinError::Scripting("transient".into())),
                    Ok(hit),
                ],
                before,
                None,
                None,
                Some(1234),
                Some(777)
            )
            .is_ok(),
            "transient read error must be absorbed by the retry budget"
        );
        // 持续读错误 → Err(最后读错误)。
        let all_err: Vec<Result<Rect>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Err(KWinError::Scripting("boom".into())))
            .collect();
        assert!(
            matches!(
                settle_readback(all_err, before, None, None, Some(1234), Some(777)),
                Err(KWinError::Scripting(_))
            ),
            "persistent read error must surface after budget exhausted"
        );
    }

    /// `settle_window_position`：move 落点要求 x/y 两个轴都命中——只落地一个轴
    /// 的中间几何不算落地，必须继续重试；预算耗尽报落点未达（带请求坐标）。
    #[test]
    fn settle_window_position_requires_both_axes() {
        let before = Rect {
            x: 300,
            y: 300,
            width: 800,
            height: 600,
        };
        // 中间几何：x 已落地、y 仍旧（部分落地）。
        let half_landed = Rect {
            x: 1700,
            y: 300,
            width: 800,
            height: 600,
        };
        let landed = Rect {
            x: 1700,
            y: 5000,
            width: 800,
            height: 600,
        };
        // 部分落地不得中断回读：等到两轴都到位才返回该几何。
        assert_eq!(
            settle_window_position(vec![Ok(half_landed), Ok(landed)], before, 1700, 5000)
                .expect("both axes landed after a half-landed read"),
            landed
        );
        // 幂等：请求前已在目标（单轴中间几何不成立，直接命中）。
        assert_eq!(
            settle_window_position(vec![Ok(before)], before, 300, 300).expect("idempotent move"),
            before
        );
        // 预算耗尽仍只落地一个轴 → Err，消息带请求坐标与末次几何。
        let all_half: Vec<Result<Rect>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Ok(half_landed))
            .collect();
        let err = settle_window_position(all_half, before, 1700, 5000)
            .expect_err("half-landed geometry must not pass");
        assert!(
            matches!(err, KWinError::Scripting(_)),
            "expected position mismatch, got {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("x=1700"), "must carry requested x: {msg}");
        assert!(msg.contains("y=5000"), "must carry requested y: {msg}");
        // 读错误计入预算：中间几何→读错误→命中 → Ok（瞬态失败被吸收）。
        assert_eq!(
            settle_window_position(
                vec![
                    Ok(half_landed),
                    Err(KWinError::Scripting("transient".into())),
                    Ok(landed),
                ],
                before,
                1700,
                5000
            )
            .expect("transient read error must be absorbed by the retry budget"),
            landed
        );
        // 持续读错误 → Err(最后读错误)，不误报落点未达。
        let all_err: Vec<Result<Rect>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Err(KWinError::Scripting("boom".into())))
            .collect();
        assert!(matches!(
            settle_window_position(all_err, before, 1700, 5000),
            Err(KWinError::Scripting(_))
        ));
    }

    /// 回归（竖排双屏假通过）：仅 x 落地的中间几何仍与上屏重叠，旧「任一维度
    /// 有变化即通过」判定会把它当落点放行，屏外落地被静默吞掉；严格判定等到
    /// 两轴都到位，落点确为屏外。
    #[test]
    fn move_landing_ignores_half_landed_geometry_on_stacked_monitors() {
        // 竖排双屏：上屏 y ∈ [-1080, 0)，下屏 y ∈ [0, 1080)。
        let monitors = vec![
            test_monitor(
                "DP-1",
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            test_monitor(
                "DP-2",
                Rect {
                    x: 0,
                    y: -1080,
                    width: 1920,
                    height: 1080,
                },
            ),
        ];
        let before = Rect {
            x: 300,
            y: 300,
            width: 800,
            height: 600,
        };
        let half_landed = Rect {
            x: 1700,
            y: 300,
            width: 800,
            height: 600,
        };
        let landed = Rect {
            x: 1700,
            y: 5000,
            width: 800,
            height: 600,
        };
        // 旧容差判定会在此放行中间几何（x 变了）——这正是被修掉的口径。
        assert!(
            readback_ok(before, half_landed, Some(1700), Some(5000), None, None),
            "tolerant predicate accepts the half-landed geometry; move must not use it"
        );
        assert!(
            is_rect_on_screen(half_landed, &monitors),
            "half-landed geometry overlaps the upper screen — the old path would read it as on-screen"
        );
        // 严格判定：中间几何不算落地，命中几何确为屏外。
        let settled = settle_window_position(vec![Ok(half_landed), Ok(landed)], before, 1700, 5000)
            .expect("both axes landed");
        assert_eq!(settled, landed);
        assert!(
            !is_rect_on_screen(settled, &monitors),
            "the true landing must be flagged off-screen"
        );
    }

    /// 回归（对角双屏假拒绝）：中间几何（y 已落地、x 仍旧）落在两屏之外，旧
    /// 判定会把合法的最终落点误判为屏外；严格判定等到两轴都到位再裁决。
    #[test]
    fn move_landing_accepts_diagonal_layout_final_position() {
        // 对角双屏：主屏 (0,0)，副屏在右下 (1920,1080)。
        let monitors = vec![
            test_monitor(
                "DP-1",
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            test_monitor(
                "DP-2",
                Rect {
                    x: 1920,
                    y: 1080,
                    width: 1920,
                    height: 1080,
                },
            ),
        ];
        let before = Rect {
            x: 300,
            y: 300,
            width: 800,
            height: 600,
        };
        // x 已落地、y 仍旧：落在两屏之间的空档（旧路径据此误报屏外）。
        let half_landed = Rect {
            x: 2300,
            y: 300,
            width: 800,
            height: 600,
        };
        let landed = Rect {
            x: 2300,
            y: 1500,
            width: 800,
            height: 600,
        };
        assert!(
            !is_rect_on_screen(half_landed, &monitors),
            "intermediate geometry sits outside both screens — the old path would reject it"
        );
        assert!(
            is_rect_on_screen(landed, &monitors),
            "the true landing is on the secondary screen"
        );
        let settled = settle_window_position(vec![Ok(half_landed), Ok(landed)], before, 2300, 1500)
            .expect("both axes landed");
        assert_eq!(settled, landed);
    }

    /// 单测用显示器信息：只填名称与几何，其余字段固定。
    fn test_monitor(name: &str, geometry: Rect) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId {
                native_id: name.to_string(),
                de_type: DesktopEnvironment::KDE,
            },
            name: name.to_string(),
            geometry,
            physical_geometry: geometry,
            scale: 1.0,
            is_primary: false,
            workspace_id: None,
        }
    }

    /// `is_rect_on_screen`：完全落在显示器之外的落点判屏外；部分越界
    /// （贴边只露一角、跨越缝隙边缘）仍算可见——否则合法边缘位置会被误报。
    #[test]
    fn is_rect_on_screen_flags_only_fully_offscreen() {
        let monitors = vec![
            test_monitor(
                "DP-1",
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            test_monitor(
                "HDMI-A-1",
                Rect {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
        ];
        // 屏内 / 贴边只露一角 / 左屏负坐标 → 可见。
        assert!(is_rect_on_screen(
            Rect {
                x: 100,
                y: 100,
                width: 800,
                height: 600
            },
            &monitors
        ));
        assert!(is_rect_on_screen(
            Rect {
                x: 1919,
                y: 300,
                width: 800,
                height: 600
            },
            &monitors
        ));
        assert!(is_rect_on_screen(
            Rect {
                x: -200,
                y: 300,
                width: 800,
                height: 600
            },
            &monitors
        ));
        // 屏外落点（KWin 不钳制时的实际落地：坐标原样落在所有显示器之外）。
        assert!(!is_rect_on_screen(
            Rect {
                x: 99999999,
                y: 99999999,
                width: 900,
                height: 600
            },
            &monitors
        ));
        // 两屏之间的缝隙：与任一屏都无正面积交集 → 屏外。
        assert!(!is_rect_on_screen(
            Rect {
                x: 1920,
                y: -600,
                width: 800,
                height: 600
            },
            &monitors
        ));
        // 退化矩形（零尺寸）不算可见。
        assert!(!is_rect_on_screen(
            Rect {
                x: 100,
                y: 100,
                width: 0,
                height: 0
            },
            &monitors
        ));
        // 无显示器信息 → 无从判定可见。
        assert!(!is_rect_on_screen(
            Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100
            },
            &[]
        ));
    }

    /// 极端坐标（CLI 的 i32 参数可到极值）不得溢出 panic：重叠比对走 i64。
    #[test]
    fn is_rect_on_screen_survives_extreme_coordinates() {
        let monitors = vec![test_monitor(
            "DP-1",
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )];
        assert!(!is_rect_on_screen(
            Rect {
                x: i32::MAX,
                y: i32::MAX,
                width: i32::MAX,
                height: i32::MAX,
            },
            &monitors
        ));
        assert!(!is_rect_on_screen(
            Rect {
                x: i32::MIN,
                y: i32::MIN,
                width: 100,
                height: 100,
            },
            &monitors
        ));
    }

    /// `format_rect`：X11 记法的符号必须前置——负坐标输出 `-1920` 而不是
    /// `+-1920`，否则诊断消息里的落点/显示器布局无法直接复用。
    #[test]
    fn format_rect_renders_x11_signs() {
        assert_eq!(
            format_rect(Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }),
            "1920x1080+0+0"
        );
        assert_eq!(
            format_rect(Rect {
                x: -1920,
                y: 40,
                width: 1920,
                height: 1080
            }),
            "1920x1080-1920+40"
        );
        assert_eq!(
            format_rect(Rect {
                x: 100,
                y: -120,
                width: 800,
                height: 600
            }),
            "800x600+100-120"
        );
        // i32::MIN 取绝对值不得 panic。
        assert_eq!(
            format_rect(Rect {
                x: i32::MIN,
                y: i32::MIN,
                width: 10,
                height: 10
            }),
            "10x10-2147483648-2147483648"
        );
    }

    /// 屏外报错消息是调用方唯一可见的诊断：必须点名 off-screen 并带上实际
    /// 落点与显示器布局（RPC 边界只保留 message，折叠为后端错误码）；负坐标
    /// 显示器/落点按 X11 记法带符号。
    #[test]
    fn off_screen_move_error_names_landed_rect_and_monitor_layout() {
        let monitors = vec![
            test_monitor(
                "DP-1",
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            test_monitor(
                "HDMI-A-1",
                Rect {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
        ];
        let msg = off_screen_move_error(
            Rect {
                x: 99999999,
                y: 99999999,
                width: 900,
                height: 600,
            },
            &monitors,
        )
        .to_string();

        assert!(msg.contains("off-screen"), "must name off-screen: {msg}");
        assert!(
            msg.contains("900x600+99999999+99999999"),
            "must carry landed rect: {msg}"
        );
        assert!(
            msg.contains("DP-1 1920x1080+0+0"),
            "must carry monitor layout: {msg}"
        );
        assert!(
            msg.contains("HDMI-A-1 1920x1080-1920+0"),
            "negative monitor origin must use an X11 sign prefix: {msg}"
        );
    }

    /// `state_matches`：方向敏感——最小化要求 `Minimized` 在集合内，还原要求
    /// 不在；方向写反会让回读校验恒真（静默 no-op 又被放过）。
    #[test]
    fn state_matches_pins_both_directions() {
        let minimized = vec![WindowState::Normal, WindowState::Minimized];
        let restored = vec![WindowState::Normal];
        assert!(state_matches(&minimized, true));
        assert!(!state_matches(&minimized, false));
        assert!(state_matches(&restored, false));
        assert!(!state_matches(&restored, true));
        // 多状态共存：Minimized 与 Maximized 同时在场仍算已最小化。
        assert!(state_matches(
            &[WindowState::Minimized, WindowState::Maximized],
            true
        ));
    }

    /// `settle_state_readback`：陈旧读→重试→命中 → Ok；预算耗尽仍还原 →
    /// Err；读错误计入预算（陈旧→错误→命中 → Ok；持续错误 → Err）。
    #[test]
    fn settle_state_readback_retries_stale_then_hit_and_absorbs_read_errors() {
        let restored = vec![WindowState::Normal];
        let minimized = vec![WindowState::Normal, WindowState::Minimized];
        // 最小化异步生效：首读仍还原、次读命中 → Ok。
        assert!(
            settle_state_readback(vec![Ok(restored.clone()), Ok(minimized.clone())], true).is_ok()
        );
        // 幂等：请求前已处目标态（已最小化再 minimize）直接通过。
        assert!(settle_state_readback(vec![Ok(minimized.clone())], true).is_ok());
        // 预算耗尽（0..=RETRIES 共 4 轮）仍还原 → Err(no-op)。
        let all_stale: Vec<Result<Vec<WindowState>>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Ok(restored.clone()))
            .collect();
        let err = settle_state_readback(all_stale, true)
            .expect_err("exhausted budget with unchanged state must fail");
        assert!(
            matches!(err, KWinError::Scripting(_)),
            "expected no-op mismatch, got {err:?}"
        );
        // 还原方向：状态一直是最小化 → Err（未达目标态）。
        assert!(
            settle_state_readback(vec![Ok(minimized.clone())], false).is_err(),
            "unminimize must not pass while Minimized is still present"
        );
        // 读错误计入预算：陈旧→读错误→命中 → Ok（瞬态往返失败被吸收）。
        assert!(settle_state_readback(
            vec![
                Ok(restored),
                Err(KWinError::Scripting("transient".into())),
                Ok(minimized),
            ],
            true
        )
        .is_ok());
        // 持续读错误 → Err(最后读错误)，而非误报 no-op。
        let all_err: Vec<Result<Vec<WindowState>>> = (0..=KWinCompositor::READBACK_RETRIES)
            .map(|_| Err(KWinError::Scripting("boom".into())))
            .collect();
        assert!(
            settle_state_readback(all_err, true).is_err(),
            "persistent read error must surface after budget exhausted"
        );
    }

    // ─────────── 假 Scripting 服务驱动的组件路径 ───────────

    use crate::dbus_bridge::tests::{spawn_fake_scripting, FakeScripting};

    async fn scripting_comp(bus: &TestBus) -> (FakeScripting, KWinCompositor) {
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let comp = KWinCompositor::for_test(bridge(bus).await, Some(true)).await;
        (fake, comp)
    }

    fn win_id(native_id: &str) -> WindowId {
        WindowId {
            native_id: native_id.to_string(),
            de_type: DesktopEnvironment::KDE,
        }
    }

    fn window_json(id: &str, x: i32, y: i32, width: i32, height: i32) -> Value {
        json!({
            "id": id,
            "title": "Terminal",
            "appId": "konsole",
            "pid": 42,
            "geometry": { "x": x, "y": y, "width": width, "height": height },
            "frameGeometry": { "x": x, "y": y, "width": width, "height": height },
            "minimized": false,
            "maximized": false,
            "fullscreen": false,
            "keepAbove": false,
            "desktop": 1,
            "stackingOrder": 0,
            "windowType": "normal",
            "desktopFile": "org.kde.konsole.desktop"
        })
    }

    fn monitors_json(name: &str, width: i32, height: i32) -> Value {
        json!([{
            "id": name,
            "name": name,
            "geometry": { "x": 0, "y": 0, "width": width, "height": height },
            "scale": 1.0,
            "isPrimary": true
        }])
    }

    /// Scripting list_windows.js 的 JSON → core `WindowInfo` 全字段映射。
    #[test]
    fn parse_window_maps_scripting_json_fields() {
        let v = json!({
            "id": "w-1",
            "title": "Editor",
            "appId": "code",
            "pid": 4242,
            "geometry": { "x": 10, "y": 20, "width": 800, "height": 600 },
            "frameGeometry": { "x": 8, "y": 18, "width": 804, "height": 604 },
            "minimized": true,
            "maximized": true,
            "fullscreen": true,
            "keepAbove": true,
            "desktop": 2,
            "windowType": "dialog",
            "desktopFile": "code.desktop"
        });
        let w = KWinCompositor::parse_window(&v, 5).expect("window must parse");
        assert_eq!(w.id, win_id("w-1"));
        assert_eq!(w.title, "Editor");
        assert_eq!(w.app_id, "code");
        assert_eq!(w.pid, Some(4242));
        assert_eq!(
            w.geometry,
            Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600
            }
        );
        assert_eq!(
            w.frame_geometry,
            Rect {
                x: 8,
                y: 18,
                width: 804,
                height: 604
            }
        );
        assert!(w.states.contains(&WindowState::Minimized));
        assert!(w.states.contains(&WindowState::Maximized));
        assert!(w.states.contains(&WindowState::FullScreen));
        assert!(w.keep_above);
        assert_eq!(w.stacking_order, 5);
        assert_eq!(
            w.workspace_id.as_ref().map(|w| w.native_id.as_str()),
            Some("2")
        );
        assert_eq!(w.desktop_file.as_deref(), Some("code.desktop"));
        assert_eq!(w.window_type, WindowType::Dialog);
    }

    /// 缺 id 的条目不可渲染（竞态窗口），必须跳过；desktop 负数/缺失归 None。
    #[test]
    fn parse_window_rejects_missing_id_and_negative_desktop() {
        assert!(KWinCompositor::parse_window(&json!({ "title": "orphan" }), 0).is_none());
        let w = KWinCompositor::parse_window(
            &json!({ "id": "w", "desktop": -1, "desktopFile": "" }),
            0,
        )
        .expect("minimal window");
        assert_eq!(w.workspace_id, None);
        assert_eq!(w.desktop_file, None);
        assert_eq!(w.states, vec![WindowState::Normal]);
        assert_eq!(w.window_type, WindowType::Unknown);
    }

    #[test]
    fn parse_window_type_maps_known_strings_and_unknown() {
        use WindowType::*;
        let cases = [
            ("normal", Normal),
            ("dialog", Dialog),
            ("dock", Dock),
            ("desktop", Desktop),
            ("dropdown_menu", DropdownMenu),
            ("menu", DropdownMenu),
            ("tooltip", Tooltip),
            ("notification", Notification),
            ("splash", Splash),
            ("utility", Utility),
            ("bogus", Unknown),
        ];
        for (raw, want) in cases {
            assert_eq!(
                parse_window_type(Some(&json!(raw))),
                want,
                "windowType {raw}"
            );
        }
        assert_eq!(parse_window_type(None), Unknown);
        assert_eq!(parse_window_type(Some(&json!(7))), Unknown);
    }

    /// 操作结果校验：缺 success 与显式 false 都报错，error 文本透传。
    #[test]
    fn check_op_requires_success_true_and_surfaces_error() {
        assert!(KWinCompositor::check_op(&json!({ "success": true })).is_ok());
        let err =
            KWinCompositor::check_op(&json!({ "success": false, "error": "Window not found" }))
                .expect_err("false must fail");
        assert!(err.to_string().contains("Window not found"), "got: {err}");
        let err = KWinCompositor::check_op(&json!({})).expect_err("missing success must fail");
        assert!(err.to_string().contains("unknown"), "got: {err}");
    }

    /// doctor 事件脚本行按注册结果/外部实例证据逐态呈现。
    #[tokio::test]
    async fn doctor_event_row_reflects_registration_evidence() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, None).await;

        *comp.event_registration.lock().unwrap() = Some(Ok(()));
        let loaded = comp.doctor_lines();
        assert!(
            loaded
                .iter()
                .any(|l| l.starts_with("✓ 事件脚本") && l.contains("已装配")),
            "{loaded:#?}"
        );

        *comp.event_registration.lock().unwrap() = Some(Err("boom".into()));
        let failed = comp.doctor_lines();
        assert!(
            failed
                .iter()
                .any(|l| l.starts_with("✗ 事件脚本") && l.contains("boom")),
            "{failed:#?}"
        );

        *comp.event_registration.lock().unwrap() = None;
        comp.bridge
            .record_late_registration(RegistrationOutcome::Failed("late".into()));
        let external_failed = comp.doctor_lines();
        assert!(
            external_failed
                .iter()
                .any(|l| l.starts_with("✗ 事件脚本") && l.contains("外部实例信号注册失败: late")),
            "{external_failed:#?}"
        );

        comp.bridge
            .record_late_registration(RegistrationOutcome::Ready);
        let external_ready = comp.doctor_lines();
        assert!(
            external_ready
                .iter()
                .any(|l| l.starts_with("⚠ 事件脚本") && l.contains("外部实例已注册")),
            "{external_ready:#?}"
        );

        // 新一轮探测清除外部证据；KWin 侧仍在跑 → 「已装配（KWin 侧）」。
        let _rx = comp.bridge.prepare_registration().await;
        let in_kwin = comp.doctor_lines_with(true, None);
        assert!(
            in_kwin
                .iter()
                .any(|l| l.starts_with("✓ 事件脚本") && l.contains("KWin 侧")),
            "{in_kwin:#?}"
        );
    }

    /// X11 形态（无协议通道）：三行 doctor、降级 health、无原生注入能力。
    #[tokio::test]
    async fn x11_shaped_instance_reports_degraded_and_three_rows() {
        let bus = TestBus::start().await;
        let comp = KWinCompositor::for_test(bridge(&bus).await, Some(true)).await;
        assert_eq!(comp.session_kind(), SessionKind::X11);
        assert_eq!(comp.kwin_version().full, "6.1.4");
        assert_eq!(comp.name(), "kwin-compositor");
        assert_eq!(comp.component_type(), ComponentType::Compositor);
        assert!(comp.is_available());
        assert_eq!(
            comp.health().await,
            ComponentHealth::Degraded("X11 session; EWMH/ICCCM + scripting".into())
        );
        let caps = comp.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(!caps.native_input);
        assert!(!caps.window_events);
        let lines = comp.doctor_lines();
        assert_eq!(lines.len(), 3, "{lines:#?}");
        assert!(lines[0].starts_with("✓ KWin 服务"));
        assert!(lines[1].starts_with("✓ D-Bus 桥接"));
        assert!(lines[2].contains("事件脚本"));
    }

    /// list_windows.js 结果 → core 列表：缺 id 条目跳过，几何/类型逐字段归一。
    #[tokio::test]
    async fn list_windows_scripting_maps_result_and_skips_orphans() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_result(json!([
            window_json("w-1", 10, 20, 800, 600),
            { "title": "orphan" }
        ]));

        let windows = comp.list_windows().await.expect("scripting list");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, win_id("w-1"));
        assert_eq!(windows[0].title, "Terminal");
        assert_eq!(windows[0].app_id, "konsole");
        assert_eq!(windows[0].pid, Some(42));
        assert_eq!(
            windows[0].frame_geometry,
            Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600
            }
        );
        assert_eq!(windows[0].window_type, WindowType::Normal);
    }

    #[tokio::test]
    async fn list_workspaces_scripting_maps_result_fields() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_result(json!([
            { "id": "0", "name": "Web", "number": 1, "isActive": true },
            { "id": "1" }
        ]));

        let ws = comp.list_workspaces().await.expect("scripting workspaces");
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0].id.native_id, "0");
        assert_eq!(ws[0].name, "Web");
        assert_eq!(ws[0].number, 1);
        assert!(ws[0].is_active);
        assert_eq!(ws[1].id.native_id, "1");
        assert_eq!(ws[1].name, "");
        assert_eq!(ws[1].number, 0);
        assert!(!ws[1].is_active);
    }

    #[tokio::test]
    async fn list_monitors_scripting_maps_geometry_and_defaults() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_result(json!([
            {
                "id": "DP-1",
                "name": "DP-1",
                "geometry": { "x": 0, "y": 0, "width": 1920, "height": 1080 },
                "scale": 1.5,
                "isPrimary": true
            },
            { "name": "fallback" }
        ]));

        let monitors = comp.list_monitors().await.expect("scripting monitors");
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].id.native_id, "DP-1");
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(
            monitors[0].geometry,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(monitors[0].scale, 1.5);
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[1].id.native_id, "");
        assert_eq!(monitors[1].geometry, Rect::default());
        assert_eq!(monitors[1].scale, 1.0);
        assert!(!monitors[1].is_primary);
    }

    #[tokio::test]
    async fn get_active_window_maps_null_to_none_and_object_to_info() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;

        fake.push_result(Value::Null);
        assert!(comp.get_active_window().await.expect("null ok").is_none());

        fake.push_result(window_json("active-1", 1, 2, 3, 4));
        let w = comp
            .get_active_window()
            .await
            .expect("object ok")
            .expect("active window present");
        assert_eq!(w.id, win_id("active-1"));
    }

    /// 一次性操作的成功/失败映射：`{success:false,error}` 必须成为带原因的
    /// Scripting 错误，而不是被吞成 Ok。
    #[tokio::test]
    async fn operation_scripts_surface_failure_reasons() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        let ws = WorkspaceId {
            native_id: "1".into(),
            de_type: DesktopEnvironment::KDE,
        };

        fake.push_result(json!({ "success": false, "error": "Window not found" }));
        let err = comp.focus_window(&id).await.expect_err("focus must fail");
        assert!(err.to_string().contains("Window not found"), "got: {err}");

        fake.push_result(json!({ "success": false, "error": "Window not found" }));
        let err = comp
            .maximize_window(&id)
            .await
            .expect_err("maximize must fail");
        assert!(err.to_string().contains("Window not found"), "got: {err}");

        fake.push_result(json!({ "success": false, "error": "Window not found" }));
        let err = comp.close_window(&id).await.expect_err("close must fail");
        assert!(err.to_string().contains("Window not found"), "got: {err}");

        fake.push_result(json!({ "success": false, "error": "Window or workspace not found" }));
        let err = comp
            .move_window_to_workspace(&id, &ws)
            .await
            .expect_err("move to workspace must fail");
        assert!(
            err.to_string().contains("Window or workspace not found"),
            "got: {err}"
        );

        fake.push_result(json!({ "success": false, "error": "Workspace not found" }));
        let err = comp
            .activate_workspace(&ws)
            .await
            .expect_err("activate workspace must fail");
        assert!(
            err.to_string().contains("Workspace not found"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn operation_scripts_return_ok_on_success() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        let ws = WorkspaceId {
            native_id: "1".into(),
            de_type: DesktopEnvironment::KDE,
        };
        for _ in 0..4 {
            fake.push_result(json!({ "success": true }));
        }
        comp.focus_window(&id).await.expect("focus");
        comp.maximize_window(&id).await.expect("maximize");
        comp.close_window(&id).await.expect("close");
        comp.move_window_to_workspace(&id, &ws)
            .await
            .expect("move to workspace");
    }

    /// 最小化：脚本成功且回读出现 Minimized 才通过。
    #[tokio::test]
    async fn minimize_scripting_verifies_state_readback() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([{ "id": "w-1", "minimized": true }]));

        comp.minimize_window(&id).await.expect("minimize confirmed");
    }

    /// 最小化回读始终未达目标态 → 报 no-op 错误（不静默成功）。
    #[tokio::test]
    async fn minimize_scripting_reports_unconfirmed_state() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!({ "success": true }));
        for _ in 0..=KWinCompositor::READBACK_RETRIES {
            fake.push_result(json!([{ "id": "w-1", "minimized": false }]));
        }

        let err = comp
            .minimize_window(&id)
            .await
            .expect_err("unconfirmed minimize must fail");
        assert!(
            err.to_string().contains("expected Minimized present"),
            "got: {err}"
        );
    }

    /// 移动：x/y 精确落地 + 落点仍在屏上才通过。
    #[tokio::test]
    async fn move_scripting_verifies_position_and_screen() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 100, 50, 800, 600)]));
        fake.push_result(monitors_json("DP-1", 1920, 1080));

        comp.move_window(&id, 100, 50)
            .await
            .expect("move confirmed");
    }

    /// 越界落点（KWin 不钳制）必须报 off-screen，消息带落点与布局。
    #[tokio::test]
    async fn move_scripting_reports_off_screen_landing() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 99999999, 99999999, 800, 600)]));
        fake.push_result(monitors_json("DP-1", 1920, 1080));

        let err = comp
            .move_window(&id, 99999999, 99999999)
            .await
            .expect_err("off-screen landing must fail");
        let msg = err.to_string();
        assert!(msg.contains("off-screen"), "got: {msg}");
        assert!(msg.contains("99999999"), "got: {msg}");
    }

    /// 静默 no-op（几何未变）必须报错，不能当成功。
    #[tokio::test]
    async fn move_scripting_reports_unconfirmed_position() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        for _ in 0..=KWinCompositor::READBACK_RETRIES {
            fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        }

        let err = comp
            .move_window(&id, 100, 50)
            .await
            .expect_err("unchanged geometry must fail");
        assert!(
            err.to_string().contains("move readback mismatch"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn resize_scripting_verifies_dimensions() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 0, 0, 1000, 700)]));

        comp.resize_window(&id, 1000, 700)
            .await
            .expect("resize confirmed");
    }

    #[tokio::test]
    async fn set_geometry_scripting_verifies_all_dimensions() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 30, 40, 1024, 768)]));

        comp.set_window_geometry(
            &id,
            Rect {
                x: 30,
                y: 40,
                width: 1024,
                height: 768,
            },
        )
        .await
        .expect("geometry confirmed");
    }

    /// 原始事件流：事件脚本装配成功后取走一次性接收端；再次订阅报已订阅。
    #[tokio::test]
    async fn subscribe_raw_assembles_event_script_then_is_one_shot() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_payload(r#"{"event":"__ready__"}"#);
        fake.push_payload(r#"{"event":"windowClosed","id":"w-1"}"#);

        let source = comp.subscribe_raw().await.expect("raw subscription");
        let err = comp
            .subscribe_raw()
            .await
            .err()
            .expect("second subscription must fail");
        assert!(err.to_string().contains("already subscribed"), "got: {err}");
        drop(source);
    }

    #[tokio::test]
    async fn subscribe_returns_stream_and_rejects_second_subscription() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_payload(r#"{"event":"__ready__"}"#);

        let stream = comp.subscribe().await.expect("event stream");
        let err = comp
            .subscribe()
            .await
            .err()
            .expect("second subscription must fail");
        assert!(err.to_string().contains("already subscribed"), "got: {err}");
        drop(stream);
    }

    /// 显示器布局为空时跳过屏外校验（附加保障不得把可用移动变成失败）。
    #[tokio::test]
    async fn move_with_empty_monitor_layout_skips_screen_check() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 99999999, 99999999, 800, 600)]));
        fake.push_result(json!([]));

        comp.move_window(&id, 99999999, 99999999)
            .await
            .expect("empty monitor layout must skip off-screen validation");
    }

    /// 显示器查询失败时同样跳过屏外校验（留痕告警，不阻断移动）。
    #[tokio::test]
    async fn move_with_monitor_probe_failure_skips_screen_check() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([window_json("w-1", 99999999, 99999999, 800, 600)]));
        fake.set(|s| s.raw_reply = Some("not-json".to_string()));

        comp.move_window(&id, 99999999, 99999999)
            .await
            .expect("monitor probe failure must not fail the move");
    }

    /// 缩放回读始终陈旧 → 报几何未变（不静默成功）。
    #[tokio::test]
    async fn resize_scripting_reports_unconfirmed_dimensions() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        fake.push_result(json!({ "success": true }));
        for _ in 0..=KWinCompositor::READBACK_RETRIES {
            fake.push_result(json!([window_json("w-1", 0, 0, 800, 600)]));
        }

        let err = comp
            .resize_window(&id, 1000, 700)
            .await
            .expect_err("unchanged dimensions must fail");
        assert!(
            err.to_string().contains("geometry readback mismatch"),
            "got: {err}"
        );
    }

    /// 还原：回读中 Minimized 消失才通过；持续存在 → 报目标态未达。
    #[tokio::test]
    async fn unminimize_scripting_requires_minimized_absent() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        let id = win_id("w-1");
        fake.push_result(json!({ "success": true }));
        fake.push_result(json!([{ "id": "w-1", "minimized": false }]));
        comp.unminimize_window(&id)
            .await
            .expect("unminimize confirmed");

        fake.push_result(json!({ "success": true }));
        for _ in 0..=KWinCompositor::READBACK_RETRIES {
            fake.push_result(json!([{ "id": "w-1", "minimized": true }]));
        }
        let err = comp
            .unminimize_window(&id)
            .await
            .expect_err("still-minimized window must fail");
        assert!(
            err.to_string().contains("expected Minimized absent"),
            "got: {err}"
        );
    }

    /// 单窗查询找不到 id → WindowNotFound（不返回空信息）。
    #[tokio::test]
    async fn get_window_info_reports_missing_window() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        // 列表投影为空，原始枚举也明确为空：才是权威缺席。
        fake.push_result(json!([]));
        fake.push_result(json!([]));
        let err = comp
            .get_window_info(&win_id("absent"))
            .await
            .expect_err("missing window must fail");
        assert!(
            matches!(err, AgentShellError::WindowNotFound(_)),
            "got: {err:?}"
        );
    }

    /// Wayland 原始枚举区分缺席与详情漏项：列表里的孤儿项不进投影，
    /// 真实窗口 id 仍在原始数组中算存在；非数组结果不构成权威结论。
    #[tokio::test]
    async fn window_presence_uses_raw_scripting_enumeration() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.push_result(json!([
            window_json("w-1", 10, 20, 800, 600),
            { "title": "orphan" }
        ]));
        assert_eq!(
            comp.window_presence(&win_id("w-1"))
                .await
                .expect("presence"),
            Some(true)
        );
        fake.push_result(json!([window_json("w-2", 0, 0, 100, 100)]));
        assert_eq!(
            comp.window_presence(&win_id("w-1"))
                .await
                .expect("presence"),
            Some(false)
        );
        fake.push_result(json!({ "unexpected": true }));
        assert_eq!(
            comp.window_presence(&win_id("w-1"))
                .await
                .expect("presence"),
            None
        );
    }

    /// 脚本返回非数组时各列表归一为空（不 panic、不把对象当列表）。
    #[tokio::test]
    async fn non_array_script_results_normalize_to_empty_lists() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        for _ in 0..3 {
            fake.push_result(json!({ "unexpected": true }));
        }
        assert!(comp.list_windows().await.expect("windows").is_empty());
        assert!(comp.list_workspaces().await.expect("workspaces").is_empty());
        assert!(comp.list_monitors().await.expect("monitors").is_empty());
    }

    /// doctor(async) 必须向 KWin 查询事件脚本是否在跑，而不是只看本进程句柄：
    /// 同一句柄在 KWin 侧已装配时如实报「已装配（KWin 侧）」。
    #[tokio::test]
    async fn doctor_async_reflects_kwin_side_event_script_state() {
        let bus = TestBus::start().await;
        let (fake, comp) = scripting_comp(&bus).await;
        fake.set(|s| s.loaded = true);
        let lines = comp.doctor_lines_async().await;
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("✓ 事件脚本") && l.contains("KWin 侧")),
            "{lines:#?}"
        );

        fake.set(|s| s.loaded = false);
        let lines = comp.doctor_lines_async().await;
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("⚠ 事件脚本") && l.contains("未加载")),
            "{lines:#?}"
        );
    }

    /// X11/EWMH 投影：在私有 Xvfb 上创建窗口并设置 EWMH 属性，覆盖
    /// `x11_stacking_list` / `x11_list_windows` / `x11_build_window_info` /
    /// `x11_desktop_names` / `x11_list_workspaces` 的真实读取路径（含
    /// `_NET_CLIENT_LIST` 回退）。用例只连自己拉起的显示，不读宿主 `DISPLAY`。
    #[tokio::test]
    async fn x11_ewmh_projection_reads_window_and_workspace_lists() {
        let Some(fixture) = agent_shell_displayserver_x11::test_fixture::PrivateDisplay::start()
        else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let x11 = fixture.connect();
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;
        let conn = x11.connection();
        let win = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            x11.root_window(),
            0,
            0,
            100,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .expect("create window");
        let atoms = x11.atoms();
        conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            b"term",
        )
        .expect("_NET_WM_NAME");
        conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms.WM_CLASS,
            AtomEnum::STRING,
            b"foot\0Foot\0",
        )
        .expect("WM_CLASS");
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[4242],
        )
        .expect("_NET_WM_PID");
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL,
            &[1],
        )
        .expect("_NET_WM_DESKTOP");
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            &[
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                atoms._NET_WM_STATE_ABOVE,
            ],
        )
        .expect("_NET_WM_STATE");
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[atoms._NET_WM_WINDOW_TYPE_DIALOG],
        )
        .expect("_NET_WM_WINDOW_TYPE");
        let root = x11.root_window();
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("stacking list");
        conn.delete_property(root, atoms._NET_CLIENT_LIST)
            .expect("delete client list");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_NUMBER_OF_DESKTOPS,
            AtomEnum::CARDINAL,
            &[2],
        )
        .expect("desktop count");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL,
            &[1],
        )
        .expect("current desktop");
        conn.change_property8(
            PropMode::REPLACE,
            root,
            atoms._NET_DESKTOP_NAMES,
            atoms.UTF8_STRING,
            b"Web\0Code\0",
        )
        .expect("desktop names");
        conn.flush().expect("flush");
        x11.sync().expect("sync");

        let windows = KWinCompositor::x11_list_windows(&x11).expect("stacking windows");
        assert_eq!(windows.len(), 1, "one managed window");
        let w = &windows[0];
        assert_eq!(w.id.native_id, win.to_string());
        assert_eq!(w.title, "term");
        assert_eq!(w.app_id, "foot");
        assert_eq!(w.pid, Some(4242));
        assert_eq!(w.geometry.width, 100);
        assert_eq!(w.geometry.height, 50);
        assert_eq!(
            w.workspace_id.as_ref().map(|id| id.native_id.as_str()),
            Some("1")
        );
        assert!(w.states.contains(&WindowState::Maximized));
        assert!(w.keep_above, "keep_above follows _NET_WM_STATE_ABOVE");
        assert_eq!(w.window_type, WindowType::Dialog);

        let workspaces = KWinCompositor::x11_list_workspaces(&x11).expect("workspaces");
        assert_eq!(workspaces.len(), 2);
        assert_eq!(workspaces[0].name, "Web");
        assert_eq!(workspaces[1].name, "Code");
        assert!(workspaces[1].is_active);
        assert_eq!(workspaces[0].id.native_id, "0");

        // `_NET_CLIENT_LIST_STACKING` 缺失 → 回退 `_NET_CLIENT_LIST`。
        conn.delete_property(root, atoms._NET_CLIENT_LIST_STACKING)
            .expect("delete stacking list");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        let fallback = KWinCompositor::x11_list_windows(&x11).expect("client list fallback");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].id.native_id, win.to_string());
    }

    /// KWin X11 的关闭确认要区分「枚举不可用」和「合法空表」：stacking 缺失、
    /// fallback 属性类型不符时不能把无效回复折叠成权威缺席，否则写前命中的
    /// 活目标会在发出关闭后被误确认并隐藏；旧只读投影不受影响。
    #[tokio::test]
    async fn x11_presence_distinguishes_invalid_enumeration_from_valid_absence() {
        let Some(fixture) = agent_shell_displayserver_x11::test_fixture::PrivateDisplay::start()
        else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let x11 = Arc::new(fixture.connect());
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;
        let conn = x11.connection();
        let root = x11.root_window();
        let atoms = x11.atoms();

        let create = |x: i16| {
            let win = conn.generate_id().expect("window id");
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                x,
                0,
                100,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .expect("create window");
            win
        };
        let win = create(0);
        let gone = create(120);
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("stacking list");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");

        let bus = TestBus::start().await;
        let (fake, mut comp) = scripting_comp(&bus).await;
        comp.x11 = Some(Arc::clone(&x11));
        let target = WindowId {
            native_id: win.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        assert_eq!(
            comp.window_presence(&target).await.expect("valid list"),
            Some(true)
        );
        let pre_write = comp.list_windows().await.expect("pre-write list");
        assert!(
            pre_write.iter().any(|w| w.id.native_id == target.native_id),
            "target must be visible before close: {pre_write:?}"
        );
        // 发出关闭并收到应答，但目标窗口仍存活。
        fake.push_result(json!({ "success": true }));
        comp.close_window(&target)
            .await
            .expect("close request acknowledged");

        // stacking 缺失 + fallback 类型不符：枚举不可用，绝不能确认缺席。
        conn.delete_property(root, atoms._NET_CLIENT_LIST_STACKING)
            .expect("delete stacking");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::CARDINAL,
            &[7],
        )
        .expect("wrong-type client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        assert_eq!(
            comp.window_presence(&target)
                .await
                .expect("wrong-type fallback"),
            None,
            "wrong-type fallback must not confirm absence"
        );
        // 属性存在但格式不是 32：同样按枚举不可用处理。
        conn.change_property8(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[0, 0, 0, 0],
        )
        .expect("wrong-format client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        assert_eq!(
            comp.window_presence(&target)
                .await
                .expect("wrong-format fallback"),
            None,
            "wrong-format fallback must not confirm absence"
        );
        // 旧只读投影仍保持宽松语义：不会因枚举不可用而报错。
        assert!(
            comp.list_windows()
                .await
                .expect("lenient projection list")
                .is_empty(),
            "read-only projection keeps existing lenient getter behavior"
        );

        // 两个属性都缺失：同样没有可用的原始枚举。
        conn.delete_property(root, atoms._NET_CLIENT_LIST)
            .expect("delete client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        assert_eq!(
            comp.window_presence(&target).await.expect("both missing"),
            None
        );

        // 有效回退：stacking 缺失，_NET_CLIENT_LIST 仍可判定存在/缺席。
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("client list fallback");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        assert_eq!(
            comp.window_presence(&target).await.expect("valid fallback"),
            Some(true)
        );
        let other = WindowId {
            native_id: gone.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        assert_eq!(
            comp.window_presence(&other)
                .await
                .expect("valid fallback absence"),
            Some(false)
        );

        // 合法空表仍判缺席。
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[],
        )
        .expect("empty stacking");
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[],
        )
        .expect("empty client list");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        assert_eq!(
            comp.window_presence(&target).await.expect("valid empty"),
            Some(false)
        );

        // 投影漏项反例：原始列表仍含目标，但目标窗口已销毁使详情投影失败；
        // 存在性仍以原始枚举为准，不把投影失败当缺席。
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[win, gone],
        )
        .expect("stacking with gone window");
        conn.destroy_window(gone).expect("destroy gone");
        conn.flush().expect("flush");
        x11.sync().expect("sync");
        let projected = comp.list_windows().await.expect("list skips BadWindow");
        assert!(
            projected.iter().all(|w| w.id.native_id != other.native_id),
            "projection omits the destroyed window: {projected:?}"
        );
        assert_eq!(
            comp.window_presence(&other)
                .await
                .expect("projection omission"),
            Some(true),
            "a projection omission is not authoritative absence"
        );

        conn.destroy_window(win).expect("destroy win");
        for property in [atoms._NET_CLIENT_LIST, atoms._NET_CLIENT_LIST_STACKING] {
            conn.delete_property(root, property)
                .expect("cleanup property");
        }
        conn.flush().expect("flush");
        x11.sync().expect("sync");
    }

    /// X server 停住时，同步 X11 读取必须离开 tokio worker：否则探针总截止
    /// 无法抢占同步 reply()，且当前运行时上的其它任务（后续连接）也被占死。
    #[tokio::test(flavor = "current_thread")]
    async fn stalled_x11_reads_yield_runtime_to_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        let Some(fixture) = agent_shell_displayserver_x11::test_fixture::PrivateDisplay::start()
        else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let x11 = fixture.connect();
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;
        let conn = x11.connection();
        let win = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            x11.root_window(),
            0,
            0,
            100,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .expect("create window");
        conn.change_property32(
            PropMode::REPLACE,
            x11.root_window(),
            x11.atoms()._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("stacking list");
        x11.sync().expect("sync");

        let bus = TestBus::start().await;
        let mut comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        comp.x11 = Some(Arc::new(x11));
        let target = WindowId {
            native_id: win.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        assert_eq!(
            comp.window_presence(&target).await.expect("warm presence"),
            Some(true)
        );

        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                loop {
                    ticks.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        fixture.suspend();
        let resume = std::thread::spawn({
            let fixture = Arc::new(fixture);
            move || {
                std::thread::sleep(Duration::from_millis(500));
                fixture.resume();
            }
        });

        let ticks_before = ticks.load(Ordering::SeqCst);
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_millis(80), async {
            tokio::join!(
                comp.list_windows(),
                comp.get_window_info(&target),
                comp.window_presence(&target)
            )
        })
        .await;
        let elapsed = started.elapsed();
        resume.join().expect("resume Xvfb");
        let ticks_after = ticks.load(Ordering::SeqCst);
        ticker.abort();

        assert!(
            outcome.is_err(),
            "stalled synchronous X11 probes must hit the outer deadline"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "deadline must preempt the blocked X11 probe, elapsed {elapsed:?}"
        );
        assert!(
            ticks_after > ticks_before,
            "runtime must keep scheduling other work while X11 is blocked"
        );
    }

    /// X server 持续不答时连续超时不能累计阻塞任务：同一通道只放行固定数量
    /// 在途任务，槽位由任务自身持有到返回；其余请求立即拒绝而不是排队。
    /// 恢复后旧任务结束并释放槽位，新的查询必须继续成功。
    #[tokio::test]
    async fn repeated_x11_timeouts_bound_in_flight_work_and_recover() {
        use std::time::Instant;

        let Some(fixture) = agent_shell_displayserver_x11::test_fixture::PrivateDisplay::start()
        else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let x11 = fixture.connect();
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xproto::{AtomEnum, CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;
        let conn = x11.connection();
        let win = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            x11.root_window(),
            0,
            0,
            100,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .expect("create window");
        conn.change_property32(
            PropMode::REPLACE,
            x11.root_window(),
            x11.atoms()._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[win],
        )
        .expect("stacking list");
        x11.sync().expect("sync");

        let bus = TestBus::start().await;
        let mut comp = KWinCompositor::for_test(bridge(&bus).await, None).await;
        comp.x11 = Some(Arc::new(x11));
        let target = WindowId {
            native_id: win.to_string(),
            de_type: DesktopEnvironment::KDE,
        };
        assert_eq!(
            comp.window_presence(&target).await.expect("warm presence"),
            Some(true)
        );

        fixture.suspend();
        let attempts = X11_BLOCKING_LIMIT + 8;
        let mut stalled = 0usize;
        let mut rejected = 0usize;
        let mut unexpected = Vec::new();
        let started = Instant::now();
        for _ in 0..attempts {
            match tokio::time::timeout(Duration::from_millis(60), comp.window_presence(&target))
                .await
            {
                Err(_) => stalled += 1,
                Ok(Err(AgentShellError::BackendUnavailable(message))) => {
                    assert!(
                        message.contains("X11 blocking channel"),
                        "over-limit request must fail fast with the channel bound: {message}"
                    );
                    rejected += 1;
                }
                Ok(other) => unexpected.push(format!("{other:?}")),
            }
        }
        let elapsed = started.elapsed();
        // 先恢复 X server，保证阻塞任务结束并释放槽位，再断言结果。
        fixture.resume();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut recovered = None;
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), comp.window_presence(&target))
                .await
            {
                Ok(Ok(present)) => {
                    recovered = Some(present);
                    break;
                }
                Ok(Err(AgentShellError::BackendUnavailable(_))) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(Err(other)) => unexpected.push(format!("recovery: {other}")),
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }

        assert!(
            unexpected.is_empty(),
            "only bounded in-flight tasks may stall; others must reject fast: {unexpected:?}"
        );
        assert_eq!(
            stalled, X11_BLOCKING_LIMIT,
            "repeated timeouts must not accumulate beyond the in-flight bound"
        );
        assert_eq!(
            rejected,
            attempts - X11_BLOCKING_LIMIT,
            "over-limit requests must be refused instead of queued"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "refusing over-limit work must be immediate, elapsed {elapsed:?}"
        );
        assert_eq!(
            recovered,
            Some(Some(true)),
            "after the X server recovers, new queries must succeed"
        );
    }
}
