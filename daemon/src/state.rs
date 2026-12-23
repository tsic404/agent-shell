//! daemon 核心状态：全部持久化连接的持有者（设计文档 §22.2 D1 / §23.2）。
//!
//! daemon 常驻用户会话，持有：
//! - 合成器通道（KDE → KWin；DDE → DdeCompositor；GNOME → MutterCompositor，
//!   D-Bus Eval/Extension 双路径，doctor 输出经 daemon 呈现）
//! - X11 通道（EWMH/ICCCM/XTest；XWayland 会话下输入注入降级用）
//! - WindowStateCache（查询走缓存；T3b 事件归一化落地后改为事件驱动刷新，
//!   当前以 TTL 短缓存近似——如实标注 `from_cache` 语义）

use agent_shell_a11y::{A11yOps, AtSpiComponent};
use agent_shell_backend_dde::{CompositorKind, DdeCompositor};
use agent_shell_capture::CaptureDispatcher;
use agent_shell_compositor_kwin::KWinCompositor;
use agent_shell_compositor_mutter::{GnomePathKind, MutterCompositor};
use agent_shell_core::component::{
    BackendCapabilities, CompositorComponent, DesktopComponent, SystemComponent,
};
use agent_shell_core::types::{WindowInfo, WorkspaceInfo};
use agent_shell_power::{BrightnessController, BrightnessOps};
use event::{EventHub, EventRing};
use std::time::{Duration, Instant};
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
}

/// daemon 持有的合成器后端。KDE 会话装 KWin，DDE 会话装 DdeCompositor，
/// GNOME 会话装 MutterCompositor（D-Bus Eval/Extension 双路径）。
enum CompositorBackend {
    Kwin(Box<KWinCompositor>),
    Dde(DdeCompositor),
    Mutter(Box<MutterCompositor>),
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

impl CompositorBackend {
    fn as_dyn(&self) -> &dyn CompositorComponent {
        match self {
            Self::Kwin(c) => c.as_ref(),
            Self::Dde(c) => c,
            Self::Mutter(c) => c.as_ref(),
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
    /// 细分（deepin-kwin→KWinWayland / Treeland→Treeland / X11→X11Generic）；
    /// Mutter 会话按窗口语义路径细分（Eval→MutterEval / Extension→MutterExtension）。
    fn event_source_kind(&self) -> event::EventSource {
        match self {
            Self::Kwin(c) => match c.session_kind() {
                agent_shell_compositor_kwin::SessionKind::X11 => event::EventSource::KWinX11,
                _ => event::EventSource::KWinWayland,
            },
            Self::Dde(c) => dde_event_source(c.compositor.kind()),
            Self::Mutter(c) => mutter_event_source(c.path_kind()),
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
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c
                .doctor_lines
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        }
    }

    /// 会话后端对应的 `WindowId` 环境标签。KWin 内部打 KDE 标签
    /// （deepin-kwin 分支复用 KWin 亦同口径）；DDE 其余分支标 DDE；
    /// Mutter 标 GNOME。
    fn de_type(&self) -> agent_shell_core::types::DesktopEnvironment {
        match self {
            Self::Kwin(_) => agent_shell_core::types::DesktopEnvironment::KDE,
            Self::Dde(c) => dde_de_type(c.compositor.kind()),
            Self::Mutter(_) => agent_shell_core::types::DesktopEnvironment::GNOME,
            #[cfg(debug_assertions)]
            Self::Acceptance(c) => c.de_type,
        }
    }

    /// 取原始事件源（§18.2），区分三态：
    /// - KWin 会话：事件脚本启动成功 → [`RawSourceOutcome::Ready`]；失败
    ///   （/Scripting 未就绪、一次性队列已被占用）→ [`RawSourceOutcome::Failed`]。
    /// - DDE Treeland / Mutter 未接线（T3b 范围外）→ [`RawSourceOutcome::Unavailable`]，
    ///   daemon 保持查询差分兜底。
    async fn raw_source_outcome(&self) -> RawSourceOutcome {
        match self {
            Self::Kwin(c) => match c.subscribe_raw().await {
                Ok(src) => RawSourceOutcome::Ready(src),
                Err(e) => RawSourceOutcome::Failed(e.to_string()),
            },
            Self::Dde(_) | Self::Mutter(_) => RawSourceOutcome::Unavailable,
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
}
/// DDE 合成器形态 → 事件源标签（§18.1 映射；deepin-kwin 复用 org_kde
/// 协议，与 KWinWayland 同源，不得误标 Treeland）。
///
/// `CompositorKind::X11 → EventSource::X11Generic` 是生产代码唯一构造点
/// （测试在 `event/tests/events.rs` 另有直接构造）：该变体 `de_type()` 恒为
/// KDE，正确性依赖「仅 DDE X11 会话发出」这一前提。通用 X11 兜底 backend
/// （`backends/generic`）无原生窗口事件流，若接入事件流须新增独立事件源，
/// 不得复用 `X11Generic`。
fn dde_event_source(kind: CompositorKind) -> event::EventSource {
    match kind {
        CompositorKind::DeepinKwin => event::EventSource::KWinWayland,
        CompositorKind::Treeland => event::EventSource::Treeland,
        CompositorKind::X11 => event::EventSource::X11Generic,
    }
}

/// DDE 合成器形态 → `WindowId` 环境标签。deepin-kwin 与 X11 分支都复用
/// KWin 实现（org_kde_* 协议 / EWMH-ICCCM + D-Bus 桥），内部 ID 一律打
/// KDE 标签（同会话自洽）；Treeland 标 DDE。
fn dde_de_type(kind: CompositorKind) -> agent_shell_core::types::DesktopEnvironment {
    match kind {
        CompositorKind::DeepinKwin | CompositorKind::X11 => {
            agent_shell_core::types::DesktopEnvironment::KDE
        }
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
    cache: Vec<WindowInfo>,
    cached_at: Option<Instant>,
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
            }));
            return;
        }
        let assembled = match session_kind().as_str() {
            "kde" => if is_wayland_session() {
                KWinCompositor::new_wayland().await
            } else {
                KWinCompositor::new_x11().await
            }
            .map(Box::new)
            .map(CompositorBackend::Kwin)
            .map(Some)
            .map_err(|e| e.to_string()),
            "dde" => DdeCompositor::connect()
                .await
                .map(CompositorBackend::Dde)
                .map(Some)
                .map_err(|e| e.to_string()),
            "gnome" => if is_wayland_session() {
                MutterCompositor::new_wayland().await
            } else {
                MutterCompositor::new_x11().await
            }
            .map(Box::new)
            .map(CompositorBackend::Mutter)
            .map(Some)
            .map_err(|e| e.to_string()),
            other => {
                tracing::warn!(
                    "no compositor component for {other:?} (implemented: KDE, DDE, GNOME)"
                );
                Ok(None)
            }
        };
        match assembled {
            Ok(Some(backend)) => self.install_compositor_backend(backend),
            Ok(None) => {
                self.compositor = None;
                self.compositor_error = None;
                self.compositor_retry.stop();
            }
            Err(reason) => {
                tracing::warn!("compositor assemble failed: {reason}");
                self.compositor = None;
                self.compositor_error = Some(reason);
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
        self.compositor_retry.stop();
        self.cache.clear();
        self.cached_at = None;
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
        if let Some(at) = self.cached_at {
            if at.elapsed() < CACHE_TTL {
                return Ok((self.cache.clone(), true));
            }
        }
        let wins = self
            .require_compositor()?
            .list_windows()
            .await
            .map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))?;
        // 窗口差异事件（查询驱动轮询差分）：把 list_windows 的刷新接回
        // `ring` 与 `hub.publish`，使订阅者能收到事件、replay 有真实数据。
        // 管线激活后（`event_pipeline_started`）窗口事件由 EventNormalizer
        // 持续推送（raw → 归一化 → hub+ring），此处差分不再发布——否则同一
        // 窗口变化会被两条路径重复发布。差分仅作无管线（TTY / DDE Treeland /
        // Mutter 未接线）时的兜底数据源。
        let now = Instant::now();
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
        Ok((self.cache.clone(), false))
    }

    /// 单窗查询（复用窗口列表缓存）。
    pub async fn window_info(
        &mut self,
        native_id: &str,
    ) -> Result<WindowInfo, (agent_shell_rpc::RpcErrorCode, String)> {
        let (wins, _) = self.list_windows().await?;
        wins.into_iter()
            .find(|w| w.id.native_id == native_id)
            .ok_or_else(|| {
                (
                    agent_shell_rpc::RpcErrorCode::NotFound,
                    format!("window not found: {native_id:?}"),
                )
            })
    }

    /// 窗口写操作（写操作直通持久化连接，不经缓存）。
    ///
    /// 整个操作受单命令预算约束：后端挂死时按超时失败，不把 daemon 的请求
    /// 串行化槽位一起扣住。
    pub async fn window_op(
        &self,
        native_id: &str,
        op: agent_shell_rpc::WindowOpKind,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
        match tokio::time::timeout(
            self.window_op_budget,
            self.window_op_inner(native_id, op, x, y, w, h),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err((
                agent_shell_rpc::RpcErrorCode::BackendError,
                format!(
                    "window operation {op:?} did not complete within {:?}: \
                     the compositor backend is not responding",
                    self.window_op_budget
                ),
            )),
        }
    }

    async fn window_op_inner(
        &self,
        native_id: &str,
        op: agent_shell_rpc::WindowOpKind,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), (agent_shell_rpc::RpcErrorCode, String)> {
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
        // 写前校验目标存在（避免协议通道乐观发送吞掉无效 uuid）。
        let windows = comp
            .list_windows()
            .await
            .map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))?;
        if !windows.iter().any(|win| win.id.native_id == native_id) {
            return Err((
                agent_shell_rpc::RpcErrorCode::NotFound,
                format!("window not found: {native_id:?}"),
            ));
        }
        let r = match op {
            K::Focus => comp.focus_window(&id).await,
            K::Move => comp.move_window(&id, x, y).await,
            K::Resize => comp.resize_window(&id, w, h).await,
            K::Minimize => comp.minimize_window(&id).await,
            K::Restore => comp.unminimize_window(&id).await,
            K::Close => comp.close_window(&id).await,
        };
        r.map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))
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
            .map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))?;
        let target = resolve_workspace(&list, ws).ok_or_else(|| {
            (
                agent_shell_rpc::RpcErrorCode::NotFound,
                format!("workspace not found: {ws:?}"),
            )
        })?;
        comp.activate_workspace(&target.id)
            .await
            .map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))
    }

    /// 工作区列表（无缓存——低频操作）。返回结构化 [`WorkspaceInfo`]，
    /// 由 dispatch 层投影为协议 JSON——格式化属 CLI 渲染职责，不在此处。
    pub async fn list_workspaces(
        &self,
    ) -> Result<Vec<WorkspaceInfo>, (agent_shell_rpc::RpcErrorCode, String)> {
        let comp = self.require_compositor()?;
        comp.list_workspaces()
            .await
            .map_err(|e| (agent_shell_rpc::RpcErrorCode::BackendError, e.to_string()))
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

    /// 窗口缓存是否新鲜（TTL 内）。`daemon.status` 据此决定是否报告缓存条目数。
    fn cache_is_warm(&self) -> bool {
        self.cached_at.is_some_and(|at| at.elapsed() < CACHE_TTL)
    }

    /// daemon.status 报告的窗口缓存条目数：缓存新鲜时返回条目数；冷缓存
    /// （从未填充或 TTL 已过期，窗口走合成器实时查询）返回 None——调用方
    /// 省略该字段，避免把「无缓存」误读为「0 个窗口」。
    pub fn windows_cached(&self) -> Option<usize> {
        self.cache_is_warm().then_some(self.cache.len())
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
        self.compositor_retry = AssemblyRetry::new(ASSEMBLY_LAZY_RETRIES);
        self.pending_acceptance_compositor = Some((component, de_type, event_source));
        self.cache.clear();
        self.cached_at = None;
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

/// 当前会话的 DE 归类（与 core 检测同口径）。
fn session_kind() -> String {
    use agent_shell_core::de_detection::detect_desktop_environment;
    use agent_shell_core::types::DesktopEnvironment::*;
    match detect_desktop_environment() {
        KDE => "kde".into(),
        DDE => "dde".into(),
        GNOME => "gnome".into(),
        Tty | Unknown => "none".into(),
        _ => "other".into(),
    }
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
        assert_eq!(
            dde_event_source(K::DeepinKwin),
            event::EventSource::KWinWayland
        );
        assert_eq!(dde_event_source(K::Treeland), event::EventSource::Treeland);
        assert_eq!(dde_event_source(K::X11), event::EventSource::X11Generic);
    }

    #[test]
    fn dde_de_type_maps_all_kinds() {
        use agent_shell_backend_dde::CompositorKind as K;
        use agent_shell_core::types::DesktopEnvironment as DE;
        assert_eq!(dde_de_type(K::DeepinKwin), DE::KDE);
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
            compositor_retry: AssemblyRetry::new(0),
            cache: Vec::new(),
            cached_at: None,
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
            pid: 1,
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
            pid: 4242,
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

    /// 可改窗口集 / 可观测写操作 / 可声明能力的离线合成器。
    struct FakeCompositor {
        windows: std::sync::Mutex<Vec<WindowInfo>>,
        workspaces: Vec<WorkspaceInfo>,
        capabilities: BackendCapabilities,
        lazy: &'static [&'static str],
        name: &'static str,
        operations: std::sync::Mutex<Vec<String>>,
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
            }
        }

        fn record(&self, op: &str, id: &str) {
            self.operations.lock().unwrap().push(format!("{op}:{id}"));
        }

        fn replace_windows(&self, windows: Vec<WindowInfo>) {
            *self.windows.lock().unwrap() = windows;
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
            Ok(self.windows.lock().unwrap().clone())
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
            Ok(())
        }

        async fn resize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            w: i32,
            h: i32,
        ) -> agent_shell_core::error::Result<()> {
            self.record("resize", &format!("{}@{w}x{h}", id.native_id));
            Ok(())
        }

        async fn minimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("minimize", &id.native_id);
            Ok(())
        }

        async fn unminimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record("restore", &id.native_id);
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
