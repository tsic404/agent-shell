//! GNOME Shell 版本探测（设计文档 §8.4 `version.rs`）。
//!
//! 探测 `org.gnome.Shell` 根对象的 `ShellVersion` 只读属性（§3.5：始终可读），解析
//! 失败回退环境变量 `GNOME_SHELL_VERSION`（测试注入用），再失败按 47+ 处理（当前
//! 主流、Extension 为推荐生产路径）。版本边界（§8.1）：47 起 Eval 默认禁用。

use serde::{Deserialize, Serialize};
use zbus::Connection;

use crate::error::{MutterError, Result, SHELL_PATH, SHELL_SERVICE};

/// GNOME 主版本归类（决定双路径选择）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GnomeMajor {
    /// GNOME < 47：Eval 路径可用（默认开启）。
    Pre47,
    /// GNOME ≥ 47：Eval 默认禁用，走 Extension 路径。
    V47Plus,
}

/// GNOME Shell 版本信息。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GnomeVersion {
    /// 完整版本字符串（如 "47.0"）；探测失败时为 "unknown"。
    pub full: String,
    /// 主版本归类。
    pub major: GnomeMajor,
}

impl GnomeVersion {
    /// 是否为 GNOME 47+（Eval 受限边界）。
    pub fn is_47_plus(&self) -> bool {
        matches!(self.major, GnomeMajor::V47Plus)
    }

    /// 按版本归类选初始路径（§8.4 双路径选择）。
    pub fn preferred_path(&self) -> GnomeMajor {
        self.major
    }
}

/// 从 ShellVersion 字符串解析版本（"47.0"、"45.2" → major 归类）。
///
/// GNOME Shell 的版本号形如 `MAJOR.MINOR(.MICRO)?`，偶有 "40.alpha"
/// 这类后缀——取首个数字段为主版本，无数字前缀返回 None。
pub fn parse_shell_version(raw: &str) -> Option<GnomeVersion> {
    let token = raw.split_whitespace().next()?;
    let major: u32 = token.split('.').next()?.parse().ok()?;
    let major = if major >= 47 {
        GnomeMajor::V47Plus
    } else {
        GnomeMajor::Pre47
    };
    Some(GnomeVersion {
        full: token.to_string(),
        major,
    })
}

/// 通过 session bus 探测 GNOME Shell 版本。
///
/// 读 `org.gnome.Shell.ShellVersion` 属性；环境变量 `GNOME_SHELL_VERSION`
/// 仅在属性读取失败时作为兜底（测试注入用）。
pub async fn detect_version(conn: &Connection) -> Result<GnomeVersion> {
    #[zbus::proxy(
        default_service = "org.gnome.Shell",
        default_path = "/org/gnome/Shell",
        interface = "org.freedesktop.DBus.Properties"
    )]
    trait Properties {
        fn get(&self, interface: &str, name: &str) -> zbus::Result<zbus::zvariant::OwnedValue>;
    }

    let props = PropertiesProxy::new(conn)
        .await
        .map_err(|e| MutterError::Version(format!("{SHELL_SERVICE} unreachable: {e}")))?;
    match props.get(SHELL_SERVICE, "ShellVersion").await {
        Ok(v) => {
            let raw: String = v
                .try_into()
                .map_err(|e| MutterError::Version(format!("ShellVersion not a string: {e}")))?;
            parse_shell_version(&raw)
                .ok_or_else(|| MutterError::Version(format!("unrecognized ShellVersion `{raw}`")))
        }
        Err(e) => {
            // 属性不可达（服务未起 / 权限收紧）：环境变量兜底。
            if let Ok(raw) = std::env::var("GNOME_SHELL_VERSION") {
                return parse_shell_version(&raw).ok_or_else(|| {
                    MutterError::Version(format!("unrecognized GNOME_SHELL_VERSION `{raw}`"))
                });
            }
            Err(MutterError::Version(format!(
                "{SHELL_PATH} ShellVersion read failed: {e}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pre47_version() {
        let v = parse_shell_version("45.2").unwrap();
        assert_eq!(v.full, "45.2");
        assert!(!v.is_47_plus());
        assert!(matches!(v.preferred_path(), GnomeMajor::Pre47));
    }

    #[test]
    fn parses_47plus_version() {
        let v = parse_shell_version("47.0").unwrap();
        assert_eq!(v.full, "47.0");
        assert!(v.is_47_plus());
    }

    #[test]
    fn boundary_is_forty_seven() {
        assert!(!parse_shell_version("46.5").unwrap().is_47_plus());
        assert!(parse_shell_version("47").unwrap().is_47_plus());
        assert!(parse_shell_version("48.beta").unwrap().is_47_plus());
    }

    #[test]
    fn rejects_non_numeric() {
        assert!(parse_shell_version("alpha").is_none());
        assert!(parse_shell_version("").is_none());
    }

    struct TestBus {
        addr: String,
        child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for version tests");
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_address_line(stdout);
            Self { addr, child }
        }

        async fn connect(&self) -> Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("address parses")
                .build()
                .await
                .expect("connect to private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            // SAFETY: 存活子进程 PID；SIGTERM 让 dbus-daemon 自行清理 socket。
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            let _ = self.child.wait();
        }
    }

    fn read_address_line(stdout: std::process::ChildStdout) -> String {
        use std::io::Read as _;
        let mut reader = std::io::BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0u8; 1];
            match reader.read_exact(&mut buf) {
                Ok(()) => bytes.push(buf[0]),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("read dbus-daemon address: {e}"),
            }
            if buf[0] == b'\n' {
                break;
            }
        }
        let line = String::from_utf8(bytes).expect("address UTF-8");
        assert!(!line.is_empty(), "dbus-daemon printed no address");
        line.trim_end_matches('\n').to_string()
    }

    /// mock `org.gnome.Shell.ShellVersion` 只读属性。
    struct FakeShellVersion {
        version: String,
    }

    #[zbus::interface(name = "org.gnome.Shell")]
    impl FakeShellVersion {
        #[zbus(property)]
        fn shell_version(&self) -> String {
            self.version.clone()
        }
    }

    /// ShellVersion 属性类型不是字符串（malformed shell）。
    struct FakeNumericVersion;

    #[zbus::interface(name = "org.gnome.Shell")]
    impl FakeNumericVersion {
        #[zbus(property)]
        fn shell_version(&self) -> u32 {
            51
        }
    }

    async fn service_with<T>(bus: &TestBus, iface: T) -> Connection
    where
        T: zbus::object_server::Interface + Send + Sync + 'static,
    {
        let conn = bus.connect().await;
        conn.object_server()
            .at(SHELL_PATH, iface)
            .await
            .expect("register org.gnome.Shell object");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from(SHELL_SERVICE.to_string()).expect("bus name");
        conn.request_name(name).await.expect("claim service");
        conn
    }

    #[tokio::test]
    async fn detect_version_reads_shell_version_property() {
        let bus = TestBus::start().await;
        let service = service_with(
            &bus,
            FakeShellVersion {
                version: "45.2".into(),
            },
        )
        .await;
        let client = bus.connect().await;
        let version = detect_version(&client).await.expect("version");
        assert_eq!(version.full, "45.2");
        assert!(!version.is_47_plus());
        std::mem::forget(service);
    }

    #[tokio::test]
    async fn detect_version_classifies_47_plus() {
        let bus = TestBus::start().await;
        let service = service_with(
            &bus,
            FakeShellVersion {
                version: "51.1".into(),
            },
        )
        .await;
        let client = bus.connect().await;
        let version = detect_version(&client).await.expect("version");
        assert!(version.is_47_plus());
        assert_eq!(version.preferred_path(), GnomeMajor::V47Plus);
        std::mem::forget(service);
    }

    #[tokio::test]
    async fn detect_version_rejects_non_string_and_unrecognized_values() {
        let bus = TestBus::start().await;
        let service = service_with(&bus, FakeNumericVersion).await;
        let client = bus.connect().await;
        let err = detect_version(&client)
            .await
            .expect_err("non-string property");
        assert!(
            matches!(&err, MutterError::Version(m) if m.contains("not a string")),
            "{err:?}"
        );
        std::mem::forget(service);

        let bus2 = TestBus::start().await;
        let service2 = service_with(
            &bus2,
            FakeShellVersion {
                version: "garbage".into(),
            },
        )
        .await;
        let client2 = bus2.connect().await;
        let err = detect_version(&client2)
            .await
            .expect_err("unrecognized version");
        assert!(
            matches!(&err, MutterError::Version(m) if m.contains("unrecognized ShellVersion")),
            "{err:?}"
        );
        std::mem::forget(service2);
    }

    #[tokio::test]
    async fn detect_version_reports_unreachable_service() {
        // 环境变量兜底会改变结果；宿主导入 GNOME_SHELL_VERSION 时跳过本断言。
        if std::env::var_os("GNOME_SHELL_VERSION").is_some() {
            return;
        }
        let bus = TestBus::start().await;
        let client = bus.connect().await;
        let err = detect_version(&client).await.expect_err("no shell service");
        assert!(
            matches!(&err, MutterError::Version(m) if m.contains("ShellVersion read failed")),
            "{err:?}"
        );
    }
}
