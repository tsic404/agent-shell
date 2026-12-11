//! DePriorityRouter——DE 封装优先路由（设计文档 §21.4）。
//!
//! 统一规则：每个能力先探测 DE 专有 D-Bus 服务
//! （org.kde.* / org.deepin.dde.* / org.gnome.*），命中用 DE 封装实现，
//! 未命中回退公共组件实例（portal / freedesktop / 公共通用实例）。
//!
//! 本 crate 提供探测原语与电源域的路由；其余能力域（通知/外观/启动器）
//! 的 DE 封装在 `backends/{kde,dde,gnome}` 内按同一模式装配。

use agent_shell_core::error::{AgentShellError, Result};

/// DDE 20/25 双服务名（§21.36.1）：DDE25 主名 org.deepin.dde.*，
/// DDE20 以 com.deepin.daemon.* 为主、少量 org.deepin.dde.* 兼容存在；
/// 先探新名，失败退旧名。
pub const DDE_POWER_NAMES: [&str; 2] = ["org.deepin.dde.Power1", "com.deepin.daemon.Power"];

/// 探测 bus 上是否存在指定服务名（NameHasOwner）。
pub async fn service_exists(conn: &zbus::Connection, name: &str) -> Result<bool> {
    use zbus::fdo::DBusProxy;
    let dbus = DBusProxy::new(conn)
        .await
        .map_err(|e| AgentShellError::DBus(format!("DBusProxy: {e}")))?;
    let bus_name: zbus::names::BusName<'_> = name
        .try_into()
        .map_err(|e| AgentShellError::DBus(format!("bad bus name {name}: {e}")))?;
    dbus.name_has_owner(bus_name)
        .await
        .map_err(|e| AgentShellError::DBus(format!("NameHasOwner({name}): {e}")))
}

/// 双名探测：依次尝试候选服务名，返回第一个在 bus 上的名字。
pub async fn probe_first_existing(
    conn: &zbus::Connection,
    names: &[&str],
) -> Result<Option<String>> {
    for name in names {
        if service_exists(conn, name).await? {
            return Ok(Some((*name).to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestBus {
        addr: String,
        child: std::process::Child,
        _dir: tempfile::TempDir,
    }

    impl TestBus {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("bus");
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .arg(format!("--address=unix:path={}", socket.display()))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for router tests");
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

    #[test]
    fn dde_power_candidates_list_new_name_first() {
        assert_eq!(
            DDE_POWER_NAMES,
            ["org.deepin.dde.Power1", "com.deepin.daemon.Power"]
        );
    }

    #[tokio::test]
    async fn probe_prefers_first_registered_candidate() {
        let bus = TestBus::start();
        let conn = bus.connect().await;
        assert_eq!(
            service_exists(&conn, DDE_POWER_NAMES[0]).await.unwrap(),
            false
        );
        assert_eq!(
            probe_first_existing(&conn, &DDE_POWER_NAMES).await.unwrap(),
            None
        );

        claim(&conn, DDE_POWER_NAMES[1]).await;
        assert_eq!(
            probe_first_existing(&conn, &DDE_POWER_NAMES).await.unwrap(),
            Some(DDE_POWER_NAMES[1].to_string()),
            "legacy name alone must still be found"
        );

        claim(&conn, DDE_POWER_NAMES[0]).await;
        assert_eq!(
            probe_first_existing(&conn, &DDE_POWER_NAMES).await.unwrap(),
            Some(DDE_POWER_NAMES[0].to_string()),
            "new name wins when both exist"
        );
        assert!(service_exists(&conn, DDE_POWER_NAMES[0]).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_bus_name_is_reported_as_dbus_error() {
        let bus = TestBus::start();
        let conn = bus.connect().await;
        let err = service_exists(&conn, "not a bus name").await.unwrap_err();
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("bad bus name"), "{err}");
    }
}
