//! 输入组件（设计文档 §12 输入子系统、§3.1 输入服务行）。
//!
//! [`InputDispatcher`] 按降级链探测并选择注入后端：首选 libei（EIS）→ ydotool
//! （/dev/uinput）→ uinput 直写（无 ydotool 时替代）→ XTest（仅原生 X11）→
//! xdotool（保底），降级链见 §12.1。装配（§4.2）结果放入 `ComponentRegistry.input`；
//! TTY 环境探测不到任何后端时 `active = None`，对外方法返回 BackendUnavailable
//! 而非 panic。
mod dispatcher;
pub mod keymap;
mod libei;
mod uinput;
mod xdotool;
mod xtest;
mod ydotool;

pub use dispatcher::{InputDispatcher, InputService, Op, SetupFailure};
pub use libei::LibeiInput;
pub use uinput::{BoundsSource, DesktopGeometrySource, DesktopLayoutSource, UinputInput};
pub use xdotool::XdotoolInput;
pub use xtest::XTestInput;
pub use ydotool::YdotoolInput;

use agent_shell_core::component::{
    ComponentHealth, ComponentType, DesktopComponent, InputComponent,
};
use agent_shell_core::error::Result;
use agent_shell_core::types::DesktopEnvironment;
use async_trait::async_trait;

/// `ComponentRegistry.input` 的具体实现：dispatcher + `DesktopComponent` 契约。
///
/// backend 装配时调用 [`InputComponentHandle::detect`]；`active == None`
/// （如 TTY）时 `is_available() == false`，registry 存 `None` 即可，
/// 因此本类型只在探测出至少一个候选后端时才构造成功。
pub struct InputComponentHandle {
    dispatcher: InputDispatcher,
    de_type: DesktopEnvironment,
}

impl InputComponentHandle {
    /// 按 DE 探测降级链并选出 active 后端。
    ///
    /// 全部后端不可用（如 TTY 或 portal 缺 ConnectToEIS）返回
    /// `Err(BackendUnavailable)`——与设计一致：registry 对 TTY 会话存 `None`，
    /// 不构造本类型。空链错误携带首选后端（libei）探测失败原因，供 daemon
    /// 保存并在 `input_send` 透出可诊断错误。
    pub async fn detect(de_type: DesktopEnvironment) -> Result<Self> {
        Self::detect_with_native(de_type, None).await
    }

    /// 按 DE 探测降级链（含 DE 原生注入候选），选出 active 后端。
    pub async fn detect_with_native(
        de_type: DesktopEnvironment,
        native: Option<Box<dyn InputService>>,
    ) -> Result<Self> {
        Self::detect_with_native_and_desktop(de_type, native, None).await
    }

    /// 同 [`Self::detect_with_native`]，额外接受桌面几何来源（合成器给出）。
    ///
    /// `desktop` 供 uinput 直写把 `--at` 像素坐标换算成设备绝对轴：原生通道
    /// 未绑定且 portal 未授权时，这是 Wayland 会话里仍可用的绝对坐标通路；
    /// 显示布局在 daemon 生命周期内可能变化，故每次移动注入前重取该来源。
    pub async fn detect_with_native_and_desktop(
        de_type: DesktopEnvironment,
        native: Option<Box<dyn InputService>>,
        desktop: Option<DesktopGeometrySource>,
    ) -> Result<Self> {
        let dispatcher = InputDispatcher::new_with_native(de_type, native, desktop).await?;
        Self::assemble(dispatcher, de_type)
    }

    /// 装配夹具入口（`tests/acceptance/<TC-id>` 用）：由给定候选链构造。
    ///
    /// 生产装配走 [`Self::detect_with_native`]（环境探测是 I/O，结果随主机
    /// 变化）；验收用例要复现「某会话已装配好一条链」的确定性输入面，故这里
    /// 直接接收候选链：active 仍按「链上首个可用候选」判定（与生产同规则）。
    pub async fn from_candidates(
        de_type: DesktopEnvironment,
        candidates: Vec<Box<dyn InputService>>,
    ) -> Result<Self> {
        Self::assemble(
            InputDispatcher::from_candidates(de_type, candidates).await,
            de_type,
        )
    }

    /// 由已构造 dispatcher 组装 handle（detect 的空链判定与错误构造）。
    ///
    /// 拆为同步纯函数便于端到端测试：`InputDispatcher::new` 的探测是环境
    /// 绑定的 I/O，无法离线确定性复现；空链错误携带探测原因是纯逻辑。
    fn assemble(dispatcher: InputDispatcher, de_type: DesktopEnvironment) -> Result<Self> {
        if dispatcher.active_backend_name().is_none() {
            return Err(dispatcher.empty_chain_error(de_type));
        }
        Ok(Self {
            dispatcher,
            de_type,
        })
    }

    /// 当前激活的注入后端名（doctor / 日志用）。
    pub fn backend_name(&self) -> Option<&'static str> {
        self.dispatcher.active_backend_name()
    }

    /// 授权待确认、仍可恢复的首选候选名（doctor 行补充说明用）。
    pub fn recovering_backend_name(&self) -> Option<&'static str> {
        self.dispatcher.recovering_backend_name()
    }

    /// 当前仍在等待用户确认的候选名（健康/doctor 用；不沿用已撤回请求）。
    pub async fn pending_authorization_name(&self) -> Option<&'static str> {
        self.dispatcher.pending_authorization_name().await
    }

    /// 统一注入入口。
    pub fn dispatcher(&self) -> &InputDispatcher {
        &self.dispatcher
    }

    /// 装配时传入的桌面环境（诊断用）。
    pub fn desktop_environment(&self) -> DesktopEnvironment {
        self.de_type
    }
}

#[async_trait]
impl DesktopComponent for InputComponentHandle {
    fn name(&self) -> &'static str {
        "input-dispatcher"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Input
    }

    fn is_available(&self) -> bool {
        self.dispatcher.active_backend_name().is_some()
    }

    async fn health(&self) -> ComponentHealth {
        let Some(name) = self.dispatcher.active_backend_name() else {
            return ComponentHealth::Unavailable;
        };
        let active = match self.dispatcher.active_health().await {
            ComponentHealth::Healthy => ComponentHealth::Healthy,
            ComponentHealth::Degraded(reason) => {
                ComponentHealth::Degraded(format!("{name}: {reason}"))
            }
            ComponentHealth::Unavailable => ComponentHealth::Degraded(format!(
                "{name}: selected but unavailable (stale probe?)"
            )),
        };
        // 首选候选仍待授权确认（后端当前确有等待确认的请求）：实际由降级
        // 候选注入时是降级态（不能报成就绪，也不是不可用）；若当前选中的
        // 就是待确认候选且没有别的后端注入过，则没有可用的活动后端——
        // 按 C-024 报不可用。已撤回的请求不算待确认。
        let pending = self.dispatcher.pending_authorization_name().await;
        match (active, pending) {
            (ComponentHealth::Degraded(_), Some(pending)) if pending == name => {
                ComponentHealth::Unavailable
            }
            (ComponentHealth::Healthy, Some(pending)) if pending != name => {
                ComponentHealth::Degraded(format!("{pending} 待授权确认，当前经 {name} 注入"))
            }
            (active, _) => active,
        }
    }
}

#[async_trait]
impl InputComponent for InputComponentHandle {
    async fn active_backend(&self) -> Result<&'static str> {
        self.dispatcher.active_backend_name().ok_or_else(|| {
            agent_shell_core::error::AgentShellError::BackendUnavailable(
                "input: no active backend".into(),
            )
        })
    }
}

/// 装配入口别名（§4.2 `InputComponent::detect(self.session_type)` 语义）。
///
/// 命名对齐 core 契约注释中的调用形态，避免与 trait `InputComponent` 混淆。
pub async fn detect(de_type: DesktopEnvironment) -> Result<InputComponentHandle> {
    InputComponentHandle::detect(de_type).await
}

/// 带 DE 原生注入通道的装配入口（daemon 用）。
///
/// `native`：DE 原生协议候选（KDE Wayland → `org_kde_kwin_fake_input`），可用时
/// 作为链首；`None` 时链从 libei 开始。原生协议无 portal 弹窗、无 /dev/uinput
/// 权限要求，是 Wayland 会话唯一能保证注入生效的通道（KDE 忽略 XWayland XTEST）。
pub async fn detect_with_native(
    de_type: DesktopEnvironment,
    native: Option<Box<dyn InputService>>,
) -> Result<InputComponentHandle> {
    InputComponentHandle::detect_with_native(de_type, native).await
}

/// 探测输入后端并返回可选的首选后端（libei）探测根因。
///
/// daemon 装配用：`detect` 空链失败时无法区分「有具体根因」（如 portal 缺
/// ConnectToEIS）与「纯 TTY/空链」（无根因）。前者保存到 `state.input_error`
/// 供 doctor/input_send 透出；后者存 `None`，doctor 回退友好文案而非裸英文
/// 内部消息。
pub async fn detect_with_reason(
    de_type: DesktopEnvironment,
) -> (Result<InputComponentHandle>, Option<String>) {
    detect_with_reason_and_native(de_type, None, None).await
}

/// 同 [`detect_with_reason`]，额外接受 DE 原生注入候选（链首）与桌面几何来源。
///
/// `desktop` 供 uinput 直写换算绝对坐标（见
/// [`InputComponentHandle::detect_with_native_and_desktop`]），移动注入前重取。
pub async fn detect_with_reason_and_native(
    de_type: DesktopEnvironment,
    native: Option<Box<dyn InputService>>,
    desktop: Option<DesktopGeometrySource>,
) -> (Result<InputComponentHandle>, Option<String>) {
    let dispatcher = match InputDispatcher::new_with_native(de_type, native, desktop).await {
        Ok(d) => d,
        Err(e) => return (Err(e), None),
    };
    assemble_with_reason(dispatcher, de_type)
}

/// 空链判定 + 根因分类的纯逻辑（脱离环境探测，供测试覆盖真实装配分类）。
///
/// 根因 = 首选后端（libei）探测失败原因；纯 TTY（无 libei 前置探测）时 None。
fn assemble_with_reason(
    dispatcher: InputDispatcher,
    de_type: DesktopEnvironment,
) -> (Result<InputComponentHandle>, Option<String>) {
    let reason = dispatcher.probe_failure().map(str::to_string);
    (InputComponentHandle::assemble(dispatcher, de_type), reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::error::AgentShellError;

    #[test]
    fn assemble_empty_chain_error_carries_probe_reason() {
        // detect 空链错误必须携带 libei 探测失败原因（如 portal 缺 ConnectToEIS），
        // 供 daemon input_send 透出可诊断错误——而非笼统 "no usable input backend"。
        let dispatcher = InputDispatcher::test_empty(Some(
            "portal backend does not support EIS: RemoteDesktop.ConnectToEIS missing".into(),
        ));
        let err = match InputComponentHandle::assemble(dispatcher, DesktopEnvironment::DDE) {
            Err(e) => e,
            Ok(_) => panic!("empty chain must fail assembly"),
        };
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(msg) if msg.contains("ConnectToEIS missing")),
            "diagnosable probe reason expected, got: {err:?}"
        );
    }

    #[test]
    fn assemble_empty_chain_without_reason_is_generic() {
        // 无 probe_failure（TTY / libei 未尝试）回退通用消息，不带空括号。
        let dispatcher = InputDispatcher::test_empty(None);
        let err = match InputComponentHandle::assemble(dispatcher, DesktopEnvironment::Tty) {
            Err(e) => e,
            Ok(_) => panic!("empty chain must fail assembly"),
        };
        assert_eq!(
            err.to_string(),
            "Backend not available: input: no usable input backend in Tty session"
        );
    }

    #[test]
    fn assemble_with_reason_returns_none_for_generic_tty() {
        // 纯 TTY：无 libei 前置探测 → 根因 None（daemon 存 None，doctor 回退
        // 友好文案，而非透出裸英文内部消息）。
        let (result, reason) =
            assemble_with_reason(InputDispatcher::test_empty(None), DesktopEnvironment::Tty);
        assert!(result.is_err(), "empty TTY chain must fail assembly");
        assert_eq!(reason, None);
    }

    #[test]
    fn assemble_with_reason_returns_probe_failure_for_missing_connect_to_eis() {
        // 缺 ConnectToEIS：libei 探测失败 → 根因 Some，daemon 保存并透出。
        let (result, reason) = assemble_with_reason(
            InputDispatcher::test_empty(Some(
                "portal backend does not support EIS: RemoteDesktop.ConnectToEIS missing".into(),
            )),
            DesktopEnvironment::DDE,
        );
        assert!(result.is_err(), "empty DDE chain must fail assembly");
        assert_eq!(
            reason.as_deref(),
            Some("portal backend does not support EIS: RemoteDesktop.ConnectToEIS missing")
        );
    }

    /// 可切换可用性的假后端：装配期可用，之后可模拟探测失效。
    struct ToggleInput {
        alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl InputService for ToggleInput {
        fn name(&self) -> &'static str {
            "fake"
        }
        async fn is_available(&self) -> bool {
            self.alive.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn send_key(&self, _combo: &agent_shell_core::types::KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: agent_shell_core::types::MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    fn toggle_input(alive: bool) -> (ToggleInput, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(alive));
        (
            ToggleInput {
                alive: std::sync::Arc::clone(&flag),
            },
            flag,
        )
    }

    #[tokio::test]
    async fn empty_handle_reports_unavailable_without_active_backend() {
        use agent_shell_core::component::{ComponentHealth, ComponentType};

        let handle = InputComponentHandle {
            dispatcher: InputDispatcher::test_empty(None),
            de_type: DesktopEnvironment::Tty,
        };
        assert_eq!(handle.name(), "input-dispatcher");
        assert_eq!(handle.component_type(), ComponentType::Input);
        assert!(!handle.is_available());
        assert!(matches!(
            handle.health().await,
            ComponentHealth::Unavailable
        ));
        assert_eq!(handle.backend_name(), None);
        assert_eq!(handle.recovering_backend_name(), None);
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::Tty);
        assert!(handle.dispatcher().backend_names().is_empty());
        let err = handle.active_backend().await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("no active backend")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn populated_handle_delegates_selection_and_health() {
        use agent_shell_core::component::ComponentHealth;

        let (fake, alive) = toggle_input(true);
        let dispatcher =
            InputDispatcher::from_candidates(DesktopEnvironment::DDE, vec![Box::new(fake)]).await;
        let handle = InputComponentHandle {
            dispatcher,
            de_type: DesktopEnvironment::DDE,
        };
        assert_eq!(handle.backend_name(), Some("fake"));
        assert_eq!(handle.recovering_backend_name(), None);
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::DDE);
        assert_eq!(handle.dispatcher().backend_names(), vec!["fake"]);
        assert!(handle.is_available());
        assert_eq!(
            handle.active_backend().await.expect("active backend"),
            "fake"
        );
        assert!(matches!(handle.health().await, ComponentHealth::Healthy));

        // 探测失效后，handle 必须把后端名并入降级原因（doctor 需要可归因）。
        alive.store(false, std::sync::atomic::Ordering::SeqCst);
        let health = handle.health().await;
        assert!(
            matches!(&health, ComponentHealth::Degraded(m)
                if m.starts_with("fake: ") && m.contains("probe failed at health check")),
            "got: {health:?}"
        );
        assert_eq!(
            handle.backend_name(),
            Some("fake"),
            "selected backend remains reported while degraded"
        );
    }

    /// 仅返回 Pending 的候选（授权尚未确认，没有任何后端完成注入）。
    struct PendingOnlyInput;

    #[async_trait]
    impl InputService for PendingOnlyInput {
        fn name(&self) -> &'static str {
            "libei"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn health(&self) -> agent_shell_core::component::ComponentHealth {
            agent_shell_core::component::ComponentHealth::Degraded(
                "portal RemoteDesktop 授权待确认（会话已保留）".into(),
            )
        }
        async fn pending_authorization(&self) -> bool {
            true
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> std::result::Result<(), SetupFailure> {
            Err(SetupFailure::Pending(AgentShellError::Permission(
                "portal RemoteDesktop 授权待确认".into(),
            )))
        }
        async fn send_key(&self, _combo: &agent_shell_core::types::KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: agent_shell_core::types::MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn pending_only_chain_reports_unavailable_health() {
        use agent_shell_core::component::ComponentHealth;

        let handle = InputComponentHandle::from_candidates(
            DesktopEnvironment::KDE,
            vec![Box::new(PendingOnlyInput)],
        )
        .await
        .expect("chain with pending candidate");
        let err = handle
            .dispatcher()
            .type_text("a", 0)
            .await
            .expect_err("only candidate awaits authorization");
        assert!(
            matches!(err, AgentShellError::Permission(_)),
            "got: {err:?}"
        );
        assert_eq!(handle.recovering_backend_name(), Some("libei"));
        assert!(
            matches!(handle.health().await, ComponentHealth::Unavailable),
            "no usable active backend while the selected candidate is pending"
        );
    }

    /// 待确认态可随请求撤回消失的候选（授权预算耗尽）。
    struct TogglePendingInput {
        pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl InputService for TogglePendingInput {
        fn name(&self) -> &'static str {
            "libei"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn health(&self) -> agent_shell_core::component::ComponentHealth {
            if self.pending.load(std::sync::atomic::Ordering::SeqCst) {
                agent_shell_core::component::ComponentHealth::Degraded(
                    "portal RemoteDesktop 授权待确认（会话已保留）".into(),
                )
            } else {
                agent_shell_core::component::ComponentHealth::Degraded(
                    "portal present but EIS session not yet established (lazy)".into(),
                )
            }
        }
        async fn pending_authorization(&self) -> bool {
            self.pending.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn ensure_ready(&self, _op: Op<'_>) -> std::result::Result<(), SetupFailure> {
            if self.pending.load(std::sync::atomic::Ordering::SeqCst) {
                Err(SetupFailure::Pending(AgentShellError::Permission(
                    "portal RemoteDesktop 授权待确认".into(),
                )))
            } else {
                Ok(())
            }
        }
        async fn send_key(&self, _combo: &agent_shell_core::types::KeyCombo) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str, _delay_ms: u32) -> Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn mouse_click(&self, _button: agent_shell_core::types::MouseButton) -> Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn withdrawn_authorization_is_not_reported_as_pending() {
        use agent_shell_core::component::ComponentHealth;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let pending = Arc::new(AtomicBool::new(true));
        let handle = InputComponentHandle::from_candidates(
            DesktopEnvironment::KDE,
            vec![Box::new(TogglePendingInput {
                pending: Arc::clone(&pending),
            })],
        )
        .await
        .expect("chain with pending candidate");
        let err = handle
            .dispatcher()
            .type_text("a", 0)
            .await
            .expect_err("authorization is pending");
        assert!(
            matches!(err, AgentShellError::Permission(_)),
            "got: {err:?}"
        );
        assert_eq!(handle.pending_authorization_name().await, Some("libei"));
        assert!(matches!(
            handle.health().await,
            ComponentHealth::Unavailable
        ));

        // 请求到期撤回：保留重试游标，但不再报待授权确认。
        pending.store(false, Ordering::SeqCst);
        assert_eq!(
            handle.recovering_backend_name(),
            Some("libei"),
            "the retry target must stay for the next command"
        );
        assert_eq!(handle.pending_authorization_name().await, None);
        let health = handle.health().await;
        assert!(
            matches!(&health, ComponentHealth::Degraded(m) if !m.contains("待授权确认")),
            "withdrawn request must not stay pending: {health:?}"
        );

        // 重新发起：待确认语义恢复。
        pending.store(true, Ordering::SeqCst);
        assert_eq!(handle.pending_authorization_name().await, Some("libei"));
        assert!(matches!(
            handle.health().await,
            ComponentHealth::Unavailable
        ));
    }

    #[tokio::test]
    async fn assemble_with_reason_success_carries_no_probe_failure() {
        let (fake, _alive) = toggle_input(true);
        let dispatcher =
            InputDispatcher::from_candidates(DesktopEnvironment::DDE, vec![Box::new(fake)]).await;
        let (result, reason) = assemble_with_reason(dispatcher, DesktopEnvironment::DDE);
        assert_eq!(reason, None, "successful assembly has no probe failure");
        let handle = result.expect("non-empty chain assembles");
        assert_eq!(handle.backend_name(), Some("fake"));
    }

    #[tokio::test]
    async fn detect_with_native_uses_the_native_candidate() {
        let (fake, _alive) = toggle_input(true);
        let handle = detect_with_native(DesktopEnvironment::Tty, Some(Box::new(fake)))
            .await
            .expect("native candidate keeps the chain non-empty");
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::Tty);
        assert!(
            handle.active_backend().await.is_ok(),
            "native candidate must be selectable"
        );
    }

    #[tokio::test]
    async fn detect_with_reason_and_native_reports_no_probe_failure_for_tty() {
        let (fake, _alive) = toggle_input(true);
        let (result, reason) =
            detect_with_reason_and_native(DesktopEnvironment::Tty, Some(Box::new(fake)), None)
                .await;
        assert_eq!(
            reason, None,
            "TTY skips libei probing, so there is no probe root cause"
        );
        let handle = result.expect("native candidate keeps the chain non-empty");
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::Tty);
    }
}
