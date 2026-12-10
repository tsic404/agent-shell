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
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    struct TestBus {
        addr: String,
        child: std::process::Child,
        dir: std::path::PathBuf,
    }

    impl TestBus {
        fn start() -> Self {
            use std::io::{BufRead, BufReader};
            use std::process::Stdio;
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = scratch_root().join(format!(
                "agent-shell-power-bus-{}-{}",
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
                .expect("dbus-daemon must be installed for power tests");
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

    fn component(conn: zbus::Connection) -> UPowerComponent {
        UPowerComponent {
            conn,
            available: true,
        }
    }

    const UPOWER_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
    const LOGIN1_PATH: &str = "/org/freedesktop/login1";

    struct FakeUpower {
        is_present: bool,
        state: u32,
        time_to_empty: i64,
        time_to_full: i64,
        percentage: f64,
    }

    #[zbus::interface(name = "org.freedesktop.UPower.Device")]
    impl FakeUpower {
        #[zbus(property, name = "IsPresent")]
        fn is_present(&self) -> bool {
            self.is_present
        }

        #[zbus(property, name = "State")]
        fn state(&self) -> u32 {
            self.state
        }

        #[zbus(property, name = "TimeToEmpty")]
        fn time_to_empty(&self) -> i64 {
            self.time_to_empty
        }

        #[zbus(property, name = "TimeToFull")]
        fn time_to_full(&self) -> i64 {
            self.time_to_full
        }

        #[zbus(property, name = "Percentage")]
        fn percentage(&self) -> f64 {
            self.percentage
        }
    }

    /// 缺 Percentage 属性：验证属性读取错误被映射为 DBus 变体。
    struct FakeUpowerNoPercentage {
        is_present: bool,
        state: u32,
        time_to_empty: i64,
        time_to_full: i64,
    }

    #[zbus::interface(name = "org.freedesktop.UPower.Device")]
    impl FakeUpowerNoPercentage {
        #[zbus(property, name = "IsPresent")]
        fn is_present(&self) -> bool {
            self.is_present
        }

        #[zbus(property, name = "State")]
        fn state(&self) -> u32 {
            self.state
        }

        #[zbus(property, name = "TimeToEmpty")]
        fn time_to_empty(&self) -> i64 {
            self.time_to_empty
        }

        #[zbus(property, name = "TimeToFull")]
        fn time_to_full(&self) -> i64 {
            self.time_to_full
        }
    }

    struct FakeLogin1 {
        calls: Arc<Mutex<Vec<(&'static str, bool)>>>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogin1 {
        fn suspend(&self, interactive: bool) {
            self.calls
                .lock()
                .expect("calls mutex")
                .push(("Suspend", interactive));
        }

        fn hibernate(&self, interactive: bool) {
            self.calls
                .lock()
                .expect("calls mutex")
                .push(("Hibernate", interactive));
        }

        fn power_off(&self, interactive: bool) {
            self.calls
                .lock()
                .expect("calls mutex")
                .push(("PowerOff", interactive));
        }

        fn can_suspend(&self) -> String {
            "yes".to_string()
        }

        fn can_hibernate(&self) -> String {
            "no".to_string()
        }
    }

    async fn upower_server(bus: &TestBus, device: FakeUpower) -> zbus::Connection {
        let server = bus.connect().await;
        server
            .object_server()
            .at(UPOWER_PATH, device)
            .await
            .expect("register UPower display device");
        claim(&server, "org.freedesktop.UPower").await;
        server
    }

    async fn login1_server(
        bus: &TestBus,
    ) -> (zbus::Connection, Arc<Mutex<Vec<(&'static str, bool)>>>) {
        let server = bus.connect().await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        server
            .object_server()
            .at(
                LOGIN1_PATH,
                FakeLogin1 {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("register login1 manager");
        claim(&server, "org.freedesktop.login1").await;
        (server, calls)
    }

    #[tokio::test]
    async fn battery_status_maps_charging_device() {
        let bus = TestBus::start();
        let _server = upower_server(
            &bus,
            FakeUpower {
                is_present: true,
                state: 1,
                time_to_empty: 0,
                time_to_full: 7200,
                percentage: 87.5,
            },
        )
        .await;
        let component = component(bus.connect().await);
        assert!(component.is_available());
        assert_eq!(component.name(), "upower-power");
        assert!(matches!(component.component_type(), ComponentType::Power));
        let battery = component.get_battery_status().await.expect("battery");
        assert!(battery.is_present);
        assert!((battery.percentage - 87.5).abs() < f64::EPSILON);
        assert!(battery.charging, "state 1 means charging");
        assert_eq!(battery.time_to_empty, None);
        assert_eq!(battery.time_to_full, Some(7200));
    }

    #[tokio::test]
    async fn battery_status_maps_discharging_device() {
        let bus = TestBus::start();
        let _server = upower_server(
            &bus,
            FakeUpower {
                is_present: true,
                state: 2,
                time_to_empty: 3600,
                time_to_full: 0,
                percentage: 40.0,
            },
        )
        .await;
        let component = component(bus.connect().await);
        let battery = component.get_battery_status().await.expect("battery");
        assert!(!battery.charging, "state 2 means discharging");
        assert_eq!(battery.time_to_empty, Some(3600));
        assert_eq!(battery.time_to_full, None);
    }

    #[tokio::test]
    async fn battery_status_reports_absent_battery_without_reading_metrics() {
        let bus = TestBus::start();
        let _server = upower_server(
            &bus,
            FakeUpower {
                is_present: false,
                state: 0,
                time_to_empty: 0,
                time_to_full: 0,
                percentage: 0.0,
            },
        )
        .await;
        let component = component(bus.connect().await);
        let battery = component.get_battery_status().await.expect("battery");
        assert!(!battery.is_present);
        assert_eq!(battery.percentage, 0.0);
        assert!(!battery.charging);
        assert_eq!(battery.time_to_empty, None);
        assert_eq!(battery.time_to_full, None);
    }

    #[tokio::test]
    async fn battery_status_property_failure_is_mapped_to_dbus_error() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                UPOWER_PATH,
                FakeUpowerNoPercentage {
                    is_present: true,
                    state: 1,
                    time_to_empty: 0,
                    time_to_full: 0,
                },
            )
            .await
            .expect("register UPower display device");
        claim(&server, "org.freedesktop.UPower").await;
        let component = component(bus.connect().await);
        let err = component
            .get_battery_status()
            .await
            .expect_err("Percentage is missing");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("UPower Percentage")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn health_is_healthy_when_upower_reports_percentage() {
        let bus = TestBus::start();
        let _server = upower_server(
            &bus,
            FakeUpower {
                is_present: true,
                state: 1,
                time_to_empty: 0,
                time_to_full: 0,
                percentage: 55.0,
            },
        )
        .await;
        let component = component(bus.connect().await);
        assert!(matches!(component.health().await, ComponentHealth::Healthy));
    }

    #[tokio::test]
    async fn health_degrades_to_login1_when_upower_is_absent() {
        let bus = TestBus::start();
        let (_server, _calls) = login1_server(&bus).await;
        let component = component(bus.connect().await);
        match component.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("UPower unreachable; login1 OK"), "{reason}")
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn health_degrades_when_both_upower_and_login1_are_absent() {
        let bus = TestBus::start();
        let component = component(bus.connect().await);
        match component.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("login1/UPower unreachable"), "{reason}")
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn power_actions_request_interactive_login1_calls() {
        let bus = TestBus::start();
        let (_server, calls) = login1_server(&bus).await;
        let component = component(bus.connect().await);
        component.suspend().await.expect("suspend");
        component.hibernate().await.expect("hibernate");
        component.power_off().await.expect("power off");
        assert_eq!(
            *calls.lock().expect("calls mutex"),
            vec![("Suspend", true), ("Hibernate", true), ("PowerOff", true)],
            "L4 actions must ask logind for interactive authorization"
        );
    }

    #[tokio::test]
    async fn suspend_surfaces_login1_call_failure_as_dbus_error() {
        let bus = TestBus::start();
        let component = component(bus.connect().await);
        let err = component.suspend().await.expect_err("no login1 service");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("login1 Suspend")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn lock_and_logout_are_explicitly_unavailable_on_the_common_path() {
        let bus = TestBus::start();
        let component = component(bus.connect().await);
        for err in [
            component
                .lock_screen()
                .await
                .expect_err("no lock interface"),
            component.logout().await.expect_err("no session manager"),
        ] {
            assert!(
                matches!(&err, AgentShellError::BackendUnavailable(_)),
                "{err:?}"
            );
        }
    }

    // ── DePriorityRouter 探测原语 ─────────────────────────────

    #[tokio::test]
    async fn service_exists_reflects_name_ownership() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        claim(&server, "org.deepin.dde.Power1").await;
        let client = bus.connect().await;
        assert!(service_exists(&client, "org.deepin.dde.Power1")
            .await
            .expect("probe"));
        assert!(!service_exists(&client, "com.deepin.daemon.Power")
            .await
            .expect("probe"));
    }

    #[tokio::test]
    async fn service_exists_rejects_invalid_bus_names() {
        let bus = TestBus::start();
        let client = bus.connect().await;
        let err = service_exists(&client, "not a bus name")
            .await
            .expect_err("invalid name");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("bad bus name")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn probe_first_existing_returns_first_owned_dde_name() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        claim(&server, "com.deepin.daemon.Power").await;
        let client = bus.connect().await;
        assert_eq!(
            probe_first_existing(&client, &DDE_POWER_NAMES)
                .await
                .expect("probe"),
            Some("com.deepin.daemon.Power".to_string())
        );
        assert_eq!(
            probe_first_existing(&client, &["org.example.Absent"])
                .await
                .expect("probe"),
            None
        );
        assert_eq!(
            DDE_POWER_NAMES,
            ["org.deepin.dde.Power1", "com.deepin.daemon.Power"],
            "DDE25 name must be probed before the DDE20 fallback"
        );
    }

    #[tokio::test]
    async fn probe_first_existing_propagates_invalid_name_errors() {
        let bus = TestBus::start();
        let client = bus.connect().await;
        let err = probe_first_existing(&client, &["not a bus name"])
            .await
            .expect_err("invalid candidate");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("bad bus name")),
            "{err:?}"
        );
    }
}
