//! Hyprland backend 装配器（§4.2–4.3、§3.3 装配矩阵 Hyprland 行）。
//!
//! 纯 Wayland 合成器（无 X11 变体）。装配清单见 §3.3：合成器 HyprlandCompositor
//! （wlr 基类 + hyprland_* 私有协议 + hyprctl socket），音频/输入/截图/无障碍/剪贴板
//! 走公共探测链，电源 UPower，通知/外观/启动器 portal 三件套，系统服务 Systemd + Logind。

use agent_shell_a11y::AtSpiComponent;
use agent_shell_appearance::PortalAppearance;
use agent_shell_capture::CaptureDispatcher;
use agent_shell_clipboard::{SessionKind, WlClipboard};
use agent_shell_compositor_hyprland::HyprlandCompositor;
use agent_shell_core::component::{
    A11yComponent, AppearanceComponent, AudioServerComponent, CaptureComponent, ClipboardComponent,
    CompositorComponent, InputComponent, LauncherComponent, NetworkComponent,
    NotificationComponent, PowerComponent,
};
use agent_shell_core::error::Result;
use agent_shell_core::registry::{BackendKind, ComponentRegistry};
use agent_shell_core::types::DesktopEnvironment;
use agent_shell_launcher::DesktopFileLauncher;
use agent_shell_notification::PortalNotification;
use agent_shell_power::UPowerComponent;

/// Hyprland backend 装配器（§4.3 `HyprlandBackend`）。
pub struct HyprlandBackend;

impl Default for HyprlandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HyprlandBackend {
    pub fn new() -> Self {
        Self
    }

    pub async fn assemble(&self) -> Result<ComponentRegistry> {
        // 1. 合成器：HyprlandCompositor（wlr 基类 + hyprland_* + hyprctl）
        let compositor: Option<Box<dyn CompositorComponent>> = match HyprlandCompositor::connect() {
            Ok(c) => Some(Box::new(c)),
            Err(e) => {
                tracing::warn!(error = %e, "HyprlandCompositor assembly failed; compositor slot None");
                None
            }
        };

        // 2. 电源：UPower（Hyprland 无 DE 层电源封装）
        let power: Option<Box<dyn PowerComponent>> = match UPowerComponent::new().await {
            Ok(u) => Some(Box::new(u)),
            Err(e) => {
                tracing::warn!(error = %e, "UPower failed; power slot None");
                None
            }
        };

        // 3. portal 三件套（通知 / 外观 / 启动器）
        let notification: Option<Box<dyn NotificationComponent>> =
            match PortalNotification::new().await {
                Ok(n) => Some(Box::new(n)),
                Err(e) => {
                    tracing::warn!(error = %e, "portal notification failed; slot None");
                    None
                }
            };
        let appearance: Option<Box<dyn AppearanceComponent>> = match PortalAppearance::new().await {
            Ok(a) => Some(Box::new(a)),
            Err(e) => {
                tracing::warn!(error = %e, "portal appearance failed; slot None");
                None
            }
        };
        let launcher: Option<Box<dyn LauncherComponent>> =
            Some(Box::new(DesktopFileLauncher::new()));

        // 4. 公共组件探测
        let audio = assemble_audio().await?;
        let network = assemble_network().await;
        let input = assemble_input(DesktopEnvironment::Hyprland).await;
        let capture = CaptureDispatcher::assemble().await;
        let a11y = AtSpiComponent::probe().await;
        // Hyprland 纯 Wayland → 剪贴板走 wl-clipboard
        let clipboard: Option<Box<dyn ClipboardComponent>> =
            Some(Box::new(WlClipboard::with_session(SessionKind::Wayland)));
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
    let router = agent_shell_audio::router::assemble_audio_router(BackendKind::Hyprland).await?;
    Ok(router.map(|r| Box::new(r) as Box<dyn AudioServerComponent>))
}

async fn assemble_network() -> Option<Box<dyn NetworkComponent>> {
    match agent_shell_network::detect(BackendKind::Hyprland).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::component::ComponentType;
    use std::ffi::OsString;
    use std::io::Read as _;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const ENV_KEYS: &[&str] = &[
        "DBUS_SESSION_BUS_ADDRESS",
        "DBUS_SYSTEM_BUS_ADDRESS",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "SWAYSOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "AT_SPI_BUS_ADDRESS",
    ];

    const DEAD_BUS: &str = "unix:path=/nonexistent/agent-shell-hyprland-test-bus";

    struct EnvSandbox {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvSandbox {
        fn clean() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let saved: Vec<(&'static str, Option<OsString>)> = ENV_KEYS
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            for key in ENV_KEYS {
                std::env::remove_var(key);
            }
            Self { _lock: lock, saved }
        }

        fn point_at(&mut self, bus_addr: &str) {
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus_addr);
            std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", bus_addr);
        }
    }

    impl Drop for EnvSandbox {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    struct TestBus {
        addr: String,
        child: std::process::Child,
        socket: Option<PathBuf>,
    }

    impl TestBus {
        fn start() -> Option<Self> {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let mut stdout = child.stdout.take()?;
            let mut bytes = Vec::new();
            let mut byte = [0u8; 1];
            while let Ok(1) = stdout.read(&mut byte) {
                if byte[0] == b'\n' {
                    break;
                }
                bytes.push(byte[0]);
            }
            let addr = String::from_utf8(bytes).ok()?.trim().to_string();
            if !addr.starts_with("unix:") {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            let socket = addr
                .strip_prefix("unix:path=")
                .map(|rest| PathBuf::from(rest.split(',').next().unwrap_or(rest)));
            Some(Self {
                addr,
                child,
                socket,
            })
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(socket) = &self.socket {
                let _ = std::fs::remove_file(socket);
            }
        }
    }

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

    #[tokio::test]
    async fn assembly_without_wayland_or_bus_leaves_compositor_and_services_empty() {
        let mut env = EnvSandbox::clean();
        env.point_at(DEAD_BUS);

        let registry = HyprlandBackend::new()
            .assemble()
            .await
            .expect("Hyprland assembler must not fail without a compositor");

        assert!(
            registry.compositor.is_none(),
            "no WAYLAND_DISPLAY → no compositor"
        );
        assert!(registry.power.is_none(), "no system bus → power slot empty");
        assert!(
            registry.notification.is_none(),
            "portal notification needs a session bus"
        );
        assert!(
            registry.appearance.is_none(),
            "portal appearance needs a session bus"
        );
        assert!(
            registry.capture.is_none(),
            "no portal and no display → capture empty"
        );
        assert!(registry.a11y.is_none());
        assert!(registry.display_layout.is_none());
        assert!(registry.init_system.is_none());
        assert!(registry.session_manager.is_none());

        let launcher = registry
            .component(ComponentType::Launcher)
            .expect("desktop-file launcher needs no bus");
        assert_eq!(launcher.name(), "desktop-file-launcher");
        assert_eq!(launcher.component_type(), ComponentType::Launcher);

        let clipboard = registry
            .component(ComponentType::Clipboard)
            .expect("Wayland clipboard is unconditional");
        assert_eq!(clipboard.name(), "wl-x-clipboard");
        assert!(clipboard.is_available());
    }

    #[tokio::test]
    async fn assembly_with_session_bus_wires_portal_services_and_system_slots() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let registry = HyprlandBackend::new()
            .assemble()
            .await
            .expect("Hyprland assembler works against a reachable bus");

        assert!(
            registry.compositor.is_none(),
            "bus presence does not fake a display"
        );

        let notification = registry
            .component(ComponentType::Notification)
            .expect("portal notification needs only a session bus");
        assert_eq!(notification.name(), "portal-notification");
        assert_eq!(notification.component_type(), ComponentType::Notification);

        let appearance = registry
            .component(ComponentType::Appearance)
            .expect("portal appearance needs only a session bus");
        assert_eq!(appearance.name(), "portal-appearance");
        assert_eq!(appearance.component_type(), ComponentType::Appearance);

        assert_eq!(
            registry
                .component(ComponentType::Launcher)
                .map(|c| c.name()),
            Some("desktop-file-launcher")
        );
        assert_eq!(
            registry
                .component(ComponentType::Clipboard)
                .map(|c| c.name()),
            Some("wl-x-clipboard")
        );
        assert_eq!(
            registry
                .component(ComponentType::Power)
                .map(|c| (c.name(), c.component_type())),
            Some(("upower-power", ComponentType::Power))
        );
        assert_eq!(
            registry
                .component(ComponentType::InitSystem)
                .map(|c| (c.name(), c.component_type())),
            Some(("systemd", ComponentType::InitSystem))
        );
        assert_eq!(
            registry
                .component(ComponentType::SessionManager)
                .map(|c| (c.name(), c.component_type())),
            Some(("logind", ComponentType::SessionManager))
        );
    }
}
