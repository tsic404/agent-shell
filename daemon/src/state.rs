//! daemon 核心状态：全部持久化连接的持有者（设计文档 §22.2 D1 / §23.2）。
//!
//! daemon 常驻用户会话，持有：
//! - 合成器通道（KDE → KWin；DDE → DdeCompositor；GNOME → MutterCompositor，
//!   D-Bus Eval/Extension 双路径，doctor 输出经 daemon 呈现）
//! - X11 通道（EWMH/ICCCM/XTest；XWayland 会话下输入注入降级用）
//! - WindowStateCache（查询走缓存；T3b 事件归一化落地后改为事件驱动刷新，
//!   当前以 TTL 短缓存近似——如实标注 `from_cache` 语义）

use agent_shell_a11y::{A11yOps, AtSpiComponent};
use agent_shell_backend_dde::{Compositor, CompositorKind, DdeCompositor};
use agent_shell_capture::CaptureDispatcher;
use agent_shell_compositor_hyprland::HyprlandCompositor;
use agent_shell_compositor_kwin::KWinCompositor;
use agent_shell_compositor_mutter::{GnomePathKind, MutterCompositor};
use agent_shell_compositor_sway::SwayCompositor;
use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::component::{
    BackendCapabilities, CompositorComponent, DesktopComponent, SystemComponent,
    WindowListProjection,
};
use agent_shell_core::types::{Rect, WindowInfo, WindowState, WorkspaceInfo};
use agent_shell_power::{BrightnessController, BrightnessOps};
use event::{EventHub, EventRing};
use std::time::{Duration, Instant};

use crate::wl_compositor::{
    missing_features_message, wl_channel_plan, SharedWindowCompositor, WlChannelPlan, WlSessionKind,
};
/// 验收夹具合成器：以 trait 对象替换真实桌面通道。
///
/// 只在 debug 构建编译。无图形 CI 无法连接 KWin/DDE/Mutter，
/// 验收用例用它让窗口、工作区与 doctor 语义走真实 `dispatch` 与状态缓存路径，
/// 而不是退化成只能断言「后端不可用」。
#[cfg(debug_assertions)]
struct AcceptanceCompositor {
    component: std::sync::Arc<dyn CompositorComponent>,
    de_type: agent_shell_core::types::DesktopEnvironment,
    event_source: event::EventSource,
    doctor_lines: std::sync::Mutex<Vec<String>>,
    /// 事件管线装配源；None = 无原生流（查询差分兜底）。
    raw_source: std::sync::Mutex<Option<Box<dyn event::RawSource>>>,
    /// 原始事件源被管线取走的次数（订阅装配的观测点）。
    raw_source_taken: std::sync::atomic::AtomicUsize,
    /// 回读坐标与 move 请求是否同属一个坐标空间（模拟 KWin 5 / X11 不可比路径）。
    move_readback_is_comparable: std::sync::atomic::AtomicBool,
}

/// daemon 持有的合成器后端。KDE 会话装 KWin，DDE 会话装 DdeCompositor，
/// GNOME 会话装 MutterCompositor（D-Bus Eval/Extension 双路径）。
enum CompositorBackend {
    Kwin(Box<KWinCompositor>),
    Dde(Box<DdeCompositor>),
    Mutter(Box<MutterCompositor>),
    Hyprland(Box<HyprlandCompositor>),
    Sway(Box<SwayCompositor>),
    Shared(Box<SharedWindowCompositor>),
    #[cfg(debug_assertions)]
    Acceptance(AcceptanceCompositor),
}

/// 合成器空槽的对外报告值（doctor 行与 `info` 后端字段共用同一措辞）。
const SESSION_UNAVAILABLE: &str = "unavailable in this session";

/// 原始事件源装配结果（区分「就绪 / 无原生流 / 失败」三态）。
enum RawSourceOutcome {
    /// 原始事件源就绪（KWin 事件脚本启动成功且接收端已取到）。
    Ready(Box<dyn event::RawSource>),
    /// 该后端无原生事件流（DDE Treeland / Mutter 未接线 / TTY）——查询差分兜底。
    Unavailable,
    /// 原始事件源装配失败（KWin 脚本启动失败 / 一次性队列已被占用）——可重试。
    Failed(String),
}

/// 单次合成器装配结果：成功、结构性空槽（C-033/C-031 结构性缺口）或失败。
/// 结构性空槽终止按需重试，失败保留重试预算。
enum CompositorAssembly {
    Ready(CompositorBackend),
    Structural(String),
    Failed(String),
}

impl CompositorBackend {
    fn as_dyn(&self) -> &dyn CompositorComponent {
        match self {
            Self::Kwin(c) => c.as_ref(),
            Self::Dde(c) => c.as_ref(),
            Self::Mutter(c) => c.as_ref(),
            Self::Hyprland(c) => c.as_ref(),
            Self::Sway(c) => c.as_ref(),
            Self::Shared(c) => c.as_ref(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.component.as_ref(),
        }
    }

    /// doctor 报告用的后端展示名（KWin 保留历史值，DDE/Mutter 委托 trait 方法）。
    /// 验收夹具代持真实后端身份：名字取自注入组件，两套夹具才能落到不同后端名。
    fn name(&self) -> &'static str {
        match self {
            Self::Kwin(_) => "kwin-compositor",
            Self::Dde(c) => c.name(),
            Self::Mutter(c) => c.name(),
            Self::Hyprland(c) => c.name(),
            Self::Sway(c) => c.name(),
            Self::Shared(c) => c.name(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.component.name(),
        }
    }

    /// KDE 原生输入注入候选（`org_kde_kwin_fake_input`），非 KWin 会话或无绑定
    /// 时 `None`——输入链据此后退到 libei/ydotool/uinput。
    fn kwin_native_input(&self) -> Option<Box<dyn agent_shell_input::InputService>> {
        let Self::Kwin(c) = self else {
            return None;
        };
        let fake_input = c.fake_input_handle()?;
        let protocols = c.protocols_handle()?;
        Some(Box::new(agent_shell_backend_kde::KWinNativeInput::new(
            fake_input, protocols,
        )))
    }

    /// 桌面逻辑几何（输出包围盒）——输入链把 `--at` 像素坐标换算成 uinput 直写
    /// 设备绝对轴时使用；探测走核心协议，不依赖 KWin 私有接口授权。
    ///
    /// 只有 KWin 会话有几何来源：其余会话的绝对坐标由各自原生通道 / libei 承担，
    /// uinput 候选保持能力缺口（dispatcher 据此给出可归因的能力错误）。
    fn desktop_geometry(&self) -> Option<agent_shell_core::types::Rect> {
        let Self::Kwin(c) = self else {
            return None;
        };
        c.desktop_geometry()
    }

    /// 桌面几何来源（调用即重探当前显示布局），交给输入链在移动注入前重取。
    ///
    /// 装配期快照有保鲜期问题：常驻 `--socket` 形态下热插拔显示器或改分辨率后，
    /// 按旧包围盒换算会把 `--at` 点到用户未指定的位置且 rc=0。非 KWin 会话没有
    /// 几何来源（返回 `None`），uinput 候选据此声明能力缺口。
    fn desktop_geometry_source(
        self: &std::sync::Arc<Self>,
    ) -> Option<agent_shell_input::DesktopGeometrySource> {
        let Self::Kwin(_) = self.as_ref() else {
            return None;
        };
        let backend = std::sync::Arc::clone(self);
        Some(agent_shell_input::DesktopGeometrySource::Bounds(
            std::sync::Arc::new(move || backend.desktop_geometry()),
        ))
    }

    /// 事件源标注：KWin 会话按 Wayland/X11 细分；DDE 会话按合成器形态
    /// 细分（Treeland→Treeland / X11→X11Generic）；
    /// Mutter 会话按窗口语义路径细分（Eval→MutterEval / Extension→MutterExtension）。
    fn event_source_kind(&self) -> event::EventSource {
        match self {
            Self::Kwin(c) => match c.session_kind() {
                agent_shell_compositor_kwin::SessionKind::X11 => event::EventSource::KWinX11,
                _ => event::EventSource::KWinWayland,
            },
            Self::Dde(c) => dde_event_source(c.compositor.kind()),
            Self::Mutter(c) => mutter_event_source(c.path_kind()),
            Self::Hyprland(_) => event::EventSource::Hyprland,
            Self::Sway(_) => event::EventSource::Sway,
            Self::Shared(c) => c.event_source(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.event_source.clone(),
        }
    }

    /// doctor 输出（与 `require_compositor` 一致的错误码映射在此不做——
    /// 返回 Vec 由 dispatch 层渲染；分支内各自补齐懒探测证据）。
    async fn doctor_lines_async(&self) -> Vec<String> {
        match self {
            Self::Kwin(c) => c.doctor_lines_async().await,
            Self::Dde(c) => c.doctor_lines_async().await,
            Self::Mutter(c) => c.doctor_lines_async().await,
            Self::Hyprland(c) => c.doctor_lines_async().await,
            Self::Sway(c) => c.doctor_lines(),
            Self::Shared(c) => c.doctor_lines(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c
                .doctor_lines
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        }
    }

    /// 会话后端对应的 `WindowId` 环境标签。KWin 内部打 KDE 标签
    /// （DDE X11 复用 KWin 实现亦同口径）；Treeland 标 DDE；
    /// Mutter 标 GNOME。
    fn de_type(&self) -> agent_shell_core::types::DesktopEnvironment {
        match self {
            Self::Kwin(_) => agent_shell_core::types::DesktopEnvironment::KDE,
            Self::Dde(c) => dde_de_type(c.compositor.kind()),
            Self::Mutter(_) => agent_shell_core::types::DesktopEnvironment::GNOME,
            Self::Hyprland(_) => agent_shell_core::types::DesktopEnvironment::Hyprland,
            Self::Sway(_) => agent_shell_core::types::DesktopEnvironment::Sway,
            Self::Shared(c) => c.de_type(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.de_type,
        }
    }

    /// 后端回读的窗口坐标是否与 move 请求同属根坐标空间。
    ///
    /// KWin 5 Scripting（写 frameGeometry、读 geometry）与 X11 EWMH（装饰
    /// 尺寸与请求坐标口径可能不同，回读以根坐标外框衡量位移）不具备可比
    /// 基准，不能拿请求坐标直接判定位移是否落地；这些分支要求观测到位置
    /// 确有变化后仍回填实际回读结果。
    fn move_readback_is_comparable(&self) -> bool {
        match self {
            Self::Kwin(c) => {
                c.session_kind() == agent_shell_compositor_kwin::SessionKind::Wayland
                    && c.kwin_version().is_v6()
            }
            Self::Dde(c) => match &c.compositor {
                Compositor::X11(_) | Compositor::Treeland { .. } => false,
            },
            Self::Mutter(_) => true,
            Self::Hyprland(_) | Self::Sway(_) => true,
            Self::Shared(_) => false,
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c
                .move_readback_is_comparable
                .load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// 取原始事件源（§18.2），区分三态：
    /// - KWin 会话：事件脚本启动成功 → [`RawSourceOutcome::Ready`]；失败
    ///   （/Scripting 未就绪、一次性队列已被占用）→ [`RawSourceOutcome::Failed`]。
    /// - DDE Treeland 事件由 `TreelandEventStream` 提供、Mutter 由语义桥提供
    ///   （均非脚本式原始源）→ [`RawSourceOutcome::Unavailable`]，daemon 保持
    ///   查询差分兜底。
    async fn raw_source_outcome(&self) -> RawSourceOutcome {
        match self {
            Self::Kwin(c) => match c.subscribe_raw().await {
                Ok(src) => RawSourceOutcome::Ready(src),
                Err(e) => RawSourceOutcome::Failed(e.to_string()),
            },
            Self::Dde(_)
            | Self::Mutter(_)
            | Self::Hyprland(_)
            | Self::Sway(_)
            | Self::Shared(_) => RawSourceOutcome::Unavailable,
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => match c
                .raw_source
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                Some(source) => {
                    c.raw_source_taken
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    RawSourceOutcome::Ready(source)
                }
                None => RawSourceOutcome::Unavailable,
            },
        }
    }

    /// 窗口列表投影能力：决定 `windows list` 哪些字段有真实来源（C-010）。
    /// 无真实来源的字段以 `null` 交付，不得伪造默认值。
    fn window_list_projection(&self) -> WindowListProjection {
        match self {
            Self::Kwin(c) => c.window_list_projection(),
            Self::Dde(c) => c.window_list_projection(),
            Self::Mutter(c) => c.window_list_projection(),
            Self::Hyprland(c) => c.window_list_projection(),
            Self::Sway(c) => c.window_list_projection(),
            Self::Shared(c) => c.window_list_projection(),
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.component.window_list_projection(),
        }
    }
}
/// DDE 合成器形态 → 事件源标签（§18.1 映射）。
///
/// `CompositorKind::X11 → EventSource::X11Generic` 是生产代码唯一构造点
/// （测试在 `event/tests/events.rs` 另有直接构造）：该变体 `de_type()` 恒为
/// KDE，正确性依赖「仅 DDE X11 会话发出」这一前提。通用 X11 兜底 backend
/// （`backends/generic`）无原生窗口事件流，若接入事件流须新增独立事件源，
/// 不得复用 `X11Generic`。
fn dde_event_source(kind: CompositorKind) -> event::EventSource {
    match kind {
        CompositorKind::Treeland => event::EventSource::Treeland,
        CompositorKind::X11 => event::EventSource::X11Generic,
    }
}

/// DDE 合成器形态 → `WindowId` 环境标签。X11 分支复用 KWin 实现
/// （EWMH-ICCCM + D-Bus 桥），内部 ID 一律打 KDE 标签（同会话自洽）；
/// Treeland 标 DDE。
fn dde_de_type(kind: CompositorKind) -> agent_shell_core::types::DesktopEnvironment {
    match kind {
        CompositorKind::X11 => agent_shell_core::types::DesktopEnvironment::KDE,
        CompositorKind::Treeland => agent_shell_core::types::DesktopEnvironment::DDE,
    }
}

/// Mutter 窗口语义路径 → 事件源标签（§18.1 映射：Eval 走 polling 桥接，
/// Extension 走 Shell Extension 信号）。
fn mutter_event_source(kind: GnomePathKind) -> event::EventSource {
    match kind {
        GnomePathKind::Eval => event::EventSource::MutterEval,
        GnomePathKind::Extension => event::EventSource::MutterExtension,
    }
}

/// 构造窗口信息解析器（§18.3 `resolve_window_info_by_id`）：归一化 open/focus
/// 原始事件时按 id 回查完整 [`WindowInfo`]。捕获合成器的 `Arc` 克隆，返回
/// `'static` future——归一化 task 的生命周期与 daemon 的 `&mut` 借用解耦。
fn window_resolver(
    compositor: std::sync::Arc<CompositorBackend>,
) -> event::normalize::WindowResolver {
    std::sync::Arc::new(move |native_id: &str| {
        let comp = std::sync::Arc::clone(&compositor);
        let native_id = native_id.to_string();
        Box::pin(async move {
            let id = agent_shell_core::types::WindowId {
                native_id,
                de_type: comp.de_type(),
            };
            comp.as_dyn().get_window_info(&id).await.ok()
        })
    })
}

/// 缓存条目有效期。T3b（EventHub 归一化）落地后由事件失效替代。
const CACHE_TTL: Duration = Duration::from_secs(2);

/// 窗口写操作预算：单条命令默认上限，后端挂死时按超时失败而非扣住串行化槽位。
const WINDOW_OP_BUDGET: Duration = agent_shell_core::fallback::DEFAULT_COMMAND_TIMEOUT;

/// 冷窗口查询预算：低于 C-154 的单命令 5s，给 RPC 往返留出余量。后端不回复时
/// 按预算返回错误而不无限占住 daemon 状态锁；已提交的阻塞读取继续由后端的
/// 在途槽位限制，恢复后槽位释放、查询继续可读。
const WINDOW_QUERY_BUDGET: Duration = Duration::from_millis(4000);

/// 写后回读确认窗口：以 C-154 的窗口列表缓存 TTL（2s）为上限，覆盖合成器
/// 若干帧内落地几何/状态以及应用异步处理关闭请求所需的等待；同时给单条
/// 命令 5s 预算留出写前校验与后端写的时间。
const WINDOW_WRITE_CONFIRM_WINDOW: Duration = CACHE_TTL;
/// 写后回读轮询间隔：一帧（60Hz ≈ 16ms）的若干倍，避免无谓的紧密轮询。
const WINDOW_WRITE_CONFIRM_INTERVAL: Duration = Duration::from_millis(50);

/// 刷新收敛探针总预算：真实刷新可能要对多个未过期写后覆盖层逐条做单窗
/// 实时回读。查询在 daemon 状态锁内执行，逐条串行等待会按覆盖层数量叠加
/// 并挡住宿位；整轮探针共用一个截止时间，到点未完成的按未知保守处理，
/// 保留已完成的快照而不是等挂死的详情读取。
const WINDOW_REFRESH_PROBE_BUDGET: Duration = Duration::from_secs(1);

/// `input.send` 命令预算：低于 C-154 的单命令 5s，给 RPC 往返留余量。
///
/// 覆盖 `click --at` 的 move+click 两次注入与 portal/EIS 会话建立——任何一次
/// 建立过程都不得把整条命令拖过 CLI 的调用预算。
pub const INPUT_COMMAND_BUDGET: Duration = Duration::from_millis(4000);

/// `a11y.action` 命令预算：定位/遍历与动作（含坐标降级的输入链）整体封顶。
pub const A11Y_ACTION_BUDGET: Duration = Duration::from_millis(4000);

/// `a11y.query` 命令预算：AT-SPI 树遍历整体封顶。
///
/// 桥接层给每次 D-Bus 调用设了单次 deadline，但逐次上限会被节点数放大；
/// 没有整条命令预算时，`serve_connection` 在状态锁内 await dispatch，超大树的
/// 累计等待或连续慢应答仍会把其它业务命令挡在锁外。低于 CLI 的 5s 预算。
pub const A11Y_QUERY_BUDGET: Duration = Duration::from_millis(4000);

/// 空槽的按需重试次数上限。
///
/// 会话组件（Shell 扩展、portal、`/dev/uinput` 权限）常晚于 daemon 就绪，
/// 一次装配失败不应让能力直到重启都不可用；但永久不可用时也不能让每条命令
/// 都重新探测。启动装配不计入该预算，之后的每次使用最多补试一次，总数有界。
const ASSEMBLY_LAZY_RETRIES: u8 = 5;

/// 两次按需重试之间的最小间隔：连续命令不重复探测同一空槽。
const ASSEMBLY_RETRY_COOLDOWN: Duration = Duration::from_secs(1);

/// 空槽的恢复动作（doctor 行）。
pub(crate) const ASSEMBLY_RECOVERY_HINT: &str =
    "待会话组件（Shell 扩展/portal/uinput）就绪后重试；\
仍不可用则重启守护进程（systemctl --user restart agent-shell-daemon）";

/// 空槽的恢复动作（命令错误面统一英文，与现有错误文案同语种）。
pub(crate) const ASSEMBLY_RECOVERY_HINT_EN: &str =
    "the session component (shell extension/portal/uinput) \
may not be ready yet; retry after it becomes available, or restart the daemon with \
`systemctl --user restart agent-shell-daemon`";

/// 会话组件空槽的有界按需重试状态。
///
/// `is_retryable == false` 表示结构性空槽（TTY、无对应后端）或已装配成功，
/// 后续使用不再探测；装配失败保留预算，等待会话组件就绪后的下一次使用。
#[derive(Debug)]
pub(crate) struct AssemblyRetry {
    is_retryable: bool,
    remaining: u8,
    last_attempt: Option<Instant>,
}

impl AssemblyRetry {
    fn new(remaining: u8) -> Self {
        Self {
            is_retryable: true,
            remaining,
            last_attempt: None,
        }
    }

    /// 取一次重试额度：结构性空槽、预算耗尽或处于冷却窗口时返回 false。
    fn take(&mut self, cooldown: Duration) -> bool {
        if !self.is_retryable || self.remaining == 0 {
            return false;
        }
        if self.last_attempt.is_some_and(|at| at.elapsed() < cooldown) {
            return false;
        }
        self.remaining -= 1;
        self.last_attempt = Some(Instant::now());
        true
    }

    /// 槽已就绪或结构性不提供：后续使用不再探测。
    fn stop(&mut self) {
        self.is_retryable = false;
        self.remaining = 0;
    }
}

/// daemon 会话状态。
pub struct Daemon {
    compositor: Option<std::sync::Arc<CompositorBackend>>,
    /// 最近一次真实后端快照（查询差分的基线）。
    cache: Vec<WindowInfo>,
    cached_at: Option<Instant>,
    /// 写后确认结果覆盖层：只覆盖目标窗口，TTL 从确认时刻起算，
    /// 不刷新真实快照的 `cached_at`。
    window_writes: Vec<WindowWrite>,
    /// 空闲退出时限（§22.2：默认 30min，可配置）。
    pub idle_timeout: Duration,
    /// capture 组件（三级降级链；None = 全后端探测失败，TTY 场景）。
    ///
    /// `Arc` 让长请求在状态锁外持有句柄执行（见 `dispatch::dispatch_screenshot`）：
    /// 门户确认等待期间不占锁，同会话的只读命令仍可应答（AC-116、C-023/C-024）。
    pub capture: Option<std::sync::Arc<CaptureDispatcher>>,
    /// input 组件（libei → ydotool → uinput → XTest 降级链；None = 全后端探测失败，TTY 场景）。
    pub input: Option<agent_shell_input::InputComponentHandle>,
    /// input 装配失败的首选后端探测根因（如 portal 缺 ConnectToEIS）。
    /// None = 装配成功，或无具体根因的纯 TTY/空链。`input_send` 在
    /// `input == None` 时透出；doctor 对 None 回退友好文案。
    pub input_error: Option<String>,
    /// 合成器装配失败的最新根因（结构性空槽或就绪时为 None）。doctor 行透出。
    pub(crate) compositor_error: Option<String>,
    /// 合成器空槽是否为结构性缺席（TTY / 通用 X11，C-031/C-033）：
    /// 无恢复动作可给，doctor 只透出原因，不渲染装配失败恢复提示。
    pub(crate) compositor_structural: bool,
    /// 合成器/输入空槽的按需重试状态（有界；见 [`AssemblyRetry`]）。
    pub(crate) compositor_retry: AssemblyRetry,
    pub(crate) input_retry: AssemblyRetry,
    /// 验收夹具：下一次装配尝试时交付的输入/合成器（模拟会话组件晚于
    /// daemon 就绪）。只在 debug 构建存在。
    #[cfg(debug_assertions)]
    pub(crate) pending_acceptance_compositor: Option<(
        std::sync::Arc<dyn CompositorComponent>,
        agent_shell_core::types::DesktopEnvironment,
        event::EventSource,
    )>,
    #[cfg(debug_assertions)]
    pub(crate) pending_acceptance_input: Option<agent_shell_input::InputComponentHandle>,
    /// Portal 会话管理器（§22.6 D5）。
    pub portal_sessions: std::sync::Arc<crate::portal_sessions::PortalSessionManager>,
    /// IME 会话（§22.8 D7）。
    pub ime_session: crate::ime_session::ImeSession,
    /// 安全判定（§22.7 D6）：daemon 层唯一权限入口。克隆共享同一份策略
    /// （见 `SecurityManager`），连接级快路径与业务 dispatch 因此同源。
    pub security: agent_shell_core::security::SecurityManager,
    /// 发起调用的 agent 身份。由宿主编排层在启动 CLI/MCP 前经
    /// `AGENT_SHELL_AGENT_ID` 注入，子进程经 fork/exec 继承；未设置回落 `"*"`。
    pub caller_id: String,
    /// rootd 连接工厂（§23.4）。生产绑定真实 system bus 探测；测试注入
    /// 恒 `None` 的失败工厂，使无 rootd 降级路径在所有主机确定性可测。
    pub rootd_connect: crate::rootd_client::RootdConnector,
    /// AT-SPI 组件（None = a11y bus 不可达，a11y.query 返回 BackendUnavailable）。
    pub a11y: Option<std::sync::Arc<dyn A11yOps>>,
    /// 亮度控制器（KDE powerdevil 优先，brightnessctl 公共降级；§21.25）。
    pub brightness: Option<std::sync::Arc<dyn BrightnessOps>>,
    /// 默认应用查询（xdg-mime / xdg-settings / mimeapps.list；§21.27）。
    pub mime: Option<std::sync::Arc<dyn agent_shell_mime::MimeOps>>,
    /// 蓝牙设备查询（BlueZ ObjectManager；§21.29）。
    pub bluetooth: Option<std::sync::Arc<dyn agent_shell_bluetooth::BluetoothOps>>,
    /// 软件管理（flatpak CLI；§21.30，v1 只读）。
    pub software: Option<std::sync::Arc<dyn agent_shell_software::SoftwareOps>>,
    /// 触控板 / 键盘布局（KWin / gsettings / setxkbmap 按 DE 选路；§21.31）。
    pub peripherals: Option<std::sync::Arc<dyn agent_shell_peripherals::PeripheralsOps>>,
    /// 全局快捷键绑定（KGlobalAccel / gsettings / hyprctl；§21.33）。
    pub shortcut: Option<std::sync::Arc<dyn agent_shell_shortcut::ShortcutOps>>,
    /// systemd 组件（timer 查询；§21.34）。
    pub systemd: Option<std::sync::Arc<dyn SystemComponent>>,
    /// 事件枢纽（§22.5 D4：订阅者 fan-out 中心）。
    pub hub: EventHub,
    /// 事件环形缓冲（§22.5 D4：CLI `events --replay`）。
    pub ring: EventRing,
    /// 待 serve_connection 取走的订阅句柄（转发任务消费）。
    pub subscriptions: Vec<event::EventSubscription>,
    /// 窗口写操作预算（默认取单命令上限；测试可缩短以覆盖超时分支）。
    pub window_op_budget: Duration,
    /// 冷窗口查询预算（默认取 [`WINDOW_QUERY_BUDGET`]；测试可缩短）。
    pub window_query_budget: Duration,
    /// 写后回读确认窗口（默认取 [`WINDOW_WRITE_CONFIRM_WINDOW`]；测试可缩短）。
    pub window_write_confirm_window: Duration,
    /// 刷新收敛探针总预算（默认取 [`WINDOW_REFRESH_PROBE_BUDGET`]；测试可缩短）。
    pub window_refresh_probe_budget: Duration,
    /// 输入注入命令预算（默认取 [`INPUT_COMMAND_BUDGET`]；测试可缩短）。
    pub input_budget: Duration,
    /// 无障碍查询命令预算（默认取 [`A11Y_QUERY_BUDGET`]；测试可缩短）。
    pub a11y_query_budget: Duration,
    /// 无障碍动作命令预算（默认取 [`A11Y_ACTION_BUDGET`]；测试可缩短）。
    pub a11y_action_budget: Duration,
    /// 事件归一化管线是否已启动（首次 `events subscribe` 时惰性装配；
    /// compositor 原始事件队列仅可消费一次，二次订阅不重复取流）。
    event_pipeline_started: bool,
}

impl Daemon {
    /// 装配：连接当前会话合成器。失败不 panic——doctor 场景需要 daemon
    /// 存活以报告诊断细节，各方法在 `compositor=None` 时返回明确错误。
    pub async fn connect(idle_timeout: Duration) -> Self {
        Self::connect_with_state_dir(idle_timeout, crate::single_instance::state_dir()).await
    }

    /// 装配到指定状态目录：生产入口 [`Self::connect`] 传 XDG 解析结果，单测基座
    /// 传一次性沙箱——portal 会话（含注入 capture 的 restore_token 后端）在装配期
    /// 就绑定该根，不会先绑定宿主再靠事后替换（漏换即污染宿主）。
    pub(crate) async fn connect_with_state_dir(
        idle_timeout: Duration,
        state_dir: std::path::PathBuf,
    ) -> Self {
        // PortalSessionManager 先建——注入 CaptureDispatcher 作 TokenStore，
        // 使 ScreenCast 能 restore_token 静默恢复（§22.7 D5）。
        let portal_sessions =
            std::sync::Arc::new(crate::portal_sessions::PortalSessionManager::new(state_dir));
        let token_store: std::sync::Arc<dyn agent_shell_capture::TokenStore> =
            std::sync::Arc::clone(&portal_sessions) as _;
        let caller_id = std::env::var("AGENT_SHELL_AGENT_ID").unwrap_or_else(|_| "*".to_string());
        // 扩展系统服务组件（§21.27–§21.34）：逐个独立装配，单个失败不阻塞
        // daemon——doctor 需要 daemon 存活以报告诊断，方法级在 None 时返回
        // BackendUnavailable 而非静默降级。
        let bluetooth = match agent_shell_bluetooth::BluezClient::new().await {
            Ok(client) => Some(std::sync::Arc::new(client)
                as std::sync::Arc<dyn agent_shell_bluetooth::BluetoothOps>),
            Err(e) => {
                tracing::warn!("bluetooth assemble failed: {e}");
                None
            }
        };
        let systemd = match agent_shell_systemd::SystemdComponent::connect().await {
            Ok(component) => {
                Some(std::sync::Arc::new(component) as std::sync::Arc<dyn SystemComponent>)
            }
            Err(e) => {
                tracing::warn!("systemd assemble failed: {e}");
                None
            }
        };
        let security =
            agent_shell_core::security::SecurityManager::load_default().unwrap_or_else(|e| {
                tracing::warn!("security config load failed, falling back to defaults: {e}");
                agent_shell_core::security::SecurityManager::with_config(
                    agent_shell_core::security::AgentShellConfig::default(),
                )
            });
        let mut daemon = Self {
            compositor: None,
            compositor_error: None,
            compositor_structural: false,
            compositor_retry: AssemblyRetry::new(ASSEMBLY_LAZY_RETRIES),
            input: None,
            input_error: None,
            input_retry: AssemblyRetry::new(ASSEMBLY_LAZY_RETRIES),
            #[cfg(debug_assertions)]
            pending_acceptance_compositor: None,
            #[cfg(debug_assertions)]
            pending_acceptance_input: None,
            capture: CaptureDispatcher::with_token_store(Some(token_store))
                .await
                .map(std::sync::Arc::new),
            cache: Vec::new(),
            cached_at: None,
            window_writes: Vec::new(),
            idle_timeout,
            portal_sessions,
            ime_session: crate::ime_session::ImeSession::new(),
            security,
            caller_id,
            a11y: AtSpiComponent::probe()
                .await
                .map(|a| std::sync::Arc::new(a) as std::sync::Arc<dyn A11yOps>),
            brightness: Some(std::sync::Arc::new(BrightnessController::new().await)),
            mime: Some(std::sync::Arc::new(
                agent_shell_mime::XdgMimeService::new().await,
            )),
            bluetooth,
            software: Some(std::sync::Arc::new(
                agent_shell_software::FlatpakClient::new(),
            )),
            peripherals: Some(std::sync::Arc::new(
                agent_shell_peripherals::DesktopPeripherals::new().await,
            )),
            shortcut: Some(std::sync::Arc::new(
                agent_shell_shortcut::ShortcutBinder::new().await,
            )),
            systemd,
            rootd_connect: crate::rootd_client::connector(),
            hub: EventHub::new(),
            ring: EventRing::default(),
            subscriptions: Vec::new(),
            window_op_budget: WINDOW_OP_BUDGET,
            window_query_budget: WINDOW_QUERY_BUDGET,
            window_write_confirm_window: WINDOW_WRITE_CONFIRM_WINDOW,
            window_refresh_probe_budget: WINDOW_REFRESH_PROBE_BUDGET,
            input_budget: INPUT_COMMAND_BUDGET,
            a11y_query_budget: A11Y_QUERY_BUDGET,
            a11y_action_budget: A11Y_ACTION_BUDGET,
            event_pipeline_started: false,
        };
        // 启动装配一次；失败后由使用路径在预算内按需补试（会话组件可能
        // 晚于 daemon 就绪）。
        daemon.refresh_compositor().await;
        daemon.refresh_input().await;
        daemon
    }

    fn require_compositor(
        &self,
    ) -> Result<&dyn CompositorComponent, (agent_shell_rpc::RpcErrorCode, String)> {
        self.compositor.as_ref().map(|c| c.as_dyn()).ok_or_else(|| {
            let msg = match self.compositor_error.as_deref() {
                Some(reason) => format!(
                    "compositor channel unavailable in this session ({reason}); \
                     {ASSEMBLY_RECOVERY_HINT_EN}"
                ),
                None => "compositor channel unavailable in this session".into(),
            };
            (agent_shell_rpc::RpcErrorCode::BackendUnavailable, msg)
        })
    }

    /// 合成器通道的可用性判定与按需装配（C-034①：命令路径与 doctor 共用）。
    ///
    /// 空槽只在本预算内补试一次：会话组件可能晚于 daemon 就绪，单次启动失败
    /// 不应把能力永久钉死；结构性空槽与冷却窗口内不重复探测。
    pub async fn ensure_compositor(&mut self) {
        if self.compositor.is_some() || !self.compositor_retry.take(ASSEMBLY_RETRY_COOLDOWN) {
            return;
        }
        self.refresh_compositor().await;
    }

    /// 输入通道的可用性判定与按需装配（C-034①：命令路径与 doctor 共用）。
    pub async fn ensure_input(&mut self) {
        if self.input.is_some() || !self.input_retry.take(ASSEMBLY_RETRY_COOLDOWN) {
            return;
        }
        self.refresh_input().await;
    }

    /// 单次合成器装配：成功装槽，结构性缺席或失败保留可归因状态。
    async fn refresh_compositor(&mut self) {
        #[cfg(debug_assertions)]
        if let Some((component, de_type, event_source)) = self.pending_acceptance_compositor.take()
        {
            self.install_compositor_backend(CompositorBackend::Acceptance(AcceptanceCompositor {
                component,
                de_type,
                event_source,
                doctor_lines: std::sync::Mutex::new(Vec::new()),
                raw_source: std::sync::Mutex::new(None),
                raw_source_taken: std::sync::atomic::AtomicUsize::new(0),
                move_readback_is_comparable: std::sync::atomic::AtomicBool::new(true),
            }));
            return;
        }
        use agent_shell_core::types::DesktopEnvironment as DE;
        let assembled = match agent_shell_core::de_detection::detect_desktop_environment() {
            DE::KDE => if is_wayland_session() {
                KWinCompositor::new_wayland().await
            } else {
                KWinCompositor::new_x11().await
            }
            .map(Box::new)
            .map(CompositorBackend::Kwin)
            .map(CompositorAssembly::Ready)
            .unwrap_or_else(|e| CompositorAssembly::Failed(e.to_string())),
            DE::DDE => DdeCompositor::connect()
                .await
                .map(Box::new)
                .map(CompositorBackend::Dde)
                .map(CompositorAssembly::Ready)
                .unwrap_or_else(|e| CompositorAssembly::Failed(e.to_string())),
            DE::GNOME => if is_wayland_session() {
                MutterCompositor::new_wayland().await
            } else {
                MutterCompositor::new_x11().await
            }
            .map(Box::new)
            .map(CompositorBackend::Mutter)
            .map(CompositorAssembly::Ready)
            .unwrap_or_else(|e| CompositorAssembly::Failed(e.to_string())),
            DE::Hyprland => assemble_wl_session(WlSessionKind::Hyprland).await,
            DE::Sway => assemble_wl_session(WlSessionKind::Sway).await,
            DE::WLRWayland => assemble_wl_session(WlSessionKind::Wlroots).await,
            DE::Tty => CompositorAssembly::Structural(
                "TTY session has no display server (C-033): no compositor channel".to_string(),
            ),
            DE::X11Generic => CompositorAssembly::Structural(
                "generic X11 session has no compositor channel (C-031)".to_string(),
            ),
            DE::Unknown => CompositorAssembly::Structural(
                "desktop environment unknown (C-030): no compositor component".to_string(),
            ),
            other => CompositorAssembly::Structural(format!(
                "desktop environment not supported (C-031): {other}"
            )),
        };
        match assembled {
            CompositorAssembly::Ready(backend) => self.install_compositor_backend(backend),
            CompositorAssembly::Structural(reason) => {
                tracing::info!("compositor slot structurally empty: {reason}");
                self.compositor = None;
                self.compositor_error = Some(reason);
                self.compositor_structural = true;
                self.compositor_retry.stop();
            }
            CompositorAssembly::Failed(reason) => {
                tracing::warn!("compositor assemble failed: {reason}");
                self.compositor = None;
                self.compositor_error = Some(reason);
                self.compositor_structural = false;
            }
        }
    }

    /// 单次输入装配：成功装槽；TTY/未知会话的缺输入是结构性的（C-033），
    /// 其余失败保留真实根因供 doctor 与 `input_send` 透出。
    async fn refresh_input(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(handle) = self.pending_acceptance_input.take() {
            self.input = Some(handle);
            self.input_error = None;
            self.input_retry.stop();
            return;
        }
        // 输入降级链（DE 原生通道 → libei → ydotool → uinput → XTest/xdotool）：
        // 与 compositor 独立装配。原生候选取自 KWin 的 org_kde_kwin_fake_input
        // 句柄——协议直达 KWin 输入栈，是 KDE Wayland 唯一保证生效的注入路径
        // （无 portal 弹窗、无需 /dev/uinput 权限、不受 XWayland XTEST 被忽略影响）。
        let de_type = agent_shell_core::de_detection::detect_desktop_environment();
        let native_input = self
            .compositor
            .as_deref()
            .and_then(CompositorBackend::kwin_native_input);
        // 传「几何来源」而非一次性快照：输入链在每次移动注入前重取，避免显示布局
        // 变化后按过期包围盒换算 `--at`（rc=0 且位置错）。GNOME Wayland 直接读取
        // 同用户会话的 Mutter DisplayConfig 布局，不依赖 Shell 扩展窗口通道是否
        // 装配成功（C-054）。
        let desktop_geometry = if de_type == agent_shell_core::types::DesktopEnvironment::GNOME {
            Some(gnome_desktop_layout_source())
        } else {
            self.compositor
                .as_ref()
                .and_then(CompositorBackend::desktop_geometry_source)
        };
        let (assembled, reason) = agent_shell_input::detect_with_reason_and_native(
            de_type,
            native_input,
            desktop_geometry,
        )
        .await;
        match assembled {
            Ok(handle) => {
                self.input = Some(handle);
                self.input_error = None;
                self.input_retry.stop();
            }
            Err(e) => {
                tracing::warn!("input assemble failed: {e}");
                self.input = None;
                if matches!(
                    de_type,
                    agent_shell_core::types::DesktopEnvironment::Tty
                        | agent_shell_core::types::DesktopEnvironment::Unknown
                ) {
                    // 结构性缺能力：重试只会重复同一个结论（C-033）。
                    self.input_error = None;
                    self.input_retry.stop();
                } else {
                    // 有首选后端探测根因时优先透出；否则保留链装配错误原文，
                    // 不把可归因的空槽退化成通用文案。
                    self.input_error = Some(reason.unwrap_or_else(|| e.to_string()));
                }
            }
        }
    }

    /// 装入合成器后端并清掉窗口缓存（恢复后不得复用旧会话的窗口快照）。
    fn install_compositor_backend(&mut self, backend: CompositorBackend) {
        self.compositor = Some(std::sync::Arc::new(backend));
        self.compositor_error = None;
        self.compositor_structural = false;
        self.compositor_retry.stop();
        self.cache.clear();
        self.cached_at = None;
        self.window_writes.clear();
    }

    /// 事件回放（`events replay`）：先刷新窗口缓存，再按过滤器快照 ring。
    ///
    /// CLI 每条命令 fork 一个瞬态 daemon，ring 是**进程内**缓冲——新进程里它
    /// 恒空，「回放历史事件」将永远返回 0 条。刷新窗口缓存会把「当前窗口集」
    /// 经查询差分（[`Self::list_windows`] 的兜底数据源）写入 ring 与 hub，
    /// 回放因此有可观测的真实事件。管线已启动（本进程订阅过）时差分关闭，
    /// 此处只做快照，不重复发布。
    ///
    /// 合成器不可用（TTY / 无显示会话）时跳过刷新，如实返回 ring 现状。
    pub async fn replay_events(&mut self, filter: &event::EventFilter) -> Vec<event::DesktopEvent> {
        if let Err((code, msg)) = self.list_windows().await {
            tracing::debug!(?code, "event replay window refresh skipped: {msg}");
        }
        self.ring
            .snapshot()
            .into_iter()
            .filter(|e| filter.matches(e))
            .collect()
    }

    /// 当前会话对应的 [`event::EventSource`]（审查建议 4：X11 会话不得错标
    /// 为 KWinWayland；DDE 会话标注 Treeland 源）。
    fn event_source_kind(&self) -> event::EventSource {
        match self.compositor.as_ref() {
            Some(c) => c.event_source_kind(),
            None => event::EventSource::KWinWayland,
        }
    }

    ///
    /// 返回 `(列表, 是否来自缓存)`。
    pub async fn list_windows(
        &mut self,
    ) -> Result<(Vec<WindowInfo>, bool), (agent_shell_rpc::RpcErrorCode, String)> {
        let now = Instant::now();
        self.prune_window_writes(now);
        if self.cache_is_warm_at(now) {
            return Ok((self.effective_windows(now), true));
        }
        let budget = self.window_query_budget;
        let comp = self.require_compositor()?;
        let wins = match tokio::time::timeout(budget, comp.list_windows()).await {
            Ok(result) => {
                result.map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))?
            }
            Err(_) => {
                return Err((
                    agent_shell_rpc::RpcErrorCode::BackendError,
                    format!(
                        "windows.list did not complete within {budget:?}: \
                         the compositor backend is not responding"
                    ),
                ))
            }
        };
        let refreshed_at = Instant::now();
        self.replace_window_cache(wins, refreshed_at).await;
        Ok((self.effective_windows(Instant::now()), false))
    }

    /// 用一次后端快照替换窗口缓存，并在事件管线未启动时发布查询差分。
    ///
    /// 管线激活后（`event_pipeline_started`）窗口事件由 EventNormalizer
    /// 持续推送（raw → 归一化 → hub+ring），此处差分不再发布——否则同一
    /// 窗口变化会被两条路径重复发布。差分仅作无管线（TTY / DDE Treeland /
    /// Mutter 未接线）时的兜底数据源。
    async fn replace_window_cache(&mut self, mut wins: Vec<WindowInfo>, now: Instant) {
        let writes = std::mem::take(&mut self.window_writes);
        let mut surviving: Vec<WindowWrite> = Vec::with_capacity(writes.len());
        let probe_deadline = Instant::now() + self.window_refresh_probe_budget;
        for write in writes {
            if now.saturating_duration_since(write.confirmed_at) >= CACHE_TTL {
                continue;
            }
            if self
                .reconcile_write_with_refresh(&mut wins, &write, probe_deadline)
                .await
            {
                surviving.push(write);
            }
        }

        if !self.event_pipeline_started {
            let source_kind = self.event_source_kind();
            let opened = wins
                .iter()
                .filter(|w| {
                    !self
                        .cache
                        .iter()
                        .any(|old| old.id.native_id == w.id.native_id)
                })
                .map(|w| event::DesktopEvent::WindowOpened {
                    info: w.clone(),
                    source: source_kind.clone(),
                    occurred_at: now,
                });
            let closed = self
                .cache
                .iter()
                .filter(|old| !wins.iter().any(|w| w.id.native_id == old.id.native_id))
                .map(|old| event::DesktopEvent::WindowClosed {
                    id: old.id.clone(),
                    source: source_kind.clone(),
                    occurred_at: now,
                });
            for evt in opened.chain(closed) {
                self.ring.push(evt.clone());
                self.hub.publish(evt).await;
            }
        }
        self.cache = wins;
        self.cached_at = Some(now);
        self.window_writes = surviving;
    }

    /// 用刷新之后的一次单窗实时回读收敛写后覆盖层。
    ///
    /// 只有**证实滞后**——实时回读明确等于写后值、而刷新列表仍保留写前
    /// 值或缺目标——才允许覆盖层压住刷新观察。刷新值等于写前值时，单凭
    /// 值无法区分「后端列表滞后」与「外部把窗口移回写前位置」；实时回读
    /// 仍等于写后值才说明列表滞后并保留覆盖层，等于写前值或另一个值则
    /// 说明是更新的外部状态，以实时回读为准并丢弃覆盖层。
    ///
    /// 实时回读超时、详情失败或无法判断（`Present(None) | Unknown`）属于
    /// **无法确认**：以刷新观察为准，丢弃覆盖层，不用写后值盖住较新的
    /// 刷新结果，也不把刷新已缺的目标补回读回视图。刷新缺少目标时只有
    /// 实时回读明确看到写后值才补回；明确缺席则按关闭处理。
    ///
    /// 缺席结论只来自后端原始枚举（`window_presence`）的明确否定；详情
    /// 漏项、读取失败与总预算耗尽都按未知保守处理，保留已完成的快照与
    /// 写后结果，不删除条目也不制造关闭差分。
    ///
    /// 返回 `true` 表示写后结果仍成立、覆盖层保留。
    async fn reconcile_write_with_refresh(
        &self,
        wins: &mut Vec<WindowInfo>,
        write: &WindowWrite,
        probe_deadline: Instant,
    ) -> bool {
        let pos = wins.iter().position(|w| w.id.native_id == write.native_id);
        match write.fields {
            WindowWriteFields::Closed => match pos {
                None => true,
                Some(idx) => match self.live_window_probe(write, probe_deadline).await {
                    LiveProbe::Absent => {
                        wins.remove(idx);
                        true
                    }
                    LiveProbe::Present(_) | LiveProbe::Unknown => false,
                },
            },
            WindowWriteFields::Geometry | WindowWriteFields::States => {
                let Some(after) = write.after.as_deref() else {
                    return false;
                };
                match pos {
                    Some(idx) => {
                        if write.controls_match(&wins[idx], after) {
                            return false;
                        }
                        if !write.controls_match(&wins[idx], &write.before) {
                            // 外部更新值（既非写前也非写后）→ 以刷新为准。
                            return false;
                        }
                        match self.live_window_probe(write, probe_deadline).await {
                            LiveProbe::Present(Some(info)) => {
                                let lagging = write.controls_match(&info, after);
                                patch_controlled_fields(&mut wins[idx], write.fields, &info);
                                lagging
                            }
                            LiveProbe::Absent => {
                                wins.remove(idx);
                                false
                            }
                            LiveProbe::Present(None) | LiveProbe::Unknown => {
                                // 无法确认列表滞后：刷新观察优先，覆盖层丢弃。
                                false
                            }
                        }
                    }
                    None => match self.live_window_probe(write, probe_deadline).await {
                        LiveProbe::Present(Some(info)) => {
                            let confirmed = write.controls_match(&info, after);
                            wins.push(*info);
                            confirmed
                        }
                        LiveProbe::Present(None) | LiveProbe::Unknown | LiveProbe::Absent => false,
                    },
                }
            }
        }
    }

    /// 刷新之后对单个目标做一次实时回读，用于区分滞后与外部变更。
    ///
    /// 探针共用整轮刷新的总截止时间：到点未返回的按未知处理，不据此判缺席。
    async fn live_window_probe(&self, write: &WindowWrite, deadline: Instant) -> LiveProbe {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return LiveProbe::Unknown;
        }
        let Some(comp) = self.compositor.as_ref().map(|c| c.as_dyn()) else {
            return LiveProbe::Unknown;
        };
        match tokio::time::timeout(remaining, probe_window_state(comp, &write.before.id)).await {
            Ok(probe) => probe,
            Err(_) => LiveProbe::Unknown,
        }
    }

    /// 单窗查询（复用窗口列表缓存）。
    pub async fn window_info(
        &mut self,
        native_id: &str,
    ) -> Result<WindowInfo, (agent_shell_rpc::RpcErrorCode, String)> {
        let (wins, _) = self.list_windows().await?;
        let window = wins
            .into_iter()
            .find(|w| w.id.native_id == native_id)
            .ok_or_else(|| {
                (
                    agent_shell_rpc::RpcErrorCode::NotFound,
                    format!("window not found: {native_id:?}"),
                )
            })?;
        // C-010 / C-043：列表投影缺真值的字段只是占位值，单窗详情不能把它们
        // 当窗口真实属性返回——能力缺口必须显式报错。
        if self.window_list_projection() != WindowListProjection::ALL {
            return Err((
                agent_shell_rpc::RpcErrorCode::BackendUnavailable,
                format!(
                    "window detail unavailable: current compositor backend exposes no geometry \
                     or window_type truth for {native_id:?}"
                ),
            ));
        }
        Ok(window)
    }

    /// 窗口写操作（写直通后端，确认实际结果后写入读回覆盖层）。
    ///
    /// 整个操作受单命令预算约束：后端挂死时按超时失败，不把 daemon 的请求
    /// 串行化槽位一起扣住。预算覆盖写前校验、后端写与写后回读确认；
    /// 预算外只更新内存覆盖层，不等待事件投递。
    pub async fn window_op(
        &mut self,
        native_id: &str,
        op: agent_shell_rpc::WindowOpKind,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
        let request = WindowWriteRequest {
            op,
            x,
            y,
            width: w,
            height: h,
        };
        let outcome = match tokio::time::timeout(
            self.window_op_budget,
            self.window_op_inner(native_id, request),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                return Err((
                    agent_shell_rpc::RpcErrorCode::BackendError,
                    format!(
                        "window operation {op:?} did not complete within {:?}: \
                         the compositor backend is not responding",
                        self.window_op_budget
                    ),
                ))
            }
        };
        self.record_window_write(native_id, op, outcome);
        Ok(())
    }

    async fn window_op_inner(
        &self,
        native_id: &str,
        request: WindowWriteRequest,
    ) -> Result<WindowWriteOutcome, (agent_shell_rpc::RpcErrorCode, String)> {
        use agent_shell_rpc::WindowOpKind as K;
        let comp = self.require_compositor()?;
        let de_type = self
            .compositor
            .as_ref()
            .map(|c| c.de_type())
            .unwrap_or(agent_shell_core::types::DesktopEnvironment::KDE);
        let id = agent_shell_core::types::WindowId {
            native_id: native_id.to_string(),
            de_type,
        };
        // 写前校验目标存在并取回写前基准（避免协议通道乐观发送吞掉无效 uuid）。
        let before = comp
            .list_windows()
            .await
            .map_err(map_window_backend_error)?
            .into_iter()
            .find(|win| win.id.native_id == native_id)
            .ok_or_else(|| {
                (
                    agent_shell_rpc::RpcErrorCode::NotFound,
                    format!("window not found: {native_id:?}"),
                )
            })?;
        let r = match request.op {
            K::Focus => comp.focus_window(&id).await,
            K::Move => comp.move_window(&id, request.x, request.y).await,
            K::Resize => comp.resize_window(&id, request.width, request.height).await,
            K::Minimize => comp.minimize_window(&id).await,
            K::Restore => comp.unminimize_window(&id).await,
            K::Close => comp.close_window(&id).await,
        };
        r.map_err(map_window_backend_error)?;
        match request.op {
            K::Focus => Ok(WindowWriteOutcome::Unchanged),
            K::Close => self.confirm_window_closed(comp, &id, before).await,
            _ => {
                let verify_move = self
                    .compositor
                    .as_ref()
                    .is_some_and(|backend| backend.move_readback_is_comparable());
                self.confirm_window_write(comp, &id, before, request, verify_move)
                    .await
            }
        }
    }

    /// 写后回读确认（C-040）：不把发送确认当落地，只回填实际观测到的结果。
    ///
    /// 合成器对几何/状态的落地是异步的（下一帧 commit、下一次布局），
    /// 请求成功应答不代表状态已变。在确认窗口内轮询单窗实际状态，达到请求
    /// 语义才返回确认结果；窗口内未生效与回读失败分别报错，后端报错或预算
    /// 超时仍先于覆盖层记录返回。
    async fn confirm_window_write(
        &self,
        comp: &dyn CompositorComponent,
        id: &agent_shell_core::types::WindowId,
        before: WindowInfo,
        request: WindowWriteRequest,
        verify_move: bool,
    ) -> Result<WindowWriteOutcome, (agent_shell_rpc::RpcErrorCode, String)> {
        let window = self.window_write_confirm_window;
        let started = Instant::now();
        let mut last: Option<WindowInfo> = None;
        let mut last_err: Option<String> = None;
        loop {
            match read_window_readback(comp, id).await {
                Ok(info) => {
                    if window_write_confirmed(&before, &info, request, verify_move) {
                        return Ok(WindowWriteOutcome::Confirmed {
                            before: Box::new(before),
                            after: Box::new(info),
                        });
                    }
                    last = Some(info);
                }
                Err(e) => last_err = Some(e.to_string()),
            }
            let elapsed = started.elapsed();
            if elapsed >= window {
                break;
            }
            tokio::time::sleep(WINDOW_WRITE_CONFIRM_INTERVAL.min(window - elapsed)).await;
        }
        let message = match (last, last_err) {
            (Some(info), _) => format!(
                "window operation {:?} on {:?} was acknowledged but did not take effect within {:?}: \
                 requested x={} y={} width={} height={}, observed geometry {:?} states {:?}",
                request.op,
                id.native_id,
                window,
                request.x,
                request.y,
                request.width,
                request.height,
                window_rect(&info),
                info.states
            ),
            (None, Some(err)) => format!(
                "window operation {:?} on {:?} was acknowledged but could not be confirmed \
                 within {:?}: readback failed: {err}",
                request.op, id.native_id, window
            ),
            (None, None) => format!(
                "window operation {:?} on {:?} was acknowledged but could not be confirmed \
                 within {:?}: no readback was available",
                request.op, id.native_id, window
            ),
        };
        Err((agent_shell_rpc::RpcErrorCode::BackendError, message))
    }

    /// 关闭写后确认（C-040）：后端应答只是「关闭请求已发送」——应用可能
    /// 仍在处理，窗口也仍在列表里。只有回读观测到目标确实消失才提交隐藏
    /// 覆盖层；仍在、或回读失败都如实报错，不伪造 `NotFound`。
    async fn confirm_window_closed(
        &self,
        comp: &dyn CompositorComponent,
        id: &agent_shell_core::types::WindowId,
        before: WindowInfo,
    ) -> Result<WindowWriteOutcome, (agent_shell_rpc::RpcErrorCode, String)> {
        let window = self.window_write_confirm_window;
        let started = Instant::now();
        let mut observed_present = false;
        let mut last_err: Option<String> = None;
        loop {
            match self.window_close_state(comp, id).await {
                WindowCloseState::Absent => {
                    return Ok(WindowWriteOutcome::Closed {
                        before: Box::new(before),
                    });
                }
                WindowCloseState::Present => observed_present = true,
                WindowCloseState::Unknown(err) => last_err = Some(err),
            }
            let elapsed = started.elapsed();
            if elapsed >= window {
                break;
            }
            tokio::time::sleep(WINDOW_WRITE_CONFIRM_INTERVAL.min(window - elapsed)).await;
        }
        let message = if observed_present {
            format!(
                "window operation Close on {:?} was acknowledged but did not take effect \
                 within {:?}: the window is still present after the close request",
                id.native_id, window
            )
        } else if let Some(err) = last_err {
            format!(
                "window operation Close on {:?} was acknowledged but could not be confirmed \
                 within {:?}: readback failed: {err}",
                id.native_id, window
            )
        } else {
            format!(
                "window operation Close on {:?} was acknowledged but could not be confirmed \
                 within {:?}: no readback was available",
                id.native_id, window
            )
        };
        Err((agent_shell_rpc::RpcErrorCode::BackendError, message))
    }

    /// 判断关闭目标当前是否仍在：区分真实缺席、仍存在与无法确认。
    ///
    /// 原始枚举（`window_presence`）优先于逐窗详情投影：X11 上详情读取
    /// 失败会让目标从投影列表漏掉，不能据此认定关闭成功。没有独立原始
    /// 枚举的后端按单窗读取与列表结果判断；两个通道都失败时如实报告
    /// 无法确认，不猜测缺席。
    async fn window_close_state(
        &self,
        comp: &dyn CompositorComponent,
        id: &agent_shell_core::types::WindowId,
    ) -> WindowCloseState {
        let presence_unknown = match window_presence_state(comp, id).await {
            WindowPresence::Present => return WindowCloseState::Present,
            WindowPresence::Absent => return WindowCloseState::Absent,
            WindowPresence::Unknown(reason) => reason,
        };
        match comp.get_window_info(id).await {
            Ok(_) => WindowCloseState::Present,
            Err(detail_err) => match comp.list_windows().await {
                Ok(windows) if windows.iter().any(|w| w.id.native_id == id.native_id) => {
                    WindowCloseState::Present
                }
                Ok(_) => WindowCloseState::Unknown(format!(
                    "{presence_unknown}; detail readback failed: {detail_err}"
                )),
                Err(list_err) => WindowCloseState::Unknown(format!(
                    "{presence_unknown}; detail readback failed: {detail_err}; \
                     list readback failed: {list_err}"
                )),
            },
        }
    }

    /// 记录一次已确认的写结果；`Unchanged`（focus）不改覆盖层。
    fn record_window_write(
        &mut self,
        native_id: &str,
        op: agent_shell_rpc::WindowOpKind,
        outcome: WindowWriteOutcome,
    ) {
        use agent_shell_rpc::WindowOpKind as K;
        let now = Instant::now();
        self.prune_window_writes(now);
        let (fields, before, after) = match outcome {
            WindowWriteOutcome::Unchanged => return,
            WindowWriteOutcome::Closed { before } => (WindowWriteFields::Closed, before, None),
            WindowWriteOutcome::Confirmed { before, after } => {
                let fields = match op {
                    K::Move | K::Resize => WindowWriteFields::Geometry,
                    K::Minimize | K::Restore => WindowWriteFields::States,
                    K::Close | K::Focus => return,
                };
                (fields, before, Some(after))
            }
        };
        if fields == WindowWriteFields::Closed {
            self.window_writes
                .retain(|write| write.native_id != native_id);
        } else {
            self.window_writes
                .retain(|write| !(write.native_id == native_id && write.fields == fields));
        }
        self.window_writes.push(WindowWrite {
            native_id: native_id.to_string(),
            fields,
            before,
            after,
            confirmed_at: now,
        });
    }

    fn prune_window_writes(&mut self, now: Instant) {
        self.window_writes
            .retain(|write| now.saturating_duration_since(write.confirmed_at) < CACHE_TTL);
    }

    /// 真实快照叠加未过期的写后结果，得到对外可读回的窗口视图。
    ///
    /// 快照本身始终是已观测的后端列表；写后结果只在自身 TTL 内叠加到读回
    /// 视图，不进入缓存、事件差分或快照 TTL。刷新时无法确认的覆盖层已被
    /// [`Self::reconcile_write_with_refresh`] 丢弃，所以刷新观察到的缺项或
    /// 更新值不会被旧写后值盖住；仍在覆盖层里的写结果来自尚未刷新的热
    /// 缓存，或来自已证实滞后的刷新。
    fn effective_windows(&self, now: Instant) -> Vec<WindowInfo> {
        let mut wins = self.cache.clone();
        for write in &self.window_writes {
            if now.saturating_duration_since(write.confirmed_at) >= CACHE_TTL {
                continue;
            }
            match write.fields {
                WindowWriteFields::Closed => {
                    wins.retain(|w| w.id.native_id != write.native_id);
                }
                WindowWriteFields::Geometry | WindowWriteFields::States => {
                    let Some(after) = write.after.as_deref() else {
                        continue;
                    };
                    if let Some(existing) =
                        wins.iter_mut().find(|w| w.id.native_id == write.native_id)
                    {
                        patch_controlled_fields(existing, write.fields, after);
                    } else {
                        wins.push(after.clone());
                    }
                }
            }
        }
        wins
    }

    /// doctor 输出行的异步版本：先补齐 `/Scripting` 探测证据再渲染
    /// （doctor 路径此前从不触发懒探测，桥接行恒为「未探测」）。
    pub async fn doctor_lines_async(&self) -> Vec<String> {
        match self.compositor.as_ref() {
            Some(c) => c.doctor_lines_async().await,
            None => Vec::new(),
        }
    }

    /// 工作区切换。
    pub async fn activate_workspace(
        &self,
        ws: &str,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
        let comp = self.require_compositor()?;
        let list = comp
            .list_workspaces()
            .await
            .map_err(map_window_backend_error)?;
        let target = resolve_workspace(&list, ws).ok_or_else(|| {
            (
                agent_shell_rpc::RpcErrorCode::NotFound,
                format!("workspace not found: {ws:?}"),
            )
        })?;
        comp.activate_workspace(&target.id)
            .await
            .map_err(map_window_backend_error)
    }

    /// 工作区列表（无缓存——低频操作）。返回结构化 [`WorkspaceInfo`]，
    /// 由 dispatch 层投影为协议 JSON——格式化属 CLI 渲染职责，不在此处。
    pub async fn list_workspaces(
        &self,
    ) -> Result<Vec<WorkspaceInfo>, (agent_shell_rpc::RpcErrorCode, String)> {
        let comp = self.require_compositor()?;
        comp.list_workspaces()
            .await
            .map_err(map_window_backend_error)
    }

    /// 组件健康摘要（doctor 数据源之一）。
    ///
    /// 单元错误表示「无合成器」；仅供 crate 内 doctor 数据源使用，不作为库出口。
    pub(crate) fn compositor_health(
        &self,
    ) -> Result<agent_shell_core::component::ComponentHealth, ()> {
        // health() 是 async；此处仅暴露可用性。完整 doctor 行在 dispatch 层异步收集。
        match &self.compositor {
            Some(_) => Ok(agent_shell_core::component::ComponentHealth::Healthy),
            None => Err(()),
        }
    }

    pub fn has_compositor(&self) -> bool {
        self.compositor.is_some()
    }

    /// 合成器能力真值（`info` 能力位表数据源）。无合成器时返回全 false
    /// ——能力位表与后端声明一致，不硬编码任何字段。
    pub fn compositor_capabilities(&self) -> BackendCapabilities {
        self.compositor
            .as_ref()
            .map(|c| c.as_dyn().capabilities())
            .unwrap_or_default()
    }

    /// 懒启动能力名集（事件流首次 `subscribe()` 才建立，激活前 false 非
    /// 永久不可用）。无合成器时为空——`info` 据此把对应行标 `lazy` 而非 `✗`。
    pub fn lazy_capabilities(&self) -> &'static [&'static str] {
        self.compositor
            .as_ref()
            .map(|c| c.as_dyn().lazy_capabilities())
            .unwrap_or(&[])
    }

    /// 窗口列表字段投影真值：无合成器时按全字段投影（调用方本就拿不到窗口）。
    pub fn window_list_projection(&self) -> WindowListProjection {
        self.compositor
            .as_ref()
            .map(|c| c.window_list_projection())
            .unwrap_or(WindowListProjection::ALL)
    }

    /// 合成器通道的对外报告值（doctor 合成器行与 `info` 后端字段共用）。
    ///
    /// 两处读同一函数：就绪时是后端身份，空槽时是本会话不可用——报告值不靠
    /// 调用方各自拼字符串维持一致。
    pub fn compositor_report(&self) -> &'static str {
        self.compositor
            .as_ref()
            .map(|c| c.name())
            .unwrap_or(SESSION_UNAVAILABLE)
    }

    /// 真实窗口快照是否新鲜（TTL 内）。`daemon.status` 据此决定是否报告缓存条目数。
    fn cache_is_warm_at(&self, now: Instant) -> bool {
        self.cached_at
            .is_some_and(|at| now.saturating_duration_since(at) < CACHE_TTL)
    }

    /// daemon.status 报告的窗口缓存条目数：缓存新鲜时返回条目数；冷缓存
    /// （从未填充或 TTL 已过期，窗口走合成器实时查询）返回 None——调用方
    /// 省略该字段，避免把「无缓存」误读为「0 个窗口」。
    pub fn windows_cached(&self) -> Option<usize> {
        let now = Instant::now();
        self.cache_is_warm_at(now)
            .then(|| self.effective_windows(now).len())
    }

    /// 当前事件订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.hub.subscriber_count()
    }
    /// 惰性装配事件归一化管线（首次 `events subscribe` 时调用，幂等）。
    ///
    /// 取 compositor 原始事件源 → 注入 [`EventNormalizer`](event::EventNormalizer)
    /// （共享 hub 与 ring）→ `run()`。返回：
    /// - `Ok(())`：管线已装配，或此前已装配，或无原生流后端（差分兜底）；
    /// - `Err(..)`：装配失败（KWin 脚本启动失败等），**未**置位启动标志，可重试。
    pub async fn ensure_event_pipeline(
        &mut self,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
        if self.event_pipeline_started {
            return Ok(());
        }
        let Some(compositor) = self.compositor.as_ref().map(std::sync::Arc::clone) else {
            // 无合成器（TTY/headless）：无原生事件流，订阅仍走查询差分兜底。
            return Ok(());
        };
        let resolver = window_resolver(std::sync::Arc::clone(&compositor));
        let outcome = compositor.raw_source_outcome().await;
        self.apply_assembly_outcome(resolver, outcome)
    }

    /// 根据装配结果更新管线状态（纯逻辑，可单测注入任意 outcome）。
    ///
    /// 仅 [`RawSourceOutcome::Ready`] 置位启动标志；`Failed` 返回 Err 且不置位，
    /// 使下次订阅可重试；`Unavailable`（无原生流后端）保持差分兜底。
    fn apply_assembly_outcome(
        &mut self,
        resolver: event::normalize::WindowResolver,
        outcome: RawSourceOutcome,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
        match outcome {
            RawSourceOutcome::Ready(source) => {
                Self::install_pipeline(&self.hub, &self.ring, resolver, source);
                self.event_pipeline_started = true;
                Ok(())
            }
            RawSourceOutcome::Unavailable => Ok(()),
            RawSourceOutcome::Failed(msg) => {
                Err((agent_shell_rpc::RpcErrorCode::BackendUnavailable, msg))
            }
        }
    }

    /// 装配归一化器并启动（可注入 source 的纯装配核心，便于单测）。
    fn install_pipeline(
        hub: &EventHub,
        ring: &EventRing,
        resolver: event::normalize::WindowResolver,
        source: Box<dyn event::RawSource>,
    ) {
        let mut normalizer = event::EventNormalizer::new(hub.clone())
            .with_ring(ring.clone())
            .with_resolver(resolver);
        normalizer.add_source(source);
        normalizer.run();
    }

    /// 测试辅助：剥离合成器（模拟 headless/无显示服务器会话），使事件管线
    /// 装配走「无原生流 → 查询差分兜底」的确定性成功路径，测试不依赖真实
    /// KWin 运行状态。
    #[cfg(test)]
    pub(crate) fn with_compositor_none(mut self) -> Self {
        self.compositor = None;
        self.compositor_error = None;
        self.compositor_structural = false;
        self.compositor_retry.stop();
        self
    }

    /// 验收夹具：以给定组件充当会话合成器。
    ///
    /// 只在 debug 构建编译；无图形 CI 无法建立真实桌面连接，
    /// 验收用例据此让窗口、工作区、doctor 与事件订阅走生产状态机。
    /// release 生产构建（`debug_assertions=false`）不含该路径。
    #[cfg(debug_assertions)]
    pub fn install_acceptance_compositor(
        &mut self,
        component: std::sync::Arc<dyn CompositorComponent>,
        de_type: agent_shell_core::types::DesktopEnvironment,
        event_source: event::EventSource,
    ) {
        self.install_compositor_backend(CompositorBackend::Acceptance(AcceptanceCompositor {
            component,
            de_type,
            event_source,
            doctor_lines: std::sync::Mutex::new(Vec::new()),
            raw_source: std::sync::Mutex::new(None),
            raw_source_taken: std::sync::atomic::AtomicUsize::new(0),
            move_readback_is_comparable: std::sync::atomic::AtomicBool::new(true),
        }));
    }

    /// 验收夹具：模拟「daemon 先于会话组件就绪」——输入槽启动时装配失败并
    /// 留下根因，下一次使用时装配成功（无需重启 daemon）。
    #[cfg(debug_assertions)]
    pub fn stage_input_recovery(
        &mut self,
        handle: agent_shell_input::InputComponentHandle,
        boot_reason: &str,
    ) {
        self.input = None;
        self.input_error = Some(boot_reason.to_string());
        self.input_retry = AssemblyRetry::new(ASSEMBLY_LAZY_RETRIES);
        self.pending_acceptance_input = Some(handle);
    }

    /// 验收夹具：同 [`Self::stage_input_recovery`]，用于合成器槽。
    #[cfg(debug_assertions)]
    pub fn stage_compositor_recovery(
        &mut self,
        component: std::sync::Arc<dyn CompositorComponent>,
        de_type: agent_shell_core::types::DesktopEnvironment,
        event_source: event::EventSource,
        boot_reason: &str,
    ) {
        self.compositor = None;
        self.compositor_error = Some(boot_reason.to_string());
        self.compositor_structural = false;
        self.compositor_retry = AssemblyRetry::new(ASSEMBLY_LAZY_RETRIES);
        self.pending_acceptance_compositor = Some((component, de_type, event_source));
        self.cache.clear();
        self.cached_at = None;
        self.window_writes.clear();
    }

    /// 验收夹具：把输入槽固定为装配失败并结束按需重试（判定面是固定状态，
    /// 不依赖本机能否探测到真实输入后端）。
    #[cfg(debug_assertions)]
    pub fn install_acceptance_input_unavailable(&mut self, reason: Option<&str>) {
        self.input = None;
        self.input_error = reason.map(str::to_string);
        self.input_retry.stop();
    }

    /// 验收夹具：把合成器槽固定为装配失败并结束按需重试。
    #[cfg(debug_assertions)]
    pub fn install_acceptance_compositor_unavailable(&mut self, reason: Option<&str>) {
        self.compositor = None;
        self.compositor_error = reason.map(str::to_string);
        self.compositor_structural = false;
        self.compositor_retry.stop();
    }

    /// 验收夹具：事件管线是否已由首次订阅装配。
    ///
    /// 只在 debug 构建存在。装配标志是生产状态机的一部分；验收据此断言
    /// 「订阅前未装配、订阅后已装配、再次订阅不重复装配」。
    #[cfg(debug_assertions)]
    pub fn acceptance_event_pipeline_started(&self) -> bool {
        self.event_pipeline_started
    }

    /// 验收夹具：原始事件源被管线取走的次数。
    #[cfg(debug_assertions)]
    pub fn acceptance_raw_source_taken(&self) -> usize {
        match self.compositor.as_deref() {
            Some(CompositorBackend::Acceptance(c)) => {
                c.raw_source_taken.load(std::sync::atomic::Ordering::SeqCst)
            }
            _ => 0,
        }
    }

    /// 验收夹具：替换合成器的 doctor 子行（模拟懒启动前后装载态变化）。
    #[cfg(debug_assertions)]
    pub fn set_acceptance_doctor_lines(&self, lines: Vec<String>) {
        if let Some(CompositorBackend::Acceptance(c)) = self.compositor.as_deref() {
            *c.doctor_lines.lock().unwrap_or_else(|p| p.into_inner()) = lines;
        }
    }

    /// 验收夹具：设定首次订阅时交付的原始事件源（None 保持差分兜底）。
    #[cfg(debug_assertions)]
    pub fn set_acceptance_raw_source(&self, source: Option<Box<dyn event::RawSource>>) {
        if let Some(CompositorBackend::Acceptance(c)) = self.compositor.as_deref() {
            *c.raw_source.lock().unwrap_or_else(|p| p.into_inner()) = source;
        }
    }

    /// 验收夹具：模拟 KWin 5 / X11 这类回读坐标与 move 请求不同基准的后端。
    #[cfg(debug_assertions)]
    pub fn set_acceptance_move_readback_comparable(&self, comparable: bool) {
        if let Some(CompositorBackend::Acceptance(c)) = self.compositor.as_deref() {
            c.move_readback_is_comparable
                .store(comparable, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// 用户输入 → 工作区：1 基 `number` 优先，`native_id` 次之，`name` 兜底。
///
/// `number` 与 `workspaces list` 展示对齐，故优先；`native_id` 是数据层定位
/// 键（X11 0 基 EWMH 索引 / KWin UUID），不等同于桌面名；`name` 覆盖照抄
/// 列表名的输入（Sway 下 native_id == name）。X11 下 number 与 native_id 差
/// 1，native_id 优先会把 "1" 错切到第二个桌面，故 number 必须在先。
fn resolve_workspace<'a>(list: &'a [WorkspaceInfo], ws: &str) -> Option<&'a WorkspaceInfo> {
    list.iter()
        .find(|w| w.number.to_string() == ws)
        .or_else(|| list.iter().find(|w| w.id.native_id == ws))
        .or_else(|| list.iter().find(|w| w.name == ws))
}

/// 写操作的请求参数（未使用的几何字段为 0）。
#[derive(Clone, Copy)]
struct WindowWriteRequest {
    op: agent_shell_rpc::WindowOpKind,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// 一次已确认写操作的读回覆盖层条目。
struct WindowWrite {
    native_id: String,
    /// 本次写操作可覆盖的字段：其余字段始终取真实刷新结果。
    fields: WindowWriteFields,
    /// 写前观测：用于识别真实刷新仍停留在写前值的滞后读。
    before: Box<WindowInfo>,
    /// 写后观测；`None` 表示已确认关闭。
    after: Option<Box<WindowInfo>>,
    /// 确认时间：覆盖层自己的 TTL 起点，不刷新真实快照的 `cached_at`。
    confirmed_at: Instant,
}

/// 写操作可覆盖的窗口字段集合。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowWriteFields {
    /// 移动/缩放只覆盖几何（`geometry` 与已知时的 `frame_geometry`）。
    Geometry,
    /// 最小化/还原只覆盖 `states`。
    States,
    /// 关闭只影响目标是否从读回视图消失。
    Closed,
}

impl WindowWrite {
    /// `current` 在本次写控制的字段上是否与 `expected` 一致。
    fn controls_match(&self, current: &WindowInfo, expected: &WindowInfo) -> bool {
        match self.fields {
            WindowWriteFields::Closed => false,
            WindowWriteFields::Geometry => window_rect(current) == window_rect(expected),
            WindowWriteFields::States => current.states == expected.states,
        }
    }
}

/// 后端原始枚举对目标存在性的结论。
enum WindowPresence {
    Present,
    Absent,
    Unknown(String),
}

/// 只有后端原始枚举明确回答「不在」才算权威缺席；`Ok(None)`（后端没有
/// 独立于有损详情投影的原始枚举）与读取失败都只是未知。
async fn window_presence_state(
    comp: &dyn CompositorComponent,
    id: &agent_shell_core::types::WindowId,
) -> WindowPresence {
    match comp.window_presence(id).await {
        Ok(Some(true)) => WindowPresence::Present,
        Ok(Some(false)) => WindowPresence::Absent,
        Ok(None) => {
            WindowPresence::Unknown("backend has no authoritative window enumeration".to_string())
        }
        Err(err) => WindowPresence::Unknown(format!("presence readback failed: {err}")),
    }
}

/// 刷新之后的单窗实时回读结果。
///
/// `Present(None)` 表示原始枚举确认目标存在但详情读取失败；`Unknown`
/// 表示无法确认存在、缺席或详情（含预算耗尽），不能据此判缺席。
enum LiveProbe {
    Present(Option<Box<WindowInfo>>),
    Absent,
    Unknown,
}

/// 刷新收敛的单窗探针：原始枚举优先判缺席，其余情况再读详情。
async fn probe_window_state(
    comp: &dyn CompositorComponent,
    id: &agent_shell_core::types::WindowId,
) -> LiveProbe {
    match window_presence_state(comp, id).await {
        WindowPresence::Absent => LiveProbe::Absent,
        WindowPresence::Present => match read_window_readback(comp, id).await {
            Ok(info) => LiveProbe::Present(Some(Box::new(info))),
            Err(_) => LiveProbe::Present(None),
        },
        WindowPresence::Unknown(_) => match read_window_readback(comp, id).await {
            Ok(info) => LiveProbe::Present(Some(Box::new(info))),
            Err(_) => LiveProbe::Unknown,
        },
    }
}

/// 单窗回读：后端不提供完整详情（`NotImplemented`，如 Treeland 协议无几何）
/// 时退回列表快照——状态写的确认只需 states，不因缺几何真值而失败。
async fn read_window_readback(
    comp: &dyn CompositorComponent,
    id: &agent_shell_core::types::WindowId,
) -> agent_shell_core::error::Result<WindowInfo> {
    use agent_shell_core::error::AgentShellError;
    match comp.get_window_info(id).await {
        Ok(info) => Ok(info),
        Err(AgentShellError::NotImplemented(_)) => comp
            .list_windows()
            .await?
            .into_iter()
            .find(|w| w.id == *id)
            .ok_or_else(|| {
                AgentShellError::WindowNotFound(format!("window not found: {:?}", id.native_id))
            }),
        Err(e) => Err(e),
    }
}

/// 关闭确认时目标的当前状态（区分真实缺席与读取失败）。
enum WindowCloseState {
    Absent,
    Present,
    Unknown(String),
}

/// 写操作经后端确认后的结果。
enum WindowWriteOutcome {
    Confirmed {
        before: Box<WindowInfo>,
        after: Box<WindowInfo>,
    },
    Closed {
        before: Box<WindowInfo>,
    },
    Unchanged,
}

/// 只把本次写控制的字段从 `source` 叠加到 `existing`，其余字段保留真实刷新值。
fn patch_controlled_fields(
    existing: &mut WindowInfo,
    fields: WindowWriteFields,
    source: &WindowInfo,
) {
    match fields {
        WindowWriteFields::Geometry => patch_window_geometry(existing, source),
        WindowWriteFields::States => existing.states = source.states.clone(),
        WindowWriteFields::Closed => {}
    }
}

/// 回读覆盖层只改本次写操作控制的字段，其余字段保持真实刷新的值。
fn patch_window_geometry(existing: &mut WindowInfo, after: &WindowInfo) {
    existing.geometry = after.geometry;
    if after.frame_geometry != Rect::default() {
        existing.frame_geometry = after.frame_geometry;
    }
}

/// 合成器写路径错误 → RPC 错误码。
///
/// C-043：能力缺失（`NotImplemented`）与参数语义不满足（`NotSupported`）
/// 必须与「已执行但未生效」「无法确认」区分，不得都折叠成泛化的后端错误。
fn map_window_backend_error(
    e: agent_shell_core::error::AgentShellError,
) -> (agent_shell_rpc::RpcErrorCode, String) {
    use agent_shell_core::error::AgentShellError;
    use agent_shell_rpc::RpcErrorCode;
    match e {
        AgentShellError::WindowNotFound(msg) => (RpcErrorCode::NotFound, msg),
        AgentShellError::BackendUnavailable(msg) => (RpcErrorCode::BackendUnavailable, msg),
        AgentShellError::NotImplemented(msg) => (RpcErrorCode::BackendUnavailable, msg),
        AgentShellError::NotSupported(msg) => (RpcErrorCode::InvalidParams, msg),
        AgentShellError::Permission(msg) => (RpcErrorCode::Denied, msg),
        other => (RpcErrorCode::BackendError, other.to_string()),
    }
}

/// 写后回读是否已达到请求语义（C-040）。
///
/// 回读与请求同属根坐标空间时，移动要求命中目标坐标；坐标基准不可比
/// （KWin 5 写 frameGeometry 读 geometry、X11 内容坐标相对 frame）时不能
/// 拿请求坐标判等，但必须观测到位置相对写前确有变化才能证明写生效。
/// 缩放允许合成器钳制——命中请求尺寸或相关维度确有变化即视为已生效，
/// 回填值取实际观测；最小化/还原要求目标状态到位。
fn window_write_confirmed(
    before: &WindowInfo,
    after: &WindowInfo,
    request: WindowWriteRequest,
    verify_move: bool,
) -> bool {
    use agent_shell_rpc::WindowOpKind as K;
    match request.op {
        K::Move => {
            let base = window_rect(before);
            let rect = window_rect(after);
            if verify_move {
                rect.x == request.x && rect.y == request.y
            } else {
                rect.x != base.x || rect.y != base.y
            }
        }
        K::Resize => {
            let rect = window_rect(after);
            let base = window_rect(before);
            (rect.width == request.width && rect.height == request.height)
                || rect.width != base.width
                || rect.height != base.height
        }
        K::Minimize => after.states.contains(&WindowState::Minimized),
        K::Restore => !after.states.contains(&WindowState::Minimized),
        K::Close | K::Focus => true,
    }
}

/// 回读窗口屏幕矩形：`frame_geometry` 优先，未知（default 全零）回退 `geometry`。
fn window_rect(info: &WindowInfo) -> Rect {
    if info.frame_geometry != Rect::default() {
        info.frame_geometry
    } else {
        info.geometry
    }
}

/// Hyprland / Sway / 通用 wlroots 会话装配（C-031 / C-035 / C-036）。
///
/// 命名会话优先专用 IPC；IPC 未编入或不可达时按 C-035 退回共享窗口通道并
/// 保留命名身份；通用 wlroots 只走共享通道（C-030 已排除命名会话）。
async fn assemble_wl_session(kind: WlSessionKind) -> CompositorAssembly {
    let ipc_compiled = match kind {
        WlSessionKind::Hyprland => agent_shell_compositor_hyprland::ipc_compiled(),
        WlSessionKind::Sway => agent_shell_compositor_sway::ipc_compiled(),
        WlSessionKind::Wlroots => false,
    };
    let shared_compiled = agent_shell_compositor_wlr_wayland::shared_window_compiled();
    match wl_channel_plan(kind, ipc_compiled, shared_compiled) {
        WlChannelPlan::MissingFeatures(features) => {
            CompositorAssembly::Failed(missing_features_message(&features))
        }
        WlChannelPlan::SharedOnly { reason } => {
            assemble_shared_window(kind, Some(&reason), None).await
        }
        WlChannelPlan::NativeOnly => match assemble_native_wl(kind).await {
            Ok(backend) => CompositorAssembly::Ready(backend),
            Err(reason) => CompositorAssembly::Failed(reason),
        },
        WlChannelPlan::NativeThenShared => match assemble_native_wl(kind).await {
            Ok(backend) => CompositorAssembly::Ready(backend),
            Err(native_reason) => {
                let switch_reason = format!("native IPC unavailable: {native_reason}");
                assemble_shared_window(kind, Some(&switch_reason), Some(&native_reason)).await
            }
        },
    }
}

/// 专用 IPC 装配（Hyprland / Sway）。任何探测/连接失败都视为该通道不可达，
/// 由调用方按 C-035 / C-034 决定退回共享通道或透出根因。
async fn assemble_native_wl(kind: WlSessionKind) -> Result<CompositorBackend, String> {
    match kind {
        WlSessionKind::Hyprland => {
            let deadline =
                std::time::Instant::now() + agent_shell_core::wayland_session::ASSEMBLY_BUDGET;
            let compositor =
                tokio::task::spawn_blocking(move || HyprlandCompositor::connect_until(deadline))
                    .await
                    .map_err(|e| format!("hyprland connect task failed: {e}"))?
                    .map_err(|e| format!("hyprland connect failed: {e}"))?;
            compositor
                .verify_ipc()
                .await
                .map_err(|e| format!("hyprland ipc unreachable: {e}"))?;
            Ok(CompositorBackend::Hyprland(Box::new(compositor)))
        }
        WlSessionKind::Sway => {
            let deadline =
                std::time::Instant::now() + agent_shell_core::wayland_session::ASSEMBLY_BUDGET;
            SwayCompositor::connect_until(deadline)
                .await
                .map(Box::new)
                .map(CompositorBackend::Sway)
                .map_err(|e| format!("sway connect failed: {e}"))
        }
        WlSessionKind::Wlroots => Err("generic wlroots has no dedicated IPC".to_string()),
    }
}

/// 共享窗口通道装配（C-036：命名会话与通用 wlroots 都会在装配期尝试绑定）。
/// 绑定失败必须带协议根因返回，不得装配出静默返回空列表的空槽。
async fn assemble_shared_window(
    kind: WlSessionKind,
    switch_reason: Option<&str>,
    native_failure: Option<&str>,
) -> CompositorAssembly {
    // 检测成功不代表装配期对端仍会回包：装配自身带截止时间，超时会关闭 socket
    // 回收阻塞 worker 并带根因返回，不能让 daemon 无限期等待。
    let deadline = std::time::Instant::now() + agent_shell_core::wayland_session::ASSEMBLY_BUDGET;
    let base =
        match tokio::task::spawn_blocking(move || WlrWaylandCompositor::connect_until(deadline))
            .await
        {
            Ok(Ok(base)) => base,
            Ok(Err(e)) => {
                let shared_reason = format!("shared window channel connect failed: {e}");
                return CompositorAssembly::Failed(match native_failure {
                    Some(native) => format!("{native}; {shared_reason}"),
                    None => shared_reason,
                });
            }
            Err(e) => {
                return CompositorAssembly::Failed(format!(
                    "shared window channel connect task failed: {e}"
                ))
            }
        };
    if let Some(failure) = base.window_channel_failure() {
        return CompositorAssembly::Failed(match native_failure {
            Some(native) => format!("{native}; {failure}"),
            None => failure,
        });
    }
    CompositorAssembly::Ready(CompositorBackend::Shared(Box::new(
        SharedWindowCompositor::new(base, kind, switch_reason),
    )))
}

/// GNOME Wayland 全桌面绝对定位的布局来源：同一用户会话的 DisplayConfig 只读
/// 查询（C-054）。不依赖 GNOME Shell 扩展通道。
fn gnome_desktop_layout_source() -> agent_shell_input::DesktopGeometrySource {
    agent_shell_input::DesktopGeometrySource::Layout(std::sync::Arc::new(|budget| {
        agent_shell_compositor_mutter::read_desktop_layout_within(capped_layout_read_budget(budget))
    }))
}

/// 单次生产布局读取的封顶：即使调用方给出整条操作预算，一次
/// `GetCurrentState` 也不超过 `LAYOUT_READ_BUDGET`（C-054 有界读取）。
fn capped_layout_read_budget(budget: Duration) -> Duration {
    budget.min(agent_shell_compositor_mutter::LAYOUT_READ_BUDGET)
}

/// 校验 fd 是否为真实 socket（纯函数，供单测注入）。
///
/// `/proc/self/fd/{fd}` symlink 指向进程已打开文件；`metadata` 跟随 symlink，
/// socket 报 `is_socket() == true`，非法/已关闭 fd 报 ENOENT → false。
fn fd_is_socket(fd: i32) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(format!("/proc/self/fd/{fd}"))
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// `WAYLAND_SOCKET` 是否指向真实 socket fd。
///
/// socket 激活形态（systemd user service / fd 传递）下 `WAYLAND_SOCKET` 是
/// 数字 fd；非法/非 socket fd 会经 wayland-client 传入 tokio I/O driver，在
/// 后台 worker 线程 panic（`Bad file descriptor`）致 daemon abort——该 panic
/// 不在 `degrade_wayland_failure` 降级路径上，须在装配前拦截。
fn wayland_socket_is_socket() -> bool {
    let Some(fd) = std::env::var_os("WAYLAND_SOCKET")
        .and_then(|v| v.to_str().and_then(|s| s.parse::<i32>().ok()))
    else {
        return false;
    };
    fd_is_socket(fd)
}

/// 会话是否为 Wayland（与 `backends/{gnome,dde,kde}/src/assemble.rs`、
/// `clipboard`、`displayserver/wayland/registry.rs` 同 `var_os().is_some()`
/// 口径；`WAYLAND_SOCKET` 额外校验为真实 socket fd，见 [`wayland_socket_is_socket`]）。
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || wayland_socket_is_socket()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Sandbox, TestDaemon};
    use agent_shell_core::component::ComponentHealth;

    #[test]
    fn layout_read_budget_caps_a_single_production_read() {
        let ceiling = agent_shell_compositor_mutter::LAYOUT_READ_BUDGET;
        assert_eq!(
            capped_layout_read_budget(Duration::from_secs(4)),
            ceiling,
            "a single read cannot inherit the whole operation budget"
        );
        assert_eq!(
            capped_layout_read_budget(Duration::from_millis(120)),
            Duration::from_millis(120),
            "smaller remaining budgets keep their tighter deadline"
        );
    }

    #[tokio::test]
    async fn connect_survives_without_compositor() {
        // daemon 契约：装配失败不 panic（doctor 场景需要 daemon 存活报告诊断）。
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        // 在无合成器会话/CI 环境下 has_compositor 可能为 false，但结构必须完整。
        assert_eq!(d.has_compositor(), d.compositor.is_some());
    }

    #[tokio::test]
    async fn require_compositor_errors_gracefully() {
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        if !d.has_compositor() {
            let (code, msg) = match d.require_compositor() {
                Err(e) => e,
                Ok(_) => panic!("expected error without compositor"),
            };
            assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
            assert!(msg.contains("unavailable"));
        }
    }

    /// portal 会话状态必须落沙箱：宿主 `sessions.json` 出现本次探针即隔离失效。
    #[tokio::test]
    async fn portal_sessions_live_in_sandbox() {
        use agent_shell_capture::TokenStore;

        const PROBE_TOKEN: &str = "portal-session-isolation-probe";
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        d.portal_sessions
            .save_restore_token(Some(PROBE_TOKEN.into()));

        let sandbox_sessions =
            std::fs::read_to_string(d.sandbox().state_dir().join("sessions.json"))
                .unwrap_or_default();
        assert!(
            sandbox_sessions.contains(PROBE_TOKEN),
            "沙箱内应有本次写入的会话：{sandbox_sessions:?}"
        );
        let host_sessions = crate::single_instance::state_dir().join("sessions.json");
        let host = std::fs::read_to_string(&host_sessions).unwrap_or_default();
        assert!(
            !host.contains(PROBE_TOKEN),
            "单测不得写宿主 sessions.json：{}",
            host_sessions.display()
        );
    }

    /// `capture` 的 restore_token 后端必须是沙箱会话管理器（装配期注入，非事后替换）。
    ///
    /// 无 session bus / 无后端时 `capture=None`，该通道不存在（无宿主读写面），
    /// 用例走空装配分支；桌面开发机上 capture 装配成功即真实覆盖该通道。
    #[tokio::test]
    async fn capture_token_store_lives_in_sandbox() {
        let probe = format!("capture-token-isolation-probe-{}", std::process::id());
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        let Some(store) = d.capture.as_deref().and_then(|c| c.token_store()) else {
            return;
        };
        let daemon_store: std::sync::Arc<dyn agent_shell_capture::TokenStore> =
            std::sync::Arc::clone(&d.portal_sessions) as _;
        assert!(
            std::sync::Arc::ptr_eq(&daemon_store, &store),
            "capture 的 token 后端必须是 daemon 持有的沙箱会话管理器"
        );

        store.save_restore_token(Some(probe.clone()));
        let sandbox_sessions =
            std::fs::read_to_string(d.sandbox().state_dir().join("sessions.json"))
                .unwrap_or_default();
        assert!(
            sandbox_sessions.contains(&probe),
            "capture 的 restore_token 必须落沙箱：{sandbox_sessions:?}"
        );
        let host_sessions = crate::single_instance::state_dir().join("sessions.json");
        let host = std::fs::read_to_string(&host_sessions).unwrap_or_default();
        assert!(
            !host.contains(&probe),
            "单测不得写宿主 sessions.json：{}",
            host_sessions.display()
        );
    }

    #[test]
    fn dde_event_source_maps_all_kinds() {
        use agent_shell_backend_dde::CompositorKind as K;
        assert_eq!(dde_event_source(K::Treeland), event::EventSource::Treeland);
        assert_eq!(dde_event_source(K::X11), event::EventSource::X11Generic);
    }

    #[test]
    fn dde_de_type_maps_all_kinds() {
        use agent_shell_backend_dde::CompositorKind as K;
        use agent_shell_core::types::DesktopEnvironment as DE;
        assert_eq!(dde_de_type(K::X11), DE::KDE);
        assert_eq!(dde_de_type(K::Treeland), DE::DDE);
    }

    #[test]
    fn mutter_event_source_maps_all_kinds() {
        use agent_shell_compositor_mutter::GnomePathKind as K;
        assert_eq!(mutter_event_source(K::Eval), event::EventSource::MutterEval);
        assert_eq!(
            mutter_event_source(K::Extension),
            event::EventSource::MutterExtension
        );
    }

    #[test]
    fn resolve_workspace_prefers_number_over_native_id() {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId, WorkspaceInfo};
        let ws = |number: u32, native: &str, name: &str| WorkspaceInfo {
            id: WorkspaceId {
                native_id: native.to_string(),
                de_type: DesktopEnvironment::KDE,
            },
            name: name.to_string(),
            number,
            is_active: false,
            monitor_ids: Vec::new(),
            window_ids: Vec::new(),
        };
        // X11：number 1 基、native_id 0 基，差 1。
        let x11 = vec![ws(1, "0", "桌面 1"), ws(2, "1", "桌面 2")];
        // "1" 命中 number=1 的 ws[0]（第一个桌面），而非 native_id="1" 的 ws[1]。
        assert_eq!(resolve_workspace(&x11, "1").unwrap().id.native_id, "0");
        assert_eq!(resolve_workspace(&x11, "2").unwrap().id.native_id, "1");
        // "0" 无对应 number，回退 native_id → 第一个桌面（0 基 EWMH 兜底）。
        assert_eq!(resolve_workspace(&x11, "0").unwrap().id.native_id, "0");
        // 桌面名兜底：照抄 `workspaces list` 展示的名字。
        assert_eq!(resolve_workspace(&x11, "桌面 2").unwrap().id.native_id, "1");
        // 非数字 native_id（KWin UUID）在 number 无命中时按 native_id 兜底。
        let kwin = vec![ws(1, "{uuid-1}", "桌面 1")];
        assert_eq!(
            resolve_workspace(&kwin, "{uuid-1}").unwrap().id.native_id,
            "{uuid-1}"
        );
        assert_eq!(
            resolve_workspace(&kwin, "桌面 1").unwrap().id.native_id,
            "{uuid-1}"
        );
        assert!(resolve_workspace(&kwin, "3").is_none());
    }

    #[test]
    fn fd_is_socket_rejects_bad_fds() {
        // 非法/越界 fd 必须判 false——否则会传入 tokio I/O driver 致 worker
        // 线程 panic、daemon abort（QA_FAILED 根因 ①）。
        assert!(!fd_is_socket(-1));
        assert!(!fd_is_socket(i32::MAX));
    }

    #[test]
    fn fd_is_socket_accepts_real_socket() {
        use std::os::fd::AsRawFd;
        let (a, _b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        assert!(fd_is_socket(a.as_raw_fd()));
    }

    /// 离线 bare Daemon 夹具：所有外部组件为 None，字段可逐项覆盖。
    /// Compositor 变体在 A1 下均需 I/O 装配（KWinCompositor/Treeland），
    /// 单测无法离线构造，故此处只固化 None 路径。状态目录（审计、portal 会话）
    /// 指向夹具沙箱，与 [`TestDaemon`] 同口径。
    fn bare_daemon(sandbox: &Sandbox) -> Daemon {
        Daemon {
            compositor: None,
            compositor_error: None,
            compositor_structural: false,
            compositor_retry: AssemblyRetry::new(0),
            cache: Vec::new(),
            cached_at: None,
            window_writes: Vec::new(),
            idle_timeout: Duration::from_secs(1),
            capture: None,
            input: None,
            input_error: None,
            input_retry: AssemblyRetry::new(0),
            #[cfg(debug_assertions)]
            pending_acceptance_compositor: None,
            #[cfg(debug_assertions)]
            pending_acceptance_input: None,
            portal_sessions: sandbox.portal_sessions(),
            ime_session: crate::ime_session::ImeSession::new(),
            security: sandbox.security(),
            caller_id: "*".into(),
            rootd_connect: crate::rootd_client::connector(),
            a11y: None,
            brightness: None,
            mime: None,
            bluetooth: None,
            software: None,
            peripherals: None,
            shortcut: None,
            systemd: None,
            hub: EventHub::new(),
            ring: EventRing::default(),
            subscriptions: Vec::new(),
            window_op_budget: WINDOW_OP_BUDGET,
            window_query_budget: WINDOW_QUERY_BUDGET,
            window_write_confirm_window: WINDOW_WRITE_CONFIRM_WINDOW,
            window_refresh_probe_budget: WINDOW_REFRESH_PROBE_BUDGET,
            input_budget: INPUT_COMMAND_BUDGET,
            a11y_query_budget: A11Y_QUERY_BUDGET,
            a11y_action_budget: A11Y_ACTION_BUDGET,
            event_pipeline_started: false,
        }
    }

    #[test]
    fn compositor_report_reports_unavailable_without_backend() {
        // 名称委托的 Dde 路径由 dde crate 的 name() 契约覆盖。此处固化 None
        // 路径（doctor 兜底展示名）。
        let sandbox = Sandbox::new();
        let d = bare_daemon(&sandbox);
        assert_eq!(d.compositor_report(), "unavailable in this session");
    }

    #[test]
    fn assembly_retry_budget_and_cooldown_are_bounded() {
        // 首次使用可取一次额度；冷却窗口内不重复探测；预算耗尽后不再探测。
        let mut retry = AssemblyRetry::new(2);
        assert!(retry.take(Duration::ZERO));
        assert!(!retry.take(Duration::from_secs(60)));
        assert!(retry.take(Duration::ZERO));
        assert!(!retry.take(Duration::ZERO));
    }

    #[test]
    fn assembly_retry_stop_is_terminal() {
        // 结构性空槽或已就绪：预算再大也不再探测（C-033 / 恢复后不重装）。
        let mut retry = AssemblyRetry::new(5);
        retry.stop();
        assert!(!retry.take(Duration::ZERO));
    }

    #[test]
    fn windows_cached_reports_count_when_warm_and_none_when_cold() {
        use agent_shell_core::types::{DesktopEnvironment, Rect, WindowId, WindowType};
        let sandbox = Sandbox::new();
        let mut d = bare_daemon(&sandbox);
        // 冷缓存（从未填充）→ None（daemon.status 省略该字段）。
        assert_eq!(d.windows_cached(), None);
        // 新鲜缓存 → 报告条目数。
        d.cache = vec![WindowInfo {
            id: WindowId {
                native_id: "w1".into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: "t".into(),
            app_id: "a".into(),
            pid: Some(1),
            geometry: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            frame_geometry: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            states: Vec::new(),
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }];
        d.cached_at = Some(Instant::now());
        assert_eq!(d.windows_cached(), Some(1));
        // TTL 过期 → 回落 None。
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        assert_eq!(d.windows_cached(), None);
    }

    #[tokio::test]
    async fn event_ring_replay_after_push() {
        // events --replay 数据源：push 一个真实 DesktopEvent 后 snapshot 非空。
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        assert!(d.ring.snapshot().is_empty());
        d.ring.push(event::DesktopEvent::Noop);
        let events = d.ring.snapshot();
        assert!(!events.is_empty());
        assert_eq!(events.len(), 1);
    }

    /// 假原始事件源：发一条 [`event::RawEvent::KWinWindowRemoved`]（无需 resolver
    /// 即可归一化为 `WindowClosed`），用于装配链路的可注入单测。
    struct FakeRawSource;

    impl event::RawSource for FakeRawSource {
        fn source_name(&self) -> &'static str {
            "fake-kwin"
        }
        fn source_kind(&self) -> event::EventSource {
            event::EventSource::KWinWayland
        }
        fn events(&self) -> futures::stream::BoxStream<'static, event::RawEvent> {
            use futures::{stream, StreamExt};
            stream::iter(std::iter::once(event::RawEvent::KWinWindowRemoved {
                id: "42".into(),
            }))
            .boxed()
        }
    }

    /// 空解析器：归一化 open/focus 事件时返回 `None`（本测试只走 close 路径）。
    fn noop_resolver() -> event::normalize::WindowResolver {
        std::sync::Arc::new(|_id: &str| {
            Box::pin(async { None::<agent_shell_core::types::WindowInfo> })
        })
    }

    /// 装配成功 → 归一化事件入 daemon ring（验收标准「subscribe 后 replay 返回
    /// 真实归一化事件」的装配链路覆盖）。
    #[tokio::test]
    async fn install_pipeline_feeds_normalized_events_into_ring() {
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        Daemon::install_pipeline(&d.hub, &d.ring, noop_resolver(), Box::new(FakeRawSource));
        // 等归一化 task flush。
        tokio::time::sleep(Duration::from_millis(100)).await;
        let events = d.ring.snapshot();
        assert_eq!(events.len(), 1, "装配成功应把归一化事件入 ring");
        assert!(matches!(
            events.first(),
            Some(event::DesktopEvent::WindowClosed { id, .. }) if id.native_id == "42"
        ));
    }

    /// 首启失败不置位启动标志（可重试）；成功后才置位（审查 #2 回归）。
    #[tokio::test]
    async fn failed_assembly_keeps_pipeline_retryable() {
        let mut d = TestDaemon::start(Duration::from_secs(1)).await;
        let resolver = noop_resolver();
        let err = d.apply_assembly_outcome(
            resolver.clone(),
            RawSourceOutcome::Failed("scripting not ready".into()),
        );
        assert!(err.is_err(), "装配失败必须返回错误");
        assert!(!d.event_pipeline_started, "失败不得置位启动标志");
        let ok =
            d.apply_assembly_outcome(resolver, RawSourceOutcome::Ready(Box::new(FakeRawSource)));
        assert!(ok.is_ok());
        assert!(d.event_pipeline_started, "成功应置位启动标志");
    }

    // ── 验收夹具合成器：走生产缓存 / 差分 / 写操作 / 工作区状态机 ──

    fn fake_window(native_id: &str, title: &str) -> WindowInfo {
        use agent_shell_core::types::{
            DesktopEnvironment, Rect, WindowId, WindowState, WindowType,
        };
        WindowInfo {
            id: WindowId {
                native_id: native_id.into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: title.into(),
            app_id: "fake.app".into(),
            pid: Some(4242),
            geometry: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            frame_geometry: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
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

    fn fake_workspace(number: u32, native_id: &str, name: &str) -> WorkspaceInfo {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId};
        WorkspaceInfo {
            id: WorkspaceId {
                native_id: native_id.into(),
                de_type: DesktopEnvironment::KDE,
            },
            name: name.into(),
            number,
            is_active: number == 1,
            monitor_ids: Vec::new(),
            window_ids: Vec::new(),
        }
    }

    /// 脚本化写行为：可模拟同步落地、异步延迟提交、静默 no-op、钳制与慢后端。
    #[derive(Default)]
    struct FakeWriteBehavior {
        ignore_move: bool,
        ignore_resize: bool,
        ignore_minimize: bool,
        defer_close: bool,
        clamped_resize: Option<(i32, i32)>,
        /// 移动落地耗时（按真实时钟推进，不按读取次数）；None = 同步落地。
        move_land_after: Option<Duration>,
        /// 模拟回读坐标与请求不同基准（KWin 5 / X11）时的偏移。
        move_offset: (i32, i32),
        /// X11 形态：移动只改根坐标外框，客户区相对窗框的偏移保持不变。
        move_updates_frame_only: bool,
        /// 关闭实际生效耗时（应用异步处理）；None = 同步移除。
        close_land_after: Option<Duration>,
        write_delay: Duration,
        fail_writes: Option<FakeWriteFailure>,
        /// 单窗回读通道报错（模拟回读失败）。
        fail_readbacks: bool,
        /// 已发出关闭请求（用于模拟关闭后的列表读回失败）。
        close_issued: bool,
        /// 关闭后目标详情投影失败（仍存在于原始枚举，但列表与单窗投影读不到）。
        close_omits_detail_projection: bool,
        /// 已从详情投影剔除的窗口（仍在原始枚举中）。
        projection_failed_ids: Vec<String>,
        /// 关闭后单窗与列表两个读取通道都失败。
        close_readback_fails: bool,
        /// 原始枚举读取失败（关闭确认无法判断是否缺席）。
        presence_fails: bool,
        /// 后端没有独立于有损详情投影的原始枚举（`window_presence` 返回 None）。
        presence_unavailable: bool,
        /// 关闭后原始枚举读取挂起（模拟对端保持连接却不回复）。
        presence_hang: bool,
        /// 列表读取挂起（模拟后端保持连接却持续不回复冷查询）。
        list_hang: bool,
        /// 单窗详情读取延迟（模拟多个慢探针累计到总预算）。
        info_delay: Option<Duration>,
        /// 单窗详情读取挂起（列表成功但刷新探针不返回）。
        info_hang: bool,
        /// 模拟列表投影滞后：`list_windows` 返回这份旧快照，`get_window_info` 仍读实时窗口。
        stale_list: Option<Vec<WindowInfo>>,
        pending_move: Option<PendingMove>,
        pending_close: Option<PendingClose>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FakeWriteFailure {
        Other,
        NotImplemented,
        NotSupported,
    }

    struct PendingMove {
        native_id: String,
        x: i32,
        y: i32,
        frame_only: bool,
        due: Instant,
    }

    struct PendingClose {
        native_id: String,
        due: Instant,
    }

    /// 可改窗口集 / 可观测写操作 / 可声明能力的离线合成器。
    struct FakeCompositor {
        windows: std::sync::Mutex<Vec<WindowInfo>>,
        workspaces: Vec<WorkspaceInfo>,
        capabilities: BackendCapabilities,
        lazy: &'static [&'static str],
        name: &'static str,
        operations: std::sync::Mutex<Vec<String>>,
        behavior: std::sync::Mutex<FakeWriteBehavior>,
        list_calls: std::sync::atomic::AtomicUsize,
        info_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeCompositor {
        fn new(windows: Vec<WindowInfo>) -> Self {
            Self {
                windows: std::sync::Mutex::new(windows),
                workspaces: vec![
                    fake_workspace(1, "{uuid-1}", "桌面 1"),
                    fake_workspace(2, "{uuid-2}", "桌面 2"),
                ],
                capabilities: BackendCapabilities {
                    window_management: true,
                    workspace_management: true,
                    window_events: true,
                    ..Default::default()
                },
                lazy: &["window_events", "workspace_events"],
                name: "fake-compositor",
                operations: std::sync::Mutex::new(Vec::new()),
                behavior: std::sync::Mutex::new(FakeWriteBehavior::default()),
                list_calls: std::sync::atomic::AtomicUsize::new(0),
                info_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn record(&self, op: &str, id: &str) {
            self.operations.lock().unwrap().push(format!("{op}:{id}"));
        }

        fn replace_windows(&self, windows: Vec<WindowInfo>) {
            *self.windows.lock().unwrap() = windows;
        }

        fn set_behavior(&self, configure: impl FnOnce(&mut FakeWriteBehavior)) {
            configure(&mut self.behavior.lock().unwrap());
        }

        fn write_timing(&self) -> (Duration, Option<FakeWriteFailure>) {
            let behavior = self.behavior.lock().unwrap();
            (behavior.write_delay, behavior.fail_writes)
        }

        /// 延迟落地：按真实时钟到期才更新快照（与读取次数无关）。
        fn advance_pending_move(&self) {
            let ready = {
                let mut behavior = self.behavior.lock().unwrap();
                let due = behavior
                    .pending_move
                    .as_ref()
                    .is_some_and(|pending| Instant::now() >= pending.due);
                if due {
                    behavior.pending_move.take()
                } else {
                    None
                }
            };
            if let Some(PendingMove {
                native_id,
                x,
                y,
                frame_only,
                ..
            }) = ready
            {
                let mut windows = self.windows.lock().unwrap();
                if let Some(win) = windows.iter_mut().find(|w| w.id.native_id == native_id) {
                    apply_fake_move(win, x, y, frame_only);
                }
            }
        }

        fn advance_pending_close(&self) {
            let ready = {
                let mut behavior = self.behavior.lock().unwrap();
                let due = behavior
                    .pending_close
                    .as_ref()
                    .is_some_and(|pending| Instant::now() >= pending.due);
                if due {
                    behavior.pending_close.take()
                } else {
                    None
                }
            };
            if let Some(PendingClose { native_id, .. }) = ready {
                self.windows
                    .lock()
                    .unwrap()
                    .retain(|w| w.id.native_id != native_id);
            }
        }
    }

    fn fake_write_failure(failure: FakeWriteFailure) -> agent_shell_core::error::AgentShellError {
        use agent_shell_core::error::AgentShellError;
        match failure {
            FakeWriteFailure::Other => AgentShellError::Other("simulated write failure".into()),
            FakeWriteFailure::NotImplemented => {
                AgentShellError::NotImplemented("simulated unsupported capability".into())
            }
            FakeWriteFailure::NotSupported => {
                AgentShellError::NotSupported("simulated unsupported parameters".into())
            }
        }
    }

    fn apply_fake_move(win: &mut WindowInfo, x: i32, y: i32, frame_only: bool) {
        if win.frame_geometry != agent_shell_core::types::Rect::default() {
            win.frame_geometry.x = x;
            win.frame_geometry.y = y;
        }
        if !frame_only {
            win.geometry.x = x;
            win.geometry.y = y;
        }
    }

    #[async_trait::async_trait]
    impl DesktopComponent for FakeCompositor {
        fn name(&self) -> &'static str {
            self.name
        }

        fn component_type(&self) -> agent_shell_core::component::ComponentType {
            agent_shell_core::component::ComponentType::Compositor
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn health(&self) -> ComponentHealth {
            ComponentHealth::Healthy
        }
    }

    #[async_trait::async_trait]
    impl CompositorComponent for FakeCompositor {
        fn capabilities(&self) -> BackendCapabilities {
            self.capabilities
        }

        fn lazy_capabilities(&self) -> &'static [&'static str] {
            self.lazy
        }

        async fn list_windows(&self) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.advance_pending_move();
            self.advance_pending_close();
            if self.behavior.lock().unwrap().list_hang {
                return std::future::pending::<agent_shell_core::error::Result<Vec<WindowInfo>>>()
                    .await;
            }
            let (list_readback_fails, stale_list, omitted) = {
                let behavior = self.behavior.lock().unwrap();
                (
                    behavior.fail_readbacks && behavior.close_issued,
                    behavior.stale_list.clone(),
                    behavior.projection_failed_ids.clone(),
                )
            };
            if list_readback_fails {
                return Err(agent_shell_core::error::AgentShellError::Other(
                    "simulated list readback failure".into(),
                ));
            }
            if let Some(stale) = stale_list {
                return Ok(stale);
            }
            Ok(self
                .windows
                .lock()
                .unwrap()
                .iter()
                .filter(|w| !omitted.contains(&w.id.native_id))
                .cloned()
                .collect())
        }

        async fn get_active_window(&self) -> agent_shell_core::error::Result<Option<WindowInfo>> {
            Ok(self.windows.lock().unwrap().first().cloned())
        }

        async fn focus_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("focus", &id.native_id);
            Ok(())
        }

        async fn move_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            x: i32,
            y: i32,
        ) -> agent_shell_core::error::Result<()> {
            self.record("move", &format!("{}@{x},{y}", id.native_id));
            let (delay, fail) = self.write_timing();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(failure) = fail {
                return Err(fake_write_failure(failure));
            }
            let (ignore, land_after, offset, frame_only) = {
                let behavior = self.behavior.lock().unwrap();
                (
                    behavior.ignore_move,
                    behavior.move_land_after,
                    behavior.move_offset,
                    behavior.move_updates_frame_only,
                )
            };
            if ignore {
                return Ok(());
            }
            if let Some(delay) = land_after {
                self.behavior.lock().unwrap().pending_move = Some(PendingMove {
                    native_id: id.native_id.clone(),
                    x: x + offset.0,
                    y: y + offset.1,
                    frame_only,
                    due: Instant::now() + delay,
                });
                return Ok(());
            }
            let mut windows = self.windows.lock().unwrap();
            if let Some(win) = windows.iter_mut().find(|w| w.id.native_id == id.native_id) {
                apply_fake_move(win, x + offset.0, y + offset.1, frame_only);
            }
            Ok(())
        }

        async fn resize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            w: i32,
            h: i32,
        ) -> agent_shell_core::error::Result<()> {
            self.record("resize", &format!("{}@{w}x{h}", id.native_id));
            let (delay, fail) = self.write_timing();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(failure) = fail {
                return Err(fake_write_failure(failure));
            }
            let (ignore, clamped) = {
                let behavior = self.behavior.lock().unwrap();
                (behavior.ignore_resize, behavior.clamped_resize)
            };
            if ignore {
                return Ok(());
            }
            let (width, height) = clamped.unwrap_or((w, h));
            let mut windows = self.windows.lock().unwrap();
            if let Some(win) = windows.iter_mut().find(|w| w.id.native_id == id.native_id) {
                win.geometry.width = width;
                win.geometry.height = height;
                if win.frame_geometry != agent_shell_core::types::Rect::default() {
                    win.frame_geometry.width = width;
                    win.frame_geometry.height = height;
                }
            }
            Ok(())
        }

        async fn minimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("minimize", &id.native_id);
            let (delay, fail) = self.write_timing();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(failure) = fail {
                return Err(fake_write_failure(failure));
            }
            if self.behavior.lock().unwrap().ignore_minimize {
                return Ok(());
            }
            let mut windows = self.windows.lock().unwrap();
            if let Some(win) = windows.iter_mut().find(|w| w.id.native_id == id.native_id) {
                win.states.retain(|state| {
                    *state != WindowState::Minimized && *state != WindowState::Normal
                });
                win.states.insert(0, WindowState::Minimized);
            }
            Ok(())
        }

        async fn unminimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("restore", &id.native_id);
            let (delay, fail) = self.write_timing();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(failure) = fail {
                return Err(fake_write_failure(failure));
            }
            if self.behavior.lock().unwrap().ignore_minimize {
                return Ok(());
            }
            let mut windows = self.windows.lock().unwrap();
            if let Some(win) = windows.iter_mut().find(|w| w.id.native_id == id.native_id) {
                win.states.retain(|state| *state != WindowState::Minimized);
                if win.states.is_empty() {
                    win.states.push(WindowState::Normal);
                }
            }
            Ok(())
        }

        async fn maximize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("maximize", &id.native_id);
            Ok(())
        }

        async fn close_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("close", &id.native_id);
            {
                let mut behavior = self.behavior.lock().unwrap();
                behavior.close_issued = true;
                if behavior.close_omits_detail_projection {
                    behavior.projection_failed_ids.push(id.native_id.clone());
                }
                if behavior.close_readback_fails {
                    behavior.fail_readbacks = true;
                    behavior.presence_fails = true;
                }
            }
            let (delay, fail) = self.write_timing();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(failure) = fail {
                return Err(fake_write_failure(failure));
            }
            let (defer, land_after) = {
                let behavior = self.behavior.lock().unwrap();
                (behavior.defer_close, behavior.close_land_after)
            };
            if defer {
                return Ok(());
            }
            if let Some(delay) = land_after {
                self.behavior.lock().unwrap().pending_close = Some(PendingClose {
                    native_id: id.native_id.clone(),
                    due: Instant::now() + delay,
                });
                return Ok(());
            }
            self.windows
                .lock()
                .unwrap()
                .retain(|w| w.id.native_id != id.native_id);
            Ok(())
        }

        async fn set_window_geometry(
            &self,
            id: &agent_shell_core::types::WindowId,
            geo: agent_shell_core::types::Rect,
        ) -> agent_shell_core::error::Result<()> {
            self.record(
                "geometry",
                &format!("{}@{}x{}", id.native_id, geo.width, geo.height),
            );
            Ok(())
        }

        async fn get_window_info(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<WindowInfo> {
            self.info_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.advance_pending_move();
            self.advance_pending_close();
            let (fail_readbacks, omitted, delay, hang) = {
                let behavior = self.behavior.lock().unwrap();
                (
                    behavior.fail_readbacks,
                    behavior.projection_failed_ids.contains(&id.native_id),
                    behavior.info_delay,
                    behavior.info_hang,
                )
            };
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if hang {
                return std::future::pending::<agent_shell_core::error::Result<WindowInfo>>().await;
            }
            if fail_readbacks {
                return Err(agent_shell_core::error::AgentShellError::Other(
                    "simulated readback failure".into(),
                ));
            }
            if omitted {
                return Err(agent_shell_core::error::AgentShellError::WindowNotFound(
                    id.native_id.clone(),
                ));
            }
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.id.native_id == id.native_id)
                .cloned()
                .ok_or_else(|| {
                    agent_shell_core::error::AgentShellError::WindowNotFound(id.native_id.clone())
                })
        }

        async fn window_presence(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<Option<bool>> {
            self.advance_pending_move();
            self.advance_pending_close();
            if self.behavior.lock().unwrap().presence_hang {
                return std::future::pending::<agent_shell_core::error::Result<Option<bool>>>()
                    .await;
            }
            if self.behavior.lock().unwrap().presence_fails {
                return Err(agent_shell_core::error::AgentShellError::Other(
                    "simulated presence readback failure".into(),
                ));
            }
            if self.behavior.lock().unwrap().presence_unavailable {
                return Ok(None);
            }
            Ok(Some(
                self.windows
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|w| w.id.native_id == id.native_id),
            ))
        }

        async fn list_workspaces(&self) -> agent_shell_core::error::Result<Vec<WorkspaceInfo>> {
            Ok(self.workspaces.clone())
        }

        async fn activate_workspace(
            &self,
            id: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("workspace", &id.native_id);
            Ok(())
        }

        async fn move_window_to_workspace(
            &self,
            wid: &agent_shell_core::types::WindowId,
            ws: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(
                "move-to-workspace",
                &format!("{}@{}", wid.native_id, ws.native_id),
            );
            Ok(())
        }

        async fn list_monitors(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::MonitorInfo>> {
            Ok(Vec::new())
        }

        async fn subscribe(
            &self,
        ) -> agent_shell_core::error::Result<Box<dyn agent_shell_core::event::EventStream>>
        {
            Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "fake compositor has no event stream".into(),
            ))
        }
    }

    fn install_fake_compositor(d: &mut Daemon, fake: &std::sync::Arc<FakeCompositor>) {
        d.install_acceptance_compositor(
            fake.clone(),
            agent_shell_core::types::DesktopEnvironment::KDE,
            event::EventSource::X11Generic,
        );
    }

    fn treeland_globals() -> Vec<(&'static str, u32)> {
        vec![
            ("treeland_foreign_toplevel_manager_v1", 2),
            ("treeland_window_management_v1", 1),
            ("wl_seat", 1),
        ]
    }

    /// 挂真实 `DdeCompositor`（Treeland 分支）到假 Treeland 服务端：
    /// daemon 层的读写回读与能力缺口走生产 DDE 后端实现，而不是 mock 断言。
    fn install_treeland_compositor(
        d: &mut Daemon,
        seeds: Vec<agent_shell_backend_dde::test_support::FakeToplevel>,
    ) -> agent_shell_backend_dde::test_support::FakeTreelandController {
        use agent_shell_backend_dde::test_support::fake_treeland;
        use agent_shell_backend_dde::{Compositor, DdeCompositor, DdeVersion, TreelandBindings};
        let (display, controller) = fake_treeland(treeland_globals(), seeds);
        let bindings = TreelandBindings::probe(&display).expect("probe treeland bindings");
        let compositor = DdeCompositor::with_parts(
            Compositor::Treeland {
                display_server: std::sync::Arc::new(display),
                bindings,
            },
            DdeVersion::default(),
        );
        d.install_acceptance_compositor(
            std::sync::Arc::new(compositor),
            agent_shell_core::types::DesktopEnvironment::DDE,
            event::EventSource::Treeland,
        );
        controller
    }

    #[tokio::test]
    async fn treeland_window_ops_confirm_states_through_list_snapshot() {
        // C-035 / C-043：Treeland 无单窗详情（get_window_info 恒 NotImplemented），
        // daemon 的写后确认必须退回列表快照读 states，否则 minimize/restore 必败。
        use agent_shell_backend_dde::test_support::{FakeToplevel, FakeTreelandRequest};
        use agent_shell_rpc::WindowOpKind as K;
        let mut d = TestDaemon::start(Duration::from_secs(1)).await;
        let controller = install_treeland_compositor(
            &mut d,
            vec![FakeToplevel::new(
                Some(11),
                "Editor",
                "deepin-editor",
                Some(6000),
            )],
        );
        d.window_write_confirm_window = Duration::from_millis(150);

        d.window_op("11", K::Focus, 0, 0, 0, 0)
            .await
            .expect("focus");
        d.window_op("11", K::Minimize, 0, 0, 0, 0)
            .await
            .expect("minimize");
        let (wins, _) = d.list_windows().await.expect("list after minimize");
        let info = wins
            .iter()
            .find(|w| w.id.native_id == "11")
            .expect("window after minimize");
        assert!(
            info.states.contains(&WindowState::Minimized),
            "minimize must be observable: {:?}",
            info.states
        );

        d.window_op("11", K::Restore, 0, 0, 0, 0)
            .await
            .expect("restore");
        let (wins, _) = d.list_windows().await.expect("list after restore");
        let info = wins
            .iter()
            .find(|w| w.id.native_id == "11")
            .expect("window after restore");
        assert!(
            !info.states.contains(&WindowState::Minimized),
            "restore must be observable: {:?}",
            info.states
        );

        d.window_op("11", K::Close, 0, 0, 0, 0)
            .await
            .expect("close");
        let (wins, _) = d.list_windows().await.expect("list after close");
        assert!(
            wins.iter().all(|w| w.id.native_id != "11"),
            "close must remove the window from list readback: {wins:?}"
        );

        let requests = controller.take_requests();
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, FakeTreelandRequest::Activate { .. })),
            "{requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, FakeTreelandRequest::SetMinimized { .. })),
            "{requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, FakeTreelandRequest::UnsetMinimized { .. })),
            "{requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, FakeTreelandRequest::Close { .. })),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn treeland_capability_gaps_are_reported_not_placeholders() {
        // C-035 / C-043 / TC-doctor-08：Treeland 无详情/工作区通道，daemon 的
        // windows.info、workspaces.* 与 windows.list --workspace 必须报能力不可用，
        // 不能把列表占位字段当详情或把 workspace 过滤静默解释为空集。
        use agent_shell_backend_dde::test_support::FakeToplevel;
        let mut d = TestDaemon::start(Duration::from_secs(1)).await;
        let _controller = install_treeland_compositor(
            &mut d,
            vec![FakeToplevel::new(
                Some(11),
                "Editor",
                "deepin-editor",
                Some(6000),
            )],
        );

        let (code, message) = d.window_info("11").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        assert!(
            message.contains("window detail unavailable"),
            "got: {message}"
        );

        let (code, message) = d.list_workspaces().await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        assert!(message.contains("treeland"), "got: {message}");
        let (code, message) = d.activate_workspace("1").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        assert!(message.contains("treeland"), "got: {message}");

        let resp = crate::dispatch::dispatch(
            &mut d,
            &agent_shell_rpc::Request::new(
                1,
                agent_shell_rpc::method::WINDOW_INFO,
                serde_json::json!({ "target": "11" }),
            ),
        )
        .await;
        let err = resp.error.expect("windows.info capability gap");
        assert_eq!(
            err.code,
            agent_shell_rpc::RpcErrorCode::BackendUnavailable as i32
        );
        assert!(
            err.message.contains("window detail unavailable"),
            "got: {}",
            err.message
        );

        let resp = crate::dispatch::dispatch(
            &mut d,
            &agent_shell_rpc::Request::new(
                2,
                agent_shell_rpc::method::WINDOWS_LIST,
                serde_json::json!({ "workspace": "1" }),
            ),
        )
        .await;
        let err = resp.error.expect("workspace filter capability gap");
        assert_eq!(
            err.code,
            agent_shell_rpc::RpcErrorCode::BackendUnavailable as i32
        );
        assert!(
            err.message.contains("workspace_management"),
            "got: {}",
            err.message
        );

        let resp = crate::dispatch::dispatch(
            &mut d,
            &agent_shell_rpc::Request::new(
                3,
                agent_shell_rpc::method::WINDOWS_LIST,
                serde_json::json!({}),
            ),
        )
        .await;
        assert!(
            resp.error.is_none(),
            "plain windows.list must succeed: {:?}",
            resp.error
        );
        let windows = resp
            .result
            .as_ref()
            .and_then(|r| r.get("windows"))
            .and_then(|w| w.as_array())
            .expect("windows array");
        assert!(
            windows
                .iter()
                .any(|w| w.get("native_id") == Some(&serde_json::json!("11"))),
            "{windows:?}"
        );
    }

    fn drain_events(sub: &mut event::EventSubscription) -> Vec<event::DesktopEvent> {
        let mut events = Vec::new();
        while let Some(evt) = sub.try_recv() {
            events.push(evt);
        }
        events
    }

    #[tokio::test]
    async fn fake_compositor_reports_identity_capabilities_and_doctor_lines() {
        let sandbox = Sandbox::new();
        let mut d = bare_daemon(&sandbox);
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);

        assert!(d.has_compositor());
        assert_eq!(d.compositor_report(), "fake-compositor");
        let caps = d.compositor_capabilities();
        assert!(caps.window_management && caps.workspace_management && caps.window_events);
        assert!(!caps.native_capture);
        assert_eq!(
            d.lazy_capabilities().to_vec(),
            vec!["window_events", "workspace_events"]
        );
        assert!(matches!(
            d.compositor_health(),
            Ok(ComponentHealth::Healthy)
        ));

        d.set_acceptance_doctor_lines(vec!["✓ compositor fixture".into()]);
        assert_eq!(d.doctor_lines_async().await, vec!["✓ compositor fixture"]);
    }

    #[tokio::test]
    async fn list_windows_caches_then_emits_open_and_close_diffs() {
        let d = TestDaemon::start(Duration::from_secs(1)).await;
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        let (mut daemon, _sandbox) = d.into_parts();
        install_fake_compositor(&mut daemon, &fake);

        let (wins, from_cache) = daemon.list_windows().await.expect("first list");
        assert_eq!(wins.len(), 1);
        assert!(!from_cache, "first query must hit the backend");
        assert_eq!(
            daemon.ring.snapshot().len(),
            1,
            "new window becomes WindowOpened"
        );
        assert!(matches!(
            daemon.ring.snapshot().first(),
            Some(event::DesktopEvent::WindowOpened { info, .. }) if info.id.native_id == "w-1"
        ));

        let (_, from_cache) = daemon.list_windows().await.expect("cached list");
        assert!(from_cache, "TTL window must be served from cache");
        assert_eq!(
            daemon.ring.snapshot().len(),
            1,
            "cache hit must not re-publish"
        );

        fake.replace_windows(vec![fake_window("w-2", "Two")]);
        daemon.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let (wins, from_cache) = daemon.list_windows().await.expect("changed list");
        assert_eq!(wins[0].id.native_id, "w-2");
        assert!(!from_cache);
        let events = daemon.ring.snapshot();
        assert_eq!(events.len(), 3, "one opened + one closed diff: {events:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            event::DesktopEvent::WindowOpened { info, .. } if info.id.native_id == "w-2"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
        )));

        assert_eq!(
            daemon.window_info("w-2").await.expect("known window").title,
            "Two"
        );
        let (code, msg) = daemon.window_info("missing").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::NotFound);
        assert!(msg.contains("missing"), "{msg}");
        assert_eq!(daemon.windows_cached(), Some(1));
    }

    #[tokio::test]
    async fn window_op_dispatches_every_kind_and_rejects_unknown_target() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);

        for (kind, expected) in [
            (WindowOpKind::Focus, "focus:w-1"),
            (WindowOpKind::Move, "move:w-1@10,20"),
            (WindowOpKind::Resize, "resize:w-1@300x200"),
            (WindowOpKind::Minimize, "minimize:w-1"),
            (WindowOpKind::Restore, "restore:w-1"),
            (WindowOpKind::Close, "close:w-1"),
        ] {
            d.window_op("w-1", kind, 10, 20, 300, 200)
                .await
                .unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
            assert!(
                fake.operations
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|op| op == expected),
                "{kind:?} -> {expected}"
            );
        }

        let (code, _) = d
            .window_op("missing", WindowOpKind::Focus, 0, 0, 0, 0)
            .await
            .unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::NotFound);
    }

    #[tokio::test]
    async fn window_writes_confirm_and_read_back_within_cache_ttl() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);

        let (wins, from_cache) = d.list_windows().await.expect("warm list");
        assert!(!from_cache, "first list must hit the backend");
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );

        d.window_op("w-1", WindowOpKind::Move, 100, 100, 0, 0)
            .await
            .expect("move");
        let (wins, from_cache) = d.list_windows().await.expect("list after move");
        assert!(from_cache, "write must leave the cache warm");
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 100,
                y: 100,
                width: 800,
                height: 600
            }
        );
        assert_eq!(
            wins[0].frame_geometry,
            Rect {
                x: 100,
                y: 100,
                width: 800,
                height: 600
            },
            "confirmed geometry must be visible through both fields"
        );
        assert_eq!(
            d.window_info("w-1")
                .await
                .expect("info after move")
                .geometry
                .x,
            100
        );

        d.window_op("w-1", WindowOpKind::Resize, 0, 0, 640, 480)
            .await
            .expect("resize");
        let (wins, from_cache) = d.list_windows().await.expect("list after resize");
        assert!(from_cache);
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 100,
                y: 100,
                width: 640,
                height: 480
            }
        );
        assert_eq!(
            wins[0].frame_geometry,
            Rect {
                x: 100,
                y: 100,
                width: 640,
                height: 480
            }
        );

        d.window_op("w-1", WindowOpKind::Minimize, 0, 0, 0, 0)
            .await
            .expect("minimize");
        let info = d.window_info("w-1").await.expect("info after minimize");
        assert!(info.states.contains(&WindowState::Minimized));
        assert!(!info.states.contains(&WindowState::Normal));

        d.window_op("w-1", WindowOpKind::Restore, 0, 0, 0, 0)
            .await
            .expect("restore");
        let info = d.window_info("w-1").await.expect("info after restore");
        assert!(!info.states.contains(&WindowState::Minimized));
        assert!(info.states.contains(&WindowState::Normal));

        // 聚焦没有可回填的缓存字段，也不得破坏已有的几何/状态。
        d.window_op("w-1", WindowOpKind::Focus, 0, 0, 0, 0)
            .await
            .expect("focus");
        let info = d.window_info("w-1").await.expect("info after focus");
        assert_eq!(
            info.geometry,
            Rect {
                x: 100,
                y: 100,
                width: 640,
                height: 480
            }
        );
        assert!(info.states.contains(&WindowState::Normal));
    }

    #[tokio::test]
    async fn move_ack_without_displacement_is_rejected() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.ignore_move = true);
        d.window_write_confirm_window = Duration::from_millis(150);
        d.list_windows().await.expect("warm list");

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Move, 100, 100, 0, 0)
            .await
            .expect_err("acknowledged move without displacement must fail");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        assert!(msg.contains("x=100"), "{msg}");
        assert!(
            d.window_writes.is_empty(),
            "failed confirmation must not record an overlay"
        );

        let info = d
            .window_info("w-1")
            .await
            .expect("info after rejected move");
        assert_eq!(
            info.geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );
        assert_eq!(info.frame_geometry, info.geometry);
    }

    #[tokio::test]
    async fn resize_backfill_uses_observed_clamped_geometry() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.clamped_resize = Some((300, 200)));
        d.list_windows().await.expect("warm list");

        d.window_op("w-1", WindowOpKind::Resize, 0, 0, 100, 100)
            .await
            .expect("clamped resize is a valid success");

        let info = d
            .window_info("w-1")
            .await
            .expect("info after clamped resize");
        assert_eq!(info.geometry.width, 300, "observed clamped width");
        assert_eq!(info.geometry.height, 200, "observed clamped height");
        assert_eq!(info.frame_geometry.width, 300);
        assert_eq!(info.frame_geometry.height, 200);
    }

    #[tokio::test]
    async fn resize_ack_without_size_change_is_rejected() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.ignore_resize = true);
        d.window_write_confirm_window = Duration::from_millis(150);
        d.list_windows().await.expect("warm list");

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Resize, 0, 0, 640, 480)
            .await
            .expect_err("resize ack without size change must fail");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        assert!(d.window_writes.is_empty());
        let info = d
            .window_info("w-1")
            .await
            .expect("info after rejected resize");
        assert_eq!(info.geometry.width, 800);
        assert_eq!(info.geometry.height, 600);
    }

    #[tokio::test]
    async fn delayed_move_lands_within_confirmation_window() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| {
            behavior.move_land_after = Some(Duration::from_millis(300));
        });
        d.list_windows().await.expect("warm list");

        let started = Instant::now();
        d.window_op("w-1", WindowOpKind::Move, 320, 240, 0, 0)
            .await
            .expect("move must wait for the compositor to commit");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "confirmation must wait for the compositor's real landing delay, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "confirmation must return once the move lands, elapsed {:?}",
            started.elapsed()
        );
        let reads = fake.info_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            reads >= 2,
            "confirmation must retry until the move lands, got {reads} readbacks"
        );

        let (wins, from_cache) = d.list_windows().await.expect("immediate readback");
        assert!(from_cache, "raw snapshot is still warm");
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 320,
                y: 240,
                width: 800,
                height: 600
            }
        );
        assert_eq!(wins[0].frame_geometry, wins[0].geometry);
    }

    #[tokio::test]
    async fn minimize_restore_ack_without_state_change_is_rejected() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.ignore_minimize = true);
        d.window_write_confirm_window = Duration::from_millis(150);
        d.list_windows().await.expect("warm list");

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Minimize, 0, 0, 0, 0)
            .await
            .expect_err("minimize ack without state change must fail");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        let info = d.window_info("w-1").await.expect("info");
        assert!(!info.states.contains(&WindowState::Minimized));
        assert!(d.window_writes.is_empty());

        fake.set_behavior(|behavior| behavior.ignore_minimize = false);
        d.window_op("w-1", WindowOpKind::Minimize, 0, 0, 0, 0)
            .await
            .expect("minimize");
        fake.set_behavior(|behavior| behavior.ignore_minimize = true);
        let (code, _) = d
            .window_op("w-1", WindowOpKind::Restore, 0, 0, 0, 0)
            .await
            .expect_err("restore ack without state change must fail");
        assert_eq!(code, RpcErrorCode::BackendError);
        let info = d.window_info("w-1").await.expect("info");
        assert!(
            info.states.contains(&WindowState::Minimized),
            "the previously confirmed state must remain visible"
        );
    }

    #[tokio::test]
    async fn move_backfill_survives_snapshot_ttl_boundary_without_extending_other_windows() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);

        let (_, from_cache) = d.list_windows().await.expect("warm list");
        assert!(!from_cache);
        let snapshot_at = d.cached_at.expect("snapshot timestamp");

        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move");
        assert_eq!(
            d.cached_at,
            Some(snapshot_at),
            "write must not refresh the real snapshot timestamp"
        );

        // 可控时钟：真实快照刚过 TTL，写后覆盖层仍新鲜。列表投影对目标仍
        // 返回滞后值，而单窗实时回读已是写后值、其他窗口已有新值——用实时
        // 回读判定列表滞后，两者按各自的真值返回。
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let mut moved_target = fake_window("w-1", "One");
        moved_target.geometry = Rect {
            x: 200,
            y: 100,
            width: 800,
            height: 600,
        };
        moved_target.frame_geometry = moved_target.geometry;
        let mut stale_target = fake_window("w-1", "One");
        stale_target.geometry = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        stale_target.frame_geometry = stale_target.geometry;
        let mut moved_other = fake_window("w-2", "Two");
        moved_other.geometry = Rect {
            x: 50,
            y: 60,
            width: 800,
            height: 600,
        };
        moved_other.frame_geometry = moved_other.geometry;
        fake.replace_windows(vec![moved_target, moved_other.clone()]);
        fake.set_behavior(|behavior| {
            behavior.stale_list = Some(vec![stale_target, moved_other]);
        });

        let (wins, from_cache) = d.list_windows().await.expect("first read across TTL");
        assert!(
            !from_cache,
            "expired snapshot must trigger a backend refresh"
        );
        let w1 = wins.iter().find(|w| w.id.native_id == "w-1").expect("w-1");
        assert_eq!(
            w1.geometry,
            Rect {
                x: 200,
                y: 100,
                width: 800,
                height: 600
            }
        );
        assert_eq!(w1.frame_geometry, w1.geometry);
        let w2 = wins.iter().find(|w| w.id.native_id == "w-2").expect("w-2");
        assert_eq!(
            w2.geometry,
            Rect {
                x: 50,
                y: 60,
                width: 800,
                height: 600
            },
            "other windows must use the refreshed backend snapshot"
        );
        assert_eq!(
            d.window_writes.len(),
            1,
            "live readback confirms the write is still in effect; overlay stays for repeat lag"
        );
    }

    #[tokio::test]
    async fn move_overlay_does_not_resurrect_externally_closed_window_on_refresh() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move");

        // 写后用户在桌面外部关闭了 w-1；下一次真实刷新观察到它已消失。
        fake.replace_windows(vec![fake_window("w-2", "Two")]);
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));

        let (wins, from_cache) = d
            .list_windows()
            .await
            .expect("refresh after external close");
        assert!(!from_cache);
        assert_eq!(wins.len(), 1, "overlay must not resurrect closed window");
        assert_eq!(wins[0].id.native_id, "w-2");
        let (code, _) = d
            .window_info("w-1")
            .await
            .expect_err("externally closed window must report NotFound");
        assert_eq!(code, RpcErrorCode::NotFound);
        let delivered = drain_events(&mut sub);
        assert!(
            delivered.iter().any(|e| matches!(
                e,
                event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
            )),
            "real refresh still emits WindowClosed: {delivered:?}"
        );
    }

    #[tokio::test]
    async fn move_overlay_preserves_updated_title_and_yields_to_external_move_on_refresh() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "Old Title")]));
        install_fake_compositor(&mut d, &fake);

        d.list_windows().await.expect("warm list");
        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move");

        // 场景 A：真实刷新带来外部更名，列表几何仍滞后于写前值，但单窗实时
        // 回读已是写后位置——保留新标题，只由实时回读纠正控制字段。
        let mut renamed_live = fake_window("w-1", "New Title");
        renamed_live.geometry = Rect {
            x: 200,
            y: 100,
            width: 800,
            height: 600,
        };
        renamed_live.frame_geometry = renamed_live.geometry;
        let mut renamed_lagging = fake_window("w-1", "New Title");
        renamed_lagging.geometry = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        renamed_lagging.frame_geometry = renamed_lagging.geometry;
        fake.replace_windows(vec![renamed_live]);
        fake.set_behavior(|behavior| {
            behavior.stale_list = Some(vec![renamed_lagging]);
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));

        let (wins, from_cache) = d.list_windows().await.expect("refresh after rename");
        assert!(!from_cache);
        assert_eq!(
            wins[0].title, "New Title",
            "geometry overlay must not clobber refreshed title"
        );
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 200,
                y: 100,
                width: 800,
                height: 600
            }
        );
        assert_eq!(
            d.window_writes.len(),
            1,
            "live readback confirms the move; overlay stays for repeat lag"
        );

        // 场景 B：真实刷新观察到外部已把窗口移到第三个位置——以真实刷新为准，
        // 不得读回陈旧移动结果。
        let mut moved_externally = fake_window("w-1", "New Title 2");
        moved_externally.geometry = Rect {
            x: 500,
            y: 400,
            width: 800,
            height: 600,
        };
        moved_externally.frame_geometry = moved_externally.geometry;
        fake.replace_windows(vec![moved_externally]);
        fake.set_behavior(|behavior| behavior.stale_list = None);
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));

        let (wins, from_cache) = d.list_windows().await.expect("refresh after external move");
        assert!(!from_cache);
        assert_eq!(wins[0].title, "New Title 2");
        assert_eq!(
            wins[0].geometry,
            Rect {
                x: 500,
                y: 400,
                width: 800,
                height: 600
            },
            "stale move overlay must yield to newer geometry from real refresh"
        );
        assert!(
            d.window_writes.is_empty(),
            "superseded overlay must be dropped on refresh"
        );
    }

    #[tokio::test]
    async fn move_overlay_yields_to_external_move_back_to_pre_write_position() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);

        let (wins, _) = d.list_windows().await.expect("warm list");
        let origin = wins[0].geometry;
        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move away");

        // A→B→A：外部把窗口移回写前位置，第一条真实刷新观察到的正是 A。
        // 写前值不能当作滞后的充分条件——实时回读也是 A，必须让位给刷新。
        fake.replace_windows(vec![fake_window("w-1", "One")]);
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let (wins, from_cache) = d.list_windows().await.expect("refresh after move back");
        assert!(!from_cache);
        assert_eq!(
            wins[0].geometry, origin,
            "external move back to pre-write position must not be overwritten by stale overlay"
        );
        assert!(
            d.window_writes.is_empty(),
            "move-back must drop the overlay instead of reporting the old target"
        );
        let info = d.window_info("w-1").await.expect("info after move back");
        assert_eq!(info.geometry, origin);
    }

    #[tokio::test]
    async fn non_comparable_move_requires_observed_change_and_rejects_noop_or_readback_failure() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        // X11 形态：客户区坐标相对窗框，移动整个窗框时客户区偏移不变，
        // 只有外框的根坐标变化。
        let mut window = fake_window("w-1", "One");
        window.geometry = Rect {
            x: 12,
            y: 34,
            width: 800,
            height: 600,
        };
        window.frame_geometry = Rect {
            x: 0,
            y: 0,
            width: 824,
            height: 634,
        };
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![window]));
        install_fake_compositor(&mut d, &fake);
        d.set_acceptance_move_readback_comparable(false);
        d.window_write_confirm_window = Duration::from_millis(150);
        fake.set_behavior(|behavior| {
            behavior.move_updates_frame_only = true;
            behavior.move_offset = (12, 34);
        });
        d.list_windows().await.expect("warm list");

        // 1. 窗框已移动且客户区偏移不变：根坐标外框发生变化即成功，回填
        // 实际观测到的外框根坐标（含偏移），不把请求坐标当结果。
        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("moved frame with unchanged client offset must succeed");
        let info = d
            .window_info("w-1")
            .await
            .expect("readback after frame move");
        assert_eq!(
            info.frame_geometry,
            Rect {
                x: 212,
                y: 134,
                width: 824,
                height: 634
            },
            "must backfill observed root frame coordinates, not requested ones"
        );
        assert_eq!(
            info.geometry,
            Rect {
                x: 12,
                y: 34,
                width: 800,
                height: 600
            },
            "client offset inside the frame stays unchanged"
        );

        // 2. 窗框与客户区都未动（静默 no-op）：必须拒绝，不得误报成功。
        fake.set_behavior(|behavior| {
            behavior.move_offset = (0, 0);
            behavior.ignore_move = true;
        });
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Move, 400, 300, 0, 0)
            .await
            .expect_err("non-comparable no-op must be rejected");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        let info = d
            .window_info("w-1")
            .await
            .expect("still at previous position");
        assert_eq!(info.frame_geometry.x, 212);
        assert_eq!(info.frame_geometry.y, 134);
        assert_eq!(info.geometry.x, 12);
        assert_eq!(info.geometry.y, 34);

        // 3. 不可比后端全部回读失败：无法确认落点——必须报错，不得返回 Ok(Unchanged)。
        fake.set_behavior(|behavior| {
            behavior.ignore_move = false;
            behavior.fail_readbacks = true;
        });
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Move, 500, 400, 0, 0)
            .await
            .expect_err("all readbacks failing must not succeed");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(
            msg.contains("could not be confirmed") && msg.contains("readback failed"),
            "must distinguish readback failure from confirmed no-op: {msg}"
        );
    }

    #[tokio::test]
    async fn window_op_distinguishes_capability_gap_parameter_error_and_unconfirmed_write() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        d.window_write_confirm_window = Duration::from_millis(150);
        d.list_windows().await.expect("warm list");

        // 能力缺失（NotImplemented）→ BackendUnavailable，不与参数错误或执行未生效混同。
        fake.set_behavior(|behavior| {
            behavior.fail_writes = Some(FakeWriteFailure::NotImplemented);
        });
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Resize, 0, 0, 640, 480)
            .await
            .expect_err("capability gap");
        assert_eq!(code, RpcErrorCode::BackendUnavailable);
        assert!(msg.contains("unsupported capability"), "{msg}");

        // 参数语义不满足（NotSupported）→ InvalidParams。
        fake.set_behavior(|behavior| {
            behavior.fail_writes = Some(FakeWriteFailure::NotSupported);
        });
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Resize, 0, 0, 640, 480)
            .await
            .expect_err("parameter semantic gap");
        assert_eq!(code, RpcErrorCode::InvalidParams);
        assert!(msg.contains("unsupported parameters"), "{msg}");

        // 回读失败（无法确认）→ BackendError 且消息标明 could not be confirmed。
        fake.set_behavior(|behavior| {
            behavior.fail_writes = None;
            behavior.fail_readbacks = true;
        });
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Move, 100, 100, 0, 0)
            .await
            .expect_err("readback failure");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("could not be confirmed"), "{msg}");
        assert!(!msg.contains("did not take effect"), "{msg}");
    }

    #[tokio::test]
    async fn cold_write_does_not_extend_other_windows_snapshot_age() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        assert_eq!(d.windows_cached(), None);

        d.window_op("w-1", WindowOpKind::Move, 320, 240, 0, 0)
            .await
            .expect("move on cold cache");
        assert_eq!(
            d.cached_at, None,
            "cold write must not fabricate a snapshot timestamp"
        );
        assert_eq!(d.windows_cached(), None);

        let mut moved_other = fake_window("w-2", "Two");
        moved_other.geometry = Rect {
            x: 50,
            y: 60,
            width: 800,
            height: 600,
        };
        moved_other.frame_geometry = moved_other.geometry;
        let mut moved_target = fake_window("w-1", "One");
        moved_target.geometry = Rect {
            x: 320,
            y: 240,
            width: 800,
            height: 600,
        };
        moved_target.frame_geometry = moved_target.geometry;
        // 列表投影对目标仍返回写前快照；单窗实时回读已是写后值。
        fake.replace_windows(vec![moved_target, moved_other.clone()]);
        fake.set_behavior(|behavior| {
            behavior.stale_list = Some(vec![fake_window("w-1", "One"), moved_other]);
        });

        let (wins, from_cache) = d.list_windows().await.expect("first read after cold write");
        assert!(!from_cache, "cold snapshot must still query the backend");
        let w1 = wins.iter().find(|w| w.id.native_id == "w-1").expect("w-1");
        assert_eq!(
            w1.geometry,
            Rect {
                x: 320,
                y: 240,
                width: 800,
                height: 600
            },
            "live readback must correct a lagging list snapshot"
        );
        let w2 = wins.iter().find(|w| w.id.native_id == "w-2").expect("w-2");
        assert_eq!(
            w2.geometry,
            Rect {
                x: 50,
                y: 60,
                width: 800,
                height: 600
            },
            "other windows must not be frozen at the write time"
        );
    }

    #[tokio::test]
    async fn close_not_effective_yet_keeps_window_visible_and_reports_error() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        // 关闭请求已应答但应用尚未处理：后端仍报告窗口存在。
        fake.set_behavior(|behavior| behavior.defer_close = true);
        d.window_write_confirm_window = Duration::from_millis(150);

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("close that has not landed must not report success");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        assert!(msg.contains("still present"), "{msg}");
        assert!(
            d.window_writes.is_empty(),
            "unconfirmed close must not hide the window"
        );

        let (wins, from_cache) = d
            .list_windows()
            .await
            .expect("list after unconfirmed close");
        assert!(from_cache);
        assert_eq!(wins.len(), 2, "window must remain visible: {wins:?}");
        let info = d
            .window_info("w-1")
            .await
            .expect("unclosed window must still be readable");
        assert_eq!(info.id.native_id, "w-1");
        assert!(drain_events(&mut sub).is_empty());
    }

    #[tokio::test]
    async fn close_presence_hang_times_out_without_overlay_and_next_rpc_returns() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| {
            behavior.defer_close = true;
            behavior.presence_hang = true;
        });
        d.window_op_budget = Duration::from_millis(150);
        d.window_write_confirm_window = Duration::from_secs(1);

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        let started = Instant::now();
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("close confirmation hang must hit the command budget");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not complete within"), "{msg}");
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "command budget must fire while presence read hangs, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            d.window_writes.is_empty(),
            "a timed-out close must not write a hidden overlay"
        );

        let info = tokio::time::timeout(Duration::from_millis(500), d.window_info("w-1"))
            .await
            .expect("next RPC must still return")
            .expect("timed-out close must leave the window readable");
        assert_eq!(info.id.native_id, "w-1");
        let (wins, from_cache) = d.list_windows().await.expect("list after timeout");
        assert!(from_cache);
        assert_eq!(wins.len(), 2, "window must remain visible: {wins:?}");
        assert!(drain_events(&mut sub).is_empty());

        fake.set_behavior(|behavior| {
            behavior.presence_hang = false;
            behavior.defer_close = false;
        });
        d.window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect("close after recovery");
        let (wins, _) = d.list_windows().await.expect("list after recovery");
        assert!(
            wins.iter().all(|w| w.id.native_id != "w-1"),
            "recovered presence must confirm the close: {wins:?}"
        );
    }

    /// 后端对冷窗口列表查询不回复时：查询按预算返回 BackendError、不写缓存；
    /// 后续独立 RPC 仍能返回；后端恢复后冷查询重新可读。
    #[tokio::test]
    async fn cold_list_hang_times_out_without_cache_and_recovers() {
        use agent_shell_rpc::RpcErrorCode;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.list_hang = true);
        d.window_query_budget = Duration::from_millis(150);
        assert!(d.cached_at.is_none(), "freshly installed backend is cold");

        let started = Instant::now();
        let (code, msg) = d
            .list_windows()
            .await
            .expect_err("cold query must hit the query budget when the backend hangs");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not complete within"), "{msg}");
        assert!(msg.contains("windows.list"), "{msg}");
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "query budget must fire while the backend hangs, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            d.cached_at.is_none(),
            "timed-out query must not write the window cache"
        );
        assert_eq!(d.windows_cached(), None);

        // 后续独立 RPC 不依赖窗口列表，仍须返回。
        let workspaces = tokio::time::timeout(Duration::from_millis(500), d.list_workspaces())
            .await
            .expect("next RPC must still return")
            .expect("workspaces");
        assert_eq!(workspaces.len(), 2);

        // 冷 info 走同一列表查询，也须在预算内返回而不是卡住。
        let info_started = Instant::now();
        let (code, msg) = d
            .window_info("w-1")
            .await
            .expect_err("cold info must also hit the query budget");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not complete within"), "{msg}");
        assert!(
            info_started.elapsed() < Duration::from_millis(800),
            "cold info must return within the query budget, elapsed {:?}",
            info_started.elapsed()
        );

        // 后端恢复后，冷查询读到目标，info 随即返回该窗口。
        fake.set_behavior(|behavior| behavior.list_hang = false);
        let (wins, from_cache) = d.list_windows().await.expect("recovered cold list");
        assert!(!from_cache, "timed-out query must not leave a warm cache");
        assert!(
            wins.iter().any(|w| w.id.native_id == "w-1"),
            "recovered list must contain the target: {wins:?}"
        );
        let info = d.window_info("w-1").await.expect("recovered info");
        assert_eq!(info.id.native_id, "w-1");
    }

    #[tokio::test]
    async fn confirmed_close_hides_window_immediately_and_emits_closed_once_on_refresh() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        // 应用在 300ms 后处理完关闭请求（旧 150ms 窗口会误判为失败）。
        fake.set_behavior(|behavior| {
            behavior.close_land_after = Some(Duration::from_millis(300));
        });

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);
        assert_eq!(d.ring.snapshot().len(), 2);

        let started = Instant::now();
        d.window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect("close");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "close must wait for the backend to actually remove the window, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            drain_events(&mut sub).is_empty(),
            "close write itself must not publish"
        );
        assert_eq!(d.ring.snapshot().len(), 2);

        let (wins, from_cache) = d.list_windows().await.expect("list after close");
        assert!(
            from_cache,
            "close must hide the window without waiting for TTL"
        );
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id.native_id, "w-2");
        assert_eq!(d.windows_cached(), Some(1));
        let (code, _) = d.window_info("w-1").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::NotFound);
        assert!(drain_events(&mut sub).is_empty());
        assert_eq!(d.ring.snapshot().len(), 2);

        // 真实刷新确认窗口已不在后端，按快照差分发出一次 WindowClosed。
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let (wins, from_cache) = d.list_windows().await.expect("refresh after backend close");
        assert!(!from_cache);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id.native_id, "w-2");

        let delivered = drain_events(&mut sub);
        let closed: Vec<_> = delivered
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
                )
            })
            .collect();
        assert_eq!(
            closed.len(),
            1,
            "subscriber sees exactly one closed: {delivered:?}"
        );
        assert_eq!(delivered.len(), 1, "no extra events: {delivered:?}");

        let replayed = d.replay_events(&event::EventFilter::all()).await;
        let replayed_closed = replayed
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
                )
            })
            .count();
        assert_eq!(replayed_closed, 1, "replay sees exactly one WindowClosed");
        assert!(
            d.ring
                .snapshot()
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
                    )
                })
                .count()
                == 1,
            "replay refresh must not duplicate the closed event"
        );
    }

    #[tokio::test]
    async fn close_readback_failure_is_not_reported_as_closed() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        // 关闭后原始枚举与详情/列表两个读取通道都失败：无法确认是否缺席。
        fake.set_behavior(|behavior| behavior.close_readback_fails = true);
        d.window_write_confirm_window = Duration::from_millis(150);
        d.list_windows().await.expect("warm list");

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("unverifiable close must not report success");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(
            msg.contains("could not be confirmed") && msg.contains("readback failed"),
            "{msg}"
        );
        assert!(d.window_writes.is_empty());
        let info = d
            .window_info("w-1")
            .await
            .expect("window must not be reported as closed");
        assert_eq!(info.id.native_id, "w-1");
    }

    #[tokio::test]
    async fn close_detail_projection_failure_does_not_report_closed() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        // 原始枚举仍含 w-1、应用尚未关闭它，但逐窗投影失败：列表会漏掉
        // 目标，单窗投影查不到（旧实现会把它误判成 WindowNotFound/已关闭）。
        fake.set_behavior(|behavior| {
            behavior.defer_close = true;
            behavior.close_omits_detail_projection = true;
        });
        d.window_write_confirm_window = Duration::from_millis(150);

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("detail projection failure must not be reported as closed");
        assert!(
            matches!(
                fake.get_window_info(&agent_shell_core::types::WindowId {
                    native_id: "w-1".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                })
                .await,
                Err(agent_shell_core::error::AgentShellError::WindowNotFound(_))
            ),
            "fixture must reproduce the projected-lookup WindowNotFound"
        );
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not take effect"), "{msg}");
        assert!(msg.contains("still present"), "{msg}");
        assert!(d.window_writes.is_empty());
        let (wins, from_cache) = d.list_windows().await.expect("list after failed close");
        assert!(from_cache, "warm cache must remain the readback source");
        assert_eq!(wins.len(), 2);
        assert!(wins.iter().any(|w| w.id.native_id == "w-1"));
        let info = d
            .window_info("w-1")
            .await
            .expect("still-open window must not be hidden");
        assert_eq!(info.id.native_id, "w-1");
        assert!(drain_events(&mut sub).is_empty());
    }

    /// 后端原始枚举返回 `None`（未知）且目标仍存活时：不得把关闭确认成功，
    /// 也不得写隐藏覆盖层或隐藏窗口。
    #[tokio::test]
    async fn none_presence_live_target_does_not_confirm_close_or_hide_window() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        // KWin X11 枚举无效/缺失形态：window_presence 返回 None（Unknown），
        // 关闭请求已应答但目标仍存活。
        fake.set_behavior(|behavior| {
            behavior.defer_close = true;
            behavior.presence_unavailable = true;
        });
        d.window_write_confirm_window = Duration::from_millis(150);

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("unknown presence must not confirm close");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("still present"), "{msg}");
        assert!(
            d.window_writes.is_empty(),
            "unknown presence must not write a hidden close overlay"
        );
        let (wins, from_cache) = d.list_windows().await.expect("list after failed close");
        assert!(from_cache);
        assert_eq!(wins.len(), 2, "window must stay visible: {wins:?}");
        assert!(drain_events(&mut sub).is_empty());
    }

    /// 无权威原始枚举的 `Ok(None)` 后端：详情投影漏项不能让关闭确认记成
    /// 已关闭或写入隐藏覆盖层。
    #[tokio::test]
    async fn none_presence_close_omission_is_not_recorded_as_closed() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        // Wayland 投影形态：关闭请求已发、应用未关闭，详情投影漏掉目标，
        // 后端又没有独立原始枚举可权威回答缺席。
        fake.set_behavior(|behavior| {
            behavior.defer_close = true;
            behavior.presence_unavailable = true;
            behavior.close_omits_detail_projection = true;
        });
        d.window_write_confirm_window = Duration::from_millis(150);

        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect_err("omitted detail without authoritative absence must not confirm close");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(
            msg.contains("could not be confirmed") && msg.contains("readback failed"),
            "unconfirmable omission must not be reported as a landed close: {msg}"
        );
        assert!(
            d.window_writes.is_empty(),
            "no authoritative absence means no close overlay"
        );
        let (wins, from_cache) = d.list_windows().await.expect("list after failed close");
        assert!(from_cache);
        assert_eq!(wins.len(), 2, "window must stay visible: {wins:?}");
        let info = d.window_info("w-1").await.expect("window stays readable");
        assert_eq!(info.id.native_id, "w-1");
        assert!(
            drain_events(&mut sub).is_empty(),
            "failed close confirmation must not emit a close event"
        );
    }

    /// 无权威原始枚举时，刷新探针的详情漏项不能被当成缺席：刷新条目保留，
    /// 不发错误关闭差分；无法确认滞后时以刷新观察为准，丢弃写后覆盖层。
    #[tokio::test]
    async fn none_presence_refresh_omission_does_not_delete_window_or_emit_closed() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move");

        // 刷新列表仍是写前几何；后端没有权威枚举，详情投影漏掉目标。
        // 旧实现把 WindowNotFound 当缺席，会删掉条目并发 WindowClosed。
        fake.set_behavior(|behavior| {
            behavior.presence_unavailable = true;
            behavior.stale_list = Some(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
            behavior.projection_failed_ids.push("w-1".into());
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));

        let (wins, from_cache) = d.list_windows().await.expect("refresh with omitted detail");
        assert!(!from_cache);
        let w1 = wins
            .iter()
            .find(|w| w.id.native_id == "w-1")
            .expect("omitted detail must not delete the refreshed entry");
        assert_eq!(
            w1.geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "an unconfirmed probe must follow the refresh observation"
        );
        assert_eq!(wins.len(), 2);
        assert!(
            d.window_writes.is_empty(),
            "an unconfirmed overlay must be dropped on refresh"
        );
        let events = drain_events(&mut sub);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
            )),
            "no authoritative absence means no close diff: {events:?}"
        );
    }

    /// 真实缺席正例：后端原始枚举明确回答 `Some(false)` 时关闭仍可确认，
    /// 并由真实刷新发出一次 `WindowClosed`。
    #[tokio::test]
    async fn authoritative_absence_confirms_close_and_emits_closed_on_refresh() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect("authoritative absence confirms close");
        assert_eq!(d.window_writes.len(), 1);
        let (wins, from_cache) = d.list_windows().await.expect("cache after close");
        assert!(from_cache);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id.native_id, "w-2");
        let (code, _) = d
            .window_info("w-1")
            .await
            .expect_err("closed window hidden");
        assert_eq!(code, RpcErrorCode::NotFound);
        assert!(
            drain_events(&mut sub).is_empty(),
            "close write waits for the real refresh diff"
        );

        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let (wins, from_cache) = d
            .list_windows()
            .await
            .expect("refresh after authoritative close");
        assert!(!from_cache);
        assert_eq!(wins.len(), 1);
        let events = drain_events(&mut sub);
        let closed = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
                )
            })
            .count();
        assert_eq!(closed, 1, "authoritative close emits once: {events:?}");
    }

    /// 列表成功但探针挂住：刷新必须在总预算内返回可完成的快照。无法确认
    /// 时以刷新观察为准，不把写后几何留在读回视图，也不让挂死的详情读取
    /// 堵住后续连接。
    #[tokio::test]
    async fn refresh_probe_hang_returns_refresh_snapshot_within_budget() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Move, 300, 220, 0, 0)
            .await
            .expect("move");
        fake.set_behavior(|behavior| {
            behavior.info_hang = true;
            behavior.stale_list = Some(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        d.window_refresh_probe_budget = Duration::from_millis(80);

        let started = Instant::now();
        let (wins, from_cache) = tokio::time::timeout(Duration::from_secs(2), d.list_windows())
            .await
            .expect("hanging probe must not block the query past its budget")
            .expect("list still returns the completed snapshot");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "refresh must stop waiting at the probe budget, elapsed {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(70),
            "must wait up to the probe budget before giving up, elapsed {elapsed:?}"
        );
        assert!(!from_cache);
        let w1 = wins.iter().find(|w| w.id.native_id == "w-1").expect("w-1");
        assert_eq!(
            w1.geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "an unconfirmed probe must follow the refresh observation"
        );
        assert_eq!(wins.len(), 2);
        assert!(
            d.window_writes.is_empty(),
            "an unconfirmed write overlay must be dropped on refresh"
        );
        assert!(drain_events(&mut sub).is_empty());
        let (_, cached) = d.list_windows().await.expect("next list");
        assert!(cached, "completed snapshot must remain as the warm cache");
    }

    /// 多个慢探针共用总截止时间：累计到预算后跳过剩余探针；已证实滞后的
    /// 目标保留写后值，未确认的目标以刷新观察为准，不把未确认项当成缺席。
    #[tokio::test]
    async fn refresh_probe_budget_caps_cumulative_slow_probes() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
            fake_window("w-3", "Three"),
            fake_window("w-4", "Four"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 4);

        let ids = ["w-1", "w-2", "w-3", "w-4"];
        for (index, id) in ids.iter().enumerate() {
            d.window_op(id, WindowOpKind::Move, 100 * (index as i32 + 1), 50, 0, 0)
                .await
                .expect("move");
        }
        assert_eq!(d.window_writes.len(), 4);

        fake.set_behavior(|behavior| {
            behavior.info_delay = Some(Duration::from_millis(80));
            behavior.stale_list = Some(vec![
                fake_window("w-1", "One"),
                fake_window("w-2", "Two"),
                fake_window("w-3", "Three"),
                fake_window("w-4", "Four"),
            ]);
        });
        let info_calls_before = fake.info_calls.load(std::sync::atomic::Ordering::SeqCst);
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        d.window_refresh_probe_budget = Duration::from_millis(120);

        let started = Instant::now();
        let (wins, from_cache) = tokio::time::timeout(Duration::from_secs(2), d.list_windows())
            .await
            .expect("slow probes must share one total budget")
            .expect("list succeeds");
        let elapsed = started.elapsed();
        assert!(!from_cache);
        assert!(
            elapsed < Duration::from_millis(250),
            "four 80ms probes must stop at the shared 120ms budget, elapsed {elapsed:?}"
        );
        let info_calls =
            fake.info_calls.load(std::sync::atomic::Ordering::SeqCst) - info_calls_before;
        assert!(
            info_calls < 4,
            "probes must be skipped once the total budget expires, ran {info_calls}"
        );
        assert_eq!(
            wins.len(),
            4,
            "completed snapshot keeps every window: {wins:?}"
        );
        let kept: Vec<&str> = d
            .window_writes
            .iter()
            .map(|write| write.native_id.as_str())
            .collect();
        assert!(
            kept.len() < ids.len(),
            "the shared budget must stop confirming every window: {kept:?}"
        );
        for (index, id) in ids.iter().enumerate() {
            let w = wins.iter().find(|w| w.id.native_id == *id).expect("window");
            if kept.contains(&id) {
                assert_eq!(
                    w.geometry,
                    Rect {
                        x: 100 * (index as i32 + 1),
                        y: 50,
                        width: 800,
                        height: 600
                    },
                    "{id} has a confirmed live readback and keeps the post-write geometry"
                );
            } else {
                assert_eq!(
                    w.geometry,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600
                    },
                    "{id} is unconfirmed and follows the refresh observation"
                );
            }
        }
        assert_eq!(d.window_writes.len(), kept.len());
        assert!(drain_events(&mut sub).is_empty());
    }

    /// 真实刷新缺目标且探针未知：以刷新观察为准，`list` 与 `info` 都不得
    /// 用旧写后值把目标补回；快照、事件差分与覆盖层 TTL 仍与读回分离。
    #[tokio::test]
    async fn unconfirmed_missing_target_follows_refresh_in_list_and_info() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move");
        // 写后目标被外部关闭：真实刷新列表已无目标，探针也读不到。
        fake.replace_windows(vec![fake_window("w-2", "Two")]);
        fake.set_behavior(|behavior| {
            behavior.presence_unavailable = true;
            behavior.info_hang = true;
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        d.window_refresh_probe_budget = Duration::from_millis(80);

        let (wins, from_cache) = d.list_windows().await.expect("refresh with unknown probe");
        assert!(!from_cache);
        assert!(
            wins.iter().all(|w| w.id.native_id != "w-1"),
            "list must follow the refresh and drop the missing target: {wins:?}"
        );
        let (code, _) = d
            .window_info("w-1")
            .await
            .expect_err("info must follow the refresh and report the missing target");
        assert_eq!(code, RpcErrorCode::NotFound);
        assert_eq!(d.cache.len(), 1, "observed snapshot keeps only w-2");
        assert!(
            d.cache.iter().all(|w| w.id.native_id != "w-1"),
            "closed target must not be resurrected in the snapshot"
        );
        assert!(
            d.window_writes.is_empty(),
            "an unconfirmed overlay must be dropped when refresh lacks the target"
        );
        let events = drain_events(&mut sub);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                event::DesktopEvent::WindowOpened { info, .. } if info.id.native_id == "w-1"
            )),
            "must not emit WindowOpened for a missing target: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e,
                    event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
                ))
                .count(),
            1,
            "the real refresh still emits exactly one WindowClosed: {events:?}"
        );
        let (wins, from_cache) = d.list_windows().await.expect("next list");
        assert!(from_cache, "completed snapshot remains warm");
        assert!(wins.iter().all(|w| w.id.native_id != "w-1"));
    }

    /// 外部把窗口移回写前位置（A→B→A）且探针未知：刷新确实观察到 A 时
    /// 以刷新为准，`list` 与 `info` 都不得用覆盖层报回 B。
    #[tokio::test]
    async fn unconfirmed_move_back_to_pre_write_position_follows_refresh_in_list_and_info() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Move, 200, 100, 0, 0)
            .await
            .expect("move away");
        let original = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        // 外部把窗口移回写前位置；刷新观察到 A，但探针未知。
        fake.replace_windows(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
        fake.set_behavior(|behavior| {
            behavior.presence_unavailable = true;
            behavior.info_hang = true;
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        d.window_refresh_probe_budget = Duration::from_millis(80);

        let (wins, from_cache) = d.list_windows().await.expect("refresh after move back");
        assert!(!from_cache);
        assert_eq!(
            wins.iter()
                .find(|w| w.id.native_id == "w-1")
                .expect("w-1")
                .geometry,
            original,
            "list must report the refreshed A instead of the stale target B"
        );
        let info = d.window_info("w-1").await.expect("info after move back");
        assert_eq!(
            info.geometry, original,
            "info must report the refreshed A instead of the stale target B"
        );
        assert_eq!(
            d.cache
                .iter()
                .find(|w| w.id.native_id == "w-1")
                .expect("observed w-1")
                .geometry,
            original,
            "observed snapshot keeps the refreshed geometry"
        );
        assert!(
            d.window_writes.is_empty(),
            "an unconfirmed overlay must yield to the refresh observation"
        );
        assert!(
            drain_events(&mut sub).is_empty(),
            "move back observed by refresh must not emit open or close events"
        );
    }

    /// 已确认关闭后刷新仍报告目标且探针未知：无法证实列表滞后，以刷新为准，
    /// `list` 与 `info` 都不得继续用关闭覆盖层隐藏刷新观察到的目标。
    #[tokio::test]
    async fn confirmed_close_overlay_yields_to_unconfirmed_refresh_in_list_and_info() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect("close");
        assert_eq!(d.window_writes.len(), 1);
        let confirmed_at = d.window_writes[0].confirmed_at;
        fake.set_behavior(|behavior| {
            behavior.presence_unavailable = true;
            behavior.info_hang = true;
            behavior.stale_list = Some(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        d.window_refresh_probe_budget = Duration::from_millis(80);

        let (wins, from_cache) = d.list_windows().await.expect("lagging refresh");
        assert!(!from_cache);
        assert_eq!(d.cache.len(), 2, "snapshot keeps the observed lagging list");
        assert!(
            d.cached_at.expect("snapshot timestamp") >= confirmed_at,
            "refresh has reset cached_at past the write confirmation"
        );
        // 覆盖层在上面的断言后被丢弃；刷新观察成为读回依据。
        let target = wins
            .iter()
            .find(|w| w.id.native_id == "w-1")
            .expect("unconfirmed close must yield to the refresh observation");
        assert_eq!(target.id.native_id, "w-1");
        assert_eq!(wins.len(), 2, "both refreshed windows must remain visible");
        let info = d
            .window_info("w-1")
            .await
            .expect("info must follow the unconfirmed refresh observation");
        assert_eq!(info.id.native_id, "w-1");
        assert_eq!(d.windows_cached(), Some(2));
        assert!(
            d.window_writes.is_empty(),
            "an unconfirmed close overlay must be dropped on refresh"
        );
        assert!(
            drain_events(&mut sub).is_empty(),
            "a refresh with unchanged membership must not emit open/close"
        );
    }

    /// 已确认关闭后遇到仍含目标的滞后列表，但原始枚举证实目标缺席：
    /// 这是证实滞后，关闭覆盖层保留并压住读回视图，刷新只发一次关闭差分。
    #[tokio::test]
    async fn confirmed_close_overlay_hides_lagging_refresh_when_presence_confirms_absence() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![
            fake_window("w-1", "One"),
            fake_window("w-2", "Two"),
        ]));
        install_fake_compositor(&mut d, &fake);
        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 2);

        d.window_op("w-1", WindowOpKind::Close, 0, 0, 0, 0)
            .await
            .expect("close");
        assert_eq!(d.window_writes.len(), 1);
        // 列表投影仍含已关闭的 w-1；原始枚举已不含它，证明列表滞后。
        fake.set_behavior(|behavior| {
            behavior.stale_list = Some(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
        });
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));

        let (wins, from_cache) = d.list_windows().await.expect("lagging refresh");
        assert!(!from_cache);
        assert_eq!(
            wins.len(),
            1,
            "confirmed absence must let the close overlay cover the lagging list"
        );
        assert_eq!(wins[0].id.native_id, "w-2");
        let (code, _) = d
            .window_info("w-1")
            .await
            .expect_err("closed target must stay hidden");
        assert_eq!(code, RpcErrorCode::NotFound);
        assert_eq!(
            d.window_writes.len(),
            1,
            "the confirmed close overlay stays"
        );
        assert!(
            drain_events(&mut sub).iter().any(|e| matches!(
                e,
                event::DesktopEvent::WindowClosed { id, .. } if id.native_id == "w-1"
            )),
            "the real refresh emits the close diff once"
        );
    }

    #[tokio::test]
    async fn late_window_is_visible_from_overlay_and_emits_opened_once_on_refresh() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);

        let mut sub = d.hub.subscribe(event::EventFilter::all());
        d.list_windows().await.expect("warm list");
        assert_eq!(drain_events(&mut sub).len(), 1);
        assert_eq!(d.ring.snapshot().len(), 1);

        // 快照建立后 w-2 才出现；写后立即可见，但不得提前发布 WindowOpened。
        fake.replace_windows(vec![fake_window("w-1", "One"), fake_window("w-2", "Two")]);
        d.window_op("w-2", WindowOpKind::Move, 10, 20, 0, 0)
            .await
            .expect("move late window");
        let (wins, from_cache) = d.list_windows().await.expect("list after late write");
        assert!(from_cache);
        assert_eq!(wins.len(), 2);
        let w2 = wins.iter().find(|w| w.id.native_id == "w-2").expect("w-2");
        assert_eq!(
            w2.geometry,
            Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600
            }
        );
        assert_eq!(d.windows_cached(), Some(2));
        assert!(
            drain_events(&mut sub).is_empty(),
            "no premature WindowOpened from the overlay"
        );
        assert_eq!(d.ring.snapshot().len(), 1);

        // 真实刷新观察到 w-2 后才发出一次 WindowOpened。
        d.cached_at = Some(Instant::now() - CACHE_TTL - Duration::from_millis(1));
        let (wins, from_cache) = d.list_windows().await.expect("refresh");
        assert!(!from_cache);
        assert_eq!(wins.len(), 2);
        let delivered = drain_events(&mut sub);
        let opened: Vec<_> = delivered
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    event::DesktopEvent::WindowOpened { info, .. } if info.id.native_id == "w-2"
                )
            })
            .collect();
        assert_eq!(
            opened.len(),
            1,
            "subscriber sees exactly one opened: {delivered:?}"
        );
        assert_eq!(delivered.len(), 1, "no extra events: {delivered:?}");

        let replayed = d.replay_events(&event::EventFilter::all()).await;
        assert_eq!(
            replayed
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        event::DesktopEvent::WindowOpened { info, .. }
                            if info.id.native_id == "w-2"
                    )
                })
                .count(),
            1,
            "replay sees exactly one WindowOpened"
        );
    }

    #[tokio::test]
    async fn backend_error_and_timeout_do_not_record_overlay() {
        use agent_shell_rpc::{RpcErrorCode, WindowOpKind};
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        d.list_windows().await.expect("warm list");

        fake.set_behavior(|behavior| behavior.fail_writes = Some(FakeWriteFailure::Other));
        let (code, _) = d
            .window_op("w-1", WindowOpKind::Move, 100, 100, 0, 0)
            .await
            .expect_err("backend error");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(d.window_writes.is_empty());
        let info = d.window_info("w-1").await.expect("readback after error");
        assert_eq!(
            info.geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );

        fake.set_behavior(|behavior| {
            behavior.fail_writes = None;
            behavior.write_delay = Duration::from_millis(200);
        });
        d.window_op_budget = Duration::from_millis(50);
        let (code, msg) = d
            .window_op("w-1", WindowOpKind::Move, 120, 120, 0, 0)
            .await
            .expect_err("timeout");
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("did not complete"), "{msg}");
        assert!(d.window_writes.is_empty());
        let info = d.window_info("w-1").await.expect("readback after timeout");
        assert_eq!(
            info.geometry,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );
    }

    #[tokio::test]
    async fn slow_write_with_backpressured_subscriber_returns_within_budget() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let windows = (0..6)
            .map(|index| fake_window(&format!("w-{index}"), "W"))
            .collect();
        let fake = std::sync::Arc::new(FakeCompositor::new(windows));
        install_fake_compositor(&mut d, &fake);
        fake.set_behavior(|behavior| behavior.write_delay = Duration::from_millis(40));
        d.window_op_budget = Duration::from_secs(2);

        // 无原生流兜底、冷缓存、订阅通道已满：旧实现会在写成功后逐条 await
        // publish，每个事件最多等 250ms，叠加后拖住写回包和后续请求。
        d.hub = EventHub::with_capacity(1);
        let sub = d.hub.subscribe(event::EventFilter::all());
        d.hub
            .publish(event::DesktopEvent::WindowClosed {
                id: agent_shell_core::types::WindowId {
                    native_id: "filler".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                },
                source: event::EventSource::X11Generic,
                occurred_at: Instant::now(),
            })
            .await;

        let started = Instant::now();
        d.window_op("w-0", WindowOpKind::Move, 30, 40, 0, 0)
            .await
            .expect("write must return without waiting for event backpressure");
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "write path awaited out-of-budget event delivery: {:?}",
            started.elapsed()
        );
        assert!(
            d.ring.snapshot().is_empty(),
            "window write must not synthesize refresh diff events"
        );

        let next = Instant::now();
        d.window_op("w-1", WindowOpKind::Focus, 0, 0, 0, 0)
            .await
            .expect("next request must run");
        assert!(
            next.elapsed() < Duration::from_millis(400),
            "next request was blocked by subscriber backpressure: {:?}",
            next.elapsed()
        );

        d.hub.unsubscribe(sub.id());
        let info = d
            .window_info("w-0")
            .await
            .expect("readback after slow write");
        assert_eq!(
            info.geometry,
            Rect {
                x: 30,
                y: 40,
                width: 800,
                height: 600
            }
        );
    }

    #[tokio::test]
    async fn move_leaves_unknown_frame_geometry_unset() {
        use agent_shell_rpc::WindowOpKind;
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let mut win = fake_window("w-1", "One");
        win.frame_geometry = Rect::default();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![win]));
        install_fake_compositor(&mut d, &fake);
        d.list_windows().await.expect("warm list");

        d.window_op("w-1", WindowOpKind::Move, 50, 60, 0, 0)
            .await
            .expect("move");
        let info = d.window_info("w-1").await.expect("info");
        assert_eq!(
            info.geometry,
            Rect {
                x: 50,
                y: 60,
                width: 800,
                height: 600
            }
        );
        assert_eq!(
            info.frame_geometry,
            Rect::default(),
            "unknown frame geometry must stay unknown"
        );
    }

    #[tokio::test]
    async fn workspace_commands_resolve_number_native_id_and_name() {
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(Vec::new()));
        install_fake_compositor(&mut d, &fake);

        let list = d.list_workspaces().await.expect("workspaces");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].number, 1);

        for (input, native) in [
            ("1", "{uuid-1}"),
            ("{uuid-2}", "{uuid-2}"),
            ("桌面 1", "{uuid-1}"),
        ] {
            d.activate_workspace(input).await.expect(input);
            assert!(
                fake.operations
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|op| op == &format!("workspace:{native}")),
                "{input} must resolve to {native}: {:?}",
                fake.operations.lock().unwrap()
            );
        }

        let (code, msg) = d.activate_workspace("missing").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::NotFound);
        assert!(msg.contains("missing"), "{msg}");
    }

    #[tokio::test]
    async fn no_compositor_paths_report_unavailable_without_panicking() {
        let (d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let mut d = d.with_compositor_none();
        assert!(!d.has_compositor());
        assert_eq!(d.compositor_report(), SESSION_UNAVAILABLE);
        assert_eq!(d.compositor_capabilities(), BackendCapabilities::default());
        assert!(d.lazy_capabilities().is_empty());
        assert!(d.doctor_lines_async().await.is_empty());
        assert!(matches!(d.compositor_health(), Err(())));

        let (code, _) = d.list_workspaces().await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        let (code, _) = d.activate_workspace("1").await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        let (code, _) = d.list_windows().await.unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
        let (code, _) = d
            .window_op("w-1", agent_shell_rpc::WindowOpKind::Focus, 0, 0, 0, 0)
            .await
            .unwrap_err();
        assert_eq!(code, agent_shell_rpc::RpcErrorCode::BackendUnavailable);
    }

    #[tokio::test]
    async fn event_pipeline_takes_raw_source_once_and_unavailable_stays_retryable() {
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(Vec::new()));
        install_fake_compositor(&mut d, &fake);
        d.set_acceptance_raw_source(Some(Box::new(FakeRawSource)));

        d.ensure_event_pipeline().await.expect("pipeline");
        assert!(d.acceptance_event_pipeline_started());
        assert_eq!(d.acceptance_raw_source_taken(), 1);
        // 幂等：第二次订阅不重复取流（一次性队列已消费）。
        d.ensure_event_pipeline().await.expect("idempotent");
        assert_eq!(d.acceptance_raw_source_taken(), 1);

        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(Vec::new()));
        install_fake_compositor(&mut d, &fake);
        d.apply_assembly_outcome(noop_resolver(), RawSourceOutcome::Unavailable)
            .expect("unavailable is not an error");
        assert!(!d.event_pipeline_started, "差分兜底不得置位原生管线标志");
        assert_eq!(d.acceptance_raw_source_taken(), 0);
    }

    /// 最小可用注入候选：仅由装配夹具 `from_candidates` 选中。
    struct FakeInputBackend;

    #[async_trait::async_trait]
    impl agent_shell_input::InputService for FakeInputBackend {
        fn name(&self) -> &'static str {
            "fake-input"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn send_key(
            &self,
            _combo: &agent_shell_core::types::KeyCombo,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn type_text(
            &self,
            _text: &str,
            _delay_ms: u32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_click(
            &self,
            _button: agent_shell_core::types::MouseButton,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn staged_compositor_and_input_recovery_install_on_next_use() {
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        d.install_acceptance_compositor_unavailable(Some("scripting not ready"));
        d.stage_compositor_recovery(
            fake.clone(),
            agent_shell_core::types::DesktopEnvironment::KDE,
            event::EventSource::X11Generic,
            "scripting not ready",
        );
        assert!(!d.has_compositor());
        assert_eq!(d.compositor_error.as_deref(), Some("scripting not ready"));

        d.ensure_compositor().await;
        assert!(
            d.has_compositor(),
            "next use must install the staged backend"
        );
        assert_eq!(d.compositor_error, None);
        assert_eq!(d.compositor_report(), "fake-compositor");

        let handle = agent_shell_input::InputComponentHandle::from_candidates(
            agent_shell_core::types::DesktopEnvironment::KDE,
            vec![Box::new(FakeInputBackend)],
        )
        .await
        .expect("fake input chain");
        d.install_acceptance_input_unavailable(Some("portal not ready"));
        d.stage_input_recovery(handle, "portal not ready");
        assert!(d.input.is_none());
        assert_eq!(d.input_error.as_deref(), Some("portal not ready"));

        d.ensure_input().await;
        assert!(
            d.input.is_some(),
            "next use must install the staged input chain"
        );
        assert_eq!(d.input_error, None);
    }

    #[tokio::test]
    async fn window_resolver_reads_window_info_through_compositor() {
        let (mut d, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let fake = std::sync::Arc::new(FakeCompositor::new(vec![fake_window("w-1", "One")]));
        install_fake_compositor(&mut d, &fake);
        let compositor = d.compositor.as_ref().expect("installed").clone();
        let resolver = window_resolver(compositor);

        let info = resolver("w-1").await.expect("known window");
        assert_eq!(info.title, "One");
        assert_eq!(info.id.native_id, "w-1");
        assert!(
            resolver("missing").await.is_none(),
            "unknown id resolves to None"
        );
    }
}
