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
pub use uinput::{DesktopGeometrySource, UinputInput};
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
        Self::assemble(InputDispatcher::from_candidates(candidates).await, de_type)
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
        // 首选候选仍待授权确认：能力本身可用（经实际注入后端），但链路是
        // 降级态——不能报成完全就绪，也不能说成不可用。
        match (active, self.dispatcher.recovering_backend_name()) {
            (ComponentHealth::Healthy, Some(recovering)) if recovering != name => {
                ComponentHealth::Degraded(format!("{recovering} 待授权确认，当前经 {name} 注入"))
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

    struct HandleBackend {
        name: &'static str,
        available: bool,
        health: ComponentHealth,
    }

    #[async_trait]
    impl InputService for HandleBackend {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn is_available(&self) -> bool {
            self.available
        }
        async fn health(&self) -> ComponentHealth {
            self.health.clone()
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

    fn backend(
        name: &'static str,
        available: bool,
        health: ComponentHealth,
    ) -> Box<dyn InputService> {
        Box::new(HandleBackend {
            name,
            available,
            health,
        })
    }

    #[tokio::test]
    async fn handle_reports_active_backend_and_component_contract() {
        let handle = InputComponentHandle::from_candidates(
            DesktopEnvironment::GNOME,
            vec![backend("fake", true, ComponentHealth::Healthy)],
        )
        .await
        .expect("candidate chain assembles");
        assert_eq!(handle.backend_name(), Some("fake"));
        assert_eq!(handle.recovering_backend_name(), None);
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::GNOME);
        assert_eq!(handle.dispatcher().active_backend_name(), Some("fake"));
        assert!(handle.is_available());
        assert_eq!(handle.name(), "input-dispatcher");
        assert_eq!(handle.component_type(), ComponentType::Input);
        assert_eq!(handle.health().await, ComponentHealth::Healthy);
        assert_eq!(handle.active_backend().await.expect("active"), "fake");
    }

    #[tokio::test]
    async fn handle_health_prefixes_degraded_and_stale_backends() {
        let degraded = InputComponentHandle::from_candidates(
            DesktopEnvironment::GNOME,
            vec![backend(
                "fake",
                true,
                ComponentHealth::Degraded("warm".into()),
            )],
        )
        .await
        .expect("candidate chain assembles");
        assert_eq!(
            degraded.health().await,
            ComponentHealth::Degraded("fake: warm".into())
        );

        let stale = InputComponentHandle::from_candidates(
            DesktopEnvironment::GNOME,
            vec![backend("fake", true, ComponentHealth::Unavailable)],
        )
        .await
        .expect("candidate chain assembles");
        assert_eq!(
            stale.health().await,
            ComponentHealth::Degraded("fake: selected but unavailable (stale probe?)".into())
        );
    }

    #[tokio::test]
    async fn handle_health_mentions_recovering_preferred_candidate() {
        let dispatcher = InputDispatcher::from_candidates(vec![
            backend("libei", true, ComponentHealth::Healthy),
            backend("uinput", true, ComponentHealth::Healthy),
        ])
        .await;
        dispatcher.test_mark_recovering(1);
        let handle = InputComponentHandle {
            dispatcher,
            de_type: DesktopEnvironment::GNOME,
        };
        assert_eq!(handle.recovering_backend_name(), Some("uinput"));
        assert_eq!(
            handle.health().await,
            ComponentHealth::Degraded("uinput 待授权确认，当前经 libei 注入".into())
        );
    }

    #[tokio::test]
    async fn handle_without_active_backend_reports_unavailable() {
        let dispatcher = InputDispatcher::from_candidates(vec![backend(
            "down",
            false,
            ComponentHealth::Healthy,
        )])
        .await;
        let handle = InputComponentHandle {
            dispatcher,
            de_type: DesktopEnvironment::Tty,
        };
        assert!(!handle.is_available());
        assert_eq!(handle.backend_name(), None);
        assert_eq!(handle.health().await, ComponentHealth::Unavailable);
        let err = handle
            .active_backend()
            .await
            .expect_err("no active backend");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("no active backend")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn from_candidates_empty_chain_fails_assembly() {
        let err = InputComponentHandle::from_candidates(DesktopEnvironment::GNOME, Vec::new())
            .await
            .err()
            .expect("empty chain cannot assemble");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m)
                if m.contains("no usable input backend")),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn detect_with_native_uses_native_candidate() {
        let handle = detect_with_native(
            DesktopEnvironment::Tty,
            Some(backend("native", true, ComponentHealth::Healthy)),
        )
        .await
        .expect("native candidate assembles the handle");
        assert_eq!(handle.backend_name(), Some("native"));
        assert_eq!(handle.desktop_environment(), DesktopEnvironment::Tty);
    }

    #[tokio::test]
    async fn detect_with_native_and_desktop_prefers_native_candidate() {
        let handle = InputComponentHandle::detect_with_native_and_desktop(
            DesktopEnvironment::GNOME,
            Some(backend("native", true, ComponentHealth::Healthy)),
            None,
        )
        .await
        .expect("native candidate keeps the chain usable");
        assert_eq!(handle.backend_name(), Some("native"));
    }

    #[tokio::test]
    async fn detect_with_reason_and_native_keeps_native_chain_without_probe_reason() {
        let (result, reason) = detect_with_reason_and_native(
            DesktopEnvironment::Tty,
            Some(backend("native", true, ComponentHealth::Healthy)),
            None,
        )
        .await;
        let handle = result.expect("native candidate assembles the handle");
        assert_eq!(handle.backend_name(), Some("native"));
        assert_eq!(reason, None, "TTY probe has no diagnosable root cause");
    }
}
