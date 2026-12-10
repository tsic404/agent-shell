//! KDE backend 装配实现（§4.3 装配代码、§3.3 装配矩阵 KDE 行）。

use agent_shell_a11y::AtSpiComponent;
use agent_shell_capture::CaptureDispatcher;
use agent_shell_clipboard::{SessionKind, WlClipboard};
use agent_shell_compositor_kwin::KWinCompositor;
use agent_shell_core::component::{
    A11yComponent, AppearanceComponent, AudioServerComponent, CaptureComponent, ClipboardComponent,
    CompositorComponent, InputComponent, LauncherComponent, NetworkComponent,
    NotificationComponent, PowerComponent,
};
use agent_shell_core::error::Result;
use agent_shell_core::registry::{BackendKind, ComponentRegistry};
use agent_shell_core::types::DesktopEnvironment;
use agent_shell_notification::FreedesktopNotification;

use crate::services::{KdeAppearance, KdeLauncher, KdePowerDevil};

/// 会话类型（§4.2：`XDG_SESSION_TYPE` 决定合成器装配形态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    /// Wayland 会话：KWin org_kde_* 私有协议基础通道。
    Wayland,
    /// X11 会话：KWin EWMH + Scripting D-Bus 通道。
    X11,
}

impl SessionType {
    /// 从环境变量探测会话类型（§16.1 判定顺序）。
    ///
    /// `WAYLAND_DISPLAY` 存在 → Wayland；`DISPLAY` 存在 → X11；两者皆无 →
    /// 调用方应已判定为 Tty，不应进入 DE backend。
    pub fn from_env() -> Self {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WAYLAND_SOCKET").is_some()
        {
            SessionType::Wayland
        } else {
            SessionType::X11
        }
    }
}

/// KDE backend 装配器（§4.3 `KdeBackend`）。
pub struct KdeBackend {
    session: SessionType,
}

impl KdeBackend {
    /// 构造（§4.3 `KdeBackend::new(dbus, session_type)`）。
    pub fn new(session: SessionType) -> Self {
        Self { session }
    }

    /// 按装配矩阵初始化公共组件实例并返回 [`ComponentRegistry`]（§4.3）。
    ///
    /// 装配清单见 §3.3 KDE 行：合成器 KWin（Wayland org_kde_* / X11 EWMH+Scripting）；
    /// 音频/输入/截图/无障碍/剪贴板走公共探测链；电源 KdePowerDevil 优先回退 UPower；
    /// 通知 freedesktop、外观 plasma-apply-* CLI、启动器 .desktop + gio；
    /// 系统服务 Systemd + Logind。
    pub async fn assemble(&self) -> Result<ComponentRegistry> {
        // 1. 合成器：KWin（Wayland 优先，回退 X11）
        let compositor: Option<Box<dyn CompositorComponent>> = match self.session {
            SessionType::Wayland => match KWinCompositor::new_wayland().await {
                Ok(c) => Some(Box::new(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "KWin Wayland assembly failed; compositor slot None");
                    None
                }
            },
            SessionType::X11 => match KWinCompositor::new_x11().await {
                Ok(c) => Some(Box::new(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "KWin X11 assembly failed; compositor slot None");
                    None
                }
            },
        };

        // 2. DE 专有组件优先（org.kde.* 接口），失败回退公共组件
        let power: Option<Box<dyn PowerComponent>> = match KdePowerDevil::try_new().await? {
            Some(p) => Some(Box::new(p)),
            None => match agent_shell_power::UPowerComponent::new().await {
                Ok(u) => Some(Box::new(u)),
                Err(e) => {
                    tracing::warn!(error = %e, "UPower fallback failed; power slot None");
                    None
                }
            },
        };

        let notification: Option<Box<dyn NotificationComponent>> =
            match FreedesktopNotification::new().await {
                Ok(n) => Some(Box::new(n)),
                Err(e) => {
                    tracing::warn!(error = %e, "freedesktop notification failed; slot None");
                    None
                }
            };

        let appearance: Option<Box<dyn AppearanceComponent>> = Some(Box::new(KdeAppearance));
        let launcher: Option<Box<dyn LauncherComponent>> = Some(Box::new(KdeLauncher::default()));

        // 3. 公共组件探测（跨 DE 一致）
        let audio = assemble_audio().await?;
        let network = assemble_network().await;
        let input = assemble_input(DesktopEnvironment::KDE).await;
        let capture = CaptureDispatcher::assemble().await;
        let a11y = AtSpiComponent::probe().await;
        let clipboard = assemble_clipboard(self.session);
        let (init_system, session_manager) = agent_shell_systemd::assemble_system_services().await;

        Ok(ComponentRegistry {
            compositor,
            audio,
            network,
            input,
            capture: capture.map(|c| Box::new(c) as Box<dyn CaptureComponent>),
            a11y: a11y.map(|a| Box::new(a) as Box<dyn A11yComponent>),
            clipboard,
            power,
            notification,
            appearance,
            launcher,
            display_layout: None,
            init_system,
            session_manager,
        })
    }
}

async fn assemble_audio() -> Result<Option<Box<dyn AudioServerComponent>>> {
    let router = agent_shell_audio::router::assemble_audio_router(BackendKind::Kde).await?;
    Ok(router.map(|r| Box::new(r) as Box<dyn AudioServerComponent>))
}

async fn assemble_network() -> Option<Box<dyn NetworkComponent>> {
    match agent_shell_network::detect(BackendKind::Kde).await {
        Some((n, _)) => Some(n),
        None => {
            tracing::info!("network component unavailable (no NM / networkd)");
            None
        }
    }
}

async fn assemble_input(de: DesktopEnvironment) -> Option<Box<dyn InputComponent>> {
    match agent_shell_input::detect(de).await {
        Ok(h) => Some(Box::new(h)),
        Err(e) => {
            tracing::info!(error = %e, "input component unavailable");
            None
        }
    }
}

fn assemble_clipboard(session: SessionType) -> Option<Box<dyn ClipboardComponent>> {
    let kind = match session {
        SessionType::Wayland => SessionKind::Wayland,
        SessionType::X11 => SessionKind::X11,
    };
    Some(Box::new(WlClipboard::with_session(kind)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::KDE_POWER_SERVICE;
    use crate::test_support::{claim_name, EnvSandbox, TestBus};
    use agent_shell_core::component::ComponentType;
    use agent_shell_core::error::AgentShellError;

    macro_rules! require_bus {
        () => {
            match TestBus::start() {
                Some(bus) => bus,
                None => {
                    eprintln!("SKIP: dbus-daemon unavailable; private session bus not started");
                    return;
                }
            }
        };
    }

    #[test]
    fn session_type_prefers_wayland_env_and_falls_back_to_x11() {
        let mut env = EnvSandbox::clean();
        assert_eq!(
            SessionType::from_env(),
            SessionType::X11,
            "no display variables → X11 fallback"
        );
        env.set("DISPLAY", ":0");
        assert_eq!(
            SessionType::from_env(),
            SessionType::X11,
            "DISPLAY alone must not select the Wayland channel"
        );
        env.set("WAYLAND_DISPLAY", "wayland-0");
        assert_eq!(SessionType::from_env(), SessionType::Wayland);
        drop(env);
        let mut env = EnvSandbox::clean();
        env.set("WAYLAND_SOCKET", "3");
        assert_eq!(
            SessionType::from_env(),
            SessionType::Wayland,
            "WAYLAND_SOCKET is the fd-passing Wayland indicator"
        );
    }

    #[tokio::test]
    async fn assembly_without_session_bus_propagates_powerdevil_probe_error() {
        let mut env = EnvSandbox::clean();
        env.point_at_dead_bus();

        let err = KdeBackend::new(SessionType::X11)
            .assemble()
            .await
            .expect_err("KDE powerdevil probe cannot run without a session bus");
        assert!(matches!(err, AgentShellError::DBus(_)), "got {err:?}");
        assert!(
            err.to_string().contains("session bus"),
            "error must name the session bus, got: {err}"
        );
    }

    #[tokio::test]
    async fn x11_assembly_without_services_falls_back_to_upower_and_keeps_de_wrappers() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let registry = KdeBackend::new(SessionType::X11)
            .assemble()
            .await
            .expect("KDE backend assembles against an empty bus");

        assert!(
            registry.compositor.is_none(),
            "no DISPLAY → KWin X11 slot empty"
        );
        assert!(registry.capture.is_none());
        assert!(registry.display_layout.is_none());

        assert_eq!(
            registry
                .component(ComponentType::Power)
                .map(|c| (c.name(), c.component_type())),
            Some(("upower-power", ComponentType::Power)),
            "powerdevil absent → UPower fallback"
        );
        assert_eq!(
            registry
                .component(ComponentType::Notification)
                .map(|c| c.name()),
            Some("freedesktop-notification")
        );
        let appearance = registry
            .component(ComponentType::Appearance)
            .expect("KDE appearance wrapper is unconditional");
        assert_eq!(appearance.name(), "kde-appearance");
        assert_eq!(appearance.component_type(), ComponentType::Appearance);
        let launcher = registry
            .component(ComponentType::Launcher)
            .expect("KDE launcher wrapper is unconditional");
        assert_eq!(launcher.name(), "kde-launcher");
        assert_eq!(launcher.component_type(), ComponentType::Launcher);
        assert_eq!(
            registry
                .component(ComponentType::Clipboard)
                .map(|c| c.name()),
            Some("wl-x-clipboard")
        );
        assert_eq!(
            registry
                .component(ComponentType::InitSystem)
                .map(|c| c.name()),
            Some("systemd")
        );
        assert_eq!(
            registry
                .component(ComponentType::SessionManager)
                .map(|c| c.name()),
            Some("logind")
        );
    }

    #[tokio::test]
    async fn wayland_assembly_prefers_powerdevil_when_service_is_registered() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);
        let owner = bus.connect().await;
        claim_name(&owner, KDE_POWER_SERVICE).await;

        let registry = KdeBackend::new(SessionType::Wayland)
            .assemble()
            .await
            .expect("KDE backend assembles with powerdevil present");

        assert!(
            registry.compositor.is_none(),
            "no WAYLAND_DISPLAY → KWin Wayland slot empty"
        );
        let power = registry
            .component(ComponentType::Power)
            .expect("powerdevil wins over UPower");
        assert_eq!(power.name(), "kde-powerdevil");
        assert_eq!(power.component_type(), ComponentType::Power);
        assert!(power.is_available());
        assert_eq!(
            registry
                .component(ComponentType::Clipboard)
                .map(|c| c.name()),
            Some("wl-x-clipboard"),
            "Wayland session → wl-clipboard channel"
        );
        assert_eq!(
            registry
                .component(ComponentType::Launcher)
                .map(|c| c.name()),
            Some("kde-launcher")
        );
    }
}
