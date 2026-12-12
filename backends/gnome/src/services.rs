//! GNOME 服务封装实例与 DePriorityRouter 装配（§21.6 内部路由）。

use agent_shell_core::component::{
    AppearanceComponent, ComponentHealth, ComponentType, DesktopComponent, PowerComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::{AppInfo, AppTarget, BatteryState, ColorScheme};
use agent_shell_power::{service_exists, UPowerComponent};
use async_trait::async_trait;
use zbus::proxy;

pub const GNOME_POWER_SERVICE: &str = "org.gnome.SettingsDaemon.Power";
pub const GNOME_SCREENSAVER: &str = "org.gnome.ScreenSaver";

/// org.gnome.SettingsDaemon.Power（bus name = 接口名，path /org/gnome/SettingsDaemon）。
#[proxy(
    interface = "org.gnome.SettingsDaemon.Power",
    default_service = "org.gnome.SettingsDaemon.Power",
    default_path = "/org/gnome/SettingsDaemon"
)]
trait GsdPower {
    fn set_power_save_mode(&self, enabled: bool) -> zbus::Result<()>;
}

/// org.gnome.ScreenSaver。
#[proxy(
    interface = "org.gnome.ScreenSaver",
    default_service = "org.gnome.ScreenSaver",
    default_path = "/org/gnome/ScreenSaver"
)]
trait ScreenSaver {
    fn lock(&self) -> zbus::Result<()>;
    fn get_active(&self) -> zbus::Result<bool>;
}

/// GNOME 电源封装：gsd.Power 命中标记 + login1 承载 L4 动作
/// （suspend/power_off interactive=true → polkit）+ UPower 电池。
pub struct GnomePower {
    conn: zbus::Connection,
    gsd_available: bool,
    login1: UPowerComponent,
}

impl GnomePower {
    /// DePriorityRouter 入口：探测 `org.gnome.SettingsDaemon.Power`；
    /// 未命中返回 None → 上层装配 `UPowerComponent`。
    pub async fn try_new() -> Result<Option<Self>> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus: {e}")))?;
        let gsd_available = service_exists(&conn, GNOME_POWER_SERVICE).await?;
        if !gsd_available {
            return Ok(None);
        }
        let login1 = UPowerComponent::new().await?;
        Ok(Some(Self {
            conn,
            gsd_available,
            login1,
        }))
    }

    async fn screensaver(&self) -> Result<ScreenSaverProxy<'static>> {
        ScreenSaverProxy::builder(&self.conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|e| AgentShellError::DBus(format!("ScreenSaver proxy: {e}")))
    }
}

#[async_trait]
impl DesktopComponent for GnomePower {
    fn name(&self) -> &'static str {
        "gnome-gsd-power"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Power
    }

    fn is_available(&self) -> bool {
        self.gsd_available
    }

    async fn health(&self) -> ComponentHealth {
        match service_exists(&self.conn, GNOME_POWER_SERVICE).await {
            Ok(true) => ComponentHealth::Healthy,
            Ok(false) => ComponentHealth::Degraded("gsd.Power left the bus".into()),
            Err(e) => ComponentHealth::Degraded(format!("{e}")),
        }
    }
}

#[async_trait]
impl PowerComponent for GnomePower {
    /// L4：调用方必须先确认。org.gnome.ScreenSaver.Lock()。
    async fn lock_screen(&self) -> Result<()> {
        self.screensaver()
            .await?
            .lock()
            .await
            .map_err(|e| AgentShellError::DBus(format!("ScreenSaver Lock: {e}")))
    }

    async fn logout(&self) -> Result<()> {
        Err(AgentShellError::NotImplemented(
            "GNOME logout via org.gnome.SessionManager Logout; pending session-manager wiring"
                .into(),
        ))
    }

    /// L4：确认后经 login1 interactive=true 触发 polkit。
    async fn suspend(&self) -> Result<()> {
        self.login1.suspend().await
    }

    async fn hibernate(&self) -> Result<()> {
        self.login1.hibernate().await
    }

    async fn power_off(&self) -> Result<()> {
        self.login1.power_off().await
    }

    async fn get_battery_status(&self) -> Result<BatteryState> {
        self.login1.get_battery_status().await
    }
}

/// GNOME 外观封装：gsettings 优先，portal 降级由上层路由。
pub struct GnomeAppearance;

fn scheme_to_gsettings(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::Dark => "prefer-dark",
        ColorScheme::Light | ColorScheme::NoPreference => "default",
    }
}

#[async_trait]
impl DesktopComponent for GnomeAppearance {
    fn name(&self) -> &'static str {
        "gnome-appearance"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Appearance
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn health(&self) -> ComponentHealth {
        let out = tokio::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => ComponentHealth::Healthy,
            _ => ComponentHealth::Degraded("gsettings schema unavailable".into()),
        }
    }
}

#[async_trait]
impl AppearanceComponent for GnomeAppearance {
    /// gsettings picture-uri；Wayland GNOME 需同时写 dark 变体
    /// （picture-uri-dark），否则深色模式下壁纸不生效。
    async fn set_wallpaper(&self, path: &str) -> Result<()> {
        let uri = if path.contains("://") {
            path.to_string()
        } else {
            let abs = std::fs::canonicalize(path)
                .map_err(|e| AgentShellError::Other(format!("{path}: {e}").into()))?;
            format!("file://{}", abs.display())
        };
        for key in ["picture-uri", "picture-uri-dark"] {
            let out = tokio::process::Command::new("gsettings")
                .args(["set", "org.gnome.desktop.background", key, uri.as_str()])
                .output()
                .await
                .map_err(|e| AgentShellError::Other(format!("gsettings: {e}").into()))?;
            if !out.status.success() {
                return Err(AgentShellError::BackendUnavailable(format!(
                    "gsettings set {key}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    async fn get_color_scheme(&self) -> Result<ColorScheme> {
        let out = tokio::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
            .await
            .map_err(|e| AgentShellError::BackendUnavailable(format!("gsettings: {e}")))?;
        let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() {
            return Err(AgentShellError::BackendUnavailable(format!(
                "gsettings get color-scheme: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(match value.trim_matches('\'') {
            "prefer-dark" => ColorScheme::Dark,
            "prefer-light" => ColorScheme::Light,
            _ => ColorScheme::NoPreference,
        })
    }

    async fn set_color_scheme(&self, scheme: ColorScheme) -> Result<()> {
        let out = tokio::process::Command::new("gsettings")
            .args([
                "set",
                "org.gnome.desktop.interface",
                "color-scheme",
                scheme_to_gsettings(scheme),
            ])
            .output()
            .await
            .map_err(|e| AgentShellError::Other(format!("gsettings: {e}").into()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(AgentShellError::BackendUnavailable(format!(
                "gsettings set color-scheme: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

/// GNOME 启动器：gio launch + portal（公共路径已覆盖），显式命名装配点。
pub struct GnomeLauncher(pub agent_shell_launcher::DesktopFileLauncher);

impl Default for GnomeLauncher {
    fn default() -> Self {
        Self(agent_shell_launcher::DesktopFileLauncher::new())
    }
}

#[async_trait]
impl DesktopComponent for GnomeLauncher {
    fn name(&self) -> &'static str {
        "gnome-launcher"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Launcher
    }

    fn is_available(&self) -> bool {
        self.0.is_available()
    }

    async fn health(&self) -> ComponentHealth {
        self.0.health().await
    }
}

#[async_trait]
impl agent_shell_core::component::LauncherComponent for GnomeLauncher {
    async fn list_installed_apps(&self) -> Result<Vec<AppInfo>> {
        self.0.list_installed_apps().await
    }

    async fn launch_app(&self, app: &AppTarget) -> Result<()> {
        self.0.launch_app(app).await
    }

    async fn launch_uri(&self, uri: &str) -> Result<()> {
        self.0.launch_uri(uri).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{claim_name, release_name, EnvSandbox, TempDir, TestBus};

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

    /// org.gnome.ScreenSaver 最小实现（只需 Lock 成功）。
    struct FakeScreenSaver;

    #[zbus::interface(name = "org.gnome.ScreenSaver")]
    impl FakeScreenSaver {
        fn lock(&self) {}

        fn get_active(&self) -> bool {
            false
        }
    }

    fn fake_gsettings_logging(log: &std::path::Path) -> String {
        format!("printf '%s\\n' \"$*\" >> '{}'\n", log.display())
    }

    #[tokio::test]
    async fn gsd_power_probe_returns_none_when_service_is_absent() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);

        let probed = GnomePower::try_new()
            .await
            .expect("empty private bus is reachable");
        assert!(
            probed.is_none(),
            "no gsd.Power on the bus → UPower fallback"
        );
    }

    #[tokio::test]
    async fn gsd_power_probe_reports_session_bus_failure() {
        let mut env = EnvSandbox::clean();
        env.point_at_dead_bus();

        let err = match GnomePower::try_new().await {
            Ok(_) => panic!("unreachable session bus must surface as DBus error"),
            Err(err) => err,
        };
        assert!(matches!(err, AgentShellError::DBus(_)), "got {err:?}");
        assert!(err.to_string().contains("session bus"), "got {err}");
    }

    #[tokio::test]
    async fn gsd_power_health_and_lock_route_through_gnome_interfaces() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);
        let gsd = bus.connect().await;
        claim_name(&gsd, GNOME_POWER_SERVICE).await;
        let screensaver = bus.connect().await;
        screensaver
            .object_server()
            .at("/org/gnome/ScreenSaver", FakeScreenSaver)
            .await
            .expect("register ScreenSaver");
        claim_name(&screensaver, GNOME_SCREENSAVER).await;

        let power = GnomePower::try_new()
            .await
            .expect("probe must not fail")
            .expect("gsd.Power service is registered");
        assert_eq!(power.name(), "gnome-gsd-power");
        assert_eq!(power.component_type(), ComponentType::Power);
        assert!(power.is_available());
        assert_eq!(power.health().await, ComponentHealth::Healthy);
        power
            .lock_screen()
            .await
            .expect("org.gnome.ScreenSaver.Lock succeeds");

        let err = power.logout().await.expect_err("logout is not wired yet");
        assert!(
            matches!(err, AgentShellError::NotImplemented(_)),
            "got {err:?}"
        );

        let failures = [
            power.suspend().await,
            power.hibernate().await,
            power.power_off().await,
            power.get_battery_status().await.map(|_| ()),
        ];
        for failure in failures {
            assert!(
                matches!(failure, Err(AgentShellError::DBus(_))),
                "login1 is absent on the private bus, got {failure:?}"
            );
        }
    }

    #[tokio::test]
    async fn gsd_power_health_degrades_when_service_leaves_bus() {
        let bus = require_bus!();
        let mut env = EnvSandbox::clean();
        env.point_at(&bus.addr);
        let owner = bus.connect().await;
        claim_name(&owner, GNOME_POWER_SERVICE).await;

        let power = GnomePower::try_new()
            .await
            .expect("probe must not fail")
            .expect("gsd.Power service is registered");
        assert_eq!(power.health().await, ComponentHealth::Healthy);

        release_name(&owner, GNOME_POWER_SERVICE).await;
        assert_eq!(
            power.health().await,
            ComponentHealth::Degraded("gsd.Power left the bus".into())
        );
    }

    #[test]
    fn scheme_to_gsettings_maps_each_color_scheme() {
        assert_eq!(scheme_to_gsettings(ColorScheme::Dark), "prefer-dark");
        assert_eq!(scheme_to_gsettings(ColorScheme::Light), "default");
        assert_eq!(scheme_to_gsettings(ColorScheme::NoPreference), "default");
    }

    #[tokio::test]
    async fn appearance_reads_color_scheme_values() {
        let dir = TempDir::new("gnome-scheme-get");
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        dir.write_script("gsettings", "printf '%s\\n' \"'prefer-dark'\"\n");
        assert_eq!(
            GnomeAppearance
                .get_color_scheme()
                .await
                .expect("dark scheme"),
            ColorScheme::Dark
        );

        dir.write_script("gsettings", "printf '%s\\n' \"'prefer-light'\"\n");
        assert_eq!(
            GnomeAppearance
                .get_color_scheme()
                .await
                .expect("light scheme"),
            ColorScheme::Light
        );

        dir.write_script("gsettings", "printf '%s\\n' \"'default'\"\n");
        assert_eq!(
            GnomeAppearance
                .get_color_scheme()
                .await
                .expect("default scheme"),
            ColorScheme::NoPreference
        );
    }

    #[tokio::test]
    async fn appearance_color_scheme_get_failure_carries_stderr() {
        let dir = TempDir::new("gnome-scheme-get-fail");
        dir.write_script("gsettings", "printf '%s\\n' 'no schema' >&2\nexit 2\n");
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        let err = GnomeAppearance
            .get_color_scheme()
            .await
            .expect_err("non-zero gsettings exit must surface");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(msg)
                if msg.contains("gsettings get color-scheme") && msg.contains("no schema")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn appearance_writes_mapped_color_scheme_values() {
        let dir = TempDir::new("gnome-scheme-set");
        let log = dir.path.join("calls.log");
        dir.write_script("gsettings", &fake_gsettings_logging(&log));
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        GnomeAppearance
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect("dark scheme applies");
        GnomeAppearance
            .set_color_scheme(ColorScheme::Light)
            .await
            .expect("light scheme applies");
        GnomeAppearance
            .set_color_scheme(ColorScheme::NoPreference)
            .await
            .expect("no-preference applies as default");

        let calls = std::fs::read_to_string(&log).expect("cli log written");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            vec![
                "set org.gnome.desktop.interface color-scheme prefer-dark",
                "set org.gnome.desktop.interface color-scheme default",
                "set org.gnome.desktop.interface color-scheme default",
            ]
        );
    }

    #[tokio::test]
    async fn appearance_color_scheme_set_failure_carries_stderr() {
        let dir = TempDir::new("gnome-scheme-set-fail");
        dir.write_script("gsettings", "printf '%s\\n' 'denied' >&2\nexit 2\n");
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        let err = GnomeAppearance
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect_err("non-zero gsettings exit must surface");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(msg)
                if msg.contains("gsettings set color-scheme") && msg.contains("denied")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn appearance_wallpaper_uri_is_written_to_both_keys() {
        let dir = TempDir::new("gnome-wallpaper-uri");
        let log = dir.path.join("calls.log");
        dir.write_script("gsettings", &fake_gsettings_logging(&log));
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        GnomeAppearance
            .set_wallpaper("file:///tmp/wall.png")
            .await
            .expect("URI wallpaper applies without canonicalization");

        let calls = std::fs::read_to_string(&log).expect("cli log written");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            vec![
                "set org.gnome.desktop.background picture-uri file:///tmp/wall.png",
                "set org.gnome.desktop.background picture-uri-dark file:///tmp/wall.png",
            ],
            "Wayland GNOME needs both light and dark wallpaper keys"
        );
    }

    #[tokio::test]
    async fn appearance_wallpaper_local_file_is_canonicalized() {
        let dir = TempDir::new("gnome-wallpaper-file");
        let log = dir.path.join("calls.log");
        dir.write_script("gsettings", &fake_gsettings_logging(&log));
        let image = dir.write_file("wall.png", "not really a png");
        let canonical = std::fs::canonicalize(&image).expect("canonical temp file");
        let expected = format!("file://{}", canonical.display());
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        GnomeAppearance
            .set_wallpaper(image.to_str().expect("utf-8 path"))
            .await
            .expect("local wallpaper applies");

        let calls = std::fs::read_to_string(&log).expect("cli log written");
        for line in calls.lines() {
            assert!(
                line.ends_with(&expected),
                "each key must receive the canonical file URI, got {line:?}"
            );
        }
        assert_eq!(calls.lines().count(), 2);
    }

    #[tokio::test]
    async fn appearance_wallpaper_missing_path_fails_before_cli() {
        let dir = TempDir::new("gnome-wallpaper-missing");
        let log = dir.path.join("calls.log");
        dir.write_script("gsettings", &fake_gsettings_logging(&log));
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        let missing = dir.path.join("absent.png");
        let err = GnomeAppearance
            .set_wallpaper(missing.to_str().expect("utf-8 path"))
            .await
            .expect_err("nonexistent wallpaper path must be rejected");
        assert!(
            matches!(&err, AgentShellError::Other(msg) if msg.to_string().contains("absent.png")),
            "got {err:?}"
        );
        assert!(
            !log.exists(),
            "canonicalize failure must abort before invoking gsettings"
        );
    }

    #[tokio::test]
    async fn appearance_wallpaper_cli_failure_carries_stderr() {
        let dir = TempDir::new("gnome-wallpaper-fail");
        dir.write_script(
            "gsettings",
            "printf '%s\\n' 'gsettings exploded' >&2\nexit 1\n",
        );
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        let err = GnomeAppearance
            .set_wallpaper("file:///tmp/wall.png")
            .await
            .expect_err("non-zero gsettings exit must surface");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(msg)
                if msg.contains("picture-uri") && msg.contains("gsettings exploded")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn appearance_health_tracks_gsettings_availability() {
        let dir = TempDir::new("gnome-appearance-health");
        let mut env = EnvSandbox::clean();
        env.set("PATH", dir.path.to_str().expect("utf-8 temp path"));

        dir.write_script("gsettings", "exit 0\n");
        assert_eq!(GnomeAppearance.health().await, ComponentHealth::Healthy);

        dir.write_script("gsettings", "exit 1\n");
        assert_eq!(
            GnomeAppearance.health().await,
            ComponentHealth::Degraded("gsettings schema unavailable".into())
        );

        std::fs::remove_file(dir.path.join("gsettings")).expect("remove fake cli");
        assert_eq!(
            GnomeAppearance.health().await,
            ComponentHealth::Degraded("gsettings schema unavailable".into()),
            "missing binary must degrade the same way as a failing one"
        );
    }

    #[test]
    fn launcher_reports_gnome_identity_and_delegated_availability() {
        let launcher = GnomeLauncher::default();
        assert_eq!(launcher.name(), "gnome-launcher");
        assert_eq!(launcher.component_type(), ComponentType::Launcher);
        assert!(launcher.is_available());
    }
}
