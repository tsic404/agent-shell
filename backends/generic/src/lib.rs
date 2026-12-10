//! 通用兜底 backend 装配器（§4.2–4.3、§3.3 装配矩阵 X11Generic / WLRWayland 行）。
//!
//! 两个兜底后端：
//! - [`X11Backend`]：无法识别 DE 时的 X11 兜底（X11Compositor，EWMH/XTest 原生）
//! - [`WlrWaylandBackend`]：未知 Wayland 合成器兜底（WlrWaylandCompositor，wlr 标准协议）
//!
//! X11Generic 装配矩阵特点：外观/启动器为 None（无 DE 层服务）；
//! 通知走 freedesktop 公共路径（无 DE 专有通知实现）。

use agent_shell_a11y::AtSpiComponent;
use agent_shell_capture::CaptureDispatcher;
use agent_shell_clipboard::{SessionKind, WlClipboard};
use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_compositor_x11::X11Compositor;
use agent_shell_core::component::{
    A11yComponent, AppearanceComponent, AudioServerComponent, CaptureComponent, ClipboardComponent,
    CompositorComponent, InputComponent, LauncherComponent, NetworkComponent,
    NotificationComponent, PowerComponent,
};
use agent_shell_core::error::Result;
use agent_shell_core::registry::{BackendKind, ComponentRegistry};
use agent_shell_core::types::DesktopEnvironment;
use agent_shell_notification::FreedesktopNotification;
use agent_shell_power::UPowerComponent;

/// X11 通用兜底 backend（§3.3 X11Generic 行：无 DE，EWMH/XTest 原生）。
///
/// 本 backend 的 `X11Compositor` 无原生窗口事件流（`window_events = false`）。
/// 若未来接入事件流，须新增独立事件源：`EventSource::X11Generic` 保留给
/// DDE X11 会话（其 `de_type()` 恒为 KDE），复用会误标本兜底会话的窗口 DE。
pub struct X11Backend;

impl Default for X11Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl X11Backend {
    pub fn new() -> Self {
        Self
    }

    pub async fn assemble(&self) -> Result<ComponentRegistry> {
        // 1. 合成器：X11Compositor（EWMH/XTest 原生）
        let compositor: Option<Box<dyn CompositorComponent>> = match X11Compositor::new() {
            Ok(c) => Some(Box::new(c)),
            Err(e) => {
                tracing::warn!(error = %e, "X11Compositor assembly failed; compositor slot None");
                None
            }
        };

        // 2. 电源：UPower（无 DE 层封装）
        let power: Option<Box<dyn PowerComponent>> = match UPowerComponent::new().await {
            Ok(u) => Some(Box::new(u)),
            Err(e) => {
                tracing::warn!(error = %e, "UPower failed; power slot None");
                None
            }
        };

        // 3. 通知：freedesktop 公共路径（无 DE 专有）
        let notification: Option<Box<dyn NotificationComponent>> =
            match FreedesktopNotification::new().await {
                Ok(n) => Some(Box::new(n)),
                Err(e) => {
                    tracing::warn!(error = %e, "freedesktop notification failed; slot None");
                    None
                }
            };

        // 外观 / 启动器：None（§3.3 矩阵：X11Generic 外观/启动器为 None）
        let appearance: Option<Box<dyn AppearanceComponent>> = None;
        let launcher: Option<Box<dyn LauncherComponent>> = None;

        // 4. 公共组件探测
        let audio = assemble_audio(BackendKind::X11Generic).await?;
        let network = assemble_network(BackendKind::X11Generic).await;
        let input = assemble_input(DesktopEnvironment::X11Generic).await;
        let capture = CaptureDispatcher::assemble().await;
        let a11y = AtSpiComponent::probe().await;
        // X11 会话 → xclip
        let clipboard: Option<Box<dyn ClipboardComponent>> =
            Some(Box::new(WlClipboard::with_session(SessionKind::X11)));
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

/// WlrWayland 兜底 backend（§3.3 WLRWayland 行：未知 wlroots 系合成器）。
pub struct WlrWaylandBackend;

impl Default for WlrWaylandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WlrWaylandBackend {
    pub fn new() -> Self {
        Self
    }

    pub async fn assemble(&self) -> Result<ComponentRegistry> {
        // 1. 合成器：WlrWaylandCompositor（wlr 标准协议全实现）
        let compositor: Option<Box<dyn CompositorComponent>> = match WlrWaylandCompositor::connect()
        {
            Ok(c) => Some(Box::new(c)),
            Err(e) => {
                tracing::warn!(error = %e, "WlrWaylandCompositor assembly failed; compositor slot None");
                None
            }
        };

        // 2. 电源：UPower
        let power: Option<Box<dyn PowerComponent>> = match UPowerComponent::new().await {
            Ok(u) => Some(Box::new(u)),
            Err(e) => {
                tracing::warn!(error = %e, "UPower failed; power slot None");
                None
            }
        };

        // 3. portal 三件套（通知 / 外观 / 启动器）
        let notification: Option<Box<dyn NotificationComponent>> =
            match agent_shell_notification::PortalNotification::new().await {
                Ok(n) => Some(Box::new(n)),
                Err(e) => {
                    tracing::warn!(error = %e, "portal notification failed; slot None");
                    None
                }
            };
        let appearance: Option<Box<dyn AppearanceComponent>> =
            match agent_shell_appearance::PortalAppearance::new().await {
                Ok(a) => Some(Box::new(a)),
                Err(e) => {
                    tracing::warn!(error = %e, "portal appearance failed; slot None");
                    None
                }
            };
        let launcher: Option<Box<dyn LauncherComponent>> =
            Some(Box::new(agent_shell_launcher::DesktopFileLauncher::new()));

        // 4. 公共组件探测
        let audio = assemble_audio(BackendKind::WlrWayland).await?;
        let network = assemble_network(BackendKind::WlrWayland).await;
        let input = assemble_input(DesktopEnvironment::WLRWayland).await;
        let capture = CaptureDispatcher::assemble().await;
        let a11y = AtSpiComponent::probe().await;
        // Wayland → wl-clipboard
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

async fn assemble_audio(de: BackendKind) -> Result<Option<Box<dyn AudioServerComponent>>> {
    let router = agent_shell_audio::router::assemble_audio_router(de).await?;
    Ok(router.map(|r| Box::new(r) as Box<dyn AudioServerComponent>))
}

async fn assemble_network(de: BackendKind) -> Option<Box<dyn NetworkComponent>> {
    match agent_shell_network::detect(de).await {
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

    /// `Connection::session()`/`Connection::system()` 读进程环境；本模块用例串行化
    /// 环境切换，避免并行用例互相看到半切换的环境。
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

    /// 不存在的 unix socket：zbus 连接立即失败（无 display / 无服务场景）。
    const DEAD_BUS: &str = "unix:path=/nonexistent/agent-shell-generic-test-bus";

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

    /// 私有 session bus（不依赖测试机的真实总线）。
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

    /// `dbus-daemon` 缺失时跳过的可见记录（CI 容器可能精简掉 dbus 工具）。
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
    async fn x11_backend_without_display_or_session_bus_leaves_de_slots_empty() {
        let mut env = EnvSandbox::clean();
        env.point_at(DEAD_BUS);

        let registry = X11Backend::new()
            .assemble()
            .await
            .expect("X11 fallback assembles without a desktop");

        assert!(registry.compositor.is_none(), "no DISPLAY → no compositor");
        assert!(
            registry.notification.is_none(),
            "no session bus → freedesktop notification slot empty"
        );
        assert!(registry.power.is_none(), "no system bus → power slot empty");
        assert!(
            registry.appearance.is_none(),
            "X11Generic has no DE appearance"
        );
        assert!(registry.launcher.is_none(), "X11Generic has no DE launcher");
        assert!(
            registry.capture.is_none(),
            "no portal and no X11 → capture empty"
        );
        assert!(registry.a11y.is_none(), "no AT-SPI service → a11y empty");
        assert!(registry.display_layout.is_none());
        assert!(
            registry.init_system.is_none(),
            "no system bus → systemd empty"
        );
        assert!(
            registry.session_manager.is_none(),
            "no system bus → logind empty"
        );

        let clipboard = registry
            .component(ComponentType::Clipboard)
            .expect("X11 clipboard is always assembled");
        assert_eq!(clipboard.name(), "wl-x-clipboard");
        assert_eq!(clipboard.component_type(), ComponentType::Clipboard);
        assert!(clipboard.is_available());
    }

    #[tokio::test]
    async fn wlr_backend_without_wayland_or_session_bus_keeps_launcher_and_clipboard() {
        let mut env = EnvSandbox::clean();
        env.point_at(DEAD_BUS);

        let registry = WlrWaylandBackend::new()
            .assemble()
            .await
            .expect("wlr fallback assembles without a compositor");

        assert!(
            registry.compositor.is_none(),
            "no WAYLAND_DISPLAY → no compositor"
        );
        assert!(
            registry.notification.is_none(),
            "portal notification needs a session bus"
        );
        assert!(
            registry.appearance.is_none(),
            "portal appearance needs a session bus"
        );
        assert!(registry.power.is_none());
        assert!(registry.capture.is_none());
        assert!(registry.a11y.is_none());
        assert!(registry.display_layout.is_none());
        assert!(registry.init_system.is_none());
        assert!(registry.session_manager.is_none());

        let launcher = registry
            .component(ComponentType::Launcher)
            .expect("desktop-file launcher needs no bus");
        assert_eq!(launcher.name(), "desktop-file-launcher");
        assert_eq!(launcher.component_type(), ComponentType::Launcher);
        assert!(launcher.is_available());

        let clipboard = registry
            .component(ComponentType::Clipboard)
            .expect("Wayland clipboard is always assembled");
        assert_eq!(clipboard.name(), "wl-x-clipboard");
        assert!(clipboard.is_available());
    }

    #[tokio::test]
    async fn x11_backend_with_session_bus_wires_freedesktop_notification_and_system_services() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let registry = X11Backend::new()
            .assemble()
            .await
            .expect("X11 fallback assembles against a reachable bus");

        assert!(
            registry.compositor.is_none(),
            "bus presence does not fake a display"
        );
        assert!(registry.appearance.is_none());
        assert!(registry.launcher.is_none());

        let notification = registry
            .component(ComponentType::Notification)
            .expect("freedesktop notification needs only a session bus");
        assert_eq!(notification.name(), "freedesktop-notification");
        assert_eq!(notification.component_type(), ComponentType::Notification);

        let power = registry
            .component(ComponentType::Power)
            .expect("UPower connects to the (private) system bus");
        assert_eq!(power.name(), "upower-power");
        assert_eq!(power.component_type(), ComponentType::Power);

        let init = registry
            .component(ComponentType::InitSystem)
            .expect("systemd connects to the (private) system bus");
        assert_eq!(init.name(), "systemd");
        assert_eq!(init.component_type(), ComponentType::InitSystem);

        let session = registry
            .component(ComponentType::SessionManager)
            .expect("logind connects to the (private) system bus");
        assert_eq!(session.name(), "logind");
        assert_eq!(session.component_type(), ComponentType::SessionManager);
    }

    #[tokio::test]
    async fn wlr_backend_with_session_bus_wires_portal_notification_and_appearance() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let registry = WlrWaylandBackend::new()
            .assemble()
            .await
            .expect("wlr fallback assembles against a reachable bus");

        assert!(registry.compositor.is_none());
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

        let launcher = registry
            .component(ComponentType::Launcher)
            .expect("desktop-file launcher is unconditional");
        assert_eq!(launcher.name(), "desktop-file-launcher");

        let clipboard = registry
            .component(ComponentType::Clipboard)
            .expect("Wayland clipboard is unconditional");
        assert_eq!(clipboard.name(), "wl-x-clipboard");
        assert!(clipboard.is_available());
    }
}
