//! `InputService` trait 与 `InputDispatcher`（设计文档 §12.2）。
//!
//! 降级链构造顺序（§12.1/§12.2）：**DE 原生协议**（KDE Wayland 为
//! `org_kde_kwin_fake_input`，由装配层作为 `native` 候选传入）→ libei（Wayland）
//! → ydotool（需 /dev/uinput）→ uinput 直写（无 ydotool 时替代）→ XTest（仅原生
//! X11）→ xdotool（`DISPLAY` 存在即压入，KDE Wayland 除外——KWin 忽略 XWayland
//! 的 XTEST 注入）；取第一个 `is_available()` 者为 active，全不可用则 active=None
//! （返回错误、不 panic）。
//! **操作期降级**：libei 的 is_available 仅验证 portal 在场、会话延迟到首次注入
//! （`ensure_ready`），瞬态失败按 §19 重试（`INPUT_RETRIES`）后才摘除回落，授权
//! 未授予（`Permission`，含弹窗未确认）不重试；注入期错误直接返回、不降级重放。
//! **能力缺口**：`InputService::supports` 为 false 的候选只跳过本次操作、不摘除
//! （后端可能仅缺某一类操作能力），整链无候选支持该操作时返回可诊断错误。
//! 超时/重试（§19）由各后端命令执行层统一施加。

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_shell_core::component::ComponentHealth;
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{DesktopEnvironment, KeyCombo, MouseButton};
use async_trait::async_trait;

/// input 注入超时（§19 超时与重试表）。
pub const INPUT_TIMEOUT: Duration = Duration::from_secs(1);
/// input 注入重试次数（§19；首次 + 重试共 3 次尝试由后端命令层实现）。
pub const INPUT_RETRIES: u32 = 3;
/// 单次输入操作（建立通道 + 注入）预算。
///
/// C-154 的单命令预算是 5s；portal 会话建立（含授权确认）必须留在该预算内，
/// 否则命令行只会看到「daemon 无响应」。这里给 RPC 往返与 daemon 命令级预算
/// 留出余量，`click --at` 的 move+click 由 daemon 再把整条命令封顶。
pub const INPUT_OPERATION_BUDGET: Duration = Duration::from_millis(3500);
/// 操作截止前留给收尾（保留待授权主回执、汇总后备诊断、返回错误）的余量。
const DISPATCH_RETURN_RESERVE: Duration = Duration::from_millis(100);
/// 下传剩余预算时再扣掉的余量：保证后端自己的截止先于 dispatcher 取消触发。
const BACKEND_BUDGET_MARGIN: Duration = Duration::from_millis(25);
/// 外层兜底超时相对操作预算的宽限，只用于回收忽略内层预算的实现。
const OUTER_TIMEOUT_GRACE: Duration = Duration::from_millis(200);

/// 单个输入注入后端的统一接口。
#[async_trait]
pub trait InputService: Send + Sync {
    /// 后端名（doctor 输出 / 日志）。
    fn name(&self) -> &'static str;

    /// 异步可用性探测（dispatcher 构造期逐个调用，选中第一个 true）。
    async fn is_available(&self) -> bool;

    /// 构造期之后的健康检查（doctor 命令调用）。
    ///
    /// 默认按 `is_available` 归一化为 Healthy/Degraded；后端可覆盖以给出
    /// 更细的降级原因。
    async fn health(&self) -> ComponentHealth {
        if self.is_available().await {
            ComponentHealth::Healthy
        } else {
            ComponentHealth::Degraded("probe failed at health check".into())
        }
    }

    /// 当前是否真的有等待用户确认的授权界面。
    ///
    /// dispatcher 的 recovering 只是「下一条命令优先重试」的游标；授权请求
    /// 可能已因会话预算耗尽被后端撤回。健康与 doctor 必须依据后端的真实
    /// 待确认态，不能继续引导用户确认已撤下的弹窗。
    async fn pending_authorization(&self) -> bool {
        false
    }

    /// 建立/验证注入通道，但不注入任何事件。
    ///
    /// `op` 用于校验该操作所需能力——libei 建会话后据此检查 keyboard/
    /// absolute-pointer/button/scroll 能力（门户可能只授权部分设备，如仅
    /// pointer 而缺 keyboard）。命令型后端（ydotool/xdotool/XTest）无持久
    /// 会话，默认 `Ok(())` 忽略 `op`。dispatcher 在执行注入操作前先调用本
    /// 方法：失败发生在任何注入之前，可安全降级重放；注入期错误则直接返回
    /// 调用方，不重放（避免重复键击/点击/文本）。
    ///
    /// 瞬态失败（连接/会话未就绪）由 dispatcher 按 §19 重试后再降级；授权
    /// 类失败（[`AgentShellError::Permission`]，含弹窗未确认）不重试——重试
    /// 只会重复弹窗。
    async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
        Ok(())
    }

    /// 在调用方剩余预算内建立通道（dispatcher 下传操作截止前的余量）。
    ///
    /// 默认委托 [`Self::ensure_ready`]；内部有可等待握手或阻塞读取的后端须
    /// 覆盖本方法，让读取在截止内自行结束，而不是被外层取消后留下运行中的
    /// 读取或丢掉「授权待确认」主回执。
    async fn ensure_ready_within(&self, op: Op<'_>, _budget: Duration) -> Result<(), SetupFailure> {
        self.ensure_ready(op).await
    }

    /// 该后端是否具备执行 `op` 的能力（纯能力声明，不触碰通道）。
    ///
    /// dispatcher 对返回 false 的候选**只跳过本次操作**、不摘除：后端可能
    /// 仅缺某一类操作的能力（uinput 直写的绝对指针需要桌面尺寸、ydotool 的
    /// 绝对移动要求其 uinput 设备声明 ABS 轴），摘除会让后续 `type`/`key`
    /// 一起失去该后端。默认 true——通道可用性由 `ensure_ready` 判定。
    fn supports(&self, _op: Op<'_>) -> bool {
        true
    }

    /// 是否可参与 GNOME Wayland 全桌面绝对定位（C-054）。
    ///
    /// 仅 libei（完成 portal 输入授权并取得可用 EIS 会话）与 uinput（声明
    /// 绝对 X/Y 轴且具备 Mutter 布局映射）可以承接；ydotool、xdotool 即使
    /// 声明绝对轴或命令返回零也必须跳过。
    fn gnome_absolute_pointer_eligible(&self) -> bool {
        false
    }

    /// 同一候选完成绝对移动与指定按钮点击。
    ///
    /// uinput 后备需要按布局序号分步提交，单独覆盖本方法；其余候选（libei）
    /// 在同一通道上依次移动与点击即可。
    async fn mouse_click_at(&self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.mouse_move(x, y).await?;
        self.mouse_click(button).await
    }

    /// 注入按键组合。
    async fn send_key(&self, combo: &KeyCombo) -> Result<()>;

    /// 键入文本（`delay_ms` 为字符间隔）。
    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()>;

    /// 移动鼠标到绝对坐标 `(x, y)`。
    async fn mouse_move(&self, x: i32, y: i32) -> Result<()>;

    /// 在调用方剩余预算内完成绝对移动（默认委托 [`Self::mouse_move`]）。
    async fn mouse_move_within(&self, x: i32, y: i32, _budget: Duration) -> Result<()> {
        self.mouse_move(x, y).await
    }

    /// 点击鼠标按键。
    async fn mouse_click(&self, button: MouseButton) -> Result<()>;

    /// 在调用方剩余预算内完成绝对定位点击（默认委托 [`Self::mouse_click_at`]）。
    async fn mouse_click_at_within(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        _budget: Duration,
    ) -> Result<()> {
        self.mouse_click_at(x, y, button).await
    }

    /// 滚动（正值 dy 向下、正值 dx 向右）。
    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()>;
}

/// 注入操作描述——把各后端统一接口归并为一个分派点，供 [`InputDispatcher::dispatch`]
/// 沿降级链逐个尝试（不借走参数，`Copy` 便于循环内复用）。
///
/// `pub`：作为 [`InputService::ensure_ready`] 的参数，libei 据此校验所需能力
/// （keyboard/absolute-pointer/button/scroll）。
#[derive(Clone, Copy)]
pub enum Op<'a> {
    Key(&'a KeyCombo),
    Text(&'a str, u32),
    Move(i32, i32),
    Click(MouseButton),
    /// 绝对定位并点击（同一候选完成移动与按钮）。
    ClickAt(i32, i32, MouseButton),
    Scroll(i32, i32),
}

impl Op<'_> {
    /// 本操作需要的能力名（诊断文案用）。
    ///
    /// 能力缺口错误必须点名缺什么能力，而非笼统的「不支持该操作」——「绝对
    /// 坐标」与「点击」在用户看来是同一命令 `input click --at`，只有点名能力
    /// 才能解释「不带 --at 可用、带 --at 不可用」。
    pub fn capability(self) -> &'static str {
        match self {
            Op::Key(..) | Op::Text(..) => "键盘注入 (keyboard-injection)",
            Op::Move(..) | Op::ClickAt(..) => "绝对坐标定位 (absolute-pointer)",
            Op::Click(..) => "指针按键注入 (pointer-button)",
            Op::Scroll(..) => "滚轮注入 (pointer-scroll)",
        }
    }
}

/// [`InputService::ensure_ready`] 的失败分类。
///
/// 能力缺口与通道建立失败是两类不同事实：前者只影响本次操作（后端可能仅缺
/// 这一类操作的能力——门户只授权了 keyboard 而缺 absolute-pointer），必须
/// **保留候选**；后者是通道本身不可用，按 §19 重试后降级摘除。混同二者会让
/// 一次 `--at` 把 libei 从整条链上摘掉，后续 `type`/`key` 一起丢失该后端。
#[derive(Debug)]
pub enum SetupFailure {
    /// 本会话该后端不具备本次操作需要的能力（能力缺口）。
    CapabilityGap(String),
    /// 通道建立仍在进行（等待用户确认 portal 授权）：本次命令已超预算，
    /// 但候选并未失效——不重试、不摘除，下一条命令可再次尝试。
    Pending(AgentShellError),
    /// 通道建立失败（权限/瞬态/结构性不可用）。
    Unavailable(AgentShellError),
}

impl From<AgentShellError> for SetupFailure {
    fn from(e: AgentShellError) -> Self {
        SetupFailure::Unavailable(e)
    }
}

impl std::fmt::Display for SetupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupFailure::CapabilityGap(m) => write!(f, "{m}"),
            SetupFailure::Pending(e) => write!(f, "{e}"),
            SetupFailure::Unavailable(e) => write!(f, "{e}"),
        }
    }
}

/// `ensure_ready_retrying` 的结果。
///
/// 操作预算耗尽与真实通道失败必须分开：前者结束本次候选遍历且不得摘除尚未
/// 尝试的候选（C-055），后者才按 §19 重试后降级摘除。
enum SetupAttempt {
    Ready,
    Failed(SetupFailure),
    /// `attempted=true`：候选已调用 `ensure_ready_within` 但等到操作截止；
    /// `attempted=false`：进入调用前余量已不足。两者都停止遍历，后者不得摘除。
    BudgetExhausted {
        error: AgentShellError,
        attempted: bool,
    },
}

/// 分发器的选中状态。
///
/// `active` 是**实际注入/选中的后端**——成功回执、doctor 选中名称与持久化
/// 状态都以它为准；`recovering` 是**授权待确认、仍可恢复的首选候选**，只影响
/// 下一条命令先试谁。二者必须分开：授权待确认后由降级候选完成注入时，若只
/// 推进一个游标，就会把「经 uinput 成功」标成「libei」，让健康报告与执行
/// 路径对同一能力给出相反结论（C-024 / C-034① / C-055）。
#[derive(Default)]
struct ActiveState {
    /// 实际注入或当前选中的后端下标。
    active: Option<usize>,
    /// 建立期返回 Pending 的候选：不摘除，下一条命令优先重试。
    recovering: Option<usize>,
}

/// 一次 dispatch 中需要跨外层兜底超时保留的失败事实。
#[derive(Default)]
struct DispatchState {
    pending_err: Option<AgentShellError>,
    last_err: Option<AgentShellError>,
    gaps: Vec<(&'static str, String)>,
}

impl DispatchState {
    fn diagnostics(&self) -> Vec<String> {
        self.gaps
            .iter()
            .map(|(name, reason)| format!("{name}: {reason}"))
            .collect()
    }

    /// 取走待授权主错误并附上后备原因/最后一次失败；外层超时也用它保留主回执。
    fn take_pending(&mut self, extra: Option<String>) -> Option<AgentShellError> {
        let err = self.pending_err.take()?;
        let mut diagnostics = self.diagnostics();
        if let Some(last) = self.last_err.take() {
            diagnostics.push(last.to_string());
        }
        if let Some(extra) = extra {
            diagnostics.push(extra);
        }
        Some(append_diagnostics(err, &diagnostics))
    }

    fn take_last(&mut self) -> Option<AgentShellError> {
        let err = self.last_err.take()?;
        let diagnostics = self.diagnostics();
        Some(append_diagnostics(err, &diagnostics))
    }
}

/// 带降级链的输入分发器（§12.2）。
///
/// 选中状态用 `Mutex` 包裹：操作期降级会在注入失败时推进 active，doctor
/// 与后续调用观察到的是降级后的真实选中后端。
pub struct InputDispatcher {
    backends: Vec<Box<dyn InputService>>,
    state: std::sync::Mutex<ActiveState>,
    /// active 状态持久化文件；`None` = 不持久化（测试装配）。
    state_path: Option<PathBuf>,
    /// 首选后端（libei）探测失败的可诊断根因——仅「portal 在场但缺
    /// ConnectToEIS」这类能力缺失（headless 无 portal / 无 session bus 是
    /// 常态，不记录）。整链无可选后端时回传，而非笼统 "no available backend"。
    probe_failure: Option<String>,
    /// 降级后端（uinput 直写）探测失败原因（如 /dev/uinput 不可写）；与
    /// `probe_failure` 一并并入整链空链时的可诊断错误。
    fallback_failure: Option<String>,
    /// 本会话是否为 GNOME Wayland（C-054 全桌面绝对定位约束只作用于该组合）。
    gnome_wayland: bool,
    /// 单次操作预算（建立通道 + 注入）；测试可缩短以确定性覆盖超时分支。
    op_budget: Duration,
}

/// 状态文件名（D9 状态持久化：`$XDG_RUNTIME_DIR/agent-shell/input-active.json`）。
const ACTIVE_STATE_FILE: &str = "input-active.json";

/// 持久化的 active 后端状态（§12.2 操作期降级跨进程可见）。
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedActive {
    active: String,
}

/// 会话级状态目录 `$XDG_RUNTIME_DIR/agent-shell`（随登出清理）。
///
/// 操作期降级是登录会话内的事实（portal 授权每次登录重新判定），不应跨重启
/// 粘连：用 `$XDG_RUNTIME_DIR` 而非 `~/.local/state`，既覆盖「瞬态 daemon
/// 重启」这一缺口，又在下次登录时重新探测。未设置 `XDG_RUNTIME_DIR`
/// （SSH/TTY）返回 `None`——该场景本就没有可持久化的降级链。
fn runtime_state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("agent-shell"))
}

/// active 状态文件路径；无会话运行目录时为 `None`（不持久化）。
fn active_state_path() -> Option<PathBuf> {
    runtime_state_dir().map(|d| d.join(ACTIVE_STATE_FILE))
}

/// 读取上次持久化的 active 后端名；文件缺失/损坏返回 `None`。
fn load_persisted_active(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<PersistedActive>(&content)
        .ok()
        .map(|p| p.active)
}

/// 把持久化的 active 后端名解析为当前链中的下标（None = 未持久化/不在链中）。
///
/// 名字解析而非下标持久化：链顺序/成员随会话变化时（如切换 DE 导致某后端
/// 不再压入）自动失效。可用性复验由 [`restore_persisted_active`] 完成。
fn resolve_persisted_active(path: &Path, backends: &[Box<dyn InputService>]) -> Option<usize> {
    let name = load_persisted_active(path)?;
    backends.iter().position(|b| b.name() == name.as_str())
}

/// 恢复持久化的 active 后端：名字仍在链中且复验 `is_available()` 通过才覆盖
/// 构造期探测结果；否则返回 `None`（回退首个可用候选，不复活损坏后端）。
async fn restore_persisted_active(
    path: &Path,
    backends: &[Box<dyn InputService>],
) -> Option<usize> {
    let i = resolve_persisted_active(path, backends)?;
    backends[i].is_available().await.then_some(i)
}

/// 原子写入 active 后端名（先写 `.tmp` 再 rename，避免崩溃产生半截文件）。
///
/// 失败不静默：持久化失败意味着下次重启回退到构造期快照，必须留下
/// `tracing::warn!` 诊断痕迹供排查。
fn persist_active(path: &Path, name: &str) {
    let Some(dir) = path.parent() else {
        tracing::warn!(path = %path.display(), "input: persist active state: no parent dir");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "input: persist active state: create dir failed");
        return;
    }
    let payload = PersistedActive {
        active: name.to_string(),
    };
    let json = match serde_json::to_string(&payload) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(error = %e, "input: persist active state: serialize failed");
            return;
        }
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &json) {
        tracing::warn!(path = %tmp.display(), error = %e, "input: persist active state: write tmp failed");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        tracing::warn!(path = %path.display(), error = %e, "input: persist active state: rename failed");
    }
}

/// 清除持久化的 active 后端状态（demote 到链尾无候选时，避免重启复活已摘除后端）。
fn clear_active_state(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            path = %path.display(),
            error = %e,
            "input: clear persisted active state failed"
        ),
    }
}

/// xdotool 是否应入链（§12.2 最后兜底）：`DISPLAY` 存在且 `xdotool` 可执行。
///
/// 刻意不依赖 `de_type`：xdotool 直连 `DISPLAY` 指向的 X server，原生 X11
/// 与 XWayland 会话均可注入。Wayland-only DE（Hyprland/Sway/WLRWayland）在
/// XWayland 会话下（`DISPLAY` 存在）此前因 `supports_x11()` 为 false 而缺
/// 最后一级兜底，ydotool 缺失时 input 完全不可用。
fn xdotool_candidate(display: Option<&std::ffi::OsStr>, has_xdotool: bool) -> bool {
    display.is_some() && has_xdotool
}

/// X11 注入通道（XTest / xdotool）在本会话是否可用。
///
/// KWin Wayland **忽略来自 XWayland 的 XTEST 注入**（实测 KDE Plasma 6.7.5：
/// 聚焦窗口下 `xdotool type/key` 对桌面零效果，命令与 X 请求均返回成功）——
/// 压入这类候选只会在整链降级到它时给出「rc=0 但无效果」的静默 no-op。KDE
/// Wayland 的原生注入通道是 `org_kde_kwin_fake_input`（链首 native 候选），
/// 故该会话不压入 X11 注入候选。其余 DE 保留：wlroots 系合成器转发 XTEST，
/// 原生 X11 会话本就以 XTest 为主通道。
fn x11_injection_usable(de_type: DesktopEnvironment) -> bool {
    x11_injection_usable_for(de_type, is_wayland_session())
}

/// [`x11_injection_usable`] 的纯逻辑（脱离环境变量，供测试覆盖判定矩阵）。
fn x11_injection_usable_for(de_type: DesktopEnvironment, is_wayland: bool) -> bool {
    !(de_type == DesktopEnvironment::KDE && is_wayland)
}

/// 会话是否为 Wayland（与 §16.1 判定同源：`WAYLAND_DISPLAY`/`WAYLAND_SOCKET`）。
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("WAYLAND_SOCKET").is_some()
}

/// 原生 X11 会话（C-054 的「原生 X11」侧）：DE 兜底判定为 `X11Generic`，或
/// 显示端点只有 X11（`DISPLAY` 存在且无 Wayland 端点）。
///
/// 不能只看 `WAYLAND_DISPLAY` 反推 Wayland：经门户/EIS 注入的会话（含由
/// systemd 拉起、环境里没有 `WAYLAND_DISPLAY` 的 Wayland 服务形态）仍属
/// Wayland 系，libei/uinput 候选必须保留；也不能只看 DE 名——DDE/XFCE 等
/// 的 X11 会话 de_type 是各自 DE，会被误判成 Wayland 系。
fn is_native_x11_session(de_type: DesktopEnvironment) -> bool {
    is_native_x11_session_for(
        de_type,
        std::env::var_os("DISPLAY").is_some(),
        is_wayland_session(),
    )
}

/// [`is_native_x11_session`] 的纯逻辑（脱离环境变量，供测试覆盖判定矩阵）。
fn is_native_x11_session_for(
    de_type: DesktopEnvironment,
    has_display: bool,
    is_wayland: bool,
) -> bool {
    !is_wayland && (de_type == DesktopEnvironment::X11Generic || has_display)
}

/// XTest 是否应入链：原生 X11 会话（`DISPLAY` 存在且非 Wayland）即压入，
/// **不按 DE 名限定**——DDE/XFCE/MATE 等 DE 的 X11 会话同样是 XTest 主通道，
/// 只有 Wayland 会话（含 KWin Wayland 的 XWayland）按 [`x11_injection_usable_for`]
/// 排除。`DISPLAY` 缺失（TTY）或 Wayland 会话不压入。
fn xtest_candidate(
    de_type: DesktopEnvironment,
    display: Option<&std::ffi::OsStr>,
    is_wayland: bool,
) -> bool {
    display.is_some() && !is_wayland && x11_injection_usable_for(de_type, is_wayland)
}

/// 通道建立失败是否值得重试（瞬时故障 vs 需人工干预）。
///
/// 可重试：DBus/EIS/进程命令的瞬时故障（会话尚未 STARTED、socket 竞争、命令超时）
/// ——立即降级会让「portal 会话延迟建立」这类可恢复故障被永久摘除（QA 复现的
/// libei 首连失败路径）。
/// 不可重试：`Permission`（含 portal 弹窗 30s 未确认——重试只会重复弹窗）与
/// 结构性不可用（`BackendUnavailable`：缺二进制、缺协议、权限不足）。
fn is_transient_setup_failure(e: &AgentShellError) -> bool {
    matches!(
        e,
        AgentShellError::DBus(_) | AgentShellError::Input(_) | AgentShellError::Timeout(_)
    )
}

impl InputDispatcher {
    /// 按 DE 探测候选集合并选出第一个可用的 active 后端。
    pub async fn new(de_type: DesktopEnvironment) -> Result<Self> {
        Self::new_with_native(de_type, None, None).await
    }

    /// 带 DE 原生注入通道的装配入口。
    ///
    /// `native`（如 KDE 的 `org_kde_kwin_fake_input`）可用时作为**链首候选**：
    /// 原生协议不经 portal 授权弹窗、不依赖 `/dev/uinput` 权限，是 Wayland 会话
    /// 唯一能保证「注入即生效」的通道（KWin 忽略 XWayland 的 XTEST 注入）。
    /// `None` 时链从 libei 开始（非 KDE / 原生协议未绑定）。
    ///
    /// `desktop`：合成器给出的桌面几何来源，供 uinput 直写把像素坐标换算成设备
    /// 绝对轴（原生通道不可用时 `--at` 的绝对坐标通路）；`None` 时该候选按
    /// 能力缺口跳过并计入可归因错误。来源在每次移动注入前重取——显示布局可能在
    /// daemon 生命周期内变化。
    pub async fn new_with_native(
        de_type: DesktopEnvironment,
        native: Option<Box<dyn InputService>>,
        desktop: Option<super::uinput::DesktopGeometrySource>,
    ) -> Result<Self> {
        let gnome_wayland = de_type == DesktopEnvironment::GNOME && !is_native_x11_session(de_type);
        let mut backends: Vec<Box<dyn InputService>> = Vec::new();
        // 首选后端探测失败的可诊断根因（仅「portal 在场但缺 ConnectToEIS」这类
        // 能力缺失；headless 无 portal / 无 session bus 是常态，不记录）。供整链
        // 无可用后端时回传可诊断错误，而非笼统 "no available backend"。
        let mut probe_failure = None;
        // 降级后端（uinput 直写）探测失败原因，与 probe_failure 一并透出。
        let mut fallback_failure = None;

        // 0. DE 原生注入通道（Wayland 会话首选）：KDE → org_kde_kwin_fake_input。
        //    无 portal 弹窗、无 uinput 权限要求；未绑定（未安装授权 .desktop /
        //    协议被过滤）时不入链，链自动退到 libei。
        if let Some(native) = native {
            backends.push(native);
        }

        // 1. libei/EIS（Wayland 首选）：portal RemoteDesktop → EI 协议。
        //    仅非原生 X11 会话（C-054「libei 仅 Wayland 系」）。不能以 DE 名
        //    代称，也不能只看 `WAYLAND_DISPLAY`：DDE 25 X11 的 de_type 是 DDE，
        //    而无显示端点的门户会话仍属 Wayland 系。探测失败不阻塞后续候选。
        if !is_native_x11_session(de_type) && !de_type.is_tty() {
            match super::libei::LibeiInput::new().await {
                Ok(libei) => {
                    backends.push(Box::new(libei.with_gnome_absolute_pointer(gnome_wayland)))
                }
                Err(e) => {
                    tracing::debug!("input: libei candidate unavailable: {e}");
                    if let Some(reason) = super::libei::missing_connect_to_eis_reason(&e) {
                        probe_failure = Some(reason.to_string());
                    }
                }
            }
        }

        // 2. ydotool（跨 DE 保底）：需要 ydotool 可执行 + /dev/uinput。
        if which::which("ydotool").is_ok() && std::path::Path::new("/dev/uinput").exists() {
            backends.push(Box::new(super::ydotool::YdotoolInput::new()));
        }

        // 3. uinput 直写（Wayland 无 ydotool 时的跨 DE 保底）：直接写
        //    /dev/uinput，不依赖 ydotool 二进制/ydotoold。仅非原生 X11 会话压入
        //    （C-054；判定同 libei）——原生 X11 由 XTest/xdotool 以像素坐标处理，
        //    uinput 的 [0,0x7fff] 设备坐标会改变 move 语义（审查 #3）。
        //    绝对坐标定位另需桌面几何来源（`desktop`）：合成器把设备轴映射到整块
        //    桌面，没有尺寸就无法换算，故几何缺失时该候选对 move 声明能力缺口
        //    （有来源则在每次注入前重取，布局变化不会用到过期包围盒）。
        //    探测 /dev/uinput 可写性，不可写/权限不足跳过候选；失败原因保存
        //    供整链空链时透出可诊断错误。
        if !is_native_x11_session(de_type) && !de_type.is_tty() {
            let uinput = match desktop {
                Some(source) => super::uinput::UinputInput::with_geometry_source(source),
                None => super::uinput::UinputInput::with_desktop(None),
            };
            match uinput {
                Ok(uinput) => backends.push(Box::new(uinput)),
                Err(e) => {
                    tracing::debug!("input: uinput direct-write candidate unavailable: {e}");
                    // 只存裸原因（剥变体前缀）：空链错误自会包裹外层变体，
                    // 重复前缀稀释诊断文案（与 libei 探测根因同口径）。
                    fallback_failure = Some(match e {
                        AgentShellError::BackendUnavailable(m) => m,
                        other => other.to_string(),
                    });
                }
            }
        }

        // 4. XTest 扩展（原生 X11）：X11 会话即压入，不按 DE 名限定——
        //    DDE 等 X11 桌面的 X11 主通道就是 XTest（此前只认 `X11Generic`，
        //    真实 DDE X11 会话因此整链无候选），Wayland 会话（含 KWin 的
        //    XWayland）由 `xtest_candidate` 排除。
        if xtest_candidate(
            de_type,
            std::env::var_os("DISPLAY").as_deref(),
            is_wayland_session(),
        ) {
            if let Ok(xtest) = super::xtest::XTestInput::new() {
                backends.push(Box::new(xtest));
            }
        }
        // 5. xdotool（X11 / XWayland 兜底）：`DISPLAY` 存在即入链——xdotool
        //    直连 `DISPLAY` 指向的 X server（原生 X11 或 XWayland 均可），
        //    不依赖 `de_type.supports_x11()`：Wayland-only DE（Hyprland/Sway/
        //    WLRWayland）在 XWayland 会话下同样可经 xdotool 注入，作为
        //    ydotool 之下的最后兜底（此前 Wayland 会话无此级时 input 全不可用）。
        //    KDE Wayland 例外见 `x11_injection_usable`。
        if xdotool_candidate(
            std::env::var_os("DISPLAY").as_deref(),
            which::which("xdotool").is_ok(),
        ) && x11_injection_usable(de_type)
        {
            backends.push(Box::new(super::xdotool::XdotoolInput::new()));
        }

        // 选择第一个可用后端。
        let mut active = None;
        for (i, b) in backends.iter().enumerate() {
            if b.is_available().await {
                active = Some(i);
                break;
            }
        }
        // 恢复操作期降级：上次 demote 持久化的后端名若仍在本链中，以其为
        // 初始 active——瞬态 daemon 重启后 doctor 显示降级后的真实后端，
        // 而非重新探测 libei 得到的构造期快照（也避免重复 portal 弹窗）。
        let state_path = active_state_path();
        if let Some(path) = &state_path {
            if let Some(i) = restore_persisted_active(path, &backends).await {
                active = Some(i);
            }
        }
        tracing::info!(
            candidates = backends.len(),
            active = active.map(|i| backends[i].name()).unwrap_or("none"),
            "input dispatcher assembled"
        );
        Ok(Self {
            backends,
            state: std::sync::Mutex::new(ActiveState {
                active,
                recovering: None,
            }),
            state_path,
            probe_failure,
            fallback_failure,
            gnome_wayland,
            op_budget: INPUT_OPERATION_BUDGET,
        })
    }

    /// 夹具装配：用给定候选链构造（不触碰环境探测、不读写状态文件）。
    ///
    /// active 取链上首个 `is_available()` 候选——与生产装配同规则；验收用例据此
    /// 复现某个真实会话的候选链（原生未绑定 / 无 ABS 的 ydotool 等）。
    pub async fn from_candidates(
        de_type: DesktopEnvironment,
        backends: Vec<Box<dyn InputService>>,
    ) -> Self {
        let mut active = None;
        for (i, b) in backends.iter().enumerate() {
            if b.is_available().await {
                active = Some(i);
                break;
            }
        }
        Self {
            backends,
            state: std::sync::Mutex::new(ActiveState {
                active,
                recovering: None,
            }),
            state_path: None,
            probe_failure: None,
            fallback_failure: None,
            gnome_wayland: de_type == DesktopEnvironment::GNOME,
            op_budget: INPUT_OPERATION_BUDGET,
        }
    }

    /// 当前激活的后端名（doctor：Healthy/Degraded 标明实际选中后端）。
    pub fn active_backend_name(&self) -> Option<&'static str> {
        self.current_active().map(|i| self.backends[i].name())
    }

    /// 授权待确认、仍可恢复的首选候选名（None = 无待恢复候选）。
    ///
    /// 只影响下一条命令先试谁；回执与 doctor 的「选中」仍取
    /// [`Self::active_backend_name`]。
    pub fn recovering_backend_name(&self) -> Option<&'static str> {
        self.current_recovering().map(|i| self.backends[i].name())
    }

    /// 当前仍在等待用户确认的候选名；依据后端真实授权状态，不看重试游标。
    pub async fn pending_authorization_name(&self) -> Option<&'static str> {
        let i = self.current_recovering()?;
        self.backends[i]
            .pending_authorization()
            .await
            .then(|| self.backends[i].name())
    }

    /// 候选后端名列表（诊断/测试用，按降级链顺序）。
    pub fn backend_names(&self) -> Vec<&'static str> {
        self.backends.iter().map(|b| b.name()).collect()
    }

    /// 首选后端（libei）探测失败的根因（None = 无前置探测或探测成功）。
    ///
    /// daemon 据此区分「有具体根因」（如 portal 缺 ConnectToEIS，透出给
    /// doctor/input_send）与「纯 TTY/空链」（无根因，doctor 回退友好文案）。
    pub fn probe_failure(&self) -> Option<&str> {
        self.probe_failure.as_deref()
    }

    /// 空链（`active == None`）时 detect 层应返回的诊断错误：携带首选后端
    /// （libei）与降级后端（uinput 直写）的探测失败原因（如 portal 缺
    /// ConnectToEIS 或 /dev/uinput 不可写），而非笼统 "no available backend"。
    /// `detect` 据此返回 `Err`，daemon 保存后经 `input_send` 透出。
    pub(crate) fn empty_chain_error(&self, de_type: DesktopEnvironment) -> AgentShellError {
        let reasons: Vec<&str> = [
            self.probe_failure.as_deref(),
            self.fallback_failure.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let reason = if reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", reasons.join("; "))
        };
        AgentShellError::BackendUnavailable(format!(
            "input: no usable input backend in {de_type} session{reason}"
        ))
    }

    /// active 后端健康检查。
    pub async fn active_health(&self) -> ComponentHealth {
        match self.current_active() {
            Some(i) => self.backends[i].health().await,
            None => ComponentHealth::Unavailable,
        }
    }

    /// 读当前 active 下标（无锁竞争时直接取）。
    fn current_active(&self) -> Option<usize> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).active
    }

    /// 读待恢复候选下标。
    fn current_recovering(&self) -> Option<usize> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recovering
    }

    /// 候选不再是「待确认」（能力缺口/通道失败/已成功建立）时清除标记。
    fn clear_recovering(&self, i: usize) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if g.recovering == Some(i) {
            g.recovering = None;
        }
    }

    /// 记录等待授权的候选：即使后续候选无一完成注入，健康行也必须知道
    /// 当前选中项仍待确认（C-024：无可用活动后端 → 不可用行）。
    fn note_pending(&self, i: usize) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if g.recovering.is_none() {
            g.recovering = Some(i);
        }
    }

    /// 记录本次真正完成注入的后端。
    ///
    /// 只有「首选候选因授权待确认而不可用、改由 `i` 完成注入」时才推进对外
    /// 选中状态并持久化：此时 `i` 就是用户实际得到服务的那一个，回执、
    /// doctor 与重启读回都必须指向它，而首选候选降为待恢复项。
    ///
    /// 能力缺口跳过的候选不在此列——它对其它操作仍然可用，继续作为选中后端
    /// （C-034⑤：回退链每一跳保持同一语义）。
    fn note_injection(&self, i: usize, pending_from: Option<usize>) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let recovering = g.recovering;
        if let Some(preferred) = pending_from {
            if preferred != i {
                g.recovering = Some(preferred);
            }
        }
        // 授权晚确认的首选候选自己完成了注入：切回它并清除待恢复标记。
        if recovering == Some(i) {
            g.recovering = None;
        }
        // 实际注入后端成为对外选中后端（回执/doctor/持久化一致）。
        let switched = g.active != Some(i) && (pending_from.is_some() || recovering == Some(i));
        if switched {
            g.active = Some(i);
            if let Some(path) = self.state_path.as_deref() {
                persist_active(path, self.backends[i].name());
            }
        }
    }

    /// 把失败后端从 active 摘除，active 前进到下一候选（末尾则 None）。
    ///
    /// 仅当 `failed` 仍是当前 active 时才推进——并发下其它调用可能已摘除
    /// 更靠前的后端，此时保持现状。持久化在锁内完成：并发 demote 串行化，
    /// 避免旧写入的 rename 后完成覆盖新状态（lost update）。
    fn demote(&self, failed: usize) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if g.recovering == Some(failed) {
            g.recovering = None;
        }
        if g.active != Some(failed) {
            return;
        }
        let next = (failed + 1 < self.backends.len()).then_some(failed + 1);
        g.active = next;
        // 锁内持久化新的 active 后端；demote 到链尾（None）时清除状态文件，
        // 避免瞬态 daemon 重启后复活已摘除后端。
        if let Some(path) = self.state_path.as_deref() {
            match next {
                Some(i) => persist_active(path, self.backends[i].name()),
                None => clear_active_state(path),
            }
        }
    }

    /// 在降级链上执行一次注入操作：先按 `supports` 跳过能力缺口候选（不摘除），
    /// 再逐个后端建立通道（`ensure_ready`，瞬态失败按 §19 重试后仍失败即摘除）；
    /// 通道就绪后注入一次，注入期错误直接返回，不降级重放（避免已注入部分事件
    /// 后回落造成的重复键击/点击/文本）。
    async fn dispatch(&self, op: Op<'_>) -> Result<()> {
        self.dispatch_used(op).await.map(|_| ())
    }

    /// 本次注入实际完成的后端名（C-054 回执）。
    ///
    /// 回执必须指向真正完成注入的候选：例如 ydotool 在场但被 GNOME 绝对定位
    /// 排除、由 uinput 完成本次点击时，回执不得沿用持久的 active 名。普通操作
    /// 的持久选路仍由 [`Self::note_injection`] 决定，不因本次回执改变。
    async fn dispatch_used(&self, op: Op<'_>) -> Result<&'static str> {
        let state = std::sync::Arc::new(std::sync::Mutex::new(DispatchState::default()));
        let started = tokio::time::Instant::now();
        let inner_deadline = started + self.inner_budget();
        let outer = started + self.op_budget + OUTER_TIMEOUT_GRACE;
        match tokio::time::timeout_at(outer, self.dispatch_inner(op, inner_deadline, &state)).await
        {
            Ok(Ok(index)) => Ok(self.backends[index].name()),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                // 外层兜底超时只应在后端忽略内层截止时触发；若已拿到“授权
                // 待确认”，仍必须保留主回执与后备原因，不能被通用超时覆盖。
                let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(err) = st.take_pending(Some(format!(
                    "operation budget {}ms exhausted before a fallback candidate completed",
                    self.op_budget.as_millis()
                ))) {
                    return Err(err);
                }
                drop(st);
                let backend = self.active_backend_name().unwrap_or("none");
                Err(AgentShellError::Timeout(format!(
                    "input: {} did not complete within {}ms on backend {backend} \
                     (channel setup or injection exceeded the command budget)",
                    op.capability(),
                    self.op_budget.as_millis()
                )))
            }
        }
    }

    /// 给后端候选的剩余预算：操作预算扣除收尾余量。
    fn inner_budget(&self) -> Duration {
        self.op_budget.saturating_sub(self.return_reserve())
    }

    /// 收尾余量随操作预算缩放：短预算测试也不能被固定余量一次性吃光。
    fn return_reserve(&self) -> Duration {
        (self.op_budget / 20).min(DISPATCH_RETURN_RESERVE)
    }

    fn injection_timeout(&self, op: Op<'_>, backend: &str) -> AgentShellError {
        AgentShellError::Timeout(format!(
            "input: {} did not complete within {}ms on backend {backend} \
             (channel setup or injection exceeded the command budget)",
            op.capability(),
            self.op_budget.as_millis()
        ))
    }

    /// [`Self::dispatch`] 本体：外层仅作兜底，内层按操作截止约束 retry 与注入。
    async fn dispatch_inner(
        &self,
        op: Op<'_>,
        inner_deadline: tokio::time::Instant,
        state: &std::sync::Arc<std::sync::Mutex<DispatchState>>,
    ) -> Result<usize> {
        // 待恢复候选优先：上一条命令等授权超时后用户可能已经确认弹窗，本次
        // 应先接续该会话；它仍未就绪时再按链顺序降级。
        let mut idx = self.current_recovering().or_else(|| self.current_active());
        let mut unsupported = 0usize;
        // 本次操作里因授权待确认而让位的首选候选：后续候选完成注入时，它才是
        // 「待恢复」的那一个。
        let mut pending_from: Option<usize> = None;
        while let Some(i) = idx {
            let backend = self.backends[i].as_ref();
            // GNOME Wayland 全桌面绝对定位只允许 libei/EIS 与具备布局映射的
            // uinput 承接（C-054）：ydotool/xdotool 即使声明绝对轴或返回零也
            // 必须跳过，不得作为后备。
            if self.gnome_wayland
                && matches!(op, Op::Move(..) | Op::ClickAt(..))
                && !backend.gnome_absolute_pointer_eligible()
            {
                tracing::debug!(
                    backend = self.backends[i].name(),
                    "input: backend excluded from GNOME Wayland absolute pointer; trying next candidate"
                );
                state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .gaps
                    .push((
                        self.backends[i].name(),
                        "excluded from GNOME Wayland absolute pointer (only libei/EIS and layout-mapped uinput qualify)"
                            .into(),
                    ));
                idx = self.next_index(i);
                continue;
            }
            if !backend.supports(op) {
                // 能力缺口：只跳过本次操作，不摘除、不污染 active（见 trait 文档）。
                tracing::debug!(
                    backend = self.backends[i].name(),
                    "input: backend lacks capability for this op; trying next candidate"
                );
                unsupported += 1;
                idx = self.next_index(i);
                continue;
            }
            // 通道建立/能力校验失败发生在任何注入之前——可安全降级重放。
            match self.ensure_ready_retrying(i, op, inner_deadline).await {
                SetupAttempt::Ready => {}
                // 建立期确认的能力缺口：与 `supports` 声明的缺口同类处理——
                // 只跳过本次操作，候选留在链上供其它操作使用。
                SetupAttempt::Failed(SetupFailure::CapabilityGap(reason)) => {
                    tracing::debug!(
                        backend = self.backends[i].name(),
                        reason = %reason,
                        "input: backend confirmed capability gap at setup; trying next candidate"
                    );
                    self.clear_recovering(i);
                    state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .gaps
                        .push((self.backends[i].name(), reason));
                    idx = self.next_index(i);
                    continue;
                }
                // 授权确认仍在等待：本次命令超预算，但不摘除候选——用户可能
                // 随后确认弹窗，下一条命令应再次尝试该后端。
                SetupAttempt::Failed(SetupFailure::Pending(e)) => {
                    tracing::warn!(
                        backend = self.backends[i].name(),
                        error = %e,
                        "input: backend setup pending; keeping candidate"
                    );
                    pending_from.get_or_insert(i);
                    self.note_pending(i);
                    state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .pending_err
                        .get_or_insert(e);
                    idx = self.next_index(i);
                    continue;
                }
                SetupAttempt::Failed(SetupFailure::Unavailable(e)) => {
                    tracing::warn!(
                        backend = self.backends[i].name(),
                        error = %e,
                        "input: backend setup failed; demoting to next candidate"
                    );
                    state.lock().unwrap_or_else(|p| p.into_inner()).last_err = Some(e);
                    // 摘除只在 `i` 仍是 active 时真正推进 active 指针（持久化随之更新）；
                    // 游标一律单调前进、**不回读** `current_active()`——失败候选位于
                    // active 之后时 demote 不推进，回读会退回到已跳过的候选：与能力
                    // 缺口跳过叠加即成死循环，永不返回要求的显式错误。
                    self.demote(i);
                    idx = self.next_index(i);
                    continue;
                }
                // 操作预算已尽：结束本次候选遍历。尚未尝试的候选不是故障，
                // 绝不摘除（C-055）；已尝试但等到截止的候选仍按通道超时摘除。
                // 已有待授权主回执与诊断由后续统一收尾保留。
                SetupAttempt::BudgetExhausted { error, attempted } => {
                    tracing::warn!(
                        backend = self.backends[i].name(),
                        error = %error,
                        attempted,
                        "input: operation budget exhausted while establishing backend; \
                         ending candidate traversal"
                    );
                    state.lock().unwrap_or_else(|p| p.into_inner()).last_err = Some(error);
                    if attempted {
                        self.demote(i);
                    }
                    break;
                }
            }
            // 通道就绪：注入一次。注入期错误不再降级重放。
            let remaining = inner_deadline.saturating_duration_since(tokio::time::Instant::now());
            let grant = remaining.saturating_sub(BACKEND_BUDGET_MARGIN);
            let result = if grant.is_zero() {
                Err(self.injection_timeout(op, backend.name()))
            } else {
                let inject = async {
                    match op {
                        Op::Key(c) => backend.send_key(c).await,
                        Op::Text(t, d) => backend.type_text(t, d).await,
                        Op::Move(x, y) => backend.mouse_move_within(x, y, grant).await,
                        Op::Click(b) => backend.mouse_click(b).await,
                        Op::ClickAt(x, y, b) => backend.mouse_click_at_within(x, y, b, grant).await,
                        Op::Scroll(dx, dy) => backend.mouse_scroll(dx, dy).await,
                    }
                };
                match tokio::time::timeout_at(inner_deadline, inject).await {
                    Ok(result) => result,
                    Err(_) => Err(self.injection_timeout(op, backend.name())),
                }
            };
            // 成功注入后才记录：授权待确认而让位的首选候选降为待恢复项，
            // 实际注入后端成为对外选中后端（回执/doctor/持久化一致）。
            if result.is_ok() {
                self.note_injection(i, pending_from);
                return Ok(i);
            }
            // 注入期失败不降级重放（C-055）；但命令以失败收尾且首选候选仍在等
            // 授权时，结果必须是「需授权」（C-161/AC-122）——低位候选的注入失败
            // 不得把它掩盖成通用后端错误（真实链：libei 待确认 → ydotool 无
            // ydotoold socket，曾把 1004 报成 1005）。
            let failure = result.expect_err("result checked above");
            {
                let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
                if st.pending_err.is_some() {
                    tracing::warn!(
                        backend = self.backends[i].name(),
                        error = %failure,
                        "input: injection failed on a fallback candidate; reporting the \
                         authorization still pending at budget end"
                    );
                    let err = st
                        .take_pending(Some(failure.to_string()))
                        .expect("pending checked");
                    return Err(err);
                }
            }
            return Err(failure);
        }
        // 授权待确认优先于后续候选的通用建立失败（C-161/AC-122：瞬态形态下
        // 预算结束时授权未完成，返回需授权结果）；其余建立失败透出原错误类型
        // （Permission 等语义不丢）；只有「无候选可服务该操作」才是能力缺口错误。
        // 无候选完成且授权仍待确认时，几何/设备错误作为辅助诊断保留（C-054）。
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.pending_err.is_some() {
            return Err(st.take_pending(None).expect("pending checked"));
        }
        if st.last_err.is_some() {
            // 非待确认路径同样不得丢弃后备候选的布局／几何根因：首选候
            // 选建链失败后，用户仍需知道后备为什么也不能完成本次定位。
            return Err(st.take_last().expect("last error checked"));
        }
        let gaps = st.gaps.clone();
        drop(st);
        Err(self.no_candidate_error(op, unsupported, &gaps))
    }

    /// `ensure_ready` 的通道建立重试（§19：首次 + 重试共 `INPUT_RETRIES` 次）。
    ///
    /// 只重试瞬态失败（连接/会话尚未就绪、DBus/EIS 竞态）：立即降级会让「portal
    /// 会话延迟建立」这类可恢复故障被永久摘除。授权类失败（`Permission`，含
    /// portal 弹窗未确认）与能力缺口都不重试——前者重试只会重复弹窗，后者重试
    /// 结论不变。
    async fn ensure_ready_retrying(
        &self,
        i: usize,
        op: Op<'_>,
        inner_deadline: tokio::time::Instant,
    ) -> SetupAttempt {
        let backend = self.backends[i].as_ref();
        let mut attempt = 0u32;
        loop {
            let remaining = inner_deadline.saturating_duration_since(tokio::time::Instant::now());
            let grant = remaining.saturating_sub(BACKEND_BUDGET_MARGIN);
            if grant.is_zero() {
                return SetupAttempt::BudgetExhausted {
                    error: AgentShellError::Timeout(format!(
                        "input: backend {} did not establish its channel within {}ms",
                        backend.name(),
                        self.op_budget.as_millis()
                    )),
                    attempted: false,
                };
            }
            let outcome = match tokio::time::timeout_at(
                inner_deadline,
                backend.ensure_ready_within(op, grant),
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    return SetupAttempt::BudgetExhausted {
                        error: AgentShellError::Timeout(format!(
                            "input: backend {} did not establish its channel within {}ms",
                            backend.name(),
                            self.op_budget.as_millis()
                        )),
                        attempted: true,
                    }
                }
            };
            match outcome {
                Ok(()) => return SetupAttempt::Ready,
                Err(SetupFailure::CapabilityGap(reason)) => {
                    return SetupAttempt::Failed(SetupFailure::CapabilityGap(reason))
                }
                Err(SetupFailure::Pending(e)) => {
                    return SetupAttempt::Failed(SetupFailure::Pending(e))
                }
                Err(SetupFailure::Unavailable(e)) => {
                    attempt += 1;
                    if attempt >= INPUT_RETRIES || !is_transient_setup_failure(&e) {
                        return SetupAttempt::Failed(SetupFailure::Unavailable(e));
                    }
                    let backoff = Duration::from_millis(100 * u64::from(attempt));
                    if tokio::time::Instant::now() + backoff >= inner_deadline {
                        return SetupAttempt::Failed(SetupFailure::Unavailable(e));
                    }
                    tracing::debug!(
                        backend = self.backends[i].name(),
                        attempt,
                        error = %e,
                        "input: transient setup failure; retrying"
                    );
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }

    /// 链上无候选能服务该操作时的错误（C-043 能力缺失）。
    ///
    /// 与「候选建立失败」区分：本错误表示**能力**问题（如整条链都没有绝对坐标
    /// 定位能力），文案须点名缺什么能力、哪个候选为什么缺，并带上整链的探测
    /// 根因——用户看到「不带 `--at` 的点击可用」时才能理解坐标版为何失效。
    fn no_candidate_error(
        &self,
        op: Op<'_>,
        unsupported: usize,
        gaps: &[(&'static str, String)],
    ) -> AgentShellError {
        if unsupported == 0 && gaps.is_empty() {
            return AgentShellError::BackendUnavailable(
                "input: no available backend in this session".into(),
            );
        }
        let mut details: Vec<String> = Vec::new();
        for (name, reason) in gaps {
            details.push(format!("{name}: {reason}"));
        }
        if unsupported > 0 {
            details.push(format!(
                "{unsupported} candidate(s) declared no capability for this operation"
            ));
        }
        for reason in [
            self.probe_failure.as_deref(),
            self.fallback_failure.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            details.push(format!("probe: {reason}"));
        }
        AgentShellError::BackendUnavailable(format!(
            "input: no backend in this session can perform {}: {}",
            op.capability(),
            details.join("; ")
        ))
    }

    /// 链上 `i` 之后的下一候选下标（能力缺口跳过用，不改动 active）。
    fn next_index(&self, i: usize) -> Option<usize> {
        (i + 1 < self.backends.len()).then_some(i + 1)
    }

    /// 注入按键组合（经降级链，失败自动回落）。
    pub async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        self.dispatch(Op::Key(combo)).await
    }

    /// 注入按键组合并返回本次实际完成的后端名。
    pub async fn send_key_used(&self, combo: &KeyCombo) -> Result<&'static str> {
        self.dispatch_used(Op::Key(combo)).await
    }

    /// 键入文本（经降级链，失败自动回落）。
    pub async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        self.dispatch(Op::Text(text, delay_ms)).await
    }

    /// 键入文本并返回本次实际完成的后端名。
    pub async fn type_text_used(&self, text: &str, delay_ms: u32) -> Result<&'static str> {
        self.dispatch_used(Op::Text(text, delay_ms)).await
    }

    /// 移动鼠标（经降级链，失败自动回落）。
    pub async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.dispatch(Op::Move(x, y)).await
    }

    /// 点击鼠标（经降级链，失败自动回落）。
    pub async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.dispatch(Op::Click(button)).await
    }

    /// 点击鼠标并返回本次实际完成的后端名。
    pub async fn mouse_click_used(&self, button: MouseButton) -> Result<&'static str> {
        self.dispatch_used(Op::Click(button)).await
    }

    /// 带坐标的点击（C-054）。
    ///
    /// GNOME Wayland 上同一候选必须完成移动与按钮，并按同一布局序号核对；
    /// 其他会话保持原两段语义（移动沿绝对坐标能力筛链，点击由 active 候选完成）。
    pub async fn click_at(&self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.click_at_used(x, y, button).await.map(|_| ())
    }

    /// 带坐标的点击并返回本次实际完成点击的后端名（C-054 回执）。
    pub async fn click_at_used(&self, x: i32, y: i32, button: MouseButton) -> Result<&'static str> {
        if self.gnome_wayland {
            self.dispatch_used(Op::ClickAt(x, y, button)).await
        } else {
            let _ = self.dispatch_used(Op::Move(x, y)).await?;
            self.dispatch_used(Op::Click(button)).await
        }
    }

    /// 滚动（经降级链，失败自动回落）。
    pub async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.dispatch(Op::Scroll(dx, dy)).await
    }

    /// 滚动并返回本次实际完成的后端名。
    pub async fn mouse_scroll_used(&self, dx: i32, dy: i32) -> Result<&'static str> {
        self.dispatch_used(Op::Scroll(dx, dy)).await
    }
}

#[cfg(test)]
impl InputDispatcher {
    /// 测试装配：空链 + 指定探测原因——`InputComponentHandle::detect` 空链
    /// 错误路径的确定性构造（真实探测是环境绑定的 I/O，无法离线复现）。
    pub(crate) fn test_empty(probe_failure: Option<String>) -> Self {
        InputDispatcher {
            backends: Vec::new(),
            state: std::sync::Mutex::new(ActiveState::default()),
            state_path: None,
            probe_failure,
            fallback_failure: None,
            gnome_wayland: false,
            op_budget: INPUT_OPERATION_BUDGET,
        }
    }

    pub(crate) fn set_op_budget_for_test(&mut self, budget: Duration) {
        self.op_budget = budget;
    }
}

/// 在授权待确认的主错误后附加几何/设备等辅助诊断（C-054 / C-161）。
fn append_diagnostics(err: AgentShellError, diagnostics: &[String]) -> AgentShellError {
    if diagnostics.is_empty() {
        return err;
    }
    let suffix = format!("; auxiliary diagnostics: {}", diagnostics.join("; "));
    match err {
        AgentShellError::Permission(msg) => AgentShellError::Permission(format!("{msg}{suffix}")),
        AgentShellError::BackendUnavailable(msg) => {
            AgentShellError::BackendUnavailable(format!("{msg}{suffix}"))
        }
        AgentShellError::DBus(msg) => AgentShellError::DBus(format!("{msg}{suffix}")),
        AgentShellError::Input(msg) => AgentShellError::Input(format!("{msg}{suffix}")),
        AgentShellError::Timeout(msg) => AgentShellError::Timeout(format!("{msg}{suffix}")),
        other => AgentShellError::Input(format!("{other}{suffix}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::{KeyName, ModifierMask};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// 记录探测顺序的假后端：第 N 个实例前 N-1 次探测返回 false。
    #[derive(Clone)]
    struct FakeBackend {
        name: &'static str,
        fail_first: Arc<AtomicUsize>,
        probed: Arc<AtomicUsize>,
        inject_ok: bool,
    }

    impl FakeBackend {
        fn new(name: &'static str, fail_count: usize) -> Self {
            Self {
                name,
                fail_first: Arc::new(AtomicUsize::new(fail_count)),
                probed: Arc::new(AtomicUsize::new(0)),
                inject_ok: true,
            }
        }
    }

    /// 注入即失败的假后端（验证错误透传）。
    struct FailingBackend;

    #[async_trait]
    impl InputService for FailingBackend {
        fn name(&self) -> &'static str {
            "failing"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Err(AgentShellError::Input("injection refused".into()))
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            unimplemented!()
        }
    }

    /// 通道建立即失败的假后端（模拟 libei 会话建立失败 `AccessDenied`）。
    struct SetupFailingBackend;

    #[async_trait]
    impl InputService for SetupFailingBackend {
        fn name(&self) -> &'static str {
            "setup-failing"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            Err(AgentShellError::BackendUnavailable("setup refused".into()).into())
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            unimplemented!("never reached: ensure_ready fails first")
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            unimplemented!()
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl InputService for FakeBackend {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn is_available(&self) -> bool {
            let n = self.probed.fetch_add(1, Ordering::SeqCst);
            n >= self.fail_first.load(Ordering::SeqCst)
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            if self.inject_ok {
                Ok(())
            } else {
                Err(AgentShellError::Input("no".into()))
            }
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    fn combo(ctrl: bool) -> KeyCombo {
        KeyCombo {
            keys: vec![agent_shell_core::types::Key::Named(KeyName::Return)],
            modifiers: if ctrl {
                ModifierMask::CTRL
            } else {
                ModifierMask::NONE
            },
        }
    }

    /// 用假后端组装 dispatcher 的测试通道（绕过真机探测）。
    fn dispatch_with(
        backends: Vec<Box<dyn InputService>>,
        active: Option<usize>,
    ) -> InputDispatcher {
        // 通过模块内私有字段构造——同 crate 测试可见。
        InputDispatcher {
            backends,
            state: std::sync::Mutex::new(ActiveState {
                active,
                recovering: None,
            }),
            state_path: None,
            probe_failure: None,
            fallback_failure: None,
            gnome_wayland: false,
            op_budget: INPUT_OPERATION_BUDGET,
        }
    }

    #[tokio::test]
    async fn picks_first_available_backend_in_chain_order() {
        let a = FakeBackend::new("a", usize::MAX); // 永不可用
        let b = FakeBackend::new("b", 0); // 首次即可用
        let c = FakeBackend::new("c", 0);
        let d = dispatch_with(vec![Box::new(a), Box::new(b), Box::new(c)], None);
        let d = reselect(d).await;
        assert_eq!(d.active_backend_name(), Some("b"));
    }

    #[tokio::test]
    async fn no_available_backend_yields_none_not_panic() {
        let a = FakeBackend::new("a", usize::MAX);
        let d = dispatch_with(vec![Box::new(a)], None);
        let d = reselect(d).await;
        assert_eq!(d.active_backend_name(), None);
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
    }

    #[test]
    fn empty_chain_error_composes_probe_and_fallback_reasons() {
        // 首选（libei）与降级（uinput）探测都失败时，空链错误必须同时透出
        // 两个原因（验收标准 2：/dev/uinput 不可用可诊断）。
        let d = InputDispatcher {
            backends: Vec::new(),
            state: std::sync::Mutex::new(ActiveState::default()),
            state_path: None,
            probe_failure: Some("portal backend does not support EIS".into()),
            fallback_failure: Some("/dev/uinput not writable: Permission denied".into()),
            gnome_wayland: false,
            op_budget: INPUT_OPERATION_BUDGET,
        };
        let err = d.empty_chain_error(DesktopEnvironment::DDE).to_string();
        assert!(err.contains("portal backend does not support EIS"), "{err}");
        assert!(err.contains("/dev/uinput not writable"), "{err}");
    }

    #[tokio::test]
    async fn delegation_reaches_active_backend() {
        let dead = FakeBackend::new("dead", usize::MAX);
        let live = FakeBackend::new("live", 0);
        let d = dispatch_with(vec![Box::new(dead), Box::new(live)], None);
        let d = reselect(d).await;
        assert_eq!(d.active_backend_name(), Some("live"));
        d.send_key(&combo(false)).await.expect("send_key delegates");
        d.type_text("hi", 10).await.expect("type_text delegates");
        d.mouse_move(5, 6).await.expect("mouse_move delegates");
        d.mouse_click(MouseButton::Left)
            .await
            .expect("mouse_click delegates");
        d.mouse_scroll(0, -3).await.expect("mouse_scroll delegates");
    }

    #[tokio::test]
    async fn backend_error_surfaces_as_input_error() {
        let d = dispatch_with(vec![Box::new(FailingBackend)], Some(0));
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(matches!(err, AgentShellError::Input(msg) if msg.contains("refused")));
    }

    #[tokio::test]
    async fn operation_falls_back_when_active_backend_setup_fails() {
        let failing = SetupFailingBackend; // ensure_ready 恒失败（注入前）
        let ok = FakeBackend::new("ok", 0); // inject_ok = true
        let d = dispatch_with(vec![Box::new(failing), Box::new(ok)], Some(0));
        // active = "setup-failing"；通道建立失败后应摘除并降级到 "ok"。
        d.send_key(&combo(true))
            .await
            .expect("falls back to next backend");
        assert_eq!(d.active_backend_name(), Some("ok"));
    }

    #[tokio::test]
    async fn injection_failure_is_not_replayed_on_next_backend() {
        // 通道就绪后的注入期错误（send_key 已可能产生副作用）不应降级重放。
        let failing = FailingBackend; // ensure_ready 默认 Ok，send_key 失败
        let ok = FakeBackend::new("ok", 0);
        let d = dispatch_with(vec![Box::new(failing), Box::new(ok)], Some(0));
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(matches!(err, AgentShellError::Input(msg) if msg.contains("refused")));
        // 未降级：active 仍停留在注入期失败的后端。
        assert_eq!(d.active_backend_name(), Some("failing"));
    }

    #[test]
    fn xdotool_candidate_requires_display_and_binary() {
        // §12.2 兜底：`DISPLAY` 存在（原生 X11 或 XWayland）且 `xdotool` 可
        // 执行即入链；不依赖 de_type（Wayland-only DE 的 XWayland 会话同样
        // 可经 xdotool 注入）。
        assert!(!xdotool_candidate(None, true), "无 DISPLAY 不压入");
        assert!(
            !xdotool_candidate(Some(std::ffi::OsStr::new(":0")), false),
            "无 xdotool 不压入"
        );
        assert!(xdotool_candidate(Some(std::ffi::OsStr::new(":0")), true));
    }

    /// 能力缺口候选：只对 `Op::Move` 声明不支持（模拟 uinput 直写无桌面尺寸）。
    struct MoveUnsupportedBackend {
        injected: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for MoveUnsupportedBackend {
        fn name(&self) -> &'static str {
            "move-gap"
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn supports(&self, op: Op<'_>) -> bool {
            !matches!(op, Op::Move(..))
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            self.injected.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unreachable!("dispatcher must skip unsupported op, not call it")
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    /// 建立期才确认能力缺口的后端（复刻 libei：门户只授权部分设备，
    /// 绝对指针能力在会话建立后才可知）。
    struct LateGapBackend {
        keys: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for LateGapBackend {
        fn name(&self) -> &'static str {
            "late-gap"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, op: Op<'_>) -> Result<(), SetupFailure> {
            match op {
                Op::Move(..) => Err(SetupFailure::CapabilityGap(
                    "libei: no absolute-pointer capability".into(),
                )),
                _ => Ok(()),
            }
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            self.keys.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unreachable!("dispatcher must skip the candidate, not call the gap op")
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    /// 瞬态建立失败的假后端：前 `fail_times` 次 `ensure_ready` 报 DBus 故障。
    struct FlakySetupBackend {
        fail_times: usize,
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for FlakySetupBackend {
        fn name(&self) -> &'static str {
            "flaky"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_times {
                Err(AgentShellError::DBus("session not started yet".into()).into())
            } else {
                Ok(())
            }
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    /// 授权未授予的假后端（portal 弹窗未确认）：`ensure_ready` 报 Permission。
    struct ConsentDeniedBackend {
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for ConsentDeniedBackend {
        fn name(&self) -> &'static str {
            "consent-denied"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(AgentShellError::Permission(
                "portal RemoteDesktop Start 授权未在 30s 内确认".into(),
            )
            .into())
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn capability_gap_skips_op_without_demoting_backend() {
        // uinput 直写无法定位绝对坐标：`mouse_move` 应跳到支持该操作的候选，
        // 而该后端对 `send_key` 仍保持 active（不被摘除）。
        let injected = Arc::new(AtomicUsize::new(0));
        let gap = MoveUnsupportedBackend {
            injected: Arc::clone(&injected),
        };
        let ok = FakeBackend::new("ok", 0);
        let d = dispatch_with(vec![Box::new(gap), Box::new(ok)], Some(0));

        d.mouse_move(100, 200).await.expect("falls through to ok");
        assert_eq!(
            d.active_backend_name(),
            Some("move-gap"),
            "capability gap must not demote the backend"
        );

        d.send_key(&combo(true))
            .await
            .expect("gap backend handles keys");
        assert_eq!(injected.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn capability_skip_then_setup_failure_terminates() {
        // 回归（审查阻塞项 2）：能力缺口跳过推进了游标，其后候选建立失败时若回读
        // `current_active()` 会退回到已跳过的候选——「跳过 + 失败」交替即死循环，
        // 永远拿不到要求的显式错误。游标必须单调前进。
        let gap = MoveUnsupportedBackend {
            injected: Arc::new(AtomicUsize::new(0)),
        };
        let dead = SetupFailingBackend; // ensure_ready 恒失败（BackendUnavailable）
        let d = dispatch_with(vec![Box::new(gap), Box::new(dead)], Some(0));
        let outcome = tokio::time::timeout(Duration::from_secs(5), d.mouse_move(1, 1)).await;
        let err = outcome
            .expect("dispatch must terminate instead of backtracking forever")
            .unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        // 能力缺口候选未摘除（active 仍是它）：后续 type/key 仍可用该后端。
        assert_eq!(d.active_backend_name(), Some("move-gap"));
    }

    #[tokio::test]
    async fn setup_stage_capability_gap_skips_without_demoting() {
        // 能力缺口可能在通道建立后才确认（门户按设备授权）：必须只跳过本次操作、
        // 保留候选——否则一次 `--at` 会把该后端从整链摘除，后续 type/key 一起
        // 失去它（C-034⑤ 回退链每一跳保持同一语义）。
        let keys = Arc::new(AtomicUsize::new(0));
        let gap = LateGapBackend {
            keys: Arc::clone(&keys),
        };
        let ok = FakeBackend::new("ok", 0);
        let d = dispatch_with(vec![Box::new(gap), Box::new(ok)], Some(0));

        d.mouse_move(10, 20)
            .await
            .expect("falls through to a candidate that supports the op");
        assert_eq!(
            d.active_backend_name(),
            Some("late-gap"),
            "setup-stage capability gap must not demote the candidate"
        );
        d.send_key(&combo(true))
            .await
            .expect("key op still served by the gapped candidate");
        assert_eq!(keys.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn setup_stage_capability_gap_error_names_capability_and_reason() {
        // 整链无候选支持该操作时，错误必须点名缺的能力并带上候选给出的原因
        // （C-043：能力缺失不得与「参数语义不满足」混同，也不得笼统报「不支持」）。
        let d = dispatch_with(
            vec![Box::new(LateGapBackend {
                keys: Arc::new(AtomicUsize::new(0)),
            })],
            Some(0),
        );
        let err = d.mouse_move(1, 2).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("absolute-pointer")
                    && m.contains("late-gap: libei: no absolute-pointer capability")),
            "got: {err:?}"
        );
        assert_eq!(d.active_backend_name(), Some("late-gap"));
    }

    #[tokio::test]
    async fn no_capable_candidate_reports_capability_gap() {
        // 全链能力缺口：错误必须指向能力缺口（而非「无可用后端」），
        // 且不得静默返回 Ok。
        let gap = MoveUnsupportedBackend {
            injected: Arc::new(AtomicUsize::new(0)),
        };
        let d = dispatch_with(vec![Box::new(gap)], Some(0));
        let err = d.mouse_move(1, 1).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("absolute-pointer") && m.contains("no capability")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn transient_setup_failure_is_retried_before_demote() {
        // QA 复现：libei 首连（portal 会话延迟建立）瞬态失败即被摘除 → 后端
        // 永久丢失。瞬态失败须先重试，成功则保持 active。
        let attempts = Arc::new(AtomicUsize::new(0));
        let flaky = FlakySetupBackend {
            fail_times: 1,
            attempts: Arc::clone(&attempts),
        };
        let d = dispatch_with(vec![Box::new(flaky)], Some(0));
        d.send_key(&combo(true)).await.expect("retry recovers");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "1 retry after 1 failure"
        );
        assert_eq!(d.active_backend_name(), Some("flaky"));
    }

    #[tokio::test]
    async fn permission_setup_failure_demotes_without_retry() {
        // 授权未授予（弹窗未确认）不是瞬态故障：重试只会重复弹窗，直接降级。
        let attempts = Arc::new(AtomicUsize::new(0));
        let denied = ConsentDeniedBackend {
            attempts: Arc::clone(&attempts),
        };
        let ok = FakeBackend::new("ok", 0);
        let d = dispatch_with(vec![Box::new(denied), Box::new(ok)], Some(0));
        d.send_key(&combo(true)).await.expect("falls back to ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "no retry on Permission");
        assert_eq!(d.active_backend_name(), Some("ok"));
    }

    /// 永不返回的通道建立（复刻 portal 弹窗无人应答）：必须由操作预算截断。
    struct HangingSetupBackend;

    #[async_trait]
    impl InputService for HangingSetupBackend {
        fn name(&self) -> &'static str {
            "hanging"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            std::future::pending::<Result<(), SetupFailure>>().await
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            unreachable!("setup never completes")
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            unreachable!("setup never completes")
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unreachable!("setup never completes")
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            unreachable!("setup never completes")
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            unreachable!("setup never completes")
        }
    }

    /// 授权等待中的通道建立（弹窗发出但用户尚未确认）。
    struct PendingSetupBackend {
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for PendingSetupBackend {
        fn name(&self) -> &'static str {
            "pending"
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn gnome_absolute_pointer_eligible(&self) -> bool {
            true
        }
        async fn pending_authorization(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(SetupFailure::Pending(AgentShellError::Permission(
                "portal RemoteDesktop Start 授权未确认".into(),
            )))
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn hanging_setup_is_cut_by_operation_budget() {
        // C-154：单次调用不得把超时预算放大——建立过程不返回时，操作必须在
        // 自己的预算内给出显式超时错误，而不是让 CLI 等到自身 5s 预算耗尽。
        let mut d = dispatch_with(vec![Box::new(HangingSetupBackend)], Some(0));
        d.op_budget = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Timeout(m) if m.contains("50ms")),
            "got: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "operation budget must cut the hanging setup: {:?}",
            started.elapsed()
        );
    }

    /// 建立期耗光操作预算的候选（复刻慢通道吃满整条命令）。
    struct BudgetHogBackend;

    #[async_trait]
    impl InputService for BudgetHogBackend {
        fn name(&self) -> &'static str {
            "hog"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            std::future::pending::<Result<(), SetupFailure>>().await
        }
        async fn ensure_ready_within(
            &self,
            _op: Op<'_>,
            budget: Duration,
        ) -> Result<(), SetupFailure> {
            tokio::time::sleep(budget + Duration::from_millis(100)).await;
            Err(SetupFailure::Unavailable(AgentShellError::Timeout(
                "slow channel".into(),
            )))
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            unreachable!("budget hog never injects")
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            unreachable!("budget hog never injects")
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unreachable!("budget hog never injects")
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            unreachable!("budget hog never injects")
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            unreachable!("budget hog never injects")
        }
    }

    /// 计数型健康候选：验证预算耗尽后未被调用、未被摘除，下一条命令可注入。
    struct CountingHealthyBackend {
        clicks: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for CountingHealthyBackend {
        fn name(&self) -> &'static str {
            "healthy"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            self.clicks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn budget_exhaustion_keeps_untried_candidate_for_next_command() {
        let clicks = Arc::new(AtomicUsize::new(0));
        let mut d = dispatch_with(
            vec![
                Box::new(BudgetHogBackend),
                Box::new(CountingHealthyBackend {
                    clicks: Arc::clone(&clicks),
                }),
            ],
            Some(0),
        );
        d.op_budget = Duration::from_millis(80);

        let err = d
            .mouse_click(MouseButton::Left)
            .await
            .expect_err("the first candidate consumes the whole budget");
        assert!(
            matches!(&err, AgentShellError::Timeout(m) if m.contains("80ms")),
            "got: {err:?}"
        );
        assert_eq!(
            clicks.load(Ordering::SeqCst),
            0,
            "the healthy fallback must not be called after the deadline"
        );
        assert_eq!(
            d.active_backend_name(),
            Some("healthy"),
            "only the tried candidate is demoted; the untried one stays selected"
        );
        assert_eq!(
            d.backend_names(),
            vec!["hog", "healthy"],
            "the untried healthy fallback must remain in the chain"
        );

        d.mouse_click(MouseButton::Left)
            .await
            .expect("the next command succeeds on the preserved healthy candidate");
        assert_eq!(clicks.load(Ordering::SeqCst), 1);
        assert_eq!(d.active_backend_name(), Some("healthy"));
    }

    /// 用满本次 grant 才返回 Pending 的首候选：留给后备的余量已不足。
    struct SlowPendingBackend {
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for SlowPendingBackend {
        fn name(&self) -> &'static str {
            "slow-pending"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn pending_authorization(&self) -> bool {
            true
        }
        async fn ensure_ready_within(
            &self,
            _op: Op<'_>,
            budget: Duration,
        ) -> Result<(), SetupFailure> {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::time::sleep(budget + Duration::from_millis(5)).await;
                return Err(SetupFailure::Pending(AgentShellError::Permission(
                    "portal RemoteDesktop Start 授权未确认".into(),
                )));
            }
            Ok(())
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn pending_receipt_survives_zero_grant_fallback_without_demoting_it() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let clicks = Arc::new(AtomicUsize::new(0));
        let mut d = dispatch_with(
            vec![
                Box::new(SlowPendingBackend {
                    attempts: Arc::clone(&attempts),
                }),
                Box::new(CountingHealthyBackend {
                    clicks: Arc::clone(&clicks),
                }),
            ],
            Some(0),
        );
        d.op_budget = Duration::from_millis(80);

        let err = d
            .mouse_click(MouseButton::Left)
            .await
            .expect_err("pending candidate leaves no budget for the fallback");
        assert!(
            matches!(&err, AgentShellError::Permission(m)
                if m.contains("授权未确认")
                    && m.contains("auxiliary diagnostics")
                    && m.contains("did not establish its channel within 80ms")),
            "pending authorization must stay primary: {err:?}"
        );
        assert_eq!(
            clicks.load(Ordering::SeqCst),
            0,
            "an untried fallback with no remaining budget must not be called"
        );
        assert_eq!(d.pending_authorization_name().await, Some("slow-pending"));
        assert_eq!(
            d.active_backend_name(),
            Some("slow-pending"),
            "the untried fallback must not be promoted or demoted"
        );
        assert_eq!(d.backend_names(), vec!["slow-pending", "healthy"]);

        d.mouse_click(MouseButton::Left)
            .await
            .expect("the next command resumes the pending candidate");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(clicks.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pending_setup_falls_through_and_reports_actual_backend() {
        // 授权尚未确认与授权被拒是两种事实：Pending 不得摘除候选，但由后续
        // 候选完成注入时，实际注入后端必须如实对外（回执/doctor/持久化）。
        let attempts = Arc::new(AtomicUsize::new(0));
        let pending = PendingSetupBackend {
            attempts: Arc::clone(&attempts),
        };
        let ok = FakeBackend::new("ok", 0);
        let d = dispatch_with(vec![Box::new(pending), Box::new(ok)], Some(0));
        d.send_key(&combo(true))
            .await
            .expect("falls through to a ready candidate");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            d.active_backend_name(),
            Some("ok"),
            "the backend that actually injected must be reported"
        );
        assert_eq!(
            d.recovering_backend_name(),
            Some("pending"),
            "the preferred candidate must stay recoverable"
        );
    }

    #[tokio::test]
    async fn pending_fallback_persists_the_actual_backend() {
        // C-055：降级后持久化的必须是真实注入后端；重启后的健康报告才不会
        // 把「经 uinput 成功」读成 libei。
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        let pending = PendingSetupBackend {
            attempts: Arc::new(AtomicUsize::new(0)),
        };
        let ok = FakeBackend::new("ok", 0);
        let mut d = dispatch_with(vec![Box::new(pending), Box::new(ok)], Some(0));
        d.state_path = Some(state_path.clone());
        d.send_key(&combo(true)).await.expect("falls through");
        let persisted: PersistedActive =
            serde_json::from_str(&std::fs::read_to_string(&state_path).expect("state file"))
                .expect("persisted state");
        assert_eq!(persisted.active, "ok");
    }

    /// 首次建立返回 Pending、之后返回就绪的候选（复刻用户晚些确认授权）。
    struct RecoveringBackend {
        pending_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl InputService for RecoveringBackend {
        fn name(&self) -> &'static str {
            "libei"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            if self.pending_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(SetupFailure::Pending(AgentShellError::Permission(
                    "fixture authorization pending".into(),
                )));
            }
            Ok(())
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn late_authorization_restores_the_preferred_candidate() {
        // 第一条命令等授权超时、经 uinput 成功；用户确认后第二条命令应回到
        // libei，并把选中状态与恢复标记一起更新。
        let recovering = RecoveringBackend {
            pending_calls: Arc::new(AtomicUsize::new(0)),
        };
        let fallback = FakeBackend::new("uinput", 0);
        let d = dispatch_with(vec![Box::new(recovering), Box::new(fallback)], Some(0));
        d.send_key(&combo(true))
            .await
            .expect("first command falls back");
        assert_eq!(d.active_backend_name(), Some("uinput"));
        assert_eq!(d.recovering_backend_name(), Some("libei"));

        d.send_key(&combo(true))
            .await
            .expect("second command resumes libei");
        assert_eq!(d.active_backend_name(), Some("libei"));
        assert_eq!(d.recovering_backend_name(), None);
    }

    #[tokio::test]
    async fn pending_only_chain_returns_permission_and_keeps_candidate() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let pending = PendingSetupBackend {
            attempts: Arc::clone(&attempts),
        };
        let d = dispatch_with(vec![Box::new(pending)], Some(0));
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(err, AgentShellError::Permission(ref m) if m.contains("授权未确认")),
            "got: {err:?}"
        );
        assert_eq!(d.active_backend_name(), Some("pending"));
    }

    /// 通道建立返回通用后端错误（复刻 ydotool 无 ydotoold socket 的 `Input`）。
    struct SetupBackendErrorBackend;

    #[async_trait]
    impl InputService for SetupBackendErrorBackend {
        fn name(&self) -> &'static str {
            "ydotool"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            Err(SetupFailure::Unavailable(AgentShellError::Input(
                "ydotool key failed after 3 attempts: failed to connect socket".into(),
            )))
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            unreachable!("setup never succeeds")
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            unreachable!("setup never succeeds")
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            unreachable!("setup never succeeds")
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            unreachable!("setup never succeeds")
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            unreachable!("setup never succeeds")
        }
    }

    #[tokio::test]
    async fn pending_authorization_survives_later_setup_failures() {
        // C-161 / AC-122：瞬态形态下授权未在预算内确认时必须返回需授权结果。
        // 真实链 libei(Pending) → ydotool（无 ydotoold socket）曾把 Permission
        // 覆盖成 ydotool 的通用错误（RPC 1005 而非 1004）。
        let pending = PendingSetupBackend {
            attempts: Arc::new(AtomicUsize::new(0)),
        };
        let d = dispatch_with(
            vec![Box::new(pending), Box::new(SetupBackendErrorBackend)],
            Some(0),
        );
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Permission(m) if m.contains("授权未确认")),
            "a lower candidate's setup failure must not mask pending authorization: {err:?}"
        );
        assert_eq!(d.active_backend_name(), Some("pending"));
    }

    #[tokio::test]
    async fn pending_authorization_survives_fallback_injection_failure() {
        // 真实链 libei(Pending) → ydotool 注入失败（无 ydotoold socket）。
        // C-055 要求注入期失败不重放，但结果仍是「需授权」而非 ydotool 的
        // 通用后端错误（C-161/AC-122）。
        let pending = PendingSetupBackend {
            attempts: Arc::new(AtomicUsize::new(0)),
        };
        let d = dispatch_with(vec![Box::new(pending), Box::new(FailingBackend)], Some(0));
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Permission(m) if m.contains("授权未确认")),
            "a fallback candidate's injection failure must not mask pending authorization: {err:?}"
        );
    }

    #[test]
    fn kwin_wayland_excludes_x11_injection_candidates() {
        // KWin Wayland 忽略 XWayland XTEST 注入（实测零效果且 rc=0）——
        // 该会话不得压入 XTest/xdotool 候选；其余 DE/会话保留 X11 注入链。
        assert!(!x11_injection_usable_for(DesktopEnvironment::KDE, true));
        assert!(x11_injection_usable_for(DesktopEnvironment::KDE, false));
        assert!(x11_injection_usable_for(DesktopEnvironment::Hyprland, true));
        assert!(x11_injection_usable_for(
            DesktopEnvironment::X11Generic,
            false
        ));
    }

    #[test]
    fn xtest_candidate_covers_native_x11_sessions_of_any_de() {
        use std::ffi::OsStr;
        // DDE 25 X11：de_type 是 DDE 而非 X11Generic，XTest 仍须入链，
        // 否则 ydotool/uinput 都不可用时整链为空（doctor ✗、input 报不可用）。
        assert!(xtest_candidate(
            DesktopEnvironment::DDE,
            Some(OsStr::new(":0")),
            false
        ));
        for de in [
            DesktopEnvironment::X11Generic,
            DesktopEnvironment::XFCE,
            DesktopEnvironment::MATE,
            DesktopEnvironment::Cinnamon,
        ] {
            assert!(
                xtest_candidate(de, Some(OsStr::new(":0")), false),
                "{de} native X11 session must keep the XTest channel"
            );
        }
        // TTY（无 DISPLAY）与 Wayland 会话（XWayland 的 XTEST 不可信）不压入。
        assert!(!xtest_candidate(DesktopEnvironment::DDE, None, false));
        assert!(!xtest_candidate(
            DesktopEnvironment::DDE,
            Some(OsStr::new(":0")),
            true
        ));
        assert!(!xtest_candidate(
            DesktopEnvironment::KDE,
            Some(OsStr::new(":1")),
            true
        ));
    }

    #[test]
    fn native_x11_gate_keeps_portal_sessions_wayland_capable() {
        // DDE 25 X11 真实会话：原生 X11，不得压入 Wayland 专属的 libei/uinput。
        assert!(is_native_x11_session_for(
            DesktopEnvironment::DDE,
            true,
            false
        ));
        assert!(is_native_x11_session_for(
            DesktopEnvironment::X11Generic,
            true,
            false
        ));
        // 门户/EIS 会话（XDG_SESSION_TYPE=wayland、无 WAYLAND_DISPLAY、无
        // DISPLAY）仍属 Wayland 系：libei/uinput 候选必须保留，否则授权未完成
        // 会被折叠成「输入不可用」而不是 1004。
        assert!(!is_native_x11_session_for(
            DesktopEnvironment::GNOME,
            false,
            false
        ));
        // XWayland 会话不是原生 X11；TTY 无显示端点，由 is_tty 另行排除。
        assert!(!is_native_x11_session_for(
            DesktopEnvironment::DDE,
            true,
            true
        ));
        assert!(!is_native_x11_session_for(
            DesktopEnvironment::Tty,
            false,
            false
        ));
    }

    #[test]
    fn timeout_constants_match_design() {
        // §19：input 注入超时 1s、重试 3 次。
        assert_eq!(INPUT_TIMEOUT, Duration::from_secs(1));
        assert_eq!(INPUT_RETRIES, 3);
        assert!(
            INPUT_OPERATION_BUDGET < agent_shell_core::fallback::DEFAULT_COMMAND_TIMEOUT,
            "operation budget must stay below the C-154 command budget"
        );
    }

    #[tokio::test]
    async fn demote_persists_active_backend_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        let failing = SetupFailingBackend;
        let ok = FakeBackend::new("ok", 0);
        let d = InputDispatcher {
            backends: vec![Box::new(failing), Box::new(ok)],
            state: std::sync::Mutex::new(ActiveState {
                active: Some(0),
                recovering: None,
            }),
            state_path: Some(state_path.clone()),
            probe_failure: None,
            fallback_failure: None,
            gnome_wayland: false,
            op_budget: INPUT_OPERATION_BUDGET,
        };
        d.send_key(&combo(true)).await.expect("falls back");
        assert_eq!(d.active_backend_name(), Some("ok"));
        // 降级后 active 名持久化到状态文件，供瞬态 daemon 重启后恢复。
        let content = std::fs::read_to_string(&state_path).expect("state file written");
        let parsed: PersistedActive = serde_json::from_str(&content).expect("valid json");
        assert_eq!(parsed.active, "ok");
    }

    #[test]
    fn resolve_persisted_active_restores_and_tolerates_stale_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        let a = FakeBackend::new("libei", 0); // 构造期首个可用
        let b = FakeBackend::new("ydotool", 0);
        let backends: Vec<Box<dyn InputService>> = vec![Box::new(a), Box::new(b)];

        // 未持久化 → None（回退首个可用）。
        assert_eq!(resolve_persisted_active(&state_path, &backends), None);

        // 持久化 "ydotool" → 恢复到其下标（跳过首个可用的 libei）。
        persist_active(&state_path, "ydotool");
        assert_eq!(
            resolve_persisted_active(&state_path, &backends),
            Some(1),
            "restored backend must override construction-time first-available"
        );

        // 持久化名不在当前链中（如切换 DE）→ None。
        persist_active(&state_path, "xdotool");
        assert_eq!(resolve_persisted_active(&state_path, &backends), None);

        // 损坏/缺失文件 → None，不 panic。
        std::fs::write(&state_path, "not-json").unwrap();
        assert_eq!(resolve_persisted_active(&state_path, &backends), None);
        assert_eq!(
            resolve_persisted_active(&dir.path().join("absent.json"), &backends),
            None
        );
    }

    #[tokio::test]
    async fn demote_to_none_clears_persisted_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        persist_active(&state_path, "setup-failing");
        let failing = SetupFailingBackend; // 唯一后端：demote 后链尾 → None
        let d = InputDispatcher {
            backends: vec![Box::new(failing)],
            state: std::sync::Mutex::new(ActiveState {
                active: Some(0),
                recovering: None,
            }),
            state_path: Some(state_path.clone()),
            probe_failure: None,
            fallback_failure: None,
            gnome_wayland: false,
            op_budget: INPUT_OPERATION_BUDGET,
        };
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert_eq!(d.active_backend_name(), None);
        // demote 到 None 清除状态文件，避免重启复活已摘除后端。
        assert!(
            !state_path.exists(),
            "state file should be cleared on demote-to-none"
        );
    }

    #[tokio::test]
    async fn restore_persisted_active_requires_availability() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        persist_active(&state_path, "ydotool");
        // ydotool 名字在链中但 is_available() == false → 不得复活。
        let libei = FakeBackend::new("libei", 0);
        let ydotool = FakeBackend::new("ydotool", usize::MAX); // 永不可用
        let backends: Vec<Box<dyn InputService>> = vec![Box::new(libei), Box::new(ydotool)];
        assert_eq!(restore_persisted_active(&state_path, &backends).await, None);
    }

    /// 测试辅助：对已构造的 dispatcher 重新执行「选第一个可用」逻辑，
    /// 使 FakeBackend 的探测计数语义生效。
    async fn reselect(mut d: InputDispatcher) -> InputDispatcher {
        d.state
            .get_mut()
            .expect("owned dispatcher uncontended")
            .active = None;
        for (i, b) in d.backends.iter().enumerate() {
            if b.is_available().await {
                d.state
                    .get_mut()
                    .expect("owned dispatcher uncontended")
                    .active = Some(i);
                break;
            }
        }
        d
    }

    #[test]
    fn op_capability_names_each_operation() {
        let combo = combo(false);
        let cases = [
            (Op::Key(&combo), "键盘注入 (keyboard-injection)"),
            (Op::Text("x", 0), "键盘注入 (keyboard-injection)"),
            (Op::Move(1, 2), "绝对坐标定位 (absolute-pointer)"),
            (
                Op::Click(MouseButton::Left),
                "指针按键注入 (pointer-button)",
            ),
            (Op::Scroll(0, 1), "滚轮注入 (pointer-scroll)"),
        ];
        for (op, expected) in cases {
            assert_eq!(op.capability(), expected);
        }
    }

    #[test]
    fn setup_failure_display_preserves_inner_message() {
        assert_eq!(
            SetupFailure::CapabilityGap("missing keyboard".into()).to_string(),
            "missing keyboard"
        );
        assert_eq!(
            SetupFailure::Pending(AgentShellError::Permission("authorization pending".into()))
                .to_string(),
            AgentShellError::Permission("authorization pending".into()).to_string()
        );
        assert_eq!(
            SetupFailure::Unavailable(AgentShellError::DBus("bus down".into())).to_string(),
            AgentShellError::DBus("bus down".into()).to_string()
        );
    }

    #[test]
    fn transient_setup_failure_classification_matches_contract() {
        for transient in [
            AgentShellError::DBus("race".into()),
            AgentShellError::Input("inject".into()),
            AgentShellError::Timeout("slow".into()),
        ] {
            assert!(is_transient_setup_failure(&transient), "{transient:?}");
        }
        for permanent in [
            AgentShellError::Permission("denied".into()),
            AgentShellError::BackendUnavailable("missing binary".into()),
        ] {
            assert!(!is_transient_setup_failure(&permanent), "{permanent:?}");
        }
    }

    #[tokio::test]
    async fn default_health_normalizes_availability_probe() {
        let live = FakeBackend::new("live", 0);
        assert!(matches!(live.health().await, ComponentHealth::Healthy));
        let dead = FakeBackend::new("dead", usize::MAX);
        assert!(
            matches!(&dead.health().await, ComponentHealth::Degraded(m) if m.contains("probe failed")),
            "unavailable backend health must explain the failed probe"
        );
    }

    #[tokio::test]
    async fn active_health_reports_unavailable_without_candidate() {
        let empty = dispatch_with(Vec::new(), None);
        assert!(matches!(
            empty.active_health().await,
            ComponentHealth::Unavailable
        ));
        let ok = dispatch_with(vec![Box::new(FakeBackend::new("ok", 0))], Some(0));
        assert!(matches!(ok.active_health().await, ComponentHealth::Healthy));
    }

    #[tokio::test]
    async fn from_candidates_exposes_names_and_selects_first_available() {
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::KDE,
            vec![
                Box::new(FakeBackend::new("dead", usize::MAX)),
                Box::new(FakeBackend::new("live", 0)),
            ],
        )
        .await;
        assert_eq!(d.active_backend_name(), Some("live"));
        assert_eq!(d.backend_names(), vec!["dead", "live"]);
        assert_eq!(d.probe_failure(), None);
        assert_eq!(d.recovering_backend_name(), None);
    }

    #[tokio::test]
    async fn empty_chain_reports_no_available_backend() {
        let d = dispatch_with(Vec::new(), None);
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("no available backend in this session")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn retry_stops_when_backoff_exceeds_operation_budget() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let flaky = FlakySetupBackend {
            fail_times: usize::MAX,
            attempts: Arc::clone(&attempts),
        };
        let mut d = dispatch_with(vec![Box::new(flaky)], Some(0));
        d.op_budget = Duration::from_millis(50);
        let err = d.send_key(&combo(true)).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("session not started yet")),
            "got: {err:?}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "100ms backoff exceeds the 50ms budget; no second attempt"
        );
    }

    #[tokio::test]
    async fn demote_already_advanced_active_clears_recovering_only() {
        let d = dispatch_with(
            vec![
                Box::new(FakeBackend::new("a", 0)),
                Box::new(FakeBackend::new("b", 0)),
            ],
            Some(1),
        );
        d.state.lock().unwrap().recovering = Some(0);
        d.demote(0);
        assert_eq!(d.active_backend_name(), Some("b"));
        assert_eq!(
            d.recovering_backend_name(),
            None,
            "demoted candidate stops being recoverable"
        );
    }

    #[tokio::test]
    async fn clear_recovering_leaves_other_candidate_marked() {
        let d = dispatch_with(
            vec![
                Box::new(FakeBackend::new("a", 0)),
                Box::new(FakeBackend::new("b", 0)),
            ],
            Some(0),
        );
        d.state.lock().unwrap().recovering = Some(1);
        d.clear_recovering(0);
        assert_eq!(d.recovering_backend_name(), Some("b"));
    }

    #[tokio::test]
    async fn note_injection_switches_to_late_authorized_candidate_and_persists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("input-active.json");
        let second_path = dir.path().join("no-switch.json");
        let mut d = dispatch_with(
            vec![
                Box::new(FakeBackend::new("libei", 0)),
                Box::new(FakeBackend::new("uinput", 0)),
            ],
            Some(1),
        );
        d.state_path = Some(state_path.clone());
        d.state.lock().unwrap().recovering = Some(0);
        d.note_injection(0, Some(0));
        assert_eq!(d.active_backend_name(), Some("libei"));
        assert_eq!(d.recovering_backend_name(), None);
        let persisted: PersistedActive =
            serde_json::from_str(&std::fs::read_to_string(&state_path).expect("state file"))
                .expect("valid json");
        assert_eq!(persisted.active, "libei");

        // 无 pending_from 且候选未切换：不得改写持久化状态。
        d.state_path = Some(second_path.clone());
        d.note_injection(1, None);
        assert_eq!(d.active_backend_name(), Some("libei"));
        assert!(
            !second_path.exists(),
            "unchanged selection must not persist"
        );
    }

    #[test]
    fn persist_active_create_dir_failure_skips_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("blocker file");
        let target = blocker.join("state.json");
        persist_active(&target, "libei");
        assert!(
            !target.exists(),
            "no state may be written under a file parent"
        );
    }

    #[test]
    fn persist_active_write_tmp_failure_skips_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("state.json");
        let tmp_dir = dir.path().join("state.json.tmp");
        std::fs::create_dir(&tmp_dir).expect("tmp dir blocks the write");
        persist_active(&target, "libei");
        assert!(!target.exists());
        assert!(
            tmp_dir.is_dir(),
            "failed tmp write leaves the blocker intact"
        );
    }

    #[test]
    fn persist_active_rename_failure_keeps_target_and_tmp_payload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("state.json");
        std::fs::create_dir(&target).expect("target dir blocks rename");
        persist_active(&target, "libei");
        assert!(target.is_dir(), "failed rename must not replace the target");
        let tmp = dir.path().join("state.json.tmp");
        assert!(
            tmp.is_file(),
            "payload remains at the tmp path after failed rename"
        );
        let persisted: PersistedActive =
            serde_json::from_str(&std::fs::read_to_string(&tmp).expect("tmp payload"))
                .expect("valid json");
        assert_eq!(persisted.active, "libei");
    }

    #[test]
    fn clear_active_state_leaves_non_file_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("state.json");
        std::fs::create_dir(&target).expect("target dir");
        clear_active_state(&target);
        assert!(target.is_dir(), "only a regular state file may be removed");
        clear_active_state(&dir.path().join("absent.json"));
    }

    #[derive(Clone, Copy)]
    enum SetupMode {
        Ready,
        Pending,
        CapabilityGap(&'static str),
        Unavailable(&'static str),
    }

    /// 记录调用并显式声明 GNOME 绝对定位资格的候选。
    struct GnomeCandidate {
        name: &'static str,
        eligible: bool,
        supports_move: bool,
        setup: SetupMode,
        fail_injection: bool,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl GnomeCandidate {
        fn boxed(
            name: &'static str,
            eligible: bool,
            supports_move: bool,
            setup: SetupMode,
            calls: &Arc<std::sync::Mutex<Vec<String>>>,
        ) -> Box<dyn InputService> {
            Box::new(Self {
                name,
                eligible,
                supports_move,
                setup,
                fail_injection: false,
                calls: Arc::clone(calls),
            })
        }

        fn record(&self, call: impl std::fmt::Display) {
            self.calls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(format!("{}: {call}", self.name));
        }
    }

    #[async_trait]
    impl InputService for GnomeCandidate {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn gnome_absolute_pointer_eligible(&self) -> bool {
            self.eligible
        }
        fn supports(&self, op: Op<'_>) -> bool {
            match op {
                Op::Move(..) | Op::ClickAt(..) => self.supports_move,
                _ => true,
            }
        }
        async fn pending_authorization(&self) -> bool {
            matches!(self.setup, SetupMode::Pending)
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            match self.setup {
                SetupMode::Ready => Ok(()),
                SetupMode::Pending => Err(SetupFailure::Pending(AgentShellError::Permission(
                    "portal RemoteDesktop Start 授权未确认".into(),
                ))),
                SetupMode::CapabilityGap(reason) => Err(SetupFailure::CapabilityGap(reason.into())),
                SetupMode::Unavailable(reason) => Err(SetupFailure::Unavailable(
                    AgentShellError::BackendUnavailable(reason.into()),
                )),
            }
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            self.record("key");
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            self.record("type");
            Ok(())
        }
        async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
            self.record(format!("move {x},{y}"));
            Ok(())
        }
        async fn mouse_click(&self, button: MouseButton) -> Result<()> {
            self.record(format!("click {button:?}"));
            Ok(())
        }
        async fn mouse_click_at(&self, x: i32, y: i32, button: MouseButton) -> Result<()> {
            if self.fail_injection {
                return Err(AgentShellError::Input(
                    "uinput write: injected failure".into(),
                ));
            }
            self.record(format!("click_at {x},{y} {button:?}"));
            Ok(())
        }
        async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
            self.record(format!("scroll {dx},{dy}"));
            Ok(())
        }
    }

    fn candidate_calls(calls: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        calls.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[tokio::test]
    async fn gnome_wayland_click_at_skips_uncertified_candidates() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed("ydotool", false, true, SetupMode::Ready, &calls),
                GnomeCandidate::boxed("xdotool", false, true, SetupMode::Ready, &calls),
                GnomeCandidate::boxed("uinput", true, true, SetupMode::Ready, &calls),
            ],
        )
        .await;

        let used = d
            .click_at_used(800, 420, MouseButton::Left)
            .await
            .expect("layout-mapped uinput handles the click");
        assert_eq!(
            used, "uinput",
            "receipt names the candidate that actually injected this click"
        );
        assert_eq!(
            candidate_calls(&calls),
            ["uinput: click_at 800,420 Left"],
            "ydotool and xdotool must never be called for GNOME absolute pointer"
        );
        assert_eq!(
            d.active_backend_name(),
            Some("ydotool"),
            "an excluded candidate stays active for operations that do not need absolute positioning"
        );

        calls.lock().unwrap().clear();
        d.mouse_move(10, 20).await.expect("uinput handles move");
        assert_eq!(
            candidate_calls(&calls),
            ["uinput: move 10,20"],
            "Move on GNOME Wayland must also skip uncertified candidates"
        );

        calls.lock().unwrap().clear();
        d.mouse_click(MouseButton::Right)
            .await
            .expect("plain click does not require absolute eligibility");
        assert_eq!(
            candidate_calls(&calls),
            ["ydotool: click Right"],
            "a click without coordinates keeps using the active candidate"
        );
        assert_eq!(
            d.active_backend_name(),
            Some("ydotool"),
            "capability skips must not demote the active candidate"
        );
    }

    #[tokio::test]
    async fn gnome_wayland_click_at_reports_reason_without_qualified_candidate() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed("ydotool", false, true, SetupMode::Ready, &calls),
                GnomeCandidate::boxed("uinput", true, false, SetupMode::Ready, &calls),
            ],
        )
        .await;

        let err = d.click_at(800, 420, MouseButton::Left).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("absolute-pointer")
                    && m.contains("ydotool: excluded from GNOME Wayland")
                    && m.contains("1 candidate(s) declared no capability")),
            "got: {err:?}"
        );
        assert!(
            candidate_calls(&calls).is_empty(),
            "no event may be injected when no candidate qualifies"
        );

        d.mouse_click(MouseButton::Left)
            .await
            .expect("plain click still succeeds");
        assert_eq!(candidate_calls(&calls), ["ydotool: click Left"]);
    }

    #[tokio::test]
    async fn gnome_wayland_click_at_completes_on_uinput_while_portal_pending() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed("libei", true, true, SetupMode::Pending, &calls),
                GnomeCandidate::boxed("uinput", true, true, SetupMode::Ready, &calls),
            ],
        )
        .await;

        d.click_at(800, 420, MouseButton::Left)
            .await
            .expect("uinput completes while libei awaits confirmation");
        assert_eq!(candidate_calls(&calls), ["uinput: click_at 800,420 Left"]);
        assert_eq!(d.active_backend_name(), Some("uinput"));
        assert_eq!(d.recovering_backend_name(), Some("libei"));
        assert_eq!(d.pending_authorization_name().await, Some("libei"));
    }

    #[tokio::test]
    async fn gnome_wayland_pending_without_completion_keeps_auxiliary_diagnostics() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed("libei", true, true, SetupMode::Pending, &calls),
                GnomeCandidate::boxed(
                    "uinput",
                    true,
                    true,
                    SetupMode::CapabilityGap(
                        "uinput: Mutter DisplayConfig layout read failed: bus down",
                    ),
                    &calls,
                ),
            ],
        )
        .await;
        let err = d.click_at(800, 420, MouseButton::Left).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Permission(m)
                if m.contains("授权未确认")
                    && m.contains("auxiliary diagnostics")
                    && m.contains("layout read failed")),
            "pending authorization stays primary, geometry is diagnostic: {err:?}"
        );
        assert!(candidate_calls(&calls).is_empty());
    }

    #[tokio::test]
    async fn gnome_wayland_pending_with_failed_injection_keeps_auxiliary_diagnostics() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing = Box::new(GnomeCandidate {
            name: "uinput",
            eligible: true,
            supports_move: true,
            setup: SetupMode::Ready,
            fail_injection: true,
            calls: Arc::clone(&calls),
        });
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed("libei", true, true, SetupMode::Pending, &calls),
                failing,
            ],
        )
        .await;
        let err = d.click_at(800, 420, MouseButton::Left).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Permission(m)
                if m.contains("授权未确认")
                    && m.contains("auxiliary diagnostics")
                    && m.contains("uinput write")),
            "injection failure is diagnostic when authorization is pending: {err:?}"
        );
        assert!(candidate_calls(&calls).is_empty());
    }

    #[derive(Clone, Copy)]
    enum BudgetedFallbackMode {
        BeforeMove,
        AfterMove,
    }

    /// 模拟带布局读取的后备：旧接口不与预算协作，带预算接口按剩余预算退出。
    struct BudgetedFallback {
        mode: BudgetedFallbackMode,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl BudgetedFallback {
        fn record(&self, call: &str) {
            self.calls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(call.to_string());
        }
    }

    #[async_trait]
    impl InputService for BudgetedFallback {
        fn name(&self) -> &'static str {
            "uinput"
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn gnome_absolute_pointer_eligible(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> Result<(), SetupFailure> {
            match self.mode {
                BudgetedFallbackMode::BeforeMove => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Err(SetupFailure::CapabilityGap("unbudgeted layout read".into()))
                }
                BudgetedFallbackMode::AfterMove => Ok(()),
            }
        }
        async fn ensure_ready_within(
            &self,
            _op: Op<'_>,
            budget: Duration,
        ) -> Result<(), SetupFailure> {
            match self.mode {
                BudgetedFallbackMode::BeforeMove => {
                    tokio::time::sleep(budget).await;
                    Err(SetupFailure::CapabilityGap(format!(
                        "uinput: Mutter DisplayConfig layout read timed out within {}ms",
                        budget.as_millis()
                    )))
                }
                BudgetedFallbackMode::AfterMove => Ok(()),
            }
        }
        async fn send_key(&self, _combo: &KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_click_at(&self, _x: i32, _y: i32, _button: MouseButton) -> Result<()> {
            self.record("move");
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.record("button");
            Ok(())
        }
        async fn mouse_click_at_within(
            &self,
            _x: i32,
            _y: i32,
            _button: MouseButton,
            budget: Duration,
        ) -> Result<()> {
            self.record("move");
            if matches!(self.mode, BudgetedFallbackMode::AfterMove) {
                tokio::time::sleep(budget).await;
                return Err(AgentShellError::Input(
                    "uinput: Mutter DisplayConfig layout read timed out; button not submitted after move"
                        .into(),
                ));
            }
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn pending_receipt_survives_fallback_budget_exhaustion_before_move() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                Box::new(PendingSetupBackend {
                    attempts: Arc::new(AtomicUsize::new(0)),
                }),
                Box::new(BudgetedFallback {
                    mode: BudgetedFallbackMode::BeforeMove,
                    calls: Arc::clone(&calls),
                }),
            ],
        )
        .await;
        d.op_budget = Duration::from_millis(80);

        let started = std::time::Instant::now();
        let err = d
            .click_at(800, 420, MouseButton::Left)
            .await
            .expect_err("fallback cannot complete");
        assert!(
            matches!(&err, AgentShellError::Permission(m)
                if m.contains("授权未确认")
                    && m.contains("auxiliary diagnostics")
                    && m.contains("layout read timed out")),
            "pending authorization must remain primary with fallback cause: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must return within the operation budget instead of hitting the outer timeout: {:?}",
            started.elapsed()
        );
        assert!(
            candidate_calls(&calls).is_empty(),
            "budget exhaustion before move must inject no event"
        );
        assert_eq!(d.pending_authorization_name().await, Some("pending"));
    }

    #[tokio::test]
    async fn pending_receipt_survives_fallback_budget_exhaustion_after_move() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                Box::new(PendingSetupBackend {
                    attempts: Arc::new(AtomicUsize::new(0)),
                }),
                Box::new(BudgetedFallback {
                    mode: BudgetedFallbackMode::AfterMove,
                    calls: Arc::clone(&calls),
                }),
            ],
        )
        .await;
        d.op_budget = Duration::from_millis(80);

        let started = std::time::Instant::now();
        let err = d
            .click_at(800, 420, MouseButton::Left)
            .await
            .expect_err("post-move layout check exhausts the remaining budget");
        assert!(
            matches!(&err, AgentShellError::Permission(m)
                if m.contains("授权未确认")
                    && m.contains("auxiliary diagnostics")
                    && m.contains("button not submitted after move")),
            "pending authorization must remain primary after the move budget runs out: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must return within the operation budget: {:?}",
            started.elapsed()
        );
        assert_eq!(
            candidate_calls(&calls),
            vec!["move".to_string()],
            "the move may be submitted, but no button and no replay after budget exhaustion"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            candidate_calls(&calls),
            vec!["move".to_string()],
            "no late button or replayed click may appear"
        );
        assert_eq!(d.pending_authorization_name().await, Some("pending"));
    }

    #[tokio::test]
    async fn non_pending_failure_keeps_primary_error_and_fallback_layout_cause() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::GNOME,
            vec![
                GnomeCandidate::boxed(
                    "libei",
                    true,
                    true,
                    SetupMode::Unavailable("libei: portal ConnectToEIS session failed"),
                    &calls,
                ),
                GnomeCandidate::boxed(
                    "uinput",
                    true,
                    true,
                    SetupMode::CapabilityGap(
                        "uinput: Mutter DisplayConfig layout read failed: bus down",
                    ),
                    &calls,
                ),
            ],
        )
        .await;
        let err = d.click_at(800, 420, MouseButton::Left).await.unwrap_err();
        assert!(
            matches!(
                &err,
                AgentShellError::BackendUnavailable(m)
                    if m.contains("ConnectToEIS session failed")
                        && m.contains("auxiliary diagnostics")
                        && m.contains("layout read failed")
            ),
            "primary category stays while the fallback layout cause remains visible: {err:?}"
        );
        assert!(
            candidate_calls(&calls).is_empty(),
            "setup failures must inject no events"
        );
    }

    #[tokio::test]
    async fn non_gnome_click_at_keeps_two_segment_dispatch() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let d = InputDispatcher::from_candidates(
            DesktopEnvironment::KDE,
            vec![
                GnomeCandidate::boxed("ydotool", true, false, SetupMode::Ready, &calls),
                GnomeCandidate::boxed("uinput", true, true, SetupMode::Ready, &calls),
            ],
        )
        .await;
        d.click_at(100, 100, MouseButton::Left)
            .await
            .expect("two-segment click");
        assert_eq!(
            candidate_calls(&calls),
            ["uinput: move 100,100", "ydotool: click Left"]
        );
    }

    #[test]
    fn click_at_requires_absolute_pointer_capability_name() {
        assert_eq!(
            Op::ClickAt(0, 0, MouseButton::Left).capability(),
            "绝对坐标定位 (absolute-pointer)"
        );
    }
}
