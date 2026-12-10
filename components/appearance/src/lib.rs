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

    /// 测试临时根目录：优先 TMPDIR；若被配额限制则退到 /dev/shm（Unix socket
    /// 路径长度敏感），最后退到构建目录旁的持久目录。
    fn scratch_root() -> std::path::PathBuf {
        fn writable(dir: &std::path::Path) -> bool {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let probe = dir.join(format!(
                ".agent-shell-probe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::write(&probe, b"probe") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    true
                }
                Err(_) => false,
            }
        }
        if let Some(root) = std::env::var_os("AGENT_SHELL_TEST_TMP") {
            let root = std::path::PathBuf::from(root);
            std::fs::create_dir_all(&root).expect("create AGENT_SHELL_TEST_TMP");
            return root;
        }
        let shm = std::path::PathBuf::from("/dev/shm/agent-shell-tests");
        if std::fs::create_dir_all(&shm).is_ok() && writable(&shm) {
            return shm;
        }
        let tmp = std::env::temp_dir();
        if writable(&tmp) {
            return tmp;
        }
        let fallback = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/agent-shell-test-tmp");
        std::fs::create_dir_all(&fallback).expect("create fallback scratch root");
        fallback
    }
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::Value;

    /// PATH 是进程全局状态：所有会 spawn 二进制的用例串行执行，保证
    /// dbus-daemon / gsettings 的解析不会被并行用例改写。
    static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct TestBus {
        addr: String,
        child: std::process::Child,
        dir: PathBuf,
    }

    impl TestBus {
        fn start() -> Self {
            use std::io::{BufRead, BufReader};
            use std::process::Stdio;
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = scratch_root().join(format!(
                "agent-shell-appearance-bus-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create private bus dir");
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .arg(format!("--address=unix:path={}", dir.join("bus").display()))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for appearance tests");
            let mut line = String::new();
            BufReader::new(child.stdout.take().expect("piped stdout"))
                .read_line(&mut line)
                .expect("read private bus address");
            let addr = line.trim().to_string();
            assert!(
                addr.starts_with("unix:path="),
                "unexpected address: {addr:?}"
            );
            Self { addr, child, dir }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("address parses")
                .build()
                .await
                .expect("connect to private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn claim(server: &zbus::Connection, name: &str) {
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
        server.request_name(name).await.expect("claim bus name");
    }

    fn appearance_component(conn: zbus::Connection) -> PortalAppearance {
        PortalAppearance {
            conn,
            available: true,
        }
    }

    struct FakePortalSettings {
        value: Arc<Mutex<Value<'static>>>,
        reads: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl FakePortalSettings {
        fn read_one(&self, namespace: String, key: String) -> Value<'static> {
            self.reads
                .lock()
                .expect("reads mutex")
                .push((namespace, key));
            self.value.lock().expect("value mutex").clone()
        }
    }

    async fn settings_server(
        bus: &TestBus,
        value: Value<'static>,
    ) -> (
        zbus::Connection,
        Arc<Mutex<Value<'static>>>,
        Arc<Mutex<Vec<(String, String)>>>,
    ) {
        let server = bus.connect().await;
        let value = Arc::new(Mutex::new(value));
        let reads = Arc::new(Mutex::new(Vec::new()));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                FakePortalSettings {
                    value: value.clone(),
                    reads: reads.clone(),
                },
            )
            .await
            .expect("register portal settings");
        claim(&server, BUS_NAME).await;
        (server, value, reads)
    }

    struct FakeWallpaper {
        calls: Arc<Mutex<Vec<(String, String, Option<String>)>>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Wallpaper")]
    impl FakeWallpaper {
        #[zbus(name = "SetWallpaperURI")]
        fn set_wallpaper_uri(
            &self,
            parent_window: String,
            uri: String,
            options: HashMap<String, Value<'_>>,
        ) {
            let token = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok());
            self.calls
                .lock()
                .expect("calls mutex")
                .push((parent_window, uri, token));
        }
    }

    async fn wallpaper_server(
        bus: &TestBus,
    ) -> (
        zbus::Connection,
        Arc<Mutex<Vec<(String, String, Option<String>)>>>,
    ) {
        let server = bus.connect().await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                FakeWallpaper {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("register portal wallpaper");
        claim(&server, BUS_NAME).await;
        (server, calls)
    }

    /// 临时目录 + PATH 覆盖保护（Drop 恢复原 PATH）。
    struct PathGuard {
        old: Option<OsString>,
        _dir: Option<tempdir::Dir>,
    }

    impl PathGuard {
        fn only() -> (Self, PathBuf) {
            let dir = tempdir::Dir::new("appearance-path");
            let path = dir.path().to_path_buf();
            let old = std::env::var_os("PATH");
            std::env::set_var("PATH", &path);
            (
                Self {
                    old,
                    _dir: Some(dir),
                },
                path,
            )
        }

        fn prepend(other: &Path) -> Self {
            let old = std::env::var_os("PATH");
            let mut paths = vec![other.to_path_buf()];
            if let Some(path) = &old {
                paths.extend(std::env::split_paths(path));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
            Self { old, _dir: None }
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    /// 极简临时目录（避免为 appearance 增加 dev-dependency）。
    mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(Clone)]
        pub struct Dir(PathBuf);

        impl Dir {
            pub fn new(tag: &str) -> Self {
                static NEXT: AtomicU32 = AtomicU32::new(0);
                let path = super::scratch_root().join(format!(
                    "agent-shell-{tag}-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = std::fs::remove_dir_all(&path);
                std::fs::create_dir_all(&path).expect("create temp dir");
                Self(path)
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        let mut perms = std::fs::metadata(&path)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod script");
        path
    }

    #[tokio::test]
    async fn color_scheme_reads_map_portal_enum_to_public_values() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, value, reads) = settings_server(&bus, Value::from(1u32)).await;
        let component = appearance_component(bus.connect().await);

        assert_eq!(
            component.get_color_scheme().await.expect("dark"),
            ColorScheme::Dark
        );
        *value.lock().expect("value mutex") = Value::from(2u32);
        assert_eq!(
            component.get_color_scheme().await.expect("light"),
            ColorScheme::Light
        );
        *value.lock().expect("value mutex") = Value::from(0u32);
        assert_eq!(
            component.get_color_scheme().await.expect("default"),
            ColorScheme::NoPreference
        );
        *value.lock().expect("value mutex") = Value::from(7u32);
        assert_eq!(
            component.get_color_scheme().await.expect("unknown enum"),
            ColorScheme::NoPreference
        );

        let reads = reads.lock().expect("reads mutex");
        assert_eq!(reads.len(), 4);
        assert_eq!(
            reads[0],
            (
                "org.freedesktop.appearance".to_string(),
                "color-scheme".to_string()
            )
        );
    }

    #[tokio::test]
    async fn color_scheme_decode_failure_is_reported_as_dbus_error() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, _value, _reads) = settings_server(&bus, Value::from("dark")).await;
        let component = appearance_component(bus.connect().await);
        let err = component
            .get_color_scheme()
            .await
            .expect_err("string is not a color-scheme enum");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("color-scheme decode")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn wallpaper_uri_is_forwarded_without_rewriting() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, calls) = wallpaper_server(&bus).await;
        let component = appearance_component(bus.connect().await);
        component
            .set_wallpaper("https://example.com/wallpaper.jpg")
            .await
            .expect("portal wall set");
        let calls = calls.lock().expect("calls mutex");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "", "empty parent window handle");
        assert_eq!(calls[0].1, "https://example.com/wallpaper.jpg");
        assert_eq!(calls[0].2.as_deref(), Some("agent-shell"));
    }

    #[tokio::test]
    async fn local_wallpaper_path_is_canonicalized_to_file_uri() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, calls) = wallpaper_server(&bus).await;
        let component = appearance_component(bus.connect().await);
        let dir = tempdir::Dir::new("wallpaper");
        let file = dir.path().join("wall.jpg");
        std::fs::write(&file, b"jpeg").expect("write wallpaper");
        component
            .set_wallpaper(file.to_str().expect("utf8 path"))
            .await
            .expect("portal wall set");
        let canonical = std::fs::canonicalize(&file).expect("canonicalize");
        let calls = calls.lock().expect("calls mutex");
        assert_eq!(
            calls[0].1,
            format!("file://{}", canonical.display()),
            "relative/non-canonical paths must become file:// URIs"
        );
    }

    #[tokio::test]
    async fn missing_local_wallpaper_path_is_rejected_before_portal_call() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, calls) = wallpaper_server(&bus).await;
        let component = appearance_component(bus.connect().await);
        let err = component
            .set_wallpaper("/definitely/not/here/wall.jpg")
            .await
            .expect_err("missing file cannot be canonicalized");
        assert!(
            matches!(&err, AgentShellError::Other(_))
                && err.to_string().contains("/definitely/not/here/wall.jpg"),
            "{err:?}"
        );
        assert!(calls.lock().expect("calls mutex").is_empty());
    }

    #[tokio::test]
    async fn wallpaper_call_failure_is_mapped_to_dbus_error() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let component = appearance_component(bus.connect().await);
        let err = component
            .set_wallpaper("https://example.com/w.jpg")
            .await
            .expect_err("no portal service");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("SetWallpaperURI")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn set_color_scheme_invokes_gsettings_with_symmetric_value() {
        let _guard = PATH_LOCK.lock().await;
        let dir = tempdir::Dir::new("gsettings-ok");
        write_script(
            dir.path(),
            "gsettings",
            "printf '%s\\n' \"$@\" > \"$0.args\"",
        );
        let _path = PathGuard::prepend(dir.path());
        let bus = TestBus::start();
        let component = appearance_component(bus.connect().await);

        component
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect("dark write");
        let args = std::fs::read_to_string(dir.path().join("gsettings.args"))
            .expect("gsettings args captured");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "set",
                "org.gnome.desktop.interface",
                "color-scheme",
                "prefer-dark"
            ]
        );

        component
            .set_color_scheme(ColorScheme::Light)
            .await
            .expect("light write");
        let args = std::fs::read_to_string(dir.path().join("gsettings.args"))
            .expect("gsettings args captured");
        assert_eq!(args.lines().last(), Some("prefer-light"));

        component
            .set_color_scheme(ColorScheme::NoPreference)
            .await
            .expect("default write");
        let args = std::fs::read_to_string(dir.path().join("gsettings.args"))
            .expect("gsettings args captured");
        assert_eq!(args.lines().last(), Some("default"));
    }

    #[tokio::test]
    async fn set_color_scheme_surfaces_gsettings_stderr_on_failure() {
        let _guard = PATH_LOCK.lock().await;
        let dir = tempdir::Dir::new("gsettings-fail");
        write_script(
            dir.path(),
            "gsettings",
            "echo 'schema not installed' >&2; exit 1",
        );
        let _path = PathGuard::prepend(dir.path());
        let bus = TestBus::start();
        let component = appearance_component(bus.connect().await);
        let err = component
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect_err("non-zero gsettings exit");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("schema not installed")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn set_color_scheme_reports_missing_gsettings_binary() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let component = appearance_component(bus.connect().await);
        let (_path, empty) = PathGuard::only();
        let err = component
            .set_color_scheme(ColorScheme::Dark)
            .await
            .expect_err("gsettings is not on PATH");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("gsettings unavailable")),
            "{err:?}"
        );
        assert!(empty.is_dir());
    }

    #[tokio::test]
    async fn health_requires_portal_owner_and_successful_settings_read() {
        let _guard = PATH_LOCK.lock().await;
        let bus = TestBus::start();
        let (_server, value, _reads) = settings_server(&bus, Value::from(1u32)).await;
        let component = appearance_component(bus.connect().await);
        assert!(component.is_available());
        assert_eq!(component.name(), "portal-appearance");
        assert!(matches!(
            component.component_type(),
            ComponentType::Appearance
        ));
        assert!(matches!(component.health().await, ComponentHealth::Healthy));

        *value.lock().expect("value mutex") = Value::from("bogus");
        match component.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("Settings.ReadOne failed"), "{reason}")
            }
            other => panic!("expected Degraded, got {other:?}"),
        }

        let bus = TestBus::start();
        let component = appearance_component(bus.connect().await);
        assert!(matches!(
            component.health().await,
            ComponentHealth::Unavailable
        ));
    }
}
