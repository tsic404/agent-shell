//! GNOME backend 装配实现（§4.3、§3.3 装配矩阵 GNOME 行）。

use agent_shell_a11y::AtSpiComponent;
use agent_shell_audio::{self};
use agent_shell_capture::CaptureDispatcher;
use agent_shell_clipboard::{SessionKind, WlClipboard};
use agent_shell_compositor_mutter::MutterCompositor;
use agent_shell_core::component::{
    A11yComponent, AppearanceComponent, AudioServerComponent, CaptureComponent, ClipboardComponent,
    CompositorComponent, InputComponent, LauncherComponent, NetworkComponent,
    NotificationComponent, PowerComponent,
};
use agent_shell_core::error::Result;
use agent_shell_core::registry::{BackendKind, ComponentRegistry};
use agent_shell_core::types::DesktopEnvironment;
use agent_shell_notification::FreedesktopNotification;

use crate::services::{GnomeAppearance, GnomeLauncher, GnomePower};

/// 会话类型（§4.2：GNOME 两会话均 MutterCompositor，但输入/剪贴板会话相关）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    Wayland,
    X11,
}

impl SessionType {
    /// 从环境变量探测会话类型。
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

/// GNOME backend 装配器（§4.3 `GnomeBackend`）。
pub struct GnomeBackend {
    session: SessionType,
}

impl GnomeBackend {
    pub fn new(session: SessionType) -> Self {
        Self { session }
    }

    /// 装配清单见 §3.3 GNOME 行：合成器 MutterCompositor（Eval/Extension 双路径，
    /// Wayland 额外组合 WaylandDisplayServer）；音频/输入/截图/无障碍/剪贴板走
    /// 公共探测链（GNOME 无 DE 层音量 D-Bus，§3.5）；网络 NetworkManager；
    /// 电源 GnomePower（gsd.Power）回退 UPower；通知 freedesktop；外观 gsettings；
    /// 启动器 .desktop + gio；系统服务 Systemd + Logind。
    pub async fn assemble(&self) -> Result<ComponentRegistry> {
        // 1. 合成器：MutterCompositor（Eval/Extension 双路径；Wayland 会话
        //    额外组合 WaylandDisplayServer 基类通道，落地 WaylandCompositor
        //    继承层次）。
        let compositor: Option<Box<dyn CompositorComponent>> = match self.session {
            SessionType::Wayland => match MutterCompositor::new_wayland().await {
                Ok(c) => Some(Box::new(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "Mutter Wayland assembly failed; compositor slot None");
                    None
                }
            },
            SessionType::X11 => match MutterCompositor::new_x11().await {
                Ok(c) => Some(Box::new(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "Mutter X11 assembly failed; compositor slot None");
                    None
                }
            },
        };

        // 2. DE 专有组件优先，失败回退公共组件
        let power = match GnomePower::try_new().await {
            Ok(Some(p)) => Some(Box::new(p) as Box<dyn PowerComponent>),
            Ok(None) => match agent_shell_power::UPowerComponent::new().await {
                Ok(u) => Some(Box::new(u) as Box<dyn PowerComponent>),
                Err(e) => {
                    tracing::warn!(error = %e, "UPower fallback failed; power slot None");
                    None
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "GnomePower probe error; trying UPower fallback");
                match agent_shell_power::UPowerComponent::new().await {
                    Ok(u) => Some(Box::new(u) as Box<dyn PowerComponent>),
                    Err(e2) => {
                        tracing::warn!(error = %e2, "UPower fallback failed; power slot None");
                        None
                    }
                }
            }
        };

        let notification: Option<Box<dyn NotificationComponent>> =
            match FreedesktopNotification::new().await {
                Ok(n) => Some(Box::new(n)),
                Err(e) => {
                    tracing::warn!(error = %e, "freedesktop notification failed; slot None");
                    None
                }
            };

        let appearance: Option<Box<dyn AppearanceComponent>> = Some(Box::new(GnomeAppearance));
        let launcher: Option<Box<dyn LauncherComponent>> = Some(Box::new(GnomeLauncher::default()));

        // 3. 公共组件探测
        let audio = assemble_audio().await?;
        let network = assemble_network().await;
        let input = assemble_input(DesktopEnvironment::GNOME).await;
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
    let router = agent_shell_audio::router::assemble_audio_router(BackendKind::Gnome).await?;
    Ok(router.map(|r| Box::new(r) as Box<dyn AudioServerComponent>))
}

async fn assemble_network() -> Option<Box<dyn NetworkComponent>> {
    match agent_shell_network::detect(BackendKind::Gnome).await {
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
    use crate::services::GNOME_POWER_SERVICE;
    use crate::test_support::{claim_name, EnvSandbox, TestBus};
    use agent_shell_core::component::ComponentType;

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
        let env = EnvSandbox::clean();
        assert_eq!(
            SessionType::from_env(),
            SessionType::X11,
            "no display variables → X11 fallback"
        );
        drop(env);

        let mut env = EnvSandbox::clean();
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
    async fn assembly_without_session_bus_keeps_unconditional_gnome_wrappers() {
        let mut env = EnvSandbox::clean();
        env.point_at_dead_bus();

        let registry = GnomeBackend::new(SessionType::X11)
            .assemble()
            .await
            .expect("GNOME assembler must not fail without a bus");

        assert!(
            registry.compositor.is_none(),
            "no DISPLAY → Mutter slot empty"
        );
        assert!(registry.power.is_none(), "gsd probe and UPower both fail");
        assert!(registry.notification.is_none());
        assert!(registry.capture.is_none());
        assert!(registry.a11y.is_none());
        assert!(registry.display_layout.is_none());
        assert!(registry.init_system.is_none());
        assert!(registry.session_manager.is_none());

        let appearance = registry
            .component(ComponentType::Appearance)
            .expect("gnome appearance wrapper is unconditional");
        assert_eq!(appearance.name(), "gnome-appearance");
        assert_eq!(appearance.component_type(), ComponentType::Appearance);
        let launcher = registry
            .component(ComponentType::Launcher)
            .expect("gnome launcher wrapper is unconditional");
        assert_eq!(launcher.name(), "gnome-launcher");
        assert_eq!(launcher.component_type(), ComponentType::Launcher);
        assert_eq!(
            registry
                .component(ComponentType::Clipboard)
                .map(|c| c.name()),
            Some("wl-x-clipboard")
        );
    }

    #[tokio::test]
    async fn x11_assembly_with_session_bus_falls_back_to_upower() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let registry = GnomeBackend::new(SessionType::X11)
            .assemble()
            .await
            .expect("GNOME backend assembles against an empty bus");

        assert!(
            registry.compositor.is_none(),
            "no DISPLAY → Mutter X11 slot empty"
        );
        assert_eq!(
            registry
                .component(ComponentType::Power)
                .map(|c| (c.name(), c.component_type())),
            Some(("upower-power", ComponentType::Power)),
            "gsd.Power absent → UPower fallback"
        );
        assert_eq!(
            registry
                .component(ComponentType::Notification)
                .map(|c| c.name()),
            Some("freedesktop-notification")
        );
        assert_eq!(
            registry
                .component(ComponentType::Appearance)
                .map(|c| c.name()),
            Some("gnome-appearance")
        );
        assert_eq!(
            registry
                .component(ComponentType::Launcher)
                .map(|c| c.name()),
            Some("gnome-launcher")
        );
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
    async fn wayland_assembly_prefers_gsd_power_when_service_is_registered() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);
        let owner = bus.connect().await;
        claim_name(&owner, GNOME_POWER_SERVICE).await;

        let registry = GnomeBackend::new(SessionType::Wayland)
            .assemble()
            .await
            .expect("GNOME backend assembles with gsd.Power present");

        assert!(
            registry.compositor.is_none(),
            "no WAYLAND_DISPLAY → Mutter Wayland slot empty"
        );
        let power = registry
            .component(ComponentType::Power)
            .expect("gsd.Power wins over UPower");
        assert_eq!(power.name(), "gnome-gsd-power");
        assert_eq!(power.component_type(), ComponentType::Power);
        assert!(power.is_available());
        assert_eq!(
            registry
                .component(ComponentType::Appearance)
                .map(|c| c.name()),
            Some("gnome-appearance")
        );
        assert_eq!(
            registry
                .component(ComponentType::Clipboard)
                .map(|c| c.name()),
            Some("wl-x-clipboard")
        );
    }
}
