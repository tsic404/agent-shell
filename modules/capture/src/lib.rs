//! 截图与捕获组件（设计文档 §13 截图与捕获子系统）。
//!
//! 三级降级的 [`CaptureDispatcher`]——为上层提供单帧捕获与流式帧：
//!
//! 1. portal ScreenCast → PipeWire 流式（各 Wayland DE 公共首选，§3.5.3）
//! 2. portal Screenshot → PNG 单帧
//! 3. X11 原生捕获（X11Generic 会话直用）
//!
//! 另含跨帧变化检测缓存 [`cache::CaptureCache`]（§13.4）。
//!
//! TTY 环境：无任何后端时组件不可用——`CaptureDispatcher::assemble`
//! 返回 `None`，所有方法返回结构化 `BackendUnavailable`，不 panic。

pub mod cache;
pub mod portal_common;
#[cfg(feature = "portal-screencast")]
pub mod portal_screencast;
pub mod portal_screenshot;
#[cfg(test)]
mod test_support;
pub mod types;
pub mod x11;

use agent_shell_core::component::{
    CaptureComponent, ComponentHealth, ComponentType, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use async_trait::async_trait;
use std::future::Future;

pub use cache::CaptureCache;
#[cfg(feature = "portal-screencast")]
pub use portal_screencast::SCREENCAST_CLEANUP_BUDGET;
#[cfg(feature = "portal-screencast")]
pub use portal_screencast::{PersistMode, ScreenCastCapture, ScreenCastOptions, ScreenCastSession};
pub use portal_screenshot::{ScreenshotAttempt, ScreenshotBudget};
pub use portal_screenshot::{ScreenshotPortal, SCREENSHOT_MAX_ATTEMPTS, SCREENSHOT_TIMEOUT};
pub use types::{CaptureTarget, Frame, PixelFormat};
pub use x11::X11Capture;

/// portal restore_token 持久化抽象——daemon 侧 `PortalSessionManager` 实现。
///
/// capture 组件不直接依赖 daemon 的 `PortalSessionManager` 类型，经此 trait
/// 解耦：daemon 装配时注入实现，capture 负责存/取 token。
pub trait TokenStore: Send + Sync {
    /// 取上次持久化的 restore_token（无则 None）。
    fn get_restore_token(&self) -> Option<String>;
    /// 保存新 restore_token（覆盖旧值；None 清除）。
    fn save_restore_token(&self, token: Option<String>);
}

/// 组件名（doctor 报告用）。
pub const COMPONENT_NAME: &str = "capture";

/// portal 段预算：静默 Screenshot + ScreenCast + 交互 Screenshot 整体封顶 3s。
///
/// C-154 的单条命令默认预算是 5s；portal 必须留出进程启动、RPC 往返与
/// x11 兜底的余量。KDE 的截图授权弹窗会让 `Screenshot` 方法调用本身无限
/// 阻塞（不是只等 `Response` 信号），因此预算必须覆盖方法调用，而不能只
/// 包住信号等待。段内第一级另有明显更短的
/// [`PORTAL_SILENT_PROBE_BUDGET`]，避免第一级吃满整段、后续级永远轮不到。
pub const PORTAL_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// 第一级静默 portal Screenshot 的探测预算。
///
/// KDE 首次截图会在 `Screenshot` 调用上弹授权窗并阻塞方法返回；若这一级
/// 与 [`PORTAL_PROBE_BUDGET`] 等长，它一超时就把整段预算耗尽，交互截图与
/// X11 兜底都不会被发起。取段预算的三分之一，超时后仍留下两秒执行后续级。
pub const PORTAL_SILENT_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// ScreenCast 降级级的固定子预算：会话建立与取帧均受它约束。
///
/// 默认特性下这一级排在交互 Screenshot 之前；若沿用 `SCREENCAST_TIMEOUT`
/// 的 10s，它会先吃满 portal 段，交互 Screenshot 永远轮不到。固定为 1s，
/// 严格小于第一级超时后的剩余段预算（2s），保证超时后仍有预算发起交互截图。
/// 其中末尾 `SCREENCAST_CLEANUP_BUDGET` 专门用于取消 Request 与关闭
/// Session，清理不会挤占后续交互截图的时间。
pub const PORTAL_SCREENCAST_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// 端到端捕获截止：portal 段 + x11 兜底整体封顶 4s，低于 C-154 的 5s
/// 命令预算，给进程启动与 RPC 往返留 1s。
pub const CAPTURE_END_TO_END_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// 交互截图级的默认确认等待：留给用户在门户确认界面点击的时间。
///
/// GNOME 的 portal Screenshot（含 `interactive=false`）先弹出确认框，用户
/// 点击后才发 Response；静默探测只在固定 1s 内判定「能否不经确认落盘」，
/// 确认等待属于交互回退级自己的预算。取值与静默探测的 1s 相加仍低于 C-154
/// 的 5s 命令预算；需要更长时间时可经 `--wait` 显式放宽。
pub const DEFAULT_CAPTURE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// 健康体检的非交互探测截止：与端到端捕获同一上限，保证 doctor 不被任何
/// 单个后端拖住，后续 RPC 也不会因 daemon 状态锁被占而排队。
pub const CAPTURE_DOCTOR_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// 捕获结果：帧或已落盘的 PNG 路径。
#[derive(Clone, Debug)]
pub enum CapturedFrame {
    /// 原始像素帧。
    Pixels(Frame),
    /// PNG 文件路径（portal Screenshot 落盘）。
    Png(std::path::PathBuf),
}

impl CapturedFrame {
    /// 原始像素访问；PNG 路径变体返回 None（由调用方按需解码）。
    pub fn pixels(&self) -> Option<&Frame> {
        match self {
            Self::Pixels(f) => Some(f),
            Self::Png(_) => None,
        }
    }
}

/// 一次区域捕获的像素帧与其真实后端（同一次操作内绑定，避免并发错配）。
#[derive(Clone, Debug)]
pub struct PixelCapture {
    pub frame: Frame,
    pub backend: ActiveBackend,
}

/// 实际选中的后端名（doctor / `active_backend` 输出）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveBackend {
    ScreenCast,
    ScreenshotPortal,
    X11,
}

impl ActiveBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::ScreenCast => "portal-screencast",
            Self::ScreenshotPortal => "portal-screenshot",
            Self::X11 => "x11",
        }
    }
}

/// 三级降级捕获组件（装配结果持有者）。
///
/// 装配探测链（design/02 §4.2）：`capture: portal ScreenCast →
/// Screenshot → X11`。ScreenCast 会话建立需用户弹窗确认，构造期只做
/// 无副作用探测（bus 上 portal 是否可达、原生 X11 会话是否存在）；实际
/// 后端由首次 [`Self::capture`] 或 [`Self::probe`] 惰性建立并记录到 `active`。
///
/// `token_store` 注入后，ScreenCast 优先尝试用持久化的 `restore_token`
/// 静默恢复会话——恢复成功则无弹窗（无交互授权路径）。
pub struct CaptureDispatcher {
    /// session bus 连接。仅在 `portal-screencast` 下被 ScreenCast 会话使用
    /// （ScreenshotPortal 自持连接）。
    #[cfg(feature = "portal-screencast")]
    conn: zbus::Connection,
    screencast_ok: bool,
    screenshot_ok: bool,
    screenshot: ScreenshotPortal,
    x11_present: bool,
    /// 当前是否 Wayland 会话（`WAYLAND_DISPLAY`/`WAYLAND_SOCKET` 存在）。
    ///
    /// Wayland 下 portal 是唯一授权闸门：无授权时降级 x11 会静默抓取
    /// XWayland root（越权），须快速失败而非抓屏。
    wayland_session: bool,
    active: std::sync::Mutex<Option<ActiveBackend>>,
    /// restore_token 持久化（daemon 的 PortalSessionManager；无则 None）。
    /// 仅在 `portal-screencast` feature 下被 ScreenCast 路径读取。
    #[cfg(feature = "portal-screencast")]
    token_store: Option<std::sync::Arc<dyn TokenStore>>,
    /// 已建立的 ScreenCast 流会话（daemon 复用，避免反复弹窗 §21.22）。
    #[cfg(feature = "portal-screencast")]
    session: tokio::sync::Mutex<Option<std::sync::Arc<ScreenCastCapture>>>,
    /// X11 捕获器（惰性建连，daemon 复用连接——审查项 #5）。
    x11: tokio::sync::OnceCell<X11Capture>,
}

impl CaptureDispatcher {
    /// 按探测链装配（无 token 持久化）。全部后端不可用返回 `None`（TTY 场景）。
    pub async fn assemble() -> Option<Self> {
        Self::with_token_store(None).await
    }

    /// 按探测链装配，注入 `restore_token` 持久化后端。
    pub async fn with_token_store(
        token_store: Option<std::sync::Arc<dyn TokenStore>>,
    ) -> Option<Self> {
        let conn = zbus::Connection::session().await.ok()?;
        // ScreenCast 通道仅在 `portal-screencast` feature 开启时探测；关闭时
        // screencast_ok 恒 false，ScreenCast 分支编译期排除。
        #[cfg(feature = "portal-screencast")]
        let screencast_ok = ScreenCastCapture::available(&conn).await;
        #[cfg(not(feature = "portal-screencast"))]
        let screencast_ok = false;
        // feature 关闭时无 ScreenCast 路径可注入 token_store，仅丢弃。
        #[cfg(not(feature = "portal-screencast"))]
        let _ = token_store;

        let screenshot = ScreenshotPortal::with_connection(conn.clone());
        let screenshot_ok = screenshot.available().await;
        let x11_present = X11Capture::display_present();
        let wayland_session = is_wayland_session();
        if !screencast_ok && !screenshot_ok && !x11_present {
            return None;
        }
        Some(Self {
            #[cfg(feature = "portal-screencast")]
            conn,
            screencast_ok,
            screenshot_ok,
            screenshot,
            x11_present,
            wayland_session,
            active: std::sync::Mutex::new(None),
            #[cfg(feature = "portal-screencast")]
            token_store,
            #[cfg(feature = "portal-screencast")]
            session: tokio::sync::Mutex::new(None),
            x11: tokio::sync::OnceCell::new(),
        })
    }

    /// 当前注入的 restore_token 持久化后端（装配后只读）。
    ///
    /// 供测试基座断言会话状态落点；`portal-screencast` 关闭时恒 `None`
    /// （ScreenCast 路径编译期排除，无 token 读写面）。
    pub fn token_store(&self) -> Option<std::sync::Arc<dyn TokenStore>> {
        #[cfg(feature = "portal-screencast")]
        {
            self.token_store.clone()
        }
        #[cfg(not(feature = "portal-screencast"))]
        {
            None
        }
    }

    /// 验收夹具：固定门户调用方身份，绕过宿主 cgroup 解析（仅 debug 构建）。
    ///
    /// 生产路径始终按宿主 cgroup 与门户进程环境解析；CI 容器的 cgroup 无法
    /// 稳定复现桌面会话身份，需要验证「已授权静默探测」分支的验收用例可据此
    /// 注入与权限库条目一致的身份。
    #[cfg(debug_assertions)]
    pub fn set_acceptance_caller_app_id(&mut self, app_id: Option<&str>) {
        self.screenshot.set_acceptance_caller_app_id(app_id);
    }

    /// 窗口直捕（X11-only；portal 无法定位 native window id）。
    /// 连接经 `OnceCell` 惰性建立并复用。
    ///
    /// 会话类型先于后端可用性判定：Wayland 会话没有 X11 窗口标识语义，任何
    /// 窗口标识都归为「无效窗口标识」，且不建 X11 连接（C-060 拒绝 X11 兜底）。
    ///
    /// 无 `DISPLAY`（无 X server 可达）返回 `BackendUnavailable`。
    pub async fn capture_window(&self, window: u32) -> Result<Frame> {
        if let Some(e) = window_capture_gate(window, self.wayland_session) {
            return Err(e);
        }
        if !self.x11_present {
            return Err(AgentShellError::BackendUnavailable(
                "x11 capture unavailable: no X server reachable".into(),
            ));
        }
        let x = self
            .x11
            .get_or_try_init(|| async { X11Capture::connect() })
            .await?;
        x.capture_window(window).await
    }

    /// 当前实际选中的后端（未捕获过则返回 None）。
    pub fn selected_backend(&self) -> Option<ActiveBackend> {
        *self.active.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 可用后端名列表（doctor 输出）。
    pub fn available_backends(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.screencast_ok {
            v.push(ActiveBackend::ScreenCast.name());
        }
        if self.screenshot_ok {
            v.push(ActiveBackend::ScreenshotPortal.name());
        }
        if self.x11_present {
            v.push(ActiveBackend::X11.name());
        }
        v
    }

    /// 记录当前激活后端（doctor / active_backend 报告源）。
    fn set_active(&self, backend: Option<ActiveBackend>) {
        *self.active.lock().unwrap_or_else(|p| p.into_inner()) = backend;
    }

    /// 单帧捕获：portal（ScreenCast → Screenshot）→ 失败/超时按会话降级 X11 或快速失败。
    ///
    /// ScreenCast 优先 `restore_token` 静默恢复（无弹窗）；`interactive=true` 允许
    /// 弹窗授权，`interactive=false` 无 token 则直接降级 Screenshot/X11。交互路径
    /// 使用 [`DEFAULT_CAPTURE_WAIT`] 等待用户在门户确认界面点击；随后降级 x11
    /// （原生 X11 会话）或快速失败（Wayland/无 x11）。
    pub async fn capture(&self, target: CaptureTarget, interactive: bool) -> Result<CapturedFrame> {
        self.capture_with_wait(target, interactive, DEFAULT_CAPTURE_WAIT)
            .await
    }

    /// 与 [`Self::capture`] 相同，确认等待预算由调用方给定。
    pub async fn capture_with_wait(
        &self,
        target: CaptureTarget,
        interactive: bool,
        wait: std::time::Duration,
    ) -> Result<CapturedFrame> {
        self.capture_impl(target, interactive, false, wait)
            .await
            .map(|(frame, _)| frame)
    }

    /// 区域裁剪所需的原始像素捕获（`--area` 路径）：静默 Screenshot → ScreenCast → X11。
    ///
    /// 静默 portal Screenshot 落盘的 PNG 在本地解码为原始像素帧
    /// （[`decode_png_frame`]），ScreenCast 返回的帧本身即像素，X11 直捕亦然
    /// ——三条路径都能给出可裁剪帧。全部不可用时按 [`portal_fallback`] 决策：
    /// 原生 X11 会话抓 X11 root 帧；Wayland 会话快速失败并给出 portal 段真实
    /// 原因（而非冒充「参数非法」）。
    pub async fn capture_pixels(&self, target: CaptureTarget, interactive: bool) -> Result<Frame> {
        self.capture_pixels_with_wait(target, interactive, DEFAULT_CAPTURE_WAIT)
            .await
    }

    /// 与 [`Self::capture_pixels`] 相同，确认等待预算由调用方给定。
    pub async fn capture_pixels_with_wait(
        &self,
        target: CaptureTarget,
        interactive: bool,
        wait: std::time::Duration,
    ) -> Result<Frame> {
        self.capture_pixels_with_backend_wait(target, interactive, wait)
            .await
            .map(|capture| capture.frame)
    }

    /// 区域裁剪用：返回本次操作实际产出的像素帧与对应后端。
    ///
    /// 后端在前端捕获路径成功时与帧一同返回，不依赖跨请求共享的
    /// `active` 状态；并发请求之间不会把另一请求的后端配给本帧（C-061）。
    pub async fn capture_pixels_with_backend_wait(
        &self,
        target: CaptureTarget,
        interactive: bool,
        wait: std::time::Duration,
    ) -> Result<PixelCapture> {
        let (captured, backend) = self.capture_impl(target, interactive, true, wait).await?;
        match captured {
            CapturedFrame::Pixels(frame) => Ok(PixelCapture { frame, backend }),
            CapturedFrame::Png(_) => Err(AgentShellError::Capture(
                "capture_pixels: portal Screenshot PNG not decoded to pixels".into(),
            )),
        }
    }

    /// [`Self::capture`] / [`Self::capture_pixels`] 的共享主体。
    ///
    /// `require_pixels` 为真时 portal Screenshot（PNG 落盘）不是可用终端——
    /// 调用方（区域裁剪）需要原始像素帧，该段被跳过，portal 失败后降级去向
    /// 仍由 [`portal_fallback`] 决定。
    async fn capture_impl(
        &self,
        target: CaptureTarget,
        interactive: bool,
        require_pixels: bool,
        wait: std::time::Duration,
    ) -> Result<(CapturedFrame, ActiveBackend)> {
        capture_with_budget(
            end_to_end_budget(interactive, wait),
            self.capture_portal_then_fallback(target, interactive, require_pixels, wait),
        )
        .await
    }

    /// portal 段（受 [`PORTAL_PROBE_BUDGET`] 子预算）→ 失败/超时降级 x11 或快速失败。
    ///
    /// portal 失败后的去向由 [`portal_fallback`] 决定：原生 X11 会话降级 x11；
    /// Wayland 会话拒绝静默抓 XWayland root（越权）、无 x11 兜底时快速失败
    /// 并给出明确报错。
    async fn capture_portal_then_fallback(
        &self,
        target: CaptureTarget,
        interactive: bool,
        require_pixels: bool,
        wait: std::time::Duration,
    ) -> Result<(CapturedFrame, ActiveBackend)> {
        let portal = capture_with_budget(
            end_to_end_budget(interactive, wait),
            // portal 段的异步状态机随功能组合增长；装箱后不进入调用方的
            // 栈上 future，避免小栈线程在构造阶段溢栈。
            Box::pin(self.capture_portal(target, interactive, require_pixels, wait)),
        )
        .await;
        match portal {
            Ok(captured) => Ok(captured),
            Err(e) => {
                tracing::warn!("portal capture unavailable: {e}");
                match portal_fallback(self.wayland_session, self.x11_present, Some(&e)) {
                    PortalFallback::X11 => self.capture_x11().await,
                    PortalFallback::Fail(err) => Err(err),
                }
            }
        }
    }

    /// [`Self::capture`] 的 portal 段主体：（静默 Screenshot）→ ScreenCast → 交互 Screenshot。
    ///
    /// 交互调用者直接走**可显示、可确认**的交互 Screenshot（KDE 6.8 的
    /// `interactive=false` 不显示授权界面）；只有在存在可静默恢复的 ScreenCast
    /// （暖会话或恢复令牌）时才先做静默短探测，那条路径不需要用户确认。
    /// ScreenCast 的 `Start` 必须由用户点授权弹窗，排在交互 Screenshot 之前
    /// 会把它挡在同一个授权请求之后。
    ///
    /// 非交互调用者（探测/健康体检）只走静默 Screenshot，不弹授权窗。
    ///
    /// `require_pixels`（区域裁剪）不再是能力缺口：Screenshot 的 PNG 在
    /// 本地解码为原始像素帧（[`decode_png_frame`]）后同样可裁剪。
    ///
    /// `wait` 是交互截图级的确认等待预算：门户的确认界面在方法返回后等用户
    /// 点击。确认等待耗尽时返回可区分的权限错误，不再发起下一级界面（只会再
    /// 叠一个无人应答的框）。
    ///
    /// 全部失败返回 `BackendUnavailable`，由调用方降级 x11 或快速失败。
    async fn capture_portal(
        &self,
        // 仅 `portal-screencast` 分支读取；关闭时 ScreenCast 段整体编译期排除。
        _target: CaptureTarget,
        interactive: bool,
        require_pixels: bool,
        wait: std::time::Duration,
    ) -> Result<(CapturedFrame, ActiveBackend)> {
        let segment_deadline = tokio::time::Instant::now() + end_to_end_budget(interactive, wait);

        // 交互级要留出的最小可执行窗口。段预算只有 `wait` 加一级静默探测，若
        // 静默探测仍独占自己的 1s 固定上限，末尾再扣返回余量后，`--wait` 取
        // 合法最小值（500ms，CLI `--wait 0` 的钳制值）时交互级只剩零预算，
        // 连立即成功的门户都发不出请求。前序各级因此只能用到「段截止减返回
        // 余量减本窗口」，各自的固定上限仍是其预算上限（C-154 不放大单次调用）。
        let interactive_floor = if interactive {
            CAPTURE_INTERACTIVE_MIN_WINDOW.min(wait)
        } else {
            std::time::Duration::ZERO
        };
        let pre_interactive_deadline = if interactive {
            segment_deadline
                .checked_sub(CAPTURE_RETURN_MARGIN + interactive_floor)
                .unwrap_or(segment_deadline)
        } else {
            segment_deadline
        };

        // 静默 Screenshot 级的确认截止：`--wait` 覆盖门户确认界面在预算内的
        // 等待，末尾留出结论回传余量（C-154：放宽的是返回后的确认等待，不放
        // 大单次方法调用）。
        let confirmation_deadline = (tokio::time::Instant::now() + wait).min(
            segment_deadline
                .checked_sub(CAPTURE_RETURN_MARGIN)
                .unwrap_or(segment_deadline),
        );

        // L1: 静默 portal Screenshot（`interactive=false`）。
        //
        // KDE 6.8 的 `interactive=false` 不显示任何授权界面：门户后端直接同步
        // 调用 ScreenShot2（`takeScreenshotNonInteractive`），未授权会话里请求
        // 既不会被确认，也一直占住门户后端；授权窗只在 `interactive=true` 时
        // 出现。因此交互调用者只有在存在可静默恢复的 ScreenCast 时才先做本级
        // 短探测（那条路径不需要用户确认，先让出预算给它）；没有它时静默截图
        // 既不能显示授权也不能确认，直接进入交互级，让请求可显示、可确认
        // （C-060/C-065、AC-40/TC-capture-01）。非交互调用者（doctor/探测）
        // 仍只走本级。
        //
        // portal 对同一调用方的 Screenshot 串行化：第一条请求的确认界面未关闭
        // 前，第二条请求不会交给后端。因此本级一旦进入确认等待，必须继续等这
        // 条请求，不能再发一条交互请求——否则两条请求互相等待，用户在预算内
        // 看不到任何可确认的界面。
        let silent_screencast = self.silent_screencast_available().await;
        let mut confirmation_cause: Option<AgentShellError> = None;
        // 权限库未授予静默截图权限时，门户前端的 interactive=false 会弹权限
        // 请求框并持有该 Request 的互斥量：既阻塞用户，又会在下一次会话总线
        // 对端断开时锁死门户主循环。此时跳过 L1，交互调用者仍会到 L3 发可
        // 显示、可确认的 interactive=true 请求。
        if (!interactive || silent_screencast) && self.screenshot.silent_request_safe().await {
            let silent_deadline = if silent_screencast {
                (tokio::time::Instant::now() + PORTAL_SILENT_PROBE_BUDGET)
                    .min(pre_interactive_deadline)
            } else {
                confirmation_deadline
            };
            let silent_budget = ScreenshotBudget {
                call: PORTAL_SILENT_PROBE_BUDGET,
                deadline: silent_deadline,
                attempts: 1,
            };
            match self.screenshot_silent(require_pixels, silent_budget).await {
                PortalAttempt::Captured(frame) => {
                    self.set_active(Some(ActiveBackend::ScreenshotPortal));
                    return Ok((frame, ActiveBackend::ScreenshotPortal));
                }
                PortalAttempt::AwaitingConfirmation(cause) => {
                    // 门户已受理请求并在等确认，确认预算内没有等到结果：不能
                    // 再发一条交互请求（会排在同一个确认界面之后），由本级给
                    // 出可区分的授权未确认结论。
                    tracing::debug!("silent portal Screenshot awaiting confirmation: {cause}");
                    confirmation_cause = Some(cause);
                }
                PortalAttempt::Unavailable => {}
            }
        }

        // L2: portal ScreenCast（流式，daemon 复用会话）。feature 关闭时编译期排除。
        // 待确认只禁止新发交互授权：已有会话与有效恢复令牌仍可静默出图，
        // 不能因为 Screenshot 在等确认就把整级跳过。
        #[cfg(feature = "portal-screencast")]
        {
            let started = tokio::time::Instant::now();
            // 从子预算中先扣除固定清理时间：Start 超时后必须在预算内取消
            // Request、关闭已创建的 Session，然后才轮到交互 Screenshot。
            let work_budget =
                PORTAL_SCREENCAST_PROBE_BUDGET.saturating_sub(SCREENCAST_CLEANUP_BUDGET);
            // 清理也要在交互级开始之前结束：整级的 1s 上限是上限，不是必须
            // 用满的配额，越小总预算下越要让位给交互回退。
            let work_deadline = (started + work_budget).min(
                pre_interactive_deadline
                    .checked_sub(SCREENCAST_CLEANUP_BUDGET)
                    .unwrap_or(pre_interactive_deadline),
            );
            if let Some(session) = self
                .ensure_screencast_session(
                    _target,
                    interactive && confirmation_cause.is_none(),
                    work_deadline,
                )
                .await
            {
                let frame_budget =
                    work_deadline.saturating_duration_since(tokio::time::Instant::now());
                let frame = tokio::time::timeout(frame_budget, session.capture_frame()).await;
                match frame {
                    Ok(Ok(frame)) => {
                        self.set_active(Some(ActiveBackend::ScreenCast));
                        return Ok((CapturedFrame::Pixels(frame), ActiveBackend::ScreenCast));
                    }
                    Ok(Err(e)) => tracing::warn!("screencast frame failed, degrade: {e}"),
                    Err(_) => {
                        tracing::warn!(
                            "screencast did not produce a frame within {}s; closing the session and \
                             degrading",
                            PORTAL_SCREENCAST_PROBE_BUDGET.as_secs()
                        );
                    }
                }
                // 会话未产出可用帧：显式关闭与 worker 退出共享同一个清理
                // 截止，Drop 不再二次计时，避免挤占交互截图预算。
                let cleanup_deadline = (tokio::time::Instant::now() + SCREENCAST_CLEANUP_BUDGET)
                    .min(pre_interactive_deadline);
                session.shutdown_until(cleanup_deadline).await;
                self.clear_session_if_current(&session).await;
                self.set_active(None);
            }
        }

        // L3: 交互 portal Screenshot（弹授权窗；`interactive=false` 时无免弹窗
        // 选项，不发起，避免静默路径反过来弹窗）。
        if interactive {
            if let Some(cause) = confirmation_cause {
                // 确认界面已在预算内等待过：Wayland 下 portal 是唯一授权闸门，
                // 按 C-063 报授权未确认；原生 X11 交回调用方降级 x11。
                if self.wayland_session {
                    return Err(authorization_not_confirmed(wait, &cause));
                }
                tracing::warn!("portal confirmation not completed; falling back: {cause}");
                return Err(AgentShellError::BackendUnavailable(format!(
                    "portal confirmation not completed ({cause})"
                )));
            }
            tracing::debug!("requesting interactive portal Screenshot (confirmation UI)");
            // 确认等待用本级自己的可配置预算，且不因前序各级而缩短：前序
            // 探测的截止已扣掉 [`CAPTURE_RETURN_MARGIN`] 与本级窗口，到这里
            // 至少还剩 `min(wait, CAPTURE_INTERACTIVE_MIN_WINDOW)`。结论仍
            // 要在整段封顶之前产出并回传，否则调用方的传输预算会先到，用户
            // 拿到的是裸传输错误。
            let deadline = (tokio::time::Instant::now() + wait).min(
                segment_deadline
                    .checked_sub(CAPTURE_RETURN_MARGIN)
                    .unwrap_or(segment_deadline),
            );
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(AgentShellError::BackendUnavailable(
                    "portal capture unavailable (Screenshot/ScreenCast unreachable or denied)"
                        .into(),
                ));
            }
            let budget = ScreenshotBudget {
                // 单次 D-Bus 方法调用保持通道固定上限；可配置的确认预算只
                // 覆盖方法返回 Request 之后的等待，不能放大这一次调用。
                call: portal_screenshot::SCREENSHOT_TIMEOUT_INTERACTIVE.min(remaining),
                deadline,
                attempts: 1,
            };
            match self.screenshot.capture_with_budget(true, budget).await {
                ScreenshotAttempt::Captured(path) => {
                    // 校验产物确为可解码的非黑 PNG：DDE 的 xdg-desktop-portal-dde
                    // 委托 KWin 落盘 JPEG（实测 /tmp/kwin_screenshot_*.jpg），
                    // portal 却把「成功」返回成 CapturedFrame::Png，默认流程不会
                    // 触发 x11 兜底，daemon 按 PNG 解析报「not a PNG file」。
                    // 非 PNG / 损坏 / 全黑一律视为 portal 不可用，降级 x11
                    // （原生 X11 会话）或快速失败（Wayland / 无 x11）。
                    match portal_screenshot_result(path, require_pixels) {
                        Some(frame) => {
                            self.set_active(Some(ActiveBackend::ScreenshotPortal));
                            return Ok((frame, ActiveBackend::ScreenshotPortal));
                        }
                        None => {
                            tracing::warn!(
                                "portal Screenshot returned a non-PNG/invalid artifact \
                                 (e.g. JPEG from xdg-desktop-portal-dde); degrading to next backend"
                            );
                            self.set_active(None);
                        }
                    }
                }
                ScreenshotAttempt::AwaitingConfirmation(cause) => {
                    if self.wayland_session {
                        return Err(authorization_not_confirmed(remaining, &cause));
                    }
                    tracing::warn!("portal confirmation not completed; falling back: {cause}");
                }
                ScreenshotAttempt::Unavailable(e) => {
                    tracing::warn!("interactive screenshot portal failed, degrade: {e}")
                }
            }
        }

        Err(AgentShellError::BackendUnavailable(
            "portal capture unavailable (Screenshot/ScreenCast unreachable or denied)".into(),
        ))
    }

    /// 静默（`interactive=false`）portal Screenshot：无弹窗落盘全屏 PNG。
    ///
    /// `require_pixels` 时把 PNG 解码为原始像素帧（区域裁剪需要像素），解码后
    /// 立即删除门户落盘文件——daemon 侧不再需要它，避免每帧在 `~/Pictures`
    /// 残留一份。
    ///
    /// 产物校验与降级口径同 [`validated_screenshot_frame`]：非 PNG（DDE 委托
    /// KWin 落盘 JPEG）、损坏、全黑一律判不可用并清理临时文件；解码失败
    /// （合法 PNG 但布局异常）同样清理并返回 `None`，由调用方继续降级链。
    async fn screenshot_silent(
        &self,
        require_pixels: bool,
        budget: ScreenshotBudget,
    ) -> PortalAttempt {
        match self.screenshot.capture_with_budget(false, budget).await {
            ScreenshotAttempt::Captured(path) => {
                match portal_screenshot_result(path, require_pixels) {
                    Some(frame) => PortalAttempt::Captured(frame),
                    None => PortalAttempt::Unavailable,
                }
            }
            ScreenshotAttempt::AwaitingConfirmation(e) => PortalAttempt::AwaitingConfirmation(e),
            ScreenshotAttempt::Unavailable(e) => {
                tracing::debug!("silent portal Screenshot unavailable: {e}");
                PortalAttempt::Unavailable
            }
        }
    }

    /// 是否存在不需要用户确认就能出图的 ScreenCast 路径。
    ///
    /// 已建立的暖会话或可静默恢复的 `restore_token` 都属于这一类：有它时
    /// portal 段还有一条零确认的路径，静默 Screenshot 只做短探测、把确认
    /// 预算留给它；没有它（含关闭该 feature 的构建）时静默 Screenshot 是
    /// 唯一的 portal 路径，由它承担完整确认预算。
    async fn silent_screencast_available(&self) -> bool {
        #[cfg(feature = "portal-screencast")]
        {
            if self.session.lock().await.is_some() {
                return true;
            }
            self.token_store
                .as_ref()
                .and_then(|store| store.get_restore_token())
                .is_some()
        }
        #[cfg(not(feature = "portal-screencast"))]
        {
            false
        }
    }

    /// X11 原生兜底（portal 不可用/超时/拒绝后）。
    ///
    /// 仅在 [`portal_fallback`] 判定「原生 X11 会话可兜底」时被调用，故此处
    /// 不再复核 `x11_present`（决策与最终错误由纯函数集中，可单测）。全黑帧
    /// （XWayland root 无合成器内容）保留并告警——上层据 [`Self::probe`] /
    /// doctor 报告降级链真实状态。
    async fn capture_x11(&self) -> Result<(CapturedFrame, ActiveBackend)> {
        let cap = X11Capture::connect().map_err(|e| {
            tracing::warn!("x11 capture unavailable: {e}");
            // 失败即清 active——否则先前记录的 stale 后端会残留，
            // doctor/selected_backend 持续报假「选中」状态。
            self.set_active(None);
            e
        })?;
        let frame = cap.capture_frame().await.map_err(|e| {
            tracing::warn!("x11 capture frame failed: {e}");
            self.set_active(None);
            e
        })?;
        if is_all_black(&frame) {
            tracing::warn!(
                "X11 fallback captured an all-black frame (likely XWayland root without \
                 compositor content); portal ScreenCast/Screenshot is the correct backend \
                 for this session"
            );
        }
        self.set_active(Some(ActiveBackend::X11));
        Ok((CapturedFrame::Pixels(frame), ActiveBackend::X11))
    }

    /// 摘下某个会话：只有槽里仍是它自己时才清空。
    ///
    /// 截图等待已移到状态锁外后，同一个旧会话可能被两个调用同时持有——一个在等
    /// `shutdown_until` 的 Close 返回，另一个幂等立即返回并先清槽、随后装上新会
    /// 话。迟到的清理不能按「槽里有什么就清什么」摘掉别人的新会话。
    #[cfg(feature = "portal-screencast")]
    async fn clear_session_if_current(&self, session: &std::sync::Arc<ScreenCastCapture>) {
        let mut slot = self.session.lock().await;
        if slot
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, session))
        {
            *slot = None;
        }
    }

    #[cfg(feature = "portal-screencast")]
    /// 建立（或复用）ScreenCast 流会话，返回可复用的会话句柄。
    ///
    /// `interactive=false` 且无 `restore_token` 时直接返回 `None`（portal 无
    /// 免弹窗选项，建立会话会弹授权窗）；有 token 则尝试静默恢复。建立失败
    /// （token 过期 / portal 不可用）返回 `None`，由调用方降级。
    ///
    /// `deadline` 覆盖建立流程的全部等待（含会话槽位与订阅注册）；失败时
    /// `start_with_deadline` 会在内置清理预算内取消 Request 并关闭已创建的
    /// Session，再返回错误。
    async fn ensure_screencast_session(
        &self,
        target: CaptureTarget,
        allow_new_authorization: bool,
        deadline: tokio::time::Instant,
    ) -> Option<std::sync::Arc<ScreenCastCapture>> {
        if !self.screencast_ok {
            return None;
        }
        let has_token = self
            .token_store
            .as_ref()
            .and_then(|s| s.get_restore_token())
            .is_some();
        let slot_budget = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut guard = match tokio::time::timeout(slot_budget, self.session.lock()).await {
            Ok(guard) => guard,
            Err(_) => {
                tracing::debug!("ScreenCast session slot unavailable within the deadline");
                return None;
            }
        };
        if guard.is_none() {
            // 只在允许新授权或持有恢复令牌时建新会话；已有会话在上方直接
            // 复用。待确认场景二者皆无时静默返回，不叠第二个授权界面。
            if !(allow_new_authorization || has_token) {
                return None;
            }
            let opts = self.build_screencast_options();
            match ScreenCastCapture::start_with_deadline(self.conn.clone(), target, &opts, deadline)
                .await
            {
                Ok(session) => {
                    // Start 返回新 restore_token 时持久化（覆盖旧值，
                    // token 单次有效）。persist_mode 未授权则无 token。
                    if let Some(store) = &self.token_store {
                        if let Some(new_token) = &session.restore_token {
                            store.save_restore_token(Some(new_token.clone()));
                        }
                    }
                    *guard = Some(std::sync::Arc::new(session.capture));
                }
                Err(e) => {
                    // 静默恢复失败（token 过期/会话不可用）且非交互时静默降级；
                    // 交互时也继续尝试其它后端。
                    if allow_new_authorization {
                        tracing::warn!("screencast start failed, degrade: {e}");
                    } else {
                        tracing::debug!("screencast restore/start failed (non-interactive): {e}");
                    }
                }
            }
        }
        guard.as_ref().cloned()
    }

    /// 非交互会话探测（doctor 用）：逐级真实验证/建立降级链中首个可用后端，
    /// 记录到 `active` 并返回。
    ///
    /// 不短路复用已记录的 `active`——已记录后端也可能已失效（ScreenCast 会话
    /// 可在两次 capture 间失效、X11 连接可断开），必须逐级重验，失败即清状态
    /// 并继续降级链。区别于 [`Self::capture`]：不产出帧/文件，全程
    /// `interactive=false`（不弹授权窗）。顺序与 [`Self::capture_portal`] 一致：
    /// 静默 Screenshot（无对话框）→ ScreenCast 静默恢复（仅持有 `restore_token`
    /// 时）→ X11 直捕一帧验证（全黑帧视为非可用——纯 Wayland 会话 XWayland root
    /// 无合成器内容）。
    ///
    /// 返回 `None` 表示无任何后端可非交互建立，并将 `active` 清空。
    pub async fn probe(&self) -> Option<ActiveBackend> {
        match tokio::time::timeout(CAPTURE_DOCTOR_BUDGET, self.probe_inner()).await {
            Ok(active) => active,
            Err(_) => {
                tracing::warn!(
                    "capture doctor probe exceeded {}s; reporting no active backend",
                    CAPTURE_DOCTOR_BUDGET.as_secs()
                );
                self.set_active(None);
                None
            }
        }
    }

    async fn probe_inner(&self) -> Option<ActiveBackend> {
        // L1: 静默 portal Screenshot（无对话框）——与 [`Self::capture_portal`]
        // 的降级顺序一致，doctor 报的「选中后端」才是 `screenshot -f` 实际会走的
        // 那一个。探测只判可用性、不留产物：门户落盘的全屏截图（可能含敏感画面）
        // 在此立即删除，否则每次 doctor 都会在用户图片目录累积一份。
        // 探测不等待确认界面：1s 内没有 Response 即视为非交互不可用。
        if self.screenshot.silent_request_safe().await {
            let probe_budget = ScreenshotBudget {
                call: PORTAL_SILENT_PROBE_BUDGET,
                deadline: tokio::time::Instant::now() + PORTAL_SILENT_PROBE_BUDGET,
                attempts: 1,
            };
            if let PortalAttempt::Captured(frame) =
                self.screenshot_silent(false, probe_budget).await
            {
                if let CapturedFrame::Png(path) = &frame {
                    if let Err(e) = std::fs::remove_file(path) {
                        tracing::debug!("probe screenshot cleanup failed {}: {e}", path.display());
                    }
                }
                self.set_active(Some(ActiveBackend::ScreenshotPortal));
                return Some(ActiveBackend::ScreenshotPortal);
            }
        } else {
            tracing::debug!(
                "probe: skipping silent screenshot because the portal screenshot permission \
                 is not granted (a silent request would raise the permission dialog)"
            );
        }

        // L2: ScreenCast 静默恢复（无 token 会弹窗，跳过）。feature 关闭时编译期排除。
        #[cfg(feature = "portal-screencast")]
        {
            let started = tokio::time::Instant::now();
            let work_budget =
                PORTAL_SCREENCAST_PROBE_BUDGET.saturating_sub(SCREENCAST_CLEANUP_BUDGET);
            let work_deadline = started + work_budget;
            if let Some(session) = self
                .ensure_screencast_session(CaptureTarget::Monitor, false, work_deadline)
                .await
            {
                let frame_budget =
                    work_deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(frame_budget, session.capture_frame()).await {
                    Ok(Ok(_)) => {
                        self.set_active(Some(ActiveBackend::ScreenCast));
                        return Some(ActiveBackend::ScreenCast);
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("screencast frame probe failed: {e}");
                    }
                    Err(_) => tracing::debug!(
                        "screencast probe frame timed out after {}ms",
                        frame_budget.as_millis()
                    ),
                }
                let cleanup_deadline = tokio::time::Instant::now() + SCREENCAST_CLEANUP_BUDGET;
                session.shutdown_until(cleanup_deadline).await;
                self.clear_session_if_current(&session).await;
                self.set_active(None);
            }
        }

        // L3: X11 原生（全黑帧判非可用——XWayland root 无内容）。
        if self.x11_present {
            match self
                .x11
                .get_or_try_init(|| async { X11Capture::connect() })
                .await
            {
                Ok(cap) => match cap.capture_frame().await {
                    Ok(frame) if !is_all_black(&frame) => {
                        self.set_active(Some(ActiveBackend::X11));
                        return Some(ActiveBackend::X11);
                    }
                    Ok(_) => tracing::warn!(
                        "X11 probe captured an all-black frame (XWayland root without compositor \
                         content); portal authorization required"
                    ),
                    Err(e) => tracing::debug!("x11 capture frame probe failed: {e}"),
                },
                Err(e) => tracing::debug!("x11 capture connect probe failed: {e}"),
            }
        }

        // 逐级验证均失败：清空 stale active，doctor 据 None 渲染不可用/需授权。
        self.set_active(None);
        None
    }

    /// 构造 ScreenCast 建会话选项：尝试 restore_token 恢复 + persist_mode 持久化。
    ///
    /// 委托 [`screencast_options_for`]——纯函数，可单测。
    #[cfg(feature = "portal-screencast")]
    fn build_screencast_options(&self) -> ScreenCastOptions {
        screencast_options_for(self.token_store.as_deref())
    }

    /// 关闭持有的 ScreenCast 会话（daemon 退出前调用）。
    pub async fn shutdown(&self) {
        #[cfg(feature = "portal-screencast")]
        if let Some(s) = self.session.lock().await.take() {
            let deadline = tokio::time::Instant::now() + SCREENCAST_CLEANUP_BUDGET;
            s.shutdown_until(deadline).await;
        }
    }
}

#[cfg(feature = "portal-screencast")]
/// 从 `TokenStore` 构造 ScreenCast 建会话选项（纯函数，可单测）。
///
/// - 有 `token_store` 且存有 `restore_token`：传入以尝试静默恢复。
/// - 有 `token_store`：设 `persist_mode = UntilRevoked` 使 Start 返回新 token。
/// - 无 `token_store`：不设 persist_mode（portal 默认 0），每次弹窗。
pub fn screencast_options_for(token_store: Option<&dyn TokenStore>) -> ScreenCastOptions {
    let mut opts = ScreenCastOptions::default();
    if let Some(store) = token_store {
        opts.restore_token = store.get_restore_token();
        opts.persist_mode = Some(PersistMode::UntilRevoked);
    }
    opts
}

#[async_trait]
impl DesktopComponent for CaptureDispatcher {
    fn name(&self) -> &'static str {
        "capture-dispatcher"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Capture
    }

    fn is_available(&self) -> bool {
        self.screencast_ok || self.screenshot_ok || self.x11_present
    }

    async fn health(&self) -> ComponentHealth {
        if !self.screencast_ok && !self.screenshot_ok && !self.x11_present {
            return ComponentHealth::Unavailable;
        }
        match self.selected_backend() {
            Some(_b) => ComponentHealth::Healthy,
            None => ComponentHealth::Degraded(format!(
                "no session yet; backends probe: {:?}",
                self.available_backends()
            )),
        }
    }
}

#[async_trait]
impl CaptureComponent for CaptureDispatcher {
    async fn active_backend(&self) -> Result<&'static str> {
        self.selected_backend()
            .map(ActiveBackend::name)
            .ok_or_else(|| {
                AgentShellError::BackendUnavailable("no capture backend activated yet".into())
            })
    }
}

/// capture 组件 doctor 行（daemon doctor 用）。
///
/// 先触发一次非交互会话探测（[`CaptureDispatcher::probe`]）——门户会话
/// 惰性建立，未探测前 `selected_backend()` 恒 `None`，doctor 只能报
/// 「候选」而无真实可用状态。探测后据实际选中的后端渲染；探测失败时复用
/// [`portal_fallback`] 决策，Wayland 无授权明示「已拒绝 x11 兜底」而非
/// 笼统「探测未就绪」。
pub async fn doctor_line(dispatcher: Option<&CaptureDispatcher>) -> String {
    const LABEL: &str = "截图捕获";
    match dispatcher {
        None => format!("✗ {LABEL:<12}: 不可用（无 portal 且无原生 X11 会话，TTY？）"),
        Some(d) => {
            let active = d.probe().await;
            let fallback = portal_fallback(d.wayland_session, d.x11_present, None);
            render_capture_doctor_line(LABEL, &d.available_backends(), active, fallback)
        }
    }
}

/// 渲染 capture doctor 行（纯函数，可单测）。
///
/// `active` 为 [`CaptureDispatcher::probe`] 探测结果：`Some`=非交互探测已建立
/// 且产物通过校验（帧非黑 / 文件为有效 PNG），即真实绑定；`None`=探测失败。
/// 失败去向复用 [`portal_fallback`]：Wayland 下 portal 是唯一授权闸门，降级 x11
/// 会静默抓 XWayland root（越权），故报「已拒绝 x11 兜底」；候选链无 `x11`
/// （纯 Wayland）时无兜底可拒，如实报无可用后端。
fn render_capture_doctor_line(
    label: &str,
    backends: &[&'static str],
    active: Option<ActiveBackend>,
    fallback: PortalFallback,
) -> String {
    let chain = backends.join(" → ");
    match active {
        Some(b) => format!("✓ {label:<12}: {chain}（选中 {}）", b.name()),
        None => match fallback {
            // Wayland + XWayland 候选链含 x11：portal 是唯一授权闸门，降级
            // x11 会静默抓 XWayland root（越权）——portal_fallback 已判定拒绝。
            // probe() 不携带失败原因，不武断「无授权」，仅保留「已拒绝 x11
            // 兜底」信号。
            PortalFallback::Fail(AgentShellError::Permission(_))
                if backends.contains(&ActiveBackend::X11.name()) =>
            {
                format!(
                    "⚠ {label:<12}: 候选 {chain}（Wayland 下 portal 未就绪/未授权，已拒绝 x11 兜底）"
                )
            }
            // 纯 Wayland（无 XWayland）候选链无 x11：无兜底可拒，如实报无可用后端。
            PortalFallback::Fail(AgentShellError::Permission(_)) => {
                format!(
                    "⚠ {label:<12}: 候选 {chain}（Wayland 下 portal 未就绪/未授权，无可用后端）"
                )
            }
            // 原生 X11：x11 兜底可用，含 portal 候选时非交互探测未就绪
            // 多半仍是 portal 未授权；仅 X11 候选则是「无可用后端」。
            _ if backends.iter().any(|b| b.starts_with("portal-")) => {
                format!("⚠ {label:<12}: 候选 {chain}（非交互探测未就绪，需 portal 交互授权）")
            }
            // 无任何可用后端（原生 X11 探测失败 / 无 x11 无 portal）。
            _ => format!("⚠ {label:<12}: 候选 {chain}（非交互探测失败，无可用后端）"),
        },
    }
}

/// 判定帧是否全黑——纯 Wayland + XWayland 会话下 X11 兜底直捕 root 的典型产物。
///
/// 仅检查 RGB 通道（忽略 Bgrx 的填充字节 / Rgba 的 alpha），避免把
/// 「alpha=255 的透明黑」误判为非黑。Rgb565/Clut8 无填充，逐字节比较。
fn is_all_black(frame: &Frame) -> bool {
    match frame.format {
        PixelFormat::Bgra | PixelFormat::Bgrx | PixelFormat::Rgba => frame
            .data
            .chunks(4)
            .all(|px| px.len() < 4 || px[..3].iter().all(|&b| b == 0)),
        _ => frame.data.iter().all(|&b| b == 0),
    }
}

/// 解码输出缓冲上限。portal Screenshot 单帧全屏 PNG：8K RGBA ≈ 127 MiB，
/// 留 ~2× 余量。伪造/损坏 PNG 的 IHDR 可声明超大宽高，`output_buffer_size()`
/// 仅按 isize::MAX 封顶；分配前据此封顶，超限判非可用，避免数 GB memset
/// 使 daemon 在 doctor 探测时 OOM。
const PNG_DECODE_MAX_BYTES: usize = 256 * 1024 * 1024;

/// 判定 Screenshot 落盘 PNG 是否「全黑或无效」——与 [`is_all_black`] 同口径：
/// 解码失败（空文件 / 损坏 / 非 PNG / 截断 / bad CRC）或所有像素 RGB 通道
/// 全 0 均视为非可用。
///
/// 仅判 RGB 通道（忽略 alpha），避免把「透明黑」误判为非黑。portal Screenshot
/// 可用性必须以帧内容为准，而非仅「文件生成成功」——本地 portal 全空帧
/// （全 0 字节）能落盘却不可用，须据此降级。
fn is_png_black_or_invalid(path: &std::path::Path) -> bool {
    use png::{Decoder, Transformations};

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return true,
    };
    let mut decoder = Decoder::new(std::io::BufReader::new(file));
    // 归一化为 8-bit 颜色（palette/tRNS/低 bit 深度统一展开），简化通道判定。
    decoder.set_transformations(Transformations::normalize_to_color8());
    let mut reader = match decoder.read_info() {
        Ok(r) => r,
        Err(_) => return true,
    };
    let Some(buf_size) = reader.output_buffer_size() else {
        return true;
    };
    // 分配前封顶：伪造 IHDR 可声明超大宽高，`output_buffer_size()` 仅以
    // isize::MAX 封顶，直接 memset 会 OOM。超限判非可用。
    if buf_size > PNG_DECODE_MAX_BYTES {
        tracing::warn!(
            buf_size,
            "portal Screenshot PNG decode buffer exceeds cap; treating as invalid"
        );
        return true;
    }
    // 逐行流式解码，不物化整帧缓冲（8K 单帧 25MB+，debug 下解压/逐像素
    // 遍历无优化，全帧物化会放大每次 doctor 探测的开销）。命中非黑行只
    // 标记、不提前返回——必须读尽全部行再 `finish()` 校验 trailer，否则
    // 首行非黑但截断/损坏（bad CRC、IDAT 截断、缺 IEND）的 PNG 会漏过
    // 校验，以 `CapturedFrame::Png` 交给 daemon。
    let (color_type, _depth) = reader.output_color_type();
    let mut has_non_black = false;
    loop {
        match reader.next_row() {
            Ok(Some(row)) => {
                if row_has_non_black(row.data(), color_type) {
                    has_non_black = true;
                }
            }
            Ok(None) => break,
            Err(_) => return true,
        }
    }
    // 读尽 IDAT 后 IEND 仍未消费：`finish()` 读至输入末尾并校验 trailer
    // CRC，截断（缺 IEND / IDAT 不完整）或坏 CRC 在此返回 Err，判不可用。
    if reader.finish().is_err() {
        return true;
    }
    !has_non_black
}

/// 单行是否含非黑像素（忽略 alpha 通道，与 [`is_all_black`] 同口径）。
///
/// `normalize_to_color8` 展开后每个像素为 1/2/3/4 字节：Rgb(3)/Rgba(4)/
/// Grayscale(1)/GrayscaleAlpha(2)。`Indexed` 经 EXPAND 后不会出现，
/// 保留防御分支（1 字节/像素）。
fn row_has_non_black(data: &[u8], color_type: png::ColorType) -> bool {
    use png::ColorType;
    let (bpp, color_channels) = match color_type {
        ColorType::Rgb => (3, 3),
        ColorType::Rgba => (4, 3),
        ColorType::Grayscale => (1, 1),
        ColorType::GrayscaleAlpha => (2, 1),
        ColorType::Indexed => (1, 1),
    };
    data.chunks(bpp)
        .any(|px| px.iter().take(color_channels).any(|&b| b != 0))
}

/// 预算封顶：在 `budget` 内执行 `fut`，超时返回 `Timeout`。
///
/// 抽成可注入预算的辅助函数以便单测（用极小 `budget` 确定性触发超时分支）——
/// 与 [`CaptureDispatcher::capture_portal`] / 端到端截止解耦，测试不依赖真实
/// portal/X11（Radian 审查 #3）。超时后的去向（降级 x11 或快速失败）由调用方
/// 的 [`portal_fallback`] 决策。
async fn capture_with_budget<F, T>(budget: std::time::Duration, fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    match tokio::time::timeout(budget, fut).await {
        Ok(res) => res,
        Err(_) => Err(AgentShellError::Timeout(format!(
            "capture exceeded {}s budget",
            budget.as_secs()
        ))),
    }
}
/// portal 失败后的降级去向（纯函数决策结果）。
#[derive(Debug)]
enum PortalFallback {
    /// 原生 X11 会话：降级 x11 抓屏。
    X11,
    /// 快速失败：Wayland 下拒绝静默抓 XWayland root，或没有任何兜底后端。
    Fail(AgentShellError),
}

/// 单级 portal 捕获的去向（与 [`ScreenshotAttempt`] 同口径，附带已解码帧）。
enum PortalAttempt {
    Captured(CapturedFrame),
    /// 门户确认界面在预算内没有被确认：可能是方法返回后的 Response 没来
    /// （GNOME 的确认框），也可能是方法调用本身因确认框阻塞到固定上限。
    /// 两种形态都是同一次授权确认，调用方一律按「未确认」处理。
    AwaitingConfirmation(AgentShellError),
    /// 该级不可用，可继续降级。
    Unavailable,
}

/// 端到端预算：交互路径覆盖静默探测与交互级的确认等待，非交互路径沿用
/// 固定上限。两级预算顺序执行、各自封顶，总和不被任何单次调用放大。
///
/// 交互路径的返回值是整段硬上限，确认结论在它之内提前
/// [`CAPTURE_RETURN_MARGIN`] 产出。调用方的 RPC 预算必须严格大于这里的
/// 返回值，否则确认结论还没回传就被传输层截断。
pub fn end_to_end_budget(interactive: bool, wait: std::time::Duration) -> std::time::Duration {
    if interactive {
        wait + PORTAL_SILENT_PROBE_BUDGET
    } else {
        CAPTURE_END_TO_END_BUDGET
    }
}

/// 确认结论的返回余量：交互级的确认截止从整段预算里预留这一段，结论因此
/// 总是先于整段封顶产出，错误构造、守卫收尾与 RPC 回传都在余量内完成。
///
/// 余量取 0 时结论与整段截止同时到期：外层超时会与结论竞争，先丢弃状态机
/// 再做收尾，调用方的传输预算随后到点，用户看到的是裸传输错误而不是可
/// 区分的授权未确认。
pub const CAPTURE_RETURN_MARGIN: std::time::Duration = std::time::Duration::from_millis(500);

/// 交互级的最小可执行窗口：前序静默探测与 ScreenCast 探测都不得占用它。
///
/// 段预算 = 确认等待（`--wait`）+ 一级静默探测，末尾还要留出
/// [`CAPTURE_RETURN_MARGIN`]。`--wait` 允许的最小值是 500ms（CLI `--wait 0`
/// 的钳制值），此时若静默探测仍可独占自己的 1s 上限，扣掉返回余量后交互级
/// 恰好为零预算，连立即成功的门户都发不出请求。取最小值同量级，保证任何
/// 合法等待值下交互回退都可执行；它只是划分前序各级的截止，不放大任何
/// 单次调用（C-154）。
pub const CAPTURE_INTERACTIVE_MIN_WINDOW: std::time::Duration =
    std::time::Duration::from_millis(500);

/// 确认界面在预算内未被确认时的可区分错误。
///
/// 不能落到通用的「捕获超出预算」：用户需要知道该确认哪个界面、以及可用
/// `--wait` 延长等待，而不是把门户界面当成后端不可用。
fn authorization_not_confirmed(
    budget: std::time::Duration,
    cause: &AgentShellError,
) -> AgentShellError {
    AgentShellError::Permission(format!(
        "portal screenshot authorization was not confirmed within {}ms; confirm the desktop's \
         screenshot prompt and retry with a longer --wait if needed ({cause})",
        budget.as_millis()
    ))
}

/// portal 失败后的降级决策（纯函数，可单测）。
///
/// - Wayland 会话：portal 是唯一授权闸门，无授权降级 x11 会静默抓取
///   XWayland root（越权），必须快速失败并给出明确报错。
/// - 原生 X11 会话且 `x11_present`：降级 x11。
/// - 无任何兜底：快速失败。
///
/// `cause` 为 portal 段的真实失败原因，拼进 Wayland 快速失败文案——否则
/// 用户只能看到「授权不可用」，无法区分「Screenshot 被拒」「ScreenCast 弹窗
/// 超时」「portal 不可达」。
fn portal_fallback(
    wayland: bool,
    x11_present: bool,
    cause: Option<&AgentShellError>,
) -> PortalFallback {
    if wayland {
        PortalFallback::Fail(AgentShellError::Permission(match cause {
            Some(c) => format!(
                "portal capture unavailable on Wayland ({c}); refusing to capture the screen \
                 (X11 fallback would grab XWayland root without authorization)"
            ),
            None => "portal authorization unavailable on Wayland; refusing to capture the screen \
                     (X11 fallback would grab XWayland root without authorization)"
                .into(),
        }))
    } else if x11_present {
        PortalFallback::X11
    } else {
        PortalFallback::Fail(AgentShellError::BackendUnavailable(
            "no capture backend available (portal unavailable/denied, no native X11 session)"
                .into(),
        ))
    }
}

/// 是否 Wayland 会话：`WAYLAND_DISPLAY` 或 `WAYLAND_SOCKET` 存在。
///
/// 与 `components/clipboard`、`daemon` 的 `is_wayland_session` 同口径
/// （`var_os().is_some()`）；抽出纯函数版 [`is_wayland_session_with`] 以便单测。
fn is_wayland_session() -> bool {
    is_wayland_session_with(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("WAYLAND_SOCKET").as_deref(),
    )
}

/// 纯函数版 Wayland 会话判定（可单测，不触碰进程环境变量）。
fn is_wayland_session_with(
    wayland_display: Option<&std::ffi::OsStr>,
    wayland_socket: Option<&std::ffi::OsStr>,
) -> bool {
    wayland_display.is_some() || wayland_socket.is_some()
}

/// 窗口直捕的会话门控（纯函数，可单测）。
///
/// 窗口截图仅 X11 支持（C-062）：Wayland 会话的窗口标识没有 X11 语义，任何
/// 标识（含 `windows list` 给出的十进制 native id）都归为「无效窗口标识」。
/// 门控先于 X11 可用性判定求值——Wayland 下不得建立 X11 连接（C-060）。
fn window_capture_gate(window: u32, wayland_session: bool) -> Option<AgentShellError> {
    if !wayland_session {
        return None;
    }
    Some(AgentShellError::NotSupported(format!(
        "invalid window id {window}: window capture is X11-only; this Wayland session \
         has no X11 window ids"
    )))
}

/// 校验 portal Screenshot 落盘产物是否可用（纯函数，可单测）：非 PNG（如
/// xdg-desktop-portal-dde 委托 KWin 落盘的 JPEG）、损坏或全黑（与
/// [`is_png_black_or_invalid`] 同口径）一律判不可用并清理临时文件，返回
/// `None`；可用则返回 `Some(path)`。调用方据 `None` 降级 x11 / 快速失败。
fn validated_screenshot_frame(path: std::path::PathBuf) -> Option<std::path::PathBuf> {
    if is_png_black_or_invalid(&path) {
        let _ = std::fs::remove_file(&path);
        None
    } else {
        Some(path)
    }
}

/// 把 portal Screenshot 落盘产物转为捕获结果。
///
/// 两条成功路径（静默与交互）共用：`require_pixels` 时解码为像素帧并删除
/// 门户落盘文件；否则直接返回 PNG 路径。非 PNG / 损坏 / 全黑或解码失败
/// 一律返回 `None` 并清理门户文件，由调用方继续降级链。
fn portal_screenshot_result(
    path: std::path::PathBuf,
    require_pixels: bool,
) -> Option<CapturedFrame> {
    let path = validated_screenshot_frame(path)?;
    if !require_pixels {
        return Some(CapturedFrame::Png(path));
    }
    match decode_png_frame(&path) {
        Ok(frame) => {
            let _ = std::fs::remove_file(&path);
            Some(CapturedFrame::Pixels(frame))
        }
        Err(e) => {
            tracing::warn!("portal Screenshot PNG decode failed ({e}); degrading");
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// 目标帧缓冲字节数（`width × 4 × height`，RGBA 展开后）。
///
/// 溢出（伪造 IHDR 声明 u32::MAX 级宽高）或超 [`PNG_DECODE_MAX_BYTES`] 一律
/// 返回 `Err`，调用方据此判产物不可用并清理。抽成纯函数以便单测直接覆盖
/// 两个分支——真实 PNG 走不到溢出分支（png crate 自身的 Limits 会先拒绝
/// 伪造尺寸），但算术守卫不得依赖上游行为。
fn png_frame_bytes(w: u32, h: u32) -> Result<usize> {
    let stride = (w as usize) * 4;
    let Some(bytes) = stride.checked_mul(h as usize) else {
        return Err(AgentShellError::Capture(format!(
            "png {w}x{h} size overflows usize"
        )));
    };
    if bytes > PNG_DECODE_MAX_BYTES {
        return Err(AgentShellError::Capture(format!(
            "png {w}x{h} exceeds decode cap ({PNG_DECODE_MAX_BYTES} bytes)"
        )));
    }
    Ok(bytes)
}

/// 把 portal Screenshot 落盘的 PNG 解码为原始像素帧（区域裁剪需要像素）。
///
/// 输出统一为 [`PixelFormat::Rgba`]：KDE/GNOME 的 Screenshot 门户落盘
/// `color_type=6`（RGBA8）PNG，逐行搬运即可；非 RGBA 的合法 PNG（RGB / 灰阶 /
/// 灰阶+alpha，其它门户实现）在搬运时按通道展开——展开一次优于让调用方
/// 处理五种布局。
///
/// 逐行流式解码（`next_row`）而非物化 `output_buffer_size()` 缓冲：8K 单帧
/// 25MB+，且伪造 IHDR 声明超大宽高时该缓冲会按 isize::MAX 分配。目标帧缓冲
/// 按声明尺寸预先封顶 [`PNG_DECODE_MAX_BYTES`]，超限直接判不可用。
///
/// 解码失败（损坏 / 截断 / bad CRC / 超限）返回 [`AgentShellError::Capture`]，
/// 由调用方清理落盘文件并继续降级链。
fn decode_png_frame(path: &std::path::Path) -> Result<Frame> {
    use png::{ColorType, Decoder, Transformations};

    let file = std::fs::File::open(path)
        .map_err(|e| AgentShellError::Capture(format!("open {}: {e}", path.display())))?;
    let mut decoder = Decoder::new(std::io::BufReader::new(file));
    // 归一化为 8-bit 颜色：调色板 / tRNS / 低位深统一展开为 RGB(A)/灰阶(A)。
    decoder.set_transformations(Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| AgentShellError::Capture(format!("png info: {e}")))?;
    let (color_type, _depth) = reader.output_color_type();
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 {
        return Err(AgentShellError::Capture(format!(
            "png degenerate size {w}x{h}"
        )));
    }
    let channels = match color_type {
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
        ColorType::Grayscale => 1,
        ColorType::GrayscaleAlpha => 2,
        // normalize_to_color8 已展开调色板，保留防御分支。
        ColorType::Indexed => 1,
    };
    let (w_usize, h_usize) = (w as usize, h as usize);
    let stride = w_usize * 4;
    let frame_bytes = png_frame_bytes(w, h)?;
    let mut data = vec![0u8; frame_bytes];
    for row in 0..h_usize {
        let Some(r) = reader
            .next_row()
            .map_err(|e| AgentShellError::Capture(format!("png row {row}: {e}")))?
        else {
            return Err(AgentShellError::Capture(format!(
                "png truncated at row {row}/{h_usize}"
            )));
        };
        let src = r.data();
        if src.len() < w_usize * channels {
            return Err(AgentShellError::Capture(format!(
                "png short row {row}: {} < {}",
                src.len(),
                w_usize * channels
            )));
        }
        let dst = &mut data[row * stride..(row + 1) * stride];
        let (dst_px, _) = dst.as_chunks_mut::<4>();
        for (px, out) in src.chunks_exact(channels).zip(dst_px) {
            *out = match channels {
                1 => [px[0], px[0], px[0], 255],
                2 => [px[0], px[0], px[0], px[1]],
                3 => [px[0], px[1], px[2], 255],
                _ => [px[0], px[1], px[2], px[3]],
            };
        }
    }
    // 读尽 IDAT 后校验 trailer（缺 IEND / IDAT 不完整 / bad CRC 在此报错）。
    reader
        .finish()
        .map_err(|e| AgentShellError::Capture(format!("png trailer: {e}")))?;
    Ok(Frame {
        data,
        width: w,
        height: h,
        stride,
        format: PixelFormat::Rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::time::Duration;

    /// 内存 TokenStore——验证 CaptureDispatcher 的 token 注入/读取逻辑。
    struct InMemoryTokenStore {
        token: Mutex<Option<String>>,
    }

    impl TokenStore for InMemoryTokenStore {
        fn get_restore_token(&self) -> Option<String> {
            self.token.lock().clone()
        }

        fn save_restore_token(&self, token: Option<String>) {
            *self.token.lock() = token;
        }
    }

    #[test]
    fn token_store_save_and_get() {
        let store = InMemoryTokenStore {
            token: Mutex::new(None),
        };
        assert!(store.get_restore_token().is_none());
        store.save_restore_token(Some("tok1".into()));
        assert_eq!(store.get_restore_token().as_deref(), Some("tok1"));
        store.save_restore_token(None);
        assert!(store.get_restore_token().is_none());
    }

    /// portal 探测预算 = 3s、端到端截止 = 4s：两者都必须小于 C-154 的 5s
    /// 单条命令默认预算，并为进程启动与 RPC 往返留余量；也远小于旧行为叠加的
    /// 2×SCREENSHOT_TIMEOUT + SCREENCAST_TIMEOUT（≈27.8s）与旧的 15s 交互预算。
    /// `SCREENCAST_TIMEOUT` 仅在 `portal-screencast` 下
    /// 存在，故整测随 feature 排除。
    #[cfg(feature = "portal-screencast")]
    #[test]
    fn capture_budgets_leave_margin_for_x11_fallback() {
        assert_eq!(PORTAL_PROBE_BUDGET, std::time::Duration::from_secs(3));
        assert_eq!(CAPTURE_END_TO_END_BUDGET, std::time::Duration::from_secs(4));
        assert!(
            CAPTURE_END_TO_END_BUDGET < std::time::Duration::from_secs(5),
            "end-to-end deadline must stay under the 5s command budget"
        );
        assert!(
            PORTAL_PROBE_BUDGET < CAPTURE_END_TO_END_BUDGET,
            "portal probe must leave room for the x11 fallback within the end-to-end deadline"
        );
        let old_stacked =
            portal_screenshot::SCREENSHOT_TIMEOUT * 2 + portal_screencast::SCREENCAST_TIMEOUT;
        assert!(PORTAL_PROBE_BUDGET < old_stacked);
        assert!(
            PORTAL_PROBE_BUDGET
                < portal_screencast::SCREENCAST_TIMEOUT
                    + portal_screenshot::SCREENSHOT_TIMEOUT_INTERACTIVE
        );
    }

    /// portal 失败后的降级决策（纯函数确定性测）：
    /// 原生 X11 会话降级 x11；Wayland 会话快速失败（拒绝静默抓 XWayland
    /// root）；无 x11 兜底时快速失败并给出明确报错。Wayland 快速失败文案必须
    /// 带上 portal 段真实原因——否则「授权不可用」无法区分被拒/超时/不可达。
    #[test]
    fn portal_fallback_decides_x11_or_fail() {
        // 原生 X11 + DISPLAY 可达 → 降级 x11。
        assert!(matches!(
            portal_fallback(false, true, None),
            PortalFallback::X11
        ));
        // Wayland（即使 XWayland DISPLAY 存在）→ 快速失败，不静默抓屏。
        let cause = AgentShellError::Timeout("capture exceeded 6s budget".into());
        match portal_fallback(true, true, Some(&cause)) {
            PortalFallback::Fail(AgentShellError::Permission(msg)) => {
                assert!(msg.contains("Wayland"), "unexpected msg: {msg}");
                assert!(
                    msg.contains("capture exceeded 6s budget"),
                    "cause must be surfaced: {msg}"
                );
            }
            other => panic!("expected Permission fail on Wayland, got {other:?}"),
        }
        // 无任何兜底（x11_present=false）→ 快速失败。
        match portal_fallback(false, false, None) {
            PortalFallback::Fail(AgentShellError::BackendUnavailable(msg)) => {
                assert!(
                    msg.contains("no native X11 session"),
                    "unexpected msg: {msg}"
                );
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
    }

    /// Wayland 会话判定：任一 env（`WAYLAND_DISPLAY` / `WAYLAND_SOCKET`）存在即真。
    #[test]
    fn wayland_session_detection() {
        use std::ffi::OsStr;
        assert!(!is_wayland_session_with(None, None));
        assert!(is_wayland_session_with(Some(OsStr::new("wayland-0")), None));
        assert!(is_wayland_session_with(None, Some(OsStr::new("12"))));
        assert!(is_wayland_session_with(
            Some(OsStr::new("wayland-0")),
            Some(OsStr::new("12"))
        ));
    }

    /// 窗口直捕会话门控：Wayland 下任何（含十进制）窗口标识都归为「无效窗口标识」，
    /// 且不进入 X11 可用性判定；原生 X11 会话不受影响。
    #[test]
    fn window_capture_gate_rejects_ids_in_wayland_sessions() {
        assert!(window_capture_gate(1211664006, false).is_none());
        match window_capture_gate(1211664006, true) {
            Some(AgentShellError::NotSupported(msg)) => {
                assert!(msg.contains("invalid window id 1211664006"), "{msg}");
                assert!(msg.contains("X11-only"), "{msg}");
                assert!(msg.contains("Wayland"), "{msg}");
                assert!(!msg.contains("x11 capture unavailable"), "{msg}");
            }
            other => panic!("expected NotSupported invalid-window-id, got {other:?}"),
        }
    }

    /// 预算封顶行为：快速 future 原样通过；慢 future 被中止并归一到 `Timeout`
    /// ——覆盖「timeout 中止 → Timeout」分支（Radian 审查 #3，可注入预算）。
    #[tokio::test]
    async fn capture_with_budget_passes_fast_and_times_out_slow() {
        let fast = capture_with_budget(
            std::time::Duration::from_secs(1),
            std::future::ready(Ok(CapturedFrame::Png("fast.png".into()))),
        )
        .await;
        assert!(fast.is_ok(), "fast future must pass through: {fast:?}");

        let slow = capture_with_budget(std::time::Duration::from_millis(10), async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            Ok(CapturedFrame::Png("slow.png".into()))
        })
        .await;
        assert!(
            matches!(slow, Err(AgentShellError::Timeout(_))),
            "slow future must be aborted into Timeout: {slow:?}"
        );
    }

    /// 第一级静默截图的预算必须明显小于包裹它的 portal 段预算：否则首次
    /// 截图在 KDE 授权弹窗上耗满整段，交互截图与 X11 兜底永远轮不到。
    #[test]
    fn silent_probe_leaves_room_for_interactive_and_x11_fallback() {
        assert_eq!(
            PORTAL_SILENT_PROBE_BUDGET,
            std::time::Duration::from_secs(1)
        );
        assert!(
            PORTAL_SILENT_PROBE_BUDGET * 2 <= PORTAL_PROBE_BUDGET,
            "the silent probe must leave at least two thirds of the portal segment"
        );
        assert_eq!(
            PORTAL_SCREENCAST_PROBE_BUDGET,
            std::time::Duration::from_secs(1)
        );
        assert!(
            PORTAL_SILENT_PROBE_BUDGET + PORTAL_SCREENCAST_PROBE_BUDGET < PORTAL_PROBE_BUDGET,
            "ScreenCast must time out before the portal segment, leaving budget for interactive capture"
        );
        #[cfg(feature = "portal-screencast")]
        assert!(
            SCREENCAST_CLEANUP_BUDGET < PORTAL_SCREENCAST_PROBE_BUDGET,
            "session cleanup must fit inside the ScreenCast probe budget"
        );
        assert!(
            PORTAL_PROBE_BUDGET < CAPTURE_END_TO_END_BUDGET,
            "the portal segment must leave room for the x11 fallback"
        );
        assert!(
            CAPTURE_END_TO_END_BUDGET < std::time::Duration::from_secs(5),
            "end-to-end deadline must stay under the 5s command budget"
        );
    }

    /// 最小合法确认等待下，前序探测不得吃掉交互级的窗口。
    ///
    /// RPC 允许的最小 `wait_ms` 是 500ms（CLI `--wait 0` 的钳制值）。段预算
    /// 只有「确认等待 + 一级静默探测」，若静默探测仍能独占 1s 且末尾再扣返回
    /// 余量，交互级就只剩零预算，连立即成功的门户都发不出请求。
    #[test]
    fn minimum_wait_reserves_an_executable_interactive_window() {
        let minimum_wait = std::time::Duration::from_millis(500);
        assert!(
            CAPTURE_INTERACTIVE_MIN_WINDOW >= minimum_wait,
            "the interactive floor must cover the smallest legal confirmation wait"
        );

        let segment = end_to_end_budget(true, minimum_wait);
        let floor = CAPTURE_INTERACTIVE_MIN_WINDOW.min(minimum_wait);
        let pre_interactive = segment.saturating_sub(CAPTURE_RETURN_MARGIN + floor);
        assert!(
            !pre_interactive.is_zero(),
            "the minimum wait must leave a non-zero window for the interactive fallback"
        );
        assert!(
            pre_interactive < PORTAL_SILENT_PROBE_BUDGET,
            "at the minimum wait the silent probe must yield part of its fixed cap"
        );

        // 正常等待值下静默探测仍可用满自己的固定上限，行为不变。
        let default_wait = DEFAULT_CAPTURE_WAIT;
        let default_segment = end_to_end_budget(true, default_wait);
        let default_pre_interactive = default_segment.saturating_sub(
            CAPTURE_RETURN_MARGIN + CAPTURE_INTERACTIVE_MIN_WINDOW.min(default_wait),
        );
        assert!(
            default_pre_interactive >= PORTAL_SILENT_PROBE_BUDGET,
            "the default wait must not shorten the silent probe"
        );
    }

    /// 产物校验：黑/无效帧 → `None` 并清理临时文件；有效帧 → `Some`
    /// ——覆盖「预探测失败 → 升级弹窗」与「非 PNG 产物 → 降级」的判定分支。
    #[test]
    fn validated_screenshot_frame_rejects_black_and_keeps_valid() {
        let dir = tempfile::tempdir().unwrap();
        // 全黑 PNG → 不可用并清理。
        let black = write_png(
            dir.path(),
            "black.png",
            png::ColorType::Rgb,
            1,
            1,
            &[0, 0, 0],
        );
        assert!(validated_screenshot_frame(black.clone()).is_none());
        assert!(
            !black.exists(),
            "black frame must be removed after rejection"
        );
        // 非黑 PNG → 可用保留。
        let red = write_png(
            dir.path(),
            "red.png",
            png::ColorType::Rgb,
            1,
            1,
            &[255, 0, 0],
        );
        assert!(validated_screenshot_frame(red.clone()).is_some());
        assert!(red.exists(), "valid frame must be kept");
    }

    /// JPEG 产物回归锚定：DDE 的 xdg-desktop-portal-dde 委托 KWin 落盘
    /// JPEG（实测 /tmp/kwin_screenshot_*.jpg），portal 却返回「成功」。
    /// 非 PNG 产物必须判为不可用并清理，由调用方降级 x11，而非把 JPEG 当
    /// PNG 解析报「not a PNG file」。
    #[test]
    fn validated_screenshot_frame_rejects_jpeg_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let jpeg = dir.path().join("kwin_screenshot.jpg");
        // JPEG SOI（FF D8 FF E0）+ 非全零填充：非 PNG 魔数、非「空/全 0」。
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend(std::iter::repeat_n(0x11, 1024));
        std::fs::write(&jpeg, &bytes).unwrap();
        assert!(is_png_black_or_invalid(&jpeg));
        assert!(validated_screenshot_frame(jpeg.clone()).is_none());
        assert!(
            !jpeg.exists(),
            "JPEG artifact must be removed after rejection"
        );
    }

    #[cfg(feature = "portal-screencast")]
    #[test]
    fn screencast_options_with_token_and_stored_restore_token() {
        // 有 token_store + 已存 token → options 应携带 restore_token
        // 和 persist_mode=UntilRevoked。
        let store = InMemoryTokenStore {
            token: Mutex::new(Some("saved_token".into())),
        };
        let opts = screencast_options_for(Some(&store));
        assert_eq!(opts.restore_token.as_deref(), Some("saved_token"));
        assert_eq!(opts.persist_mode, Some(PersistMode::UntilRevoked));
    }

    #[cfg(feature = "portal-screencast")]
    #[test]
    fn screencast_options_with_token_store_but_no_token() {
        // 有 token_store 但无已存 token → persist_mode 设但 restore_token=None。
        // portal 收到 persist_mode 无 restore_token → 首次授权弹窗，返回新 token。
        let store = InMemoryTokenStore {
            token: Mutex::new(None),
        };
        let opts = screencast_options_for(Some(&store));
        assert!(opts.restore_token.is_none());
        assert_eq!(opts.persist_mode, Some(PersistMode::UntilRevoked));
    }

    #[cfg(feature = "portal-screencast")]
    #[test]
    fn screencast_options_without_token_store() {
        // 无 token_store → options 应为默认（无 restore_token、无 persist_mode）。
        // 这锚定无持久化时回退到弹窗路径的行为。
        let opts = screencast_options_for(None);
        assert!(opts.restore_token.is_none());
        assert!(opts.persist_mode.is_none());
    }

    #[test]
    fn is_all_black_detects_black_frames() {
        // Bgrx 全黑（RGB=0）应为黑，即使填充字节非 0。
        let black_bgrx = Frame {
            data: vec![0, 0, 0, 0, 0, 0, 0, 0],
            width: 2,
            height: 1,
            stride: 8,
            format: PixelFormat::Bgrx,
        };
        assert!(is_all_black(&black_bgrx));
        // Rgba 透明黑（RGB=0、alpha=255）仍应判黑。
        let transparent_black_rgba = Frame {
            data: vec![0, 0, 0, 255, 0, 0, 0, 255],
            width: 2,
            height: 1,
            stride: 8,
            format: PixelFormat::Rgba,
        };
        assert!(is_all_black(&transparent_black_rgba));
        // 非黑（任一 RGB 通道非 0）应判非黑。
        let red_bgrx = Frame {
            data: vec![0, 0, 1, 0],
            width: 1,
            height: 1,
            stride: 4,
            format: PixelFormat::Bgrx,
        };
        assert!(!is_all_black(&red_bgrx));
        // Rgb565 全零为黑。
        let black_rgb565 = Frame {
            data: vec![0, 0, 0, 0],
            width: 2,
            height: 1,
            stride: 4,
            format: PixelFormat::Rgb565,
        };
        assert!(is_all_black(&black_rgb565));
    }

    /// 写一个 8-bit PNG 到 `dir` 下，返回文件路径。
    fn write_png(
        dir: &std::path::Path,
        name: &str,
        color: png::ColorType,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        path
    }

    /// 构造 IHDR 声明超大宽高的最小 PNG（含合法 CRC），用于验证解码前封顶。
    fn write_oversized_png(
        dir: &std::path::Path,
        name: &str,
        width: u32,
        height: u32,
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut bytes = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        // depth 8 / RGB / compression / filter / interlace
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_png_chunk(&mut bytes, b"IHDR", &ihdr);
        push_png_chunk(&mut bytes, b"IDAT", &[]);
        push_png_chunk(&mut bytes, b"IEND", &[]);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// 追加一个 PNG chunk：length + type + data + CRC32(type || data)。
    fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32fast::hash(&crc_input).to_be_bytes());
    }

    #[test]
    fn is_png_black_or_invalid_detects_black_frames() {
        let dir = tempfile::tempdir().unwrap();
        // 全黑 RGB。
        let rgb_black = write_png(
            dir.path(),
            "rgb_black.png",
            png::ColorType::Rgb,
            2,
            2,
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        assert!(is_png_black_or_invalid(&rgb_black));
        // 不透明黑 RGBA（RGB=0、alpha=255）→ 忽略 alpha 仍判黑。
        let opaque_black = write_png(
            dir.path(),
            "opaque_black.png",
            png::ColorType::Rgba,
            1,
            2,
            &[0, 0, 0, 255, 0, 0, 0, 255],
        );
        assert!(is_png_black_or_invalid(&opaque_black));
        // 透明黑 RGBA（RGB=0、alpha=0）→ 忽略 alpha 仍判黑。
        let transparent_black = write_png(
            dir.path(),
            "transparent_black.png",
            png::ColorType::Rgba,
            1,
            2,
            &[0, 0, 0, 0, 0, 0, 0, 0],
        );
        assert!(is_png_black_or_invalid(&transparent_black));
        // 全黑灰度。
        let gray_black = write_png(
            dir.path(),
            "gray_black.png",
            png::ColorType::Grayscale,
            2,
            1,
            &[0, 0],
        );
        assert!(is_png_black_or_invalid(&gray_black));
        // 全黑灰度+alpha（gray=0、alpha=255）→ 忽略 alpha 仍判黑。
        let gray_alpha_black = write_png(
            dir.path(),
            "gray_alpha_black.png",
            png::ColorType::GrayscaleAlpha,
            2,
            1,
            &[0, 255, 0, 255],
        );
        assert!(is_png_black_or_invalid(&gray_alpha_black));
    }

    #[test]
    fn is_png_black_or_invalid_rejects_non_black_frames() {
        let dir = tempfile::tempdir().unwrap();
        // 非黑 RGB。
        let red = write_png(
            dir.path(),
            "red.png",
            png::ColorType::Rgb,
            1,
            1,
            &[255, 0, 0],
        );
        assert!(!is_png_black_or_invalid(&red));
        // 非黑灰度。
        let gray = write_png(
            dir.path(),
            "gray.png",
            png::ColorType::Grayscale,
            1,
            1,
            &[128],
        );
        assert!(!is_png_black_or_invalid(&gray));
        // 非黑灰度+alpha（gray=128、alpha=0）→ 灰度通道非 0，判非黑。
        let gray_alpha = write_png(
            dir.path(),
            "gray_alpha.png",
            png::ColorType::GrayscaleAlpha,
            1,
            1,
            &[128, 0],
        );
        assert!(!is_png_black_or_invalid(&gray_alpha));
    }

    #[test]
    fn is_png_black_or_invalid_detects_non_black_after_black_rows() {
        // 逐行流式解码的跨行继续扫描路径：前两行全黑、第三行出现非黑像素，
        // 应短路判非黑（`row_has_non_black == false` 后继续读下一行直至命中）。
        let dir = tempfile::tempdir().unwrap();
        let top_black_bottom_red = write_png(
            dir.path(),
            "top_black_bottom_red.png",
            png::ColorType::Rgb,
            2,
            3,
            &[
                0, 0, 0, 0, 0, 0, // 第 1 行：黑
                0, 0, 0, 0, 0, 0, // 第 2 行：黑
                255, 0, 0, 255, 0, 0, // 第 3 行：红
            ],
        );
        assert!(!is_png_black_or_invalid(&top_black_bottom_red));
    }

    #[test]
    fn is_png_black_or_invalid_detects_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        // 全 0 字节（非 PNG）。
        let raw = dir.path().join("raw.bin");
        std::fs::write(&raw, vec![0u8; 1024]).unwrap();
        assert!(is_png_black_or_invalid(&raw));
        // 不存在。
        assert!(is_png_black_or_invalid(&dir.path().join("missing.png")));
    }

    #[test]
    fn is_png_black_or_invalid_rejects_oversized_png() {
        // IHDR 声明 100000×100000 RGB（≈ 28 GB），解码前封顶应判非可用，
        // 而非触发数 GB memset 导致 OOM。
        let dir = tempfile::tempdir().unwrap();
        let huge = write_oversized_png(dir.path(), "huge.png", 100_000, 100_000);
        assert!(is_png_black_or_invalid(&huge));
    }

    /// 首行非黑但尾部截断/损坏的 PNG 必须判不可用——首个非黑行即短路返回
    /// 「可用」会让 bad CRC / IDAT 截断 / 缺 IEND 的产物漏过校验，以
    /// `CapturedFrame::Png` 交给 daemon（Radian 审查 / sourcery-ai 反馈）。
    #[test]
    fn is_png_black_or_invalid_rejects_corrupt_non_black_png() {
        let dir = tempfile::tempdir().unwrap();
        // 2×2 RGB：首行红（非黑）、次行黑。IDAT 完整可解出首行，损坏在尾部。
        let src = write_png(
            dir.path(),
            "src.png",
            png::ColorType::Rgb,
            2,
            2,
            &[255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        let valid = std::fs::read(&src).unwrap();

        // (1) 缺 IEND：截掉末尾 12 字节（IEND chunk）。
        let missing_iend = dir.path().join("missing_iend.png");
        std::fs::write(&missing_iend, &valid[..valid.len() - 12]).unwrap();
        assert!(is_png_black_or_invalid(&missing_iend));

        // (2) IDAT 截断：再截深一层，砍掉 IEND + 一段 IDAT 数据。
        let truncated_idat = dir.path().join("truncated_idat.png");
        std::fs::write(&truncated_idat, &valid[..valid.len() - 24]).unwrap();
        assert!(is_png_black_or_invalid(&truncated_idat));

        // (3) 坏 trailer CRC：翻转 IEND 的 CRC 末字节（文件末尾 4 字节）。
        let bad_crc = dir.path().join("bad_crc.png");
        let mut bytes = valid.clone();
        let n = bytes.len();
        bytes[n - 1] ^= 0xFF;
        std::fs::write(&bad_crc, &bytes).unwrap();
        assert!(is_png_black_or_invalid(&bad_crc));
    }

    /// `decode_png_frame` 的通道映射：RGBA 直搬、RGB / 灰阶按通道展开——
    /// 区域裁剪拿到的像素必须与 PNG 内容逐字节一致（含 alpha）。
    #[test]
    fn decode_png_frame_maps_channels_to_rgba() {
        let dir = tempfile::tempdir().unwrap();
        // 2x1 RGBA：不透明红 + 半透明绿（alpha 必须保留）。
        let rgba = write_png(
            dir.path(),
            "rgba.png",
            png::ColorType::Rgba,
            2,
            1,
            &[255, 0, 0, 255, 0, 255, 0, 128],
        );
        let f = decode_png_frame(&rgba).unwrap();
        assert_eq!((f.width, f.height, f.stride), (2, 1, 8));
        assert_eq!(f.format, PixelFormat::Rgba);
        assert_eq!(f.data, vec![255, 0, 0, 255, 0, 255, 0, 128]);

        // 2x1 RGB（无 alpha 通道）→ 展开为不透明 RGBA。
        let rgb = write_png(
            dir.path(),
            "rgb.png",
            png::ColorType::Rgb,
            2,
            1,
            &[1, 2, 3, 4, 5, 6],
        );
        let f = decode_png_frame(&rgb).unwrap();
        assert_eq!(f.data, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        // 2x1 灰阶 → 三通道同值 + 不透明 alpha。
        let gray = write_png(
            dir.path(),
            "gray.png",
            png::ColorType::Grayscale,
            2,
            1,
            &[7, 9],
        );
        let f = decode_png_frame(&gray).unwrap();
        assert_eq!(f.data, vec![7, 7, 7, 255, 9, 9, 9, 255]);
    }

    /// 非 PNG、IHDR 超限（伪造超大宽高）必须报错而非返回部分帧或 panic：
    /// 调用方据此清理门户落盘文件并继续降级链，不得把半帧当有效像素裁剪。
    #[test]
    fn decode_png_frame_rejects_invalid_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not a png at all").unwrap();
        assert!(decode_png_frame(&bad).is_err());

        let big = write_oversized_png(dir.path(), "big.png", 20000, 20000);
        assert!(decode_png_frame(&big).is_err());

        let forged = write_oversized_png(dir.path(), "forged.png", u32::MAX, u32::MAX);
        assert!(decode_png_frame(&forged).is_err());
    }

    /// 尺寸守卫的算术边界（纯函数直测）：`w × 4 × h` 溢出 usize 必须显式报错
    /// 而非回绕后照常分配；超上限走封顶分支；正常尺寸放行。
    #[test]
    fn png_frame_bytes_guards_overflow_and_cap() {
        let overflow = png_frame_bytes(u32::MAX, u32::MAX).unwrap_err();
        assert!(
            overflow.to_string().contains("overflows"),
            "expected overflow diagnosis, got: {overflow}"
        );
        // 20000×20000×4 = 1.6 GB > 上限。
        let capped = png_frame_bytes(20000, 20000).unwrap_err();
        assert!(
            capped.to_string().contains("decode cap"),
            "expected cap diagnosis, got: {capped}"
        );
        assert_eq!(png_frame_bytes(1920, 1080).unwrap(), 1920 * 4 * 1080);
    }

    #[test]
    fn render_capture_doctor_line_with_active_backend() {
        // 已建立真实会话（probe 返回 Some）→ ✓ + 选中后端名。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot", "x11"],
            Some(ActiveBackend::ScreenCast),
            PortalFallback::X11,
        );
        assert!(
            line.starts_with("✓ 截图捕获"),
            "selected backend must render ✓: {line}"
        );
        assert!(line.contains("portal-screencast → portal-screenshot → x11"));
        assert!(line.contains("选中 portal-screencast"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_with_screenshot_portal_on_wayland_keeps_check() {
        // Wayland 下非交互探测选中 Screenshot 门户，即 `probe()` 已真实落盘一帧
        // 有效 PNG（全黑/损坏帧在 probe 内即被剔除）——静默 Screenshot 是真实
        // capture 的第一段，doctor 勾选与实际捕获一致，不得回落 ⚠。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot"],
            Some(ActiveBackend::ScreenshotPortal),
            PortalFallback::Fail(AgentShellError::Permission(
                "portal authorization unavailable on Wayland".into(),
            )),
        );
        assert!(line.starts_with("✓ 截图捕获"), "{line}");
        assert!(line.contains("选中 portal-screenshot"), "{line}");
        assert!(!line.contains("需 portal 交互授权"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_with_screenshot_portal_without_screencast_keeps_check() {
        // 候选链无 portal-screencast（`portal-screencast` feature 关闭或 ScreenCast
        // 门户不可用）：真实 capture 直落 Screenshot 非交互预探测即成功，✓ 准确——
        // 回落 ⚠ 反而复刻「doctor 与真实捕获不符」的缺陷镜像。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screenshot"],
            Some(ActiveBackend::ScreenshotPortal),
            PortalFallback::Fail(AgentShellError::Permission(
                "portal authorization unavailable on Wayland".into(),
            )),
        );
        assert!(line.starts_with("✓ 截图捕获"), "{line}");
        assert!(line.contains("选中 portal-screenshot"), "{line}");
        assert!(!line.contains("需 portal 交互授权"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_with_screenshot_portal_on_x11_keeps_check() {
        // 原生 X11 会话：Screenshot 门户选中后，真实 capture 失败仍可降级 x11
        // 兜底，故 ✓ 准确，不受 Wayland ⚠ 分支影响。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot", "x11"],
            Some(ActiveBackend::ScreenshotPortal),
            PortalFallback::X11,
        );
        assert!(line.starts_with("✓ 截图捕获"), "{line}");
        assert!(line.contains("选中 portal-screenshot"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_without_active_backend_native_x11() {
        // 原生 X11 会话、含 portal 候选（probe 返回 None）→ ⚠ 提示需 portal
        // 交互授权，不再用旧的「尚未实际建立会话」（探测已真实执行过）。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot"],
            None,
            PortalFallback::X11,
        );
        assert!(line.starts_with("⚠ 截图捕获"), "{line}");
        assert!(line.contains("候选 portal-screencast → portal-screenshot"));
        assert!(line.contains("需 portal 交互授权"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_without_active_backend_wayland_refuses_x11() {
        // Wayland + XWayland 候选链含 x11（probe 返回 None、portal_fallback
        // 拒绝 x11 兜底）→ 明示「已拒绝 x11 兜底」；probe() 不携带失败原因，
        // 故不武断「无授权」，只报「portal 未就绪/未授权」。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot", "x11"],
            None,
            PortalFallback::Fail(AgentShellError::Permission(
                "portal authorization unavailable on Wayland".into(),
            )),
        );
        assert!(line.starts_with("⚠ 截图捕获"), "{line}");
        assert!(line.contains("候选 portal-screencast → portal-screenshot → x11"));
        assert!(line.contains("Wayland 下 portal 未就绪/未授权"), "{line}");
        assert!(line.contains("已拒绝 x11 兜底"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_without_active_backend_pure_wayland_no_x11() {
        // 纯 Wayland（无 XWayland，候选链无 x11）→ 无兜底可拒，
        // 如实报「无可用后端」而非「已拒绝 x11 兜底」（Radian 审查）。
        let line = render_capture_doctor_line(
            "截图捕获",
            &["portal-screencast", "portal-screenshot"],
            None,
            PortalFallback::Fail(AgentShellError::Permission(
                "portal authorization unavailable on Wayland".into(),
            )),
        );
        assert!(line.starts_with("⚠ 截图捕获"), "{line}");
        assert!(line.contains("候选 portal-screencast → portal-screenshot"));
        assert!(line.contains("Wayland 下 portal 未就绪/未授权"), "{line}");
        assert!(line.contains("无可用后端"), "{line}");
        assert!(!line.contains("已拒绝 x11 兜底"), "{line}");
    }

    #[test]
    fn render_capture_doctor_line_without_active_backend_x11_only() {
        // 候选集仅含 X11（无 portal 后端）→ 探测失败与授权无关，须渲染
        // 「无可用后端」而非「需 portal 交互授权」（Radian 建议 3）。
        let line = render_capture_doctor_line("截图捕获", &["x11"], None, PortalFallback::X11);
        assert!(line.starts_with("⚠ 截图捕获"), "{line}");
        assert!(line.contains("候选 x11"), "{line}");
        assert!(line.contains("无可用后端"), "{line}");
        assert!(!line.contains("portal"), "{line}");
    }

    use crate::test_support::{
        encode_png, sample_png, serve_permission_store, serve_screenshot_portal,
        PermissionStoreMock, PrivateBus, ScreenshotMock, ShotBehavior,
    };
    #[cfg(feature = "portal-screencast")]
    use crate::test_support::{serve_screencast_portal, ScreenCastMock};

    #[allow(clippy::too_many_arguments)]
    fn assemble_test_dispatcher(
        conn: zbus::Connection,
        screenshot: ScreenshotPortal,
        screencast_ok: bool,
        screenshot_ok: bool,
        x11_present: bool,
        wayland_session: bool,
        token_store: Option<std::sync::Arc<dyn TokenStore>>,
    ) -> CaptureDispatcher {
        #[cfg(not(feature = "portal-screencast"))]
        let _ = (conn, token_store);
        CaptureDispatcher {
            #[cfg(feature = "portal-screencast")]
            conn,
            screencast_ok,
            screenshot_ok,
            screenshot,
            x11_present,
            wayland_session,
            active: std::sync::Mutex::new(None),
            #[cfg(feature = "portal-screencast")]
            token_store,
            #[cfg(feature = "portal-screencast")]
            session: tokio::sync::Mutex::new(None),
            x11: tokio::sync::OnceCell::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn test_dispatcher(
        conn: zbus::Connection,
        screencast_ok: bool,
        screenshot_ok: bool,
        x11_present: bool,
        wayland_session: bool,
        token_store: Option<std::sync::Arc<dyn TokenStore>>,
    ) -> CaptureDispatcher {
        let screenshot = ScreenshotPortal::with_test_app_id(conn.clone(), Some(CALLER_APP_ID));
        assemble_test_dispatcher(
            conn,
            screenshot,
            screencast_ok,
            screenshot_ok,
            x11_present,
            wayland_session,
            token_store,
        )
    }

    /// 给默认测试调用方授予静默截图权限（权限库 `yes`）。
    async fn grant_silent_screenshot(bus: &PrivateBus) -> zbus::Connection {
        serve_permission_store(bus, PermissionStoreMock::new(CALLER_APP_ID, &["yes"])).await
    }

    #[allow(clippy::too_many_arguments)]
    fn test_dispatcher_with_caller_app_id(
        conn: zbus::Connection,
        caller_app_id: Option<&str>,
        screencast_ok: bool,
        screenshot_ok: bool,
        x11_present: bool,
        wayland_session: bool,
        token_store: Option<std::sync::Arc<dyn TokenStore>>,
    ) -> CaptureDispatcher {
        let screenshot = ScreenshotPortal::with_test_app_id(conn.clone(), caller_app_id);
        assemble_test_dispatcher(
            conn,
            screenshot,
            screencast_ok,
            screenshot_ok,
            x11_present,
            wayland_session,
            token_store,
        )
    }

    fn files_in(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .count()
    }

    /// 静默门户成功：直接返回 PNG 路径并记录 Screenshot 后端。
    #[tokio::test]
    async fn silent_capture_returns_png_and_selects_screenshot_portal() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let captured = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect("silent screenshot succeeds");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(d.selected_backend(), Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(d.available_backends(), vec!["portal-screenshot"]);
        assert_eq!(mock.calls(), 1);
    }

    const CALLER_APP_ID: &str = "org.kde.konsole";

    /// 权限库未授予调用方身份静默截图：probe 不发会弹权限框的静默请求，直接判未绑定。
    #[tokio::test]
    async fn silent_probe_skips_request_when_permission_would_prompt() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions =
            serve_permission_store(&bus, PermissionStoreMock::new(CALLER_APP_ID, &["ask"])).await;
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            Some(CALLER_APP_ID),
            false,
            true,
            false,
            false,
            None,
        );

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        assert_eq!(
            mock.calls(),
            0,
            "probe must not send a silent request that raises the permission dialog"
        );
    }

    /// 权限库已授予调用方身份静默截图：probe 仍发静默请求并校验产物，保持绑定态。
    #[tokio::test]
    async fn silent_probe_runs_when_permission_is_granted() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[
                (CALLER_APP_ID, &["yes"]),
                ("org.example.other", &["ask"]),
                ("", &["ask"]),
            ]),
        )
        .await;
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            Some(CALLER_APP_ID),
            false,
            true,
            false,
            false,
            None,
        );

        assert_eq!(d.probe().await, Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(mock.calls(), 1);
        assert_eq!(files_in(dir.path()), 0, "probe must not leave screenshots");
    }

    /// 权限只授予其他 app ID（和空身份）：当前调用方不得借用它们的静默授权。
    #[tokio::test]
    async fn silent_probe_skips_request_when_permission_belongs_to_other_identity() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[("org.example.other", &["yes"]), ("", &["yes"])]),
        )
        .await;
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            Some(CALLER_APP_ID),
            false,
            true,
            false,
            false,
            None,
        );

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        assert_eq!(
            mock.calls(),
            0,
            "another app ID's permission must not allow this caller's silent request"
        );
    }

    /// 无法可靠确认调用身份时，即使权限库给空身份 yes 也不能借用。
    #[tokio::test]
    async fn silent_probe_skips_request_when_caller_identity_is_unknown() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions =
            serve_permission_store(&bus, PermissionStoreMock::new("", &["yes"])).await;
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            None,
            false,
            true,
            false,
            false,
            None,
        );

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        assert_eq!(
            mock.calls(),
            0,
            "an unconfirmed caller identity must not borrow the empty app ID permission"
        );
    }

    #[cfg(feature = "portal-screencast")]
    async fn assert_interactive_skips_silent_probe(
        caller_app_id: Option<&str>,
        entries: &[(&str, &[&str])],
    ) {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::Hang);
        mock.set_interactive_behavior(ShotBehavior::Success);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions =
            serve_permission_store(&bus, PermissionStoreMock::with_entries(entries)).await;
        let store = std::sync::Arc::new(InMemoryTokenStore {
            token: Mutex::new(Some("restore-token".into())),
        });
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            caller_app_id,
            false,
            true,
            false,
            true,
            Some(store as std::sync::Arc<dyn TokenStore>),
        );

        let captured = d
            .capture(CaptureTarget::Monitor, true)
            .await
            .expect("interactive capture must still request confirmation");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(mock.calls(), 1, "only the interactive request may be sent");
        assert_eq!(mock.interactive_calls(), 1);
    }

    /// 有恢复令牌走静默 ScreenCast 的交互调用者：调用方权限未授予（另有其他
    /// 身份获准）时跳过静默 Screenshot 探测，仍发出可显示、可确认的交互请求。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn interactive_capture_skips_silent_probe_when_permission_would_prompt() {
        assert_interactive_skips_silent_probe(
            Some(CALLER_APP_ID),
            &[("org.example.other", &["yes"]), (CALLER_APP_ID, &["ask"])],
        )
        .await;
    }

    /// 身份无法确认时同样不借用空身份授权，且不妨碍走到交互请求。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn interactive_capture_skips_silent_probe_when_caller_identity_is_unknown() {
        assert_interactive_skips_silent_probe(None, &[("", &["yes"])]).await;
    }

    /// 前端在线但权限库服务不在场：不能证明静默请求不会触发 Access 权限框，
    /// doctor 不得发静默请求。
    #[tokio::test]
    async fn silent_probe_skips_request_when_permission_store_is_absent() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        assert_eq!(
            mock.calls(),
            0,
            "a missing permission store must not be treated as silent capability"
        );
    }

    /// L1（非交互截图）在权限库缺失时同样跳过静默请求。
    #[tokio::test]
    async fn silent_capture_skips_request_when_permission_store_is_absent() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("no portal backend can be confirmed without a permission store");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert_eq!(mock.calls(), 0);
        assert_eq!(d.selected_backend(), None);
    }

    /// 前端在线、权限库缺席且有恢复令牌时，交互路径仍发 interactive=true
    /// 请求并产出图像。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn interactive_capture_skips_silent_probe_when_permission_store_is_absent() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::Hang);
        mock.set_interactive_behavior(ShotBehavior::Success);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let store = std::sync::Arc::new(InMemoryTokenStore {
            token: Mutex::new(Some("restore-token".into())),
        });
        let d = test_dispatcher_with_caller_app_id(
            bus.connect().await,
            Some(CALLER_APP_ID),
            false,
            true,
            false,
            true,
            Some(store as std::sync::Arc<dyn TokenStore>),
        );

        let captured = d
            .capture(CaptureTarget::Monitor, true)
            .await
            .expect("interactive capture must still reach the confirmation request");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(mock.calls(), 1, "only the interactive request may be sent");
        assert_eq!(mock.interactive_calls(), 1);
    }

    const HOST_APP_CGROUP: &str = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4242.scope\n";

    fn write_host_executable(dir: &std::path::Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_host_desktop(apps: &std::path::Path, body: &str) {
        std::fs::create_dir_all(apps).unwrap();
        std::fs::write(apps.join("org.kde.konsole.desktop"), body).unwrap();
    }

    fn host_dispatcher(
        conn: zbus::Connection,
        apps: &std::path::Path,
        bin: &std::path::Path,
    ) -> CaptureDispatcher {
        let env = crate::portal_screenshot::PortalHostEnvironment::for_test(
            vec![apps.to_path_buf()],
            Some(bin.to_str().expect("utf-8 test bin")),
        );
        let screenshot =
            ScreenshotPortal::with_test_host_identity(conn.clone(), HOST_APP_CGROUP, env);
        assemble_test_dispatcher(conn, screenshot, false, true, false, false, None)
    }

    /// 门户拒绝的桌面条目（GIO 拒绝 `Hidden=true` → 门户按空身份查询）不得
    /// 触发 doctor 或 L1 的静默请求，即使旧 app ID 的权限为 yes。
    #[tokio::test]
    async fn portal_rejected_desktop_entry_never_sends_silent_request() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\nHidden=true\n",
        );
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let d = host_dispatcher(bus.connect().await, &apps, &bin);

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("rejected desktop entry cannot authorize a silent capture");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert_eq!(
            mock.calls(),
            0,
            "the old app id's yes must not be read for a portal-rejected entry"
        );
    }

    /// GLib 拒绝的本地化键（`Name [en]`）使门户条目不可确认：doctor/L1 不得
    /// 借旧 app ID 的 `yes` 发静默请求，交互路径仍出图。
    #[tokio::test]
    async fn locale_key_with_space_never_sends_silent_request() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nName [en]=Konsole\nExec=true\n",
        );
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let d = host_dispatcher(bus.connect().await, &apps, &bin);
        mock.set_interactive_behavior(ShotBehavior::Success);

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("a GKeyFile-rejected entry cannot authorize a silent capture");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert_eq!(
            mock.calls(),
            0,
            "the old app id's yes must not be read for a GKeyFile-rejected entry"
        );

        let captured = d
            .capture(CaptureTarget::Monitor, true)
            .await
            .expect("interactive capture must still produce an image");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(mock.calls(), 1, "only the interactive request may be sent");
        assert_eq!(mock.interactive_calls(), 1);
    }

    /// 用户目录隐藏条目遮住系统目录同名条目时，同样不得发出静默请求。
    #[tokio::test]
    async fn masked_desktop_entry_never_sends_silent_request() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let user_apps = dir.path().join("user-applications");
        let system_apps = dir.path().join("system-applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &user_apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\nHidden=true\n",
        );
        write_host_desktop(
            &system_apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n",
        );
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions =
            serve_permission_store(&bus, PermissionStoreMock::new(CALLER_APP_ID, &["yes"])).await;
        let env = crate::portal_screenshot::PortalHostEnvironment::for_test(
            vec![user_apps, system_apps],
            Some(bin.to_str().expect("utf-8 test bin")),
        );
        let conn = bus.connect().await;
        let screenshot =
            ScreenshotPortal::with_test_host_identity(conn.clone(), HOST_APP_CGROUP, env);
        let d = assemble_test_dispatcher(conn, screenshot, false, true, false, false, None);

        assert_eq!(d.probe().await, None);
        assert_eq!(mock.calls(), 0);
    }

    /// 门户确认的桌面条目 + 权限库 `yes`：doctor 仍绑定 portal-screenshot，
    /// 获准的静默探测仍清理产物；静默捕获照常出图。
    #[tokio::test]
    async fn confirmed_desktop_entry_binds_and_cleans_silent_probe() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n",
        );
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let d = host_dispatcher(bus.connect().await, &apps, &bin);

        assert_eq!(d.probe().await, Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(mock.calls(), 1);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|e| e == "png"))
                .count(),
            0,
            "probe must delete the granted screenshot artifact"
        );

        let captured = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect("granted silent capture succeeds");
        assert!(matches!(captured, CapturedFrame::Png(_)));
        assert_eq!(mock.calls(), 2);
    }

    /// 慢目录扫描不能拖住 doctor 或 L1：身份查询在 500ms 预算内放弃时
    /// 不发静默请求，调用方立即落回未确认。
    #[tokio::test]
    async fn slow_desktop_lookup_skips_silent_request_within_budget() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n",
        );
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let d = host_dispatcher(bus.connect().await, &apps, &bin);
        let _slow = crate::portal_screenshot::scan_delay::delay_scan_of(
            apps.clone(),
            std::time::Duration::from_millis(1800),
        );

        let started = std::time::Instant::now();
        assert_eq!(
            d.probe().await,
            None,
            "a timed-out identity lookup must not bind a backend"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "doctor must not wait for a slow desktop scan: {elapsed:?}"
        );
        assert_eq!(
            mock.calls(),
            0,
            "a timed-out identity lookup must not request a silent screenshot"
        );

        let started = std::time::Instant::now();
        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("a timed-out identity lookup cannot authorize silent capture");
        let elapsed = started.elapsed();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "L1 silent capture must not wait for a slow desktop scan: {elapsed:?}"
        );
        assert_eq!(mock.calls(), 0);
    }

    /// 一个扫描卡在不响应取消的阻塞读里时：后续 doctor/L1 立即退回且不再提交
    /// 扫描（配额直到阻塞操作真正返回才释放）；读操作恢复后获准探测重新绑定并
    /// 清理产物。
    #[tokio::test]
    async fn blocked_desktop_scan_skips_follow_up_requests_until_scan_returns() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n",
        );
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let d = host_dispatcher(bus.connect().await, &apps, &bin);
        let gate = crate::portal_screenshot::scan_gate::hold_scan_of(apps.clone());

        let started = std::time::Instant::now();
        assert_eq!(
            d.probe().await,
            None,
            "a scan stuck before returning must not bind a backend"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1200),
            "doctor must return within budget while the scan is blocked: {:?}",
            started.elapsed()
        );
        assert!(
            gate.wait_until_entered(std::time::Duration::from_secs(2))
                .await
        );
        assert_eq!(gate.entered(), 1);
        assert_eq!(gate.exited(), 0);
        assert_eq!(mock.calls(), 0);

        let started = std::time::Instant::now();
        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("a busy scan slot cannot authorize silent capture");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "a follow-up L1 must skip immediately instead of waiting for the slot: {:?}",
            started.elapsed()
        );
        assert_eq!(
            gate.entered(),
            1,
            "a follow-up L1 must not submit another blocking scan"
        );
        assert_eq!(mock.calls(), 0);

        let started = std::time::Instant::now();
        assert_eq!(
            d.probe().await,
            None,
            "a follow-up doctor probe must skip while the scan slot is busy"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "a follow-up doctor probe must skip immediately: {:?}",
            started.elapsed()
        );
        assert_eq!(
            gate.entered(),
            1,
            "a follow-up doctor probe must not submit another blocking scan"
        );
        assert_eq!(mock.calls(), 0);

        gate.release();
        assert!(
            gate.wait_until_exited(std::time::Duration::from_secs(2))
                .await,
            "the blocked scan must finish after the read returns"
        );
        assert!(
            crate::portal_screenshot::wait_for_identity_scan_idle(std::time::Duration::from_secs(
                2
            ))
            .await,
            "the scan slot must be released after the blocking read returns"
        );

        assert_eq!(d.probe().await, Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(mock.calls(), 1);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|e| e == "png"))
                .count(),
            0,
            "probe must delete the granted screenshot artifact"
        );
        let captured = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect("granted silent capture succeeds after the scan returns");
        assert!(matches!(captured, CapturedFrame::Png(_)));
        assert_eq!(mock.calls(), 2);
    }

    /// 交互路径先做 L1 身份探测；慢目录超时后仍应在预算内进入可显示、
    /// 可确认的交互请求并产出图像。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn interactive_capture_reaches_confirmation_after_slow_desktop_lookup() {
        let _scan = crate::portal_screenshot::scan_gate::host_scan_test_exclusive().await;
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        let bin = dir.path().join("bin");
        write_host_executable(&bin, "true");
        write_host_desktop(
            &apps,
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n",
        );
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::Hang);
        mock.set_interactive_behavior(ShotBehavior::Success);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = serve_permission_store(
            &bus,
            PermissionStoreMock::with_entries(&[(CALLER_APP_ID, &["yes"]), ("", &["ask"])]),
        )
        .await;
        let store = std::sync::Arc::new(InMemoryTokenStore {
            token: Mutex::new(Some("restore-token".into())),
        });
        let env = crate::portal_screenshot::PortalHostEnvironment::for_test(
            vec![apps.clone()],
            Some(bin.to_str().expect("utf-8 test bin")),
        );
        let conn = bus.connect().await;
        let screenshot =
            ScreenshotPortal::with_test_host_identity(conn.clone(), HOST_APP_CGROUP, env);
        let d = assemble_test_dispatcher(
            conn,
            screenshot,
            false,
            true,
            false,
            true,
            Some(store as std::sync::Arc<dyn TokenStore>),
        );
        let _slow = crate::portal_screenshot::scan_delay::delay_scan_of(
            apps.clone(),
            std::time::Duration::from_millis(1800),
        );

        let started = std::time::Instant::now();
        let captured = d
            .capture(CaptureTarget::Monitor, true)
            .await
            .expect("interactive capture must still reach the confirmation request");
        let elapsed = started.elapsed();
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "slow desktop lookup must fall back to interactive confirmation in budget: {elapsed:?}"
        );
        assert_eq!(mock.calls(), 1, "only the interactive request may be sent");
        assert_eq!(mock.interactive_calls(), 1);
    }

    /// 区域裁剪要求像素：静默 PNG 被解码为 RGBA 帧并删除门户源文件。
    #[tokio::test]
    async fn capture_pixels_decodes_silent_png_and_removes_portal_file() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let frame = d
            .capture_pixels(CaptureTarget::Monitor, false)
            .await
            .expect("pixels decode");
        assert_eq!((frame.width, frame.height, frame.stride), (2, 1, 8));
        assert_eq!(frame.format, PixelFormat::Rgba);
        assert_eq!(frame.data, vec![255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(files_in(dir.path()), 0, "decoded source must be cleaned up");
    }

    /// 全黑门户产物视为不可用：无兜底后端时快速失败并清空选中后端。
    #[tokio::test]
    async fn black_silent_png_degrades_to_backend_unavailable() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let black = encode_png(1, 1, &[0, 0, 0, 255]);
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), black);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("black artifact must not be captured");
        match err {
            AgentShellError::BackendUnavailable(msg) => {
                assert!(msg.contains("no capture backend available"), "{msg}")
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        assert_eq!(d.selected_backend(), None);
        assert_eq!(mock.calls(), 1);
    }

    /// 非 PNG 产物（DDE 的 JPEG 委托）同样判不可用并清理。
    #[tokio::test]
    async fn jpeg_portal_artifact_degrades_without_leaking_file() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend(std::iter::repeat_n(0x11, 128));
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), jpeg);
        let _server = serve_screenshot_portal(&bus, mock).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        assert!(d.capture(CaptureTarget::Monitor, false).await.is_err());
        assert_eq!(files_in(dir.path()), 0, "invalid artifact must be removed");
    }

    /// doctor 探测：静默截图成功即选中 Screenshot 并删除探测落盘文件。
    #[tokio::test]
    async fn probe_selects_silent_screenshot_and_removes_artifact() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        assert_eq!(d.probe().await, Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(d.selected_backend(), Some(ActiveBackend::ScreenshotPortal));
        assert_eq!(files_in(dir.path()), 0, "probe must not leave screenshots");
        assert_eq!(mock.calls(), 1);
    }

    /// doctor 探测全部失败：返回 None 并清空 active。
    #[tokio::test]
    async fn probe_returns_none_when_every_backend_fails() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        let _server = serve_screenshot_portal(&bus, mock).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        assert_eq!(d.probe().await, None);
        assert_eq!(d.selected_backend(), None);
    }

    /// 交互捕获直接发交互 Screenshot（KDE 6.8 的静默请求不显示授权界面）：
    /// 第一条请求就是 `interactive=true`，静默剧本不参与。
    #[tokio::test]
    async fn interactive_capture_requests_portal_authorization_on_first_call() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::Hang);
        mock.set_interactive_behavior(ShotBehavior::Success);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, true, None);

        let captured = d
            .capture(CaptureTarget::Monitor, true)
            .await
            .expect("interactive capture succeeds on the confirmation request");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(
            mock.calls(),
            1,
            "interactive capture must not send a silent request first"
        );
        assert_eq!(mock.interactive_calls(), 1);
        assert_eq!(d.selected_backend(), Some(ActiveBackend::ScreenshotPortal));
    }

    /// 交互级的确认界面在预算内确认后，用同一条请求完成捕获：不再发第二条
    /// Screenshot（portal 对同一调用方串行化，第二条会排在确认界面之后，
    /// 永远等不到 Response——KDE 6.8 实测）。
    #[tokio::test]
    async fn interactive_confirmation_within_budget_captures_the_same_request() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::ConfirmAfter(Duration::from_millis(150)));
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, true, None);

        let captured = d
            .capture_with_wait(CaptureTarget::Monitor, true, Duration::from_millis(1_200))
            .await
            .expect("confirmation inside the budget captures the same request");
        match captured {
            CapturedFrame::Png(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Png, got {other:?}"),
        }
        assert_eq!(
            mock.calls(),
            1,
            "no second Screenshot request may be issued"
        );
        assert_eq!(
            mock.interactive_calls(),
            1,
            "the single request must be the interactive one"
        );
        assert_eq!(d.selected_backend(), Some(ActiveBackend::ScreenshotPortal));
    }

    /// 交互级的确认预算耗尽：报授权未确认，不再发第二条请求。
    #[tokio::test]
    async fn interactive_confirmation_exhausted_reports_permission_without_second_request() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Hang);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, true, None);

        let err = d
            .capture_with_wait(CaptureTarget::Monitor, true, Duration::from_millis(400))
            .await
            .expect_err("unconfirmed authorization must fail explicitly");
        assert!(
            matches!(&err, AgentShellError::Permission(m) if m.contains("not confirmed")),
            "got: {err:?}"
        );
        assert_eq!(
            mock.calls(),
            1,
            "no second Screenshot request may be issued"
        );
        assert_eq!(
            mock.interactive_calls(),
            1,
            "the single request must be the interactive one"
        );
    }

    /// 零确认预算：交互级无剩余窗口，直接报无可用后端且不弹窗。
    #[tokio::test]
    async fn zero_wait_interactive_capture_skips_portal_prompt() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let err = d
            .capture_with_wait(CaptureTarget::Monitor, true, std::time::Duration::ZERO)
            .await
            .expect_err("zero confirmation budget cannot capture");
        match err {
            AgentShellError::BackendUnavailable(msg) => {
                assert!(msg.contains("no capture backend available"), "{msg}")
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        assert_eq!(mock.interactive_calls(), 0);
    }

    /// Wayland 下交互确认超时：返回可区分的 Permission（提示确认界面与 --wait）。
    #[tokio::test]
    async fn wayland_unconfirmed_interactive_capture_returns_permission() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        mock.set_interactive_behavior(ShotBehavior::Hang);
        let _server = serve_screenshot_portal(&bus, mock).await;
        let d = test_dispatcher(bus.connect().await, false, true, true, true, None);

        let started = std::time::Instant::now();
        let err = d
            .capture_with_wait(
                CaptureTarget::Monitor,
                true,
                std::time::Duration::from_millis(500),
            )
            .await
            .expect_err("unconfirmed capture must fail");
        match err {
            AgentShellError::Permission(msg) => {
                assert!(msg.contains("authorization was not confirmed"), "{msg}");
                assert!(msg.contains("--wait"), "{msg}");
            }
            other => panic!("expected Permission, got {other:?}"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "confirmation verdict must be produced within the segment budget"
        );
    }

    /// 原生会话下未确认：继续降级链，最终报无可用后端而非 Permission。
    #[tokio::test]
    async fn native_unconfirmed_capture_falls_through_to_backend_unavailable() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        mock.set_interactive_behavior(ShotBehavior::Hang);
        let _server = serve_screenshot_portal(&bus, mock).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let err = d
            .capture_with_wait(
                CaptureTarget::Monitor,
                true,
                std::time::Duration::from_millis(500),
            )
            .await
            .expect_err("no backend can complete");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
    }

    /// Wayland portal 拒绝：快速失败，明确拒绝静默抓 XWayland root。
    #[tokio::test]
    async fn wayland_portal_denial_refuses_x11_fallback() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        let _server = serve_screenshot_portal(&bus, mock).await;
        let d = test_dispatcher(bus.connect().await, false, true, true, true, None);

        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("Wayland must not fall back to X11");
        match err {
            AgentShellError::Permission(msg) => {
                assert!(msg.contains("refusing to capture the screen"), "{msg}");
                assert!(msg.contains("Wayland"), "{msg}");
            }
            other => panic!("expected Permission, got {other:?}"),
        }
    }

    /// 窗口直捕门控：Wayland 先拒绝；无 DISPLAY/无 X11 时报后端不可用。
    #[tokio::test]
    async fn capture_window_gates_wayland_before_x11_availability() {
        let bus = PrivateBus::start();
        let wayland = test_dispatcher(bus.connect().await, false, false, true, true, None);
        match wayland.capture_window(1211664006).await {
            Err(AgentShellError::NotSupported(msg)) => {
                assert!(msg.contains("invalid window id 1211664006"), "{msg}")
            }
            other => panic!("expected NotSupported, got {other:?}"),
        }

        let no_x11 = test_dispatcher(bus.connect().await, false, false, false, false, None);
        match no_x11.capture_window(7).await {
            Err(AgentShellError::BackendUnavailable(msg)) => {
                assert!(msg.contains("no X server reachable"), "{msg}")
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
    }

    /// 无语义授权且无恢复 token：不建立会弹窗的 ScreenCast 会话。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn screencast_session_skipped_without_authorization_or_token() {
        let bus = PrivateBus::start();
        let mock = ScreenCastMock::new();
        let _server = serve_screencast_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, true, false, false, false, None);

        let session = d
            .ensure_screencast_session(
                CaptureTarget::Monitor,
                false,
                tokio::time::Instant::now() + std::time::Duration::from_millis(200),
            )
            .await;
        assert!(session.is_none());
        assert_eq!(mock.calls(), 0);
    }

    /// 建立会话后持久化 Start 返回的新 token；复用同一 Arc，shutdown 关闭会话。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn screencast_session_saves_token_and_reuses_capture() {
        let bus = PrivateBus::start();
        let mock = ScreenCastMock::new();
        mock.set_new_restore_token(Some("new-session-token"));
        let _server = serve_screencast_portal(&bus, mock.clone()).await;
        let store = std::sync::Arc::new(InMemoryTokenStore {
            token: Mutex::new(None),
        });
        let d = test_dispatcher(
            bus.connect().await,
            true,
            false,
            false,
            false,
            Some(store.clone() as std::sync::Arc<dyn TokenStore>),
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let first = d
            .ensure_screencast_session(CaptureTarget::Monitor, true, deadline)
            .await
            .expect("session established");
        assert_eq!(
            store.get_restore_token().as_deref(),
            Some("new-session-token")
        );
        let second = d
            .ensure_screencast_session(CaptureTarget::Monitor, true, deadline)
            .await
            .expect("existing session reused");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(
            mock.create_calls(),
            1,
            "second call must not create a session"
        );

        d.shutdown().await;
        assert_eq!(mock.session_closes(), 1);
    }

    /// 会话槽位被占用到截止：返回 None 而非阻塞调用方。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn screencast_session_slot_timeout_returns_none() {
        let bus = PrivateBus::start();
        let d = test_dispatcher(bus.connect().await, true, false, false, false, None);
        let _guard = d.session.lock().await;
        let session = d
            .ensure_screencast_session(
                CaptureTarget::Monitor,
                true,
                tokio::time::Instant::now() + std::time::Duration::from_millis(30),
            )
            .await;
        assert!(session.is_none());
    }

    /// token_store 访问器按装配结果返回注入后端。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn token_store_accessor_reflects_injection() {
        let bus = PrivateBus::start();
        let store = std::sync::Arc::new(InMemoryTokenStore {
            token: Mutex::new(None),
        });
        let with_store =
            test_dispatcher(bus.connect().await, false, false, false, false, Some(store));
        assert!(with_store.token_store().is_some());
        let without = test_dispatcher(bus.connect().await, false, false, false, false, None);
        assert!(without.token_store().is_none());
    }

    /// 健康/可用状态与 active 后端联动；无会话时 Degraded。
    #[tokio::test]
    async fn health_and_active_backend_track_selection() {
        let bus = PrivateBus::start();
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);
        assert!(d.is_available());
        assert!(matches!(d.health().await, ComponentHealth::Degraded(_)));
        match d.active_backend().await {
            Err(AgentShellError::BackendUnavailable(msg)) => {
                assert!(msg.contains("no capture backend activated"), "{msg}")
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }

        d.set_active(Some(ActiveBackend::X11));
        assert!(matches!(d.health().await, ComponentHealth::Healthy));
        assert_eq!(d.active_backend().await.unwrap(), "x11");

        let empty = test_dispatcher(bus.connect().await, false, false, false, false, None);
        assert!(!empty.is_available());
        assert!(matches!(empty.health().await, ComponentHealth::Unavailable));
        empty.shutdown().await;
    }

    /// doctor 行：无 dispatcher 明示 TTY 不可用；有真实探测结果时报选中后端。
    #[tokio::test]
    async fn doctor_line_reports_availability_from_probe() {
        let none = doctor_line(None).await;
        assert!(none.contains("不可用"), "{none}");
        assert!(none.contains("TTY"), "{none}");

        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);
        let line = doctor_line(Some(&d)).await;
        assert!(line.starts_with("✓ 截图捕获"), "{line}");
        assert!(line.contains("选中 portal-screenshot"), "{line}");
    }
    /// 静默级在 1s 探测预算内等不到确认：不叠交互界面，直接降级失败；
    /// 守卫在 Drop 里清掉晚到的门户 PNG。
    #[tokio::test]
    async fn silent_confirmation_hang_degrades_and_cleans_late_file() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::HangWithLateFile);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let _permissions = grant_silent_screenshot(&bus).await;
        let d = test_dispatcher(bus.connect().await, false, true, false, false, None);

        let started = std::time::Instant::now();
        let err = d
            .capture(CaptureTarget::Monitor, false)
            .await
            .expect_err("unconfirmed silent probe must degrade");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(900),
            "silent probe must consume its fixed 1s budget before degrading"
        );
        assert_eq!(
            mock.interactive_calls(),
            0,
            "no interactive prompt on non-interactive path"
        );

        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let late = mock.late_files();
        assert_eq!(late.len(), 1);
        assert!(!late[0].exists(), "guard must remove the late artifact");
    }

    /// ScreenCast 建会话失败：静默降级为 None，不向外传播错误。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn screencast_start_failure_degrades_to_none() {
        let bus = PrivateBus::start();
        let mock = ScreenCastMock::new();
        mock.set_create(crate::test_support::ScCreate::Cancel);
        let _server = serve_screencast_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, true, false, false, false, None);
        let session = d
            .ensure_screencast_session(
                CaptureTarget::Monitor,
                true,
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            )
            .await;
        assert!(session.is_none());
        assert_eq!(mock.create_calls(), 1);
        assert!(d.session.lock().await.is_none());
    }

    /// 旧会话的清理迟到时不能摘掉别人装的新会话。
    ///
    /// 复现：A 被一次截图持有并在 `shutdown_until` 里等 Close，槽被清空后装入新
    /// 会话 C；A 的清理此刻才返回。按「槽里有什么就清什么」会摘掉 C，下一次调用
    /// 只好重建（第三次 CreateSession）。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn stale_session_cleanup_keeps_the_newer_session() {
        let bus = PrivateBus::start();
        let mock = ScreenCastMock::new();
        let _server = serve_screencast_portal(&bus, mock.clone()).await;
        let d = test_dispatcher(bus.connect().await, true, false, false, false, None);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);

        let _ = d
            .ensure_screencast_session(CaptureTarget::Monitor, true, deadline)
            .await
            .expect("first session");
        // A 已离开槽位、正被并发截图使用。
        let a = d.session.lock().await.take().expect("session slot");
        let fresh = d
            .ensure_screencast_session(CaptureTarget::Monitor, true, deadline)
            .await
            .expect("replacement session");
        assert!(!std::sync::Arc::ptr_eq(&a, &fresh));

        // A 的迟到清理。
        d.clear_session_if_current(&a).await;
        let reused = d
            .ensure_screencast_session(CaptureTarget::Monitor, true, deadline)
            .await
            .expect("replacement session must stay in the slot");
        assert!(
            std::sync::Arc::ptr_eq(&fresh, &reused),
            "the late cleanup dropped the newer session"
        );
        assert_eq!(
            mock.create_calls(),
            2,
            "no third CreateSession after a stale cleanup"
        );
    }

    /// 装配探测判定 ScreenCast 不可用时直接跳过，不触碰 portal。
    #[cfg(feature = "portal-screencast")]
    #[tokio::test]
    async fn screencast_unavailable_skips_session_establishment() {
        let bus = PrivateBus::start();
        let d = test_dispatcher(bus.connect().await, false, false, false, false, None);
        let session = d
            .ensure_screencast_session(
                CaptureTarget::Monitor,
                true,
                tokio::time::Instant::now() + std::time::Duration::from_millis(200),
            )
            .await;
        assert!(session.is_none());
    }

    /// GrayscaleAlpha 解码：灰度通道展开到 RGB，alpha 原样保留。
    #[test]
    fn decode_png_frame_maps_grayscale_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let ga = write_png(
            dir.path(),
            "ga.png",
            png::ColorType::GrayscaleAlpha,
            2,
            1,
            &[10, 255, 20, 128],
        );
        let f = decode_png_frame(&ga).unwrap();
        assert_eq!(f.data, vec![10, 10, 10, 255, 20, 20, 20, 128]);
    }

    /// 截断 PNG：逐行解码在缺行/trailer 处报错，绝不返回半帧。
    #[test]
    fn decode_png_frame_rejects_truncated_stream() {
        let dir = tempfile::tempdir().unwrap();
        let src = write_png(
            dir.path(),
            "src.png",
            png::ColorType::Rgb,
            2,
            2,
            &[255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        let bytes = std::fs::read(&src).unwrap();
        let truncated = dir.path().join("truncated.png");
        std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
        assert!(decode_png_frame(&truncated).is_err());
    }
}
