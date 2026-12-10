//! 外观组件（设计文档 §21.3 外观与壁纸、§21.4 AppearanceComponent）。
//!
//! 公共降级路径：壁纸 portal Wallpaper.SetWallpaperURI；配色读取 portal
//! Settings.ReadOne（`org.freedesktop.appearance` → `color-scheme`）；配色写入
//! 无跨 DE portal，按 DE 走 gsettings / plasma-apply-colorscheme /
//! org.deepin.dde.Appearance1（DE 封装负责），GNOME 公共路径可直接写 gsettings。

use agent_shell_core::component::{
    AppearanceComponent, ComponentHealth, ComponentType, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::ColorScheme;
use async_trait::async_trait;

pub const BUS_NAME: &str = "org.freedesktop.portal.Desktop";

/// portal 外观组件（Settings 读 + Wallpaper 写）。
pub struct PortalAppearance {
    conn: zbus::Connection,
    available: bool,
}

impl PortalAppearance {
    pub async fn new() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus: {e}")))?;
        Ok(Self {
            conn,
            available: true,
        })
    }

    async fn portal(&self, iface: &'static str) -> Result<zbus::Proxy<'static>> {
        zbus::Proxy::new_owned(
            self.conn.clone(),
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            iface,
        )
        .await
        .map_err(|e| AgentShellError::DBus(format!("portal proxy {iface}: {e}")))
    }

    /// ReadOne 返回 Variant 包裹的 u32。
    async fn read_color_scheme(&self) -> Result<ColorScheme> {
        let p = self.portal("org.freedesktop.portal.Settings").await?;
        let reply: zbus::zvariant::OwnedValue = p
            .call("ReadOne", &("org.freedesktop.appearance", "color-scheme"))
            .await
            .map_err(|e| AgentShellError::DBus(format!("Settings.ReadOne: {e}")))?;
        let v = u32::try_from(reply)
            .map_err(|e| AgentShellError::DBus(format!("color-scheme decode: {e}")))?;
        Ok(match v {
            1 => ColorScheme::Dark,
            2 => ColorScheme::Light,
            _ => ColorScheme::NoPreference,
        })
    }
}

#[async_trait]
impl DesktopComponent for PortalAppearance {
    fn name(&self) -> &'static str {
        "portal-appearance"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Appearance
    }

    fn is_available(&self) -> bool {
        self.available
    }

    async fn health(&self) -> ComponentHealth {
        use zbus::fdo::DBusProxy;
        let dbus = match DBusProxy::new(&self.conn).await {
            Ok(d) => d,
            Err(e) => return ComponentHealth::Degraded(format!("{e}")),
        };
        match dbus
            .name_has_owner(BUS_NAME.try_into().expect("valid bus name"))
            .await
        {
            Ok(true) => match self.read_color_scheme().await {
                Ok(_) => ComponentHealth::Healthy,
                Err(e) => ComponentHealth::Degraded(format!("Settings.ReadOne failed: {e}")),
            },
            Ok(false) => ComponentHealth::Unavailable,
            Err(e) => ComponentHealth::Degraded(format!("{e}")),
        }
    }
}

#[async_trait]
impl AppearanceComponent for PortalAppearance {
    async fn set_wallpaper(&self, path: &str) -> Result<()> {
        let uri = if path.contains("://") {
            path.to_string()
        } else {
            let abs = std::fs::canonicalize(path)
                .map_err(|e| AgentShellError::Other(format!("{path}: {e}").into()))?;
            format!("file://{}", abs.display())
        };
        // SetWallpaperURI(parent_window "", uri, options {handle_token})
        let p = self.portal("org.freedesktop.portal.Wallpaper").await?;
        let mut options: std::collections::HashMap<String, zbus::zvariant::Value> =
            std::collections::HashMap::new();
        options.insert(
            "handle_token".into(),
            zbus::zvariant::Value::from("agent-shell".to_string()),
        );
        let arg: (
            &str,
            &str,
            std::collections::HashMap<String, zbus::zvariant::Value>,
        ) = ("", uri.as_str(), options);
        let _reply: () = p
            .call("SetWallpaperURI", &arg)
            .await
            .map_err(|e| AgentShellError::DBus(format!("SetWallpaperURI: {e}")))?;
        Ok(())
    }

    async fn get_color_scheme(&self) -> Result<ColorScheme> {
        self.read_color_scheme().await
    }

    async fn set_color_scheme(&self, scheme: ColorScheme) -> Result<()> {
        // 无跨 DE 写入 portal；GNOME 上 gsettings 可用则直接写。
        let value = match scheme {
            // GNOME color-scheme 合法值 default/prefer-dark/prefer-light；
            // 写 default 读回是 NoPreference，浅色必须写 prefer-light（读写对称）。
            ColorScheme::Dark => "prefer-dark",
            ColorScheme::Light => "prefer-light",
            ColorScheme::NoPreference => "default",
        };
        let out = tokio::process::Command::new("gsettings")
            .args(["set", "org.gnome.desktop.interface", "color-scheme", value])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(AgentShellError::BackendUnavailable(format!(
                "gsettings color-scheme write failed (non-GNOME DE should route to its \
                 backend wrapper): {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))),
            Err(e) => Err(AgentShellError::BackendUnavailable(format!(
                "gsettings unavailable: {e}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    /// 进程环境在测试间共享：改动 env 的用例串行并恢复。
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct EnvScope {
        _guard: tokio::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvScope {
        async fn new(vars: &[(&'static str, Option<&str>)]) -> Self {
            let guard = ENV_LOCK.lock().await;
            let saved: Vec<(&'static str, Option<std::ffi::OsString>)> = vars
                .iter()
                .map(|(key, _)| (*key, std::env::var_os(key)))
                .collect();
            for (key, value) in vars {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            Self {
                _guard: guard,
                saved,
            }
        }
    }

    impl Drop for EnvScope {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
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
        _dir: tempfile::TempDir,
    }

    /// `dbus-daemon` 的绝对路径。
    ///
    /// 本文件有临时改写 `PATH` 的用例（桩 `gsettings`）。并行执行时，按 `PATH`
    /// 查找守护进程会与这些用例竞态而得到 `NotFound`——查一次绝对路径即可，
    /// 不依赖 `PATH` 的当前值。
    fn dbus_daemon_path() -> std::path::PathBuf {
        for candidate in ["/usr/bin/dbus-daemon", "/bin/dbus-daemon"] {
            let path = std::path::PathBuf::from(candidate);
            if path.is_file() {
                return path;
            }
        }
        std::env::var_os("PATH")
            .and_then(|value| {
                std::env::split_paths(&value)
                    .map(|dir| dir.join("dbus-daemon"))
                    .find(|path| path.is_file())
            })
            .unwrap_or_else(|| std::path::PathBuf::from("dbus-daemon"))
    }

    impl TestBus {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("bus");
            let mut child = std::process::Command::new(dbus_daemon_path())
                .args(["--session", "--nofork", "--print-address=1"])
                .arg(format!("--address=unix:path={}", socket.display()))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for appearance tests");
            let mut stdout = child.stdout.take().expect("piped stdout");
            use std::io::Read as _;
            let mut bytes = Vec::new();
            let mut buf = [0u8; 1];
            while let Ok(1) = stdout.read(&mut buf) {
                if buf[0] == b'\n' {
                    break;
                }
                bytes.push(buf[0]);
            }
            let addr = String::from_utf8(bytes).expect("UTF-8 address");
            assert!(addr.starts_with("unix:"), "{addr:?}");
            Self {
                addr,
                child,
                _dir: dir,
            }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("address parses")
                .build()
                .await
                .expect("connect private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    async fn claim(conn: &zbus::Connection, name: &str) {
        conn.request_name(zbus::names::WellKnownName::try_from(name).unwrap())
            .await
            .expect("claim bus name");
    }

    fn owned_u32(value: u32) -> zbus::zvariant::OwnedValue {
        zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from(value))
            .expect("ownable u32")
    }

    struct MockSettings {
        value: Arc<Mutex<zbus::zvariant::OwnedValue>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl MockSettings {
        fn read_one(
            &self,
            _namespace: &str,
            _key: &str,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedValue> {
            Ok(self.value.lock().unwrap().clone())
        }
    }

    struct MockSettingsText;

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl MockSettingsText {
        fn read_one(
            &self,
            _namespace: &str,
            _key: &str,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedValue> {
            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from("dark"))
                .map_err(|e| zbus::fdo::Error::Failed(format!("own string: {e}")))
        }
    }

    #[derive(Default)]
    struct WallpaperRecord {
        calls: Vec<(String, String, Option<String>)>,
        fail: bool,
    }

    struct MockWallpaper {
        record: Arc<Mutex<WallpaperRecord>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Wallpaper")]
    impl MockWallpaper {
        #[zbus(name = "SetWallpaperURI")]
        fn set_wallpaper_uri(
            &self,
            parent_window: &str,
            uri: &str,
            options: HashMap<String, zbus::zvariant::Value<'_>>,
        ) -> zbus::fdo::Result<()> {
            let mut record = self.record.lock().unwrap();
            if record.fail {
                return Err(zbus::fdo::Error::Failed("mock wallpaper failure".into()));
            }
            record.calls.push((
                parent_window.to_string(),
                uri.to_string(),
                options
                    .get("handle_token")
                    .and_then(|value| value.downcast_ref::<String>().ok()),
            ));
            Ok(())
        }
    }

    async fn appearance_on(conn: zbus::Connection) -> PortalAppearance {
        PortalAppearance {
            conn,
            available: true,
        }
    }

    #[tokio::test]
    async fn new_uses_session_bus_and_reports_identity() {
        let bus = TestBus::start();
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let appearance = PortalAppearance::new().await.expect("connect");
        assert_eq!(appearance.name(), "portal-appearance");
        assert_eq!(appearance.component_type(), ComponentType::Appearance);
        assert!(appearance.is_available());
    }

    #[tokio::test]
    async fn health_is_healthy_when_settings_answers() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                MockSettings {
                    value: Arc::new(Mutex::new(owned_u32(1))),
                },
            )
            .await
            .expect("register settings");
        claim(&server, BUS_NAME).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let appearance = PortalAppearance::new().await.expect("connect");
        assert_eq!(appearance.health().await, ComponentHealth::Healthy);
    }

    #[tokio::test]
    async fn health_reports_unreadable_settings_and_missing_owner() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at("/org/freedesktop/portal/desktop", MockSettingsText)
            .await
            .expect("register settings");
        claim(&server, BUS_NAME).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let appearance = PortalAppearance::new().await.expect("connect");
        let health = appearance.health().await;
        let ComponentHealth::Degraded(message) = health else {
            panic!("wrong variant type must degrade, got {health:?}");
        };
        assert!(message.contains("Settings.ReadOne failed"), "{message}");
        drop(_env);

        // 无 owner 的独立 bus：不可用而非降级。
        let empty = TestBus::start();
        let _env2 = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(empty.addr.as_str()))]).await;
        let appearance = PortalAppearance::new().await.expect("connect");
        assert_eq!(appearance.health().await, ComponentHealth::Unavailable);
    }

    #[tokio::test]
    async fn color_scheme_decodes_variant_values() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let value = Arc::new(Mutex::new(owned_u32(1)));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                MockSettings {
                    value: Arc::clone(&value),
                },
            )
            .await
            .expect("register settings");
        claim(&server, BUS_NAME).await;
        let appearance = appearance_on(bus.connect().await).await;

        assert_eq!(
            appearance.get_color_scheme().await.unwrap(),
            ColorScheme::Dark
        );
        *value.lock().unwrap() = owned_u32(2);
        assert_eq!(
            appearance.get_color_scheme().await.unwrap(),
            ColorScheme::Light
        );
        *value.lock().unwrap() = owned_u32(3);
        assert_eq!(
            appearance.get_color_scheme().await.unwrap(),
            ColorScheme::NoPreference
        );
        *value.lock().unwrap() = owned_u32(0);
        assert_eq!(
            appearance.get_color_scheme().await.unwrap(),
            ColorScheme::NoPreference
        );
    }

    fn write_stub(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn set_color_scheme_writes_gnome_value_and_surfaces_failures() {
        let bus = TestBus::start();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("gsettings.log");
        write_stub(
            dir.path(),
            "gsettings",
            &format!("printf '%s\\n' \"$@\" >> {}\nexit 0", log.display()),
        );
        let _env = EnvScope::new(&[("PATH", Some(dir.path().to_str().unwrap()))]).await;
        let appearance = appearance_on(bus.connect().await).await;
        appearance
            .set_color_scheme(ColorScheme::Dark)
            .await
            .unwrap();
        appearance
            .set_color_scheme(ColorScheme::Light)
            .await
            .unwrap();
        appearance
            .set_color_scheme(ColorScheme::NoPreference)
            .await
            .unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        for expected in ["prefer-dark", "prefer-light", "default"] {
            assert!(logged.contains(expected), "missing {expected} in {logged}");
        }
        assert!(logged.contains("org.gnome.desktop.interface"), "{logged}");

        write_stub(dir.path(), "gsettings", "echo 'schema missing' >&2\nexit 1");
        let err = appearance
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect_err("non-zero exit must fail");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("schema missing"), "{err}");

        let empty = tempfile::tempdir().unwrap();
        std::env::set_var("PATH", empty.path());
        let err = appearance
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect_err("missing gsettings must fail");
        assert!(err.to_string().contains("gsettings unavailable"), "{err}");
    }

    #[tokio::test]
    async fn set_wallpaper_passes_uris_and_canonicalizes_paths() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(WallpaperRecord::default()));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                MockWallpaper {
                    record: Arc::clone(&record),
                },
            )
            .await
            .expect("register wallpaper");
        claim(&server, BUS_NAME).await;
        let appearance = appearance_on(bus.connect().await).await;

        appearance
            .set_wallpaper("file:///tmp/wall.png")
            .await
            .expect("uri passthrough");
        let calls = record.lock().unwrap().calls.clone();
        assert_eq!(calls[0].0, "");
        assert_eq!(calls[0].1, "file:///tmp/wall.png");
        assert_eq!(calls[0].2.as_deref(), Some("agent-shell"));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wall.png");
        std::fs::write(&file, b"png").unwrap();
        appearance
            .set_wallpaper(file.to_str().unwrap())
            .await
            .expect("canonicalize");
        let calls = record.lock().unwrap().calls.clone();
        assert_eq!(
            calls[1].1,
            format!("file://{}", file.canonicalize().unwrap().display())
        );

        let missing = dir.path().join("missing.png");
        let err = appearance
            .set_wallpaper(missing.to_str().unwrap())
            .await
            .expect_err("missing path must fail");
        assert!(matches!(err, AgentShellError::Other(_)), "{err:?}");
        assert!(err.to_string().contains("missing.png"), "{err}");
    }

    #[tokio::test]
    async fn set_wallpaper_failure_maps_to_dbus_error() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                MockWallpaper {
                    record: Arc::new(Mutex::new(WallpaperRecord {
                        calls: Vec::new(),
                        fail: true,
                    })),
                },
            )
            .await
            .expect("register wallpaper");
        claim(&server, BUS_NAME).await;
        let appearance = appearance_on(bus.connect().await).await;
        let err = appearance
            .set_wallpaper("file:///tmp/wall.png")
            .await
            .expect_err("mock wallpaper fails");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("SetWallpaperURI"), "{err}");
    }
}
