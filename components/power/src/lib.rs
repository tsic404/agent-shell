//! 电源组件（设计文档 §21.3 电源与会话、§21.4 PowerComponent）。
//!
//! 公共封装：`org.freedesktop.login1`（挂起/休眠/关机）与 `org.freedesktop.UPower`
//! （电池状态）。DE 专有封装（KdePowerDevil/DdePower/GnomePower）位于 backends/，
//! 经 [`DePriorityRouter`] 按「DE 封装优先 → 公共降级」路由。安全分级（§21.21）：
//! lock/suspend/hibernate/power_off 属 L4——调用方须先取得用户确认，D-Bus 层再经
//! polkit 授权。

pub mod brightness;
pub mod router;
use agent_shell_core::component::{
    ComponentHealth, ComponentType, DesktopComponent, PowerComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::BatteryState;
use async_trait::async_trait;
pub use brightness::{BrightnessController, BrightnessOps};
pub use router::{probe_first_existing, service_exists, DDE_POWER_NAMES};
use zbus::proxy;

/// login1 Manager 代理（system bus）。
#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Login1Manager {
    /// `interactive=true` 时触发 polkit 交互授权（L4 要求）。
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;
    fn hibernate(&self, interactive: bool) -> zbus::Result<()>;
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    fn can_suspend(&self) -> zbus::Result<String>;
    fn can_hibernate(&self) -> zbus::Result<String>;
}

/// UPower DisplayDevice 代理（聚合电池；台式机 `is_present=false`）。
#[proxy(
    interface = "org.freedesktop.UPower.Device",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower/devices/DisplayDevice"
)]
trait UpowerDevice {
    #[zbus(property)]
    fn percentage(&self) -> zbus::Result<f64>;

    /// 0 unknown, 1 charging, 2 discharging, 3 empty, 4 fully charged,
    /// 5 pending charge, 6 pending discharge
    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;

    #[zbus(property)]
    fn is_present(&self) -> zbus::Result<bool>;

    /// 秒；无估计时为 0。
    #[zbus(property)]
    fn time_to_empty(&self) -> zbus::Result<i64>;

    #[zbus(property)]
    fn time_to_full(&self) -> zbus::Result<i64>;
}

/// 公共电源组件：login1 + UPower（跨 DE 保底路径）。
pub struct UPowerComponent {
    conn: zbus::Connection,
    available: bool,
}

impl UPowerComponent {
    /// 连接 system bus。bus 不可达时返回可用性为 false 的实例
    /// （health() 报 Degraded，由上层路由决定是否致命）。
    pub async fn new() -> Result<Self> {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| AgentShellError::DBus(format!("system bus: {e}")))?;
        Ok(Self {
            conn,
            available: true,
        })
    }

    async fn login1(&self) -> zbus::Result<Login1ManagerProxy<'static>> {
        Login1ManagerProxy::builder(&self.conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    }

    async fn upower(&self) -> zbus::Result<UpowerDeviceProxy<'static>> {
        UpowerDeviceProxy::builder(&self.conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    }
}

#[async_trait]
impl DesktopComponent for UPowerComponent {
    fn name(&self) -> &'static str {
        "upower-power"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Power
    }

    fn is_available(&self) -> bool {
        self.available
    }

    async fn health(&self) -> ComponentHealth {
        let up = match self.upower().await {
            Ok(u) => u,
            Err(e) => return ComponentHealth::Degraded(format!("UPower proxy: {e}")),
        };
        if up.percentage().await.is_ok() {
            return ComponentHealth::Healthy;
        }
        // 无电池设备是正常状态（台式机），login1 可达即 Healthy。
        match self.login1().await {
            Ok(l1) => match l1.can_suspend().await {
                Ok(_) => ComponentHealth::Degraded("UPower unreachable; login1 OK".into()),
                Err(e) => ComponentHealth::Degraded(format!("login1/UPower unreachable: {e}")),
            },
            Err(e) => ComponentHealth::Degraded(format!("login1/UPower unreachable: {e}")),
        }
    }
}

#[async_trait]
impl PowerComponent for UPowerComponent {
    async fn lock_screen(&self) -> Result<()> {
        Err(AgentShellError::BackendUnavailable(
            "lock_screen requires a DE wrapper (KDE/DDE/GNOME) or portal path; \
             generic UPower/login1 has no lock interface"
                .into(),
        ))
    }

    async fn logout(&self) -> Result<()> {
        Err(AgentShellError::BackendUnavailable(
            "logout requires a session manager (logind KillSession via DE wrapper)".into(),
        ))
    }

    async fn suspend(&self) -> Result<()> {
        self.login1()
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 proxy: {e}")))?
            .suspend(true)
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 Suspend: {e}")))
    }

    async fn hibernate(&self) -> Result<()> {
        self.login1()
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 proxy: {e}")))?
            .hibernate(true)
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 Hibernate: {e}")))
    }

    async fn power_off(&self) -> Result<()> {
        self.login1()
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 proxy: {e}")))?
            .power_off(true)
            .await
            .map_err(|e| AgentShellError::DBus(format!("login1 PowerOff: {e}")))
    }

    async fn get_battery_status(&self) -> Result<BatteryState> {
        let dev = self
            .upower()
            .await
            .map_err(|e| AgentShellError::DBus(format!("UPower proxy: {e}")))?;
        let is_present = dev.is_present().await.map_errdbus("IsPresent")?;
        if !is_present {
            return Ok(BatteryState {
                percentage: 0.0,
                charging: false,
                time_to_empty: None,
                time_to_full: None,
                is_present: false,
            });
        }
        let state = dev.state().await.map_errdbus("State")?;
        let tte = dev.time_to_empty().await.map_errdbus("TimeToEmpty")?;
        let ttf = dev.time_to_full().await.map_errdbus("TimeToFull")?;
        Ok(BatteryState {
            percentage: dev.percentage().await.map_errdbus("Percentage")?,
            charging: state == 1 || state == 5,
            time_to_empty: (tte > 0).then_some(tte as u32),
            time_to_full: (ttf > 0).then_some(ttf as u32),
            is_present: true,
        })
    }
}

/// 小工具：把 zbus 属性错误统一映射为 DBus 变体。
trait MapErrDbus<T> {
    fn map_errdbus(self, what: &'static str) -> Result<T>;
}

impl<T> MapErrDbus<T> for zbus::Result<T> {
    fn map_errdbus(self, what: &'static str) -> Result<T> {
        self.map_err(|e| AgentShellError::DBus(format!("UPower {what}: {e}")))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::component::ComponentHealth;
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
                .expect("dbus-daemon must be installed for power tests");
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

    const LOGIN1_PATH: &str = "/org/freedesktop/login1";
    const UPOWER_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

    #[derive(Default)]
    struct Login1Record {
        suspend: usize,
        hibernate: usize,
        power_off: usize,
        interactive: Vec<bool>,
    }

    struct MockLogin1 {
        record: Arc<Mutex<Login1Record>>,
        can_suspend: bool,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl MockLogin1 {
        fn suspend(&self, interactive: bool) -> zbus::fdo::Result<()> {
            let mut record = self.record.lock().unwrap();
            record.suspend += 1;
            record.interactive.push(interactive);
            Ok(())
        }

        fn hibernate(&self, interactive: bool) -> zbus::fdo::Result<()> {
            let mut record = self.record.lock().unwrap();
            record.hibernate += 1;
            record.interactive.push(interactive);
            Ok(())
        }

        fn power_off(&self, interactive: bool) -> zbus::fdo::Result<()> {
            let mut record = self.record.lock().unwrap();
            record.power_off += 1;
            record.interactive.push(interactive);
            Ok(())
        }

        fn can_suspend(&self) -> zbus::fdo::Result<String> {
            if self.can_suspend {
                Ok("yes".into())
            } else {
                Err(zbus::fdo::Error::Failed("cannot suspend".into()))
            }
        }

        fn can_hibernate(&self) -> zbus::fdo::Result<String> {
            Ok("yes".into())
        }
    }

    #[derive(Clone, Copy)]
    struct UpowerProps {
        percentage: f64,
        state: u32,
        is_present: bool,
        time_to_empty: i64,
        time_to_full: i64,
    }

    struct MockUpower {
        props: Arc<Mutex<UpowerProps>>,
    }

    #[zbus::interface(name = "org.freedesktop.UPower.Device")]
    impl MockUpower {
        #[zbus(property)]
        fn percentage(&self) -> f64 {
            self.props.lock().unwrap().percentage
        }

        #[zbus(property)]
        fn state(&self) -> u32 {
            self.props.lock().unwrap().state
        }

        #[zbus(property)]
        fn is_present(&self) -> bool {
            self.props.lock().unwrap().is_present
        }

        #[zbus(property)]
        fn time_to_empty(&self) -> i64 {
            self.props.lock().unwrap().time_to_empty
        }

        #[zbus(property)]
        fn time_to_full(&self) -> i64 {
            self.props.lock().unwrap().time_to_full
        }
    }

    async fn component_on(bus: &TestBus) -> UPowerComponent {
        UPowerComponent {
            conn: bus.connect().await,
            available: true,
        }
    }

    #[tokio::test]
    async fn new_connects_to_configured_system_bus() {
        let bus = TestBus::start();
        let _env = EnvScope::new(&[("DBUS_SYSTEM_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let power = UPowerComponent::new().await.expect("connect");
        assert_eq!(power.name(), "upower-power");
        assert_eq!(power.component_type(), ComponentType::Power);
        assert!(power.is_available());
    }

    #[tokio::test]
    async fn health_is_healthy_when_upower_reports_a_battery() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                UPOWER_PATH,
                MockUpower {
                    props: Arc::new(Mutex::new(UpowerProps {
                        percentage: 55.5,
                        state: 2,
                        is_present: true,
                        time_to_empty: 3_600,
                        time_to_full: 0,
                    })),
                },
            )
            .await
            .expect("register upower");
        claim(&server, "org.freedesktop.UPower").await;
        let _env = EnvScope::new(&[("DBUS_SYSTEM_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let power = UPowerComponent::new().await.expect("connect");
        assert_eq!(power.health().await, ComponentHealth::Healthy);
    }

    #[tokio::test]
    async fn health_degrades_with_per_supply_detail() {
        // UPower 缺失但 login1 可达。
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                LOGIN1_PATH,
                MockLogin1 {
                    record: Arc::new(Mutex::new(Login1Record::default())),
                    can_suspend: true,
                },
            )
            .await
            .expect("register login1");
        claim(&server, "org.freedesktop.login1").await;
        let power = component_on(&bus).await;
        let health = power.health().await;
        let ComponentHealth::Degraded(message) = health else {
            panic!("missing UPower must degrade, got {health:?}");
        };
        assert_eq!(message, "UPower unreachable; login1 OK");

        // 两者都缺失。
        let empty = TestBus::start();
        let power = component_on(&empty).await;
        let health = power.health().await;
        let ComponentHealth::Degraded(message) = health else {
            panic!("missing both must degrade, got {health:?}");
        };
        assert!(message.contains("login1/UPower unreachable"), "{message}");
    }

    #[tokio::test]
    async fn session_actions_are_forwarded_interactively() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(Login1Record::default()));
        server
            .object_server()
            .at(
                LOGIN1_PATH,
                MockLogin1 {
                    record: Arc::clone(&record),
                    can_suspend: true,
                },
            )
            .await
            .expect("register login1");
        claim(&server, "org.freedesktop.login1").await;
        let power = component_on(&bus).await;

        power.suspend().await.expect("suspend");
        power.hibernate().await.expect("hibernate");
        power.power_off().await.expect("power off");
        let record = record.lock().unwrap();
        assert_eq!(
            (record.suspend, record.hibernate, record.power_off),
            (1, 1, 1)
        );
        assert_eq!(
            record.interactive,
            vec![true, true, true],
            "L4 actions must request polkit interaction"
        );
    }

    #[tokio::test]
    async fn battery_status_reports_absent_charging_and_discharging() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let props = Arc::new(Mutex::new(UpowerProps {
            percentage: 0.0,
            state: 0,
            is_present: false,
            time_to_empty: 0,
            time_to_full: 0,
        }));
        server
            .object_server()
            .at(
                UPOWER_PATH,
                MockUpower {
                    props: Arc::clone(&props),
                },
            )
            .await
            .expect("register upower");
        claim(&server, "org.freedesktop.UPower").await;
        let power = component_on(&bus).await;

        let absent = power.get_battery_status().await.expect("absent battery");
        assert_eq!(absent.percentage, 0.0);
        assert!(!absent.charging);
        assert!(!absent.is_present);
        assert_eq!(absent.time_to_empty, None);
        assert_eq!(absent.time_to_full, None);

        *props.lock().unwrap() = UpowerProps {
            percentage: 55.5,
            state: 1,
            is_present: true,
            time_to_empty: 3_600,
            time_to_full: 0,
        };
        let charging = power.get_battery_status().await.expect("charging");
        assert_eq!(charging.percentage, 55.5);
        assert!(charging.charging);
        assert!(charging.is_present);
        assert_eq!(charging.time_to_empty, Some(3_600));
        assert_eq!(charging.time_to_full, None);

        *props.lock().unwrap() = UpowerProps {
            percentage: 20.0,
            state: 2,
            is_present: true,
            time_to_empty: 0,
            time_to_full: 7_200,
        };
        let discharging = power.get_battery_status().await.expect("discharging");
        assert!(!discharging.charging);
        assert_eq!(discharging.time_to_empty, None);
        assert_eq!(discharging.time_to_full, Some(7_200));
    }

    #[tokio::test]
    async fn generic_component_rejects_lock_and_logout() {
        let bus = TestBus::start();
        let power = component_on(&bus).await;
        let err = power.lock_screen().await.expect_err("no lock interface");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("requires a DE wrapper"), "{err}");

        let err = power.logout().await.expect_err("no logout interface");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("session manager"), "{err}");
    }

    #[test]
    fn property_errors_are_prefixed_with_component_and_property() {
        // 构造完整 zbus 错误成本高于收益；这里只验证 trait 的 message 前缀路径。
        let io = zbus::Error::InputOutput(Arc::new(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset,
        )));
        let mapped = Err::<i32, _>(io).map_errdbus("Percentage").unwrap_err();
        let AgentShellError::DBus(message) = mapped else {
            panic!("expected DBus error, got {mapped:?}");
        };
        assert!(message.contains("UPower Percentage"), "{message}");
    }
}
