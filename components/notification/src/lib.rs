//! 通知组件（设计文档 §21.3 通知、§21.4 NotificationComponent）。
//!
//! 降级链：DE 封装（backends/，如 KdeNotification）→
//! `org.freedesktop.Notifications`（session bus 标准规范，KDE/GNOME/DDE 均实现）
//! → portal `org.freedesktop.portal.Notification`。
//!
//! Hyprland 的 xdg-desktop-portal-hyprland 不支持 Notification portal（§3.5.3），
//! 因此公共兜底是 freedesktop Notifications 而非 portal。

use agent_shell_core::component::{
    ComponentHealth, ComponentType, DesktopComponent, NotificationComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::{NotificationSpec, NotificationUrgency};
use async_trait::async_trait;
use zbus::proxy;

const OWNER_NAME: &str = "org.freedesktop.Notifications";
const PORTAL_OWNER: &str = "org.freedesktop.portal.Desktop";

/// org.freedesktop.Notifications 标准代理。
#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait FreedesktopNotifications {
    /// 返回通知 id；`replaces_id > 0` 时替换既有通知。
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<&str>,
        hints: std::collections::HashMap<&str, zbus::zvariant::Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    fn close_notification(&self, id: u32) -> zbus::Result<()>;
}

fn urgency_value(urgency: NotificationUrgency) -> u8 {
    match urgency {
        NotificationUrgency::Low => 0,
        NotificationUrgency::Normal => 1,
        // Critical 不被自动超时吞掉：urgency=2 且 timeout=0（常驻）。
        NotificationUrgency::Critical => 2,
    }
}

/// 组装 Notify 调用的 hints 表（urgency；动作经 actions 数组传递）。
fn build_hints(
    spec: &NotificationSpec,
) -> std::collections::HashMap<&'static str, zbus::zvariant::Value<'static>> {
    let mut hints = std::collections::HashMap::new();
    hints.insert(
        "urgency",
        zbus::zvariant::Value::from(urgency_value(spec.urgency)),
    );
    // desktop-entry 标识通知来源应用，与是否有动作无关——总是设置。
    hints.insert("desktop-entry", zbus::zvariant::Value::from("agent-shell"));
    hints
}

fn actions_flat(spec: &NotificationSpec) -> Vec<String> {
    let mut flat = Vec::with_capacity(spec.actions.len() * 2);
    for (key, label) in &spec.actions {
        flat.push(key.clone());
        flat.push(label.clone());
    }
    flat
}

/// freedesktop 标准通知组件（session bus 公共路径）。
pub struct FreedesktopNotification {
    conn: zbus::Connection,
    available: bool,
}

impl FreedesktopNotification {
    pub async fn new() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus: {e}")))?;
        Ok(Self {
            conn,
            available: true,
        })
    }

    async fn proxy(&self) -> Result<FreedesktopNotificationsProxy<'static>> {
        FreedesktopNotificationsProxy::builder(&self.conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|e| AgentShellError::DBus(format!("Notifications proxy: {e}")))
    }

    fn map<T>(r: zbus::Result<T>, what: &'static str) -> Result<T> {
        r.map_err(|e| AgentShellError::DBus(format!("Notifications {what}: {e}")))
    }
}

#[async_trait]
impl DesktopComponent for FreedesktopNotification {
    fn name(&self) -> &'static str {
        "freedesktop-notification"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Notification
    }

    fn is_available(&self) -> bool {
        self.available
    }

    async fn health(&self) -> ComponentHealth {
        use zbus::fdo::DBusProxy;
        match DBusProxy::new(&self.conn).await {
            Ok(dbus) => match dbus.name_has_owner(OWNER_NAME.try_into().unwrap()).await {
                Ok(true) => ComponentHealth::Healthy,
                Ok(false) => {
                    ComponentHealth::Degraded("no org.freedesktop.Notifications owner".into())
                }
                Err(e) => ComponentHealth::Degraded(format!("{e}")),
            },
            Err(e) => ComponentHealth::Degraded(format!("{e}")),
        }
    }
}

#[async_trait]
impl NotificationComponent for FreedesktopNotification {
    async fn send_notification(&self, notif: &NotificationSpec) -> Result<u32> {
        let actions = actions_flat(notif);
        let action_refs: Vec<&str> = actions.iter().map(String::as_str).collect();
        let hints = build_hints(notif);
        // Critical 常驻（0 = 不超时）；其余用 spec 超时或 -1（服务默认）。
        let timeout = if notif.urgency == NotificationUrgency::Critical {
            0
        } else {
            notif.timeout_ms.unwrap_or(-1)
        };
        Self::map(
            self.proxy()
                .await?
                .notify(
                    "agent-shell",
                    0,
                    notif.icon.as_deref().unwrap_or("dialog-information"),
                    &notif.summary,
                    notif.body.as_deref().unwrap_or(""),
                    action_refs,
                    hints,
                    timeout,
                )
                .await,
            "Notify",
        )
    }

    async fn close_notification(&self, id: u32) -> Result<()> {
        Self::map(
            self.proxy().await?.close_notification(id).await,
            "CloseNotification",
        )
    }
}

/// portal 通知降级（org.freedesktop.portal.Notification）。
///
/// 注意 portal AddNotification 的 id 由调用方指定（string id），返回值语义与
/// freedesktop 规范的递增 uint 不同——此处用内部计数器映射为 u32。
pub struct PortalNotification {
    conn: zbus::Connection,
    counter: std::sync::atomic::AtomicU32,
    available: bool,
}

impl PortalNotification {
    pub async fn new() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus: {e}")))?;
        Ok(Self {
            conn,
            counter: std::sync::atomic::AtomicU32::new(1),
            available: true,
        })
    }

    async fn portal(&self) -> Result<zbus::Proxy<'_>> {
        zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Notification",
        )
        .await
        .map_err(|e| AgentShellError::DBus(format!("portal Notification proxy: {e}")))
    }

    fn spec_to_portal_body(notif: &NotificationSpec) -> zbus::zvariant::Value<'static> {
        use zbus::zvariant::Value;
        let mut fields: std::collections::HashMap<String, Value<'static>> =
            std::collections::HashMap::new();
        fields.insert("title".into(), Value::from(notif.summary.clone()));
        if let Some(body) = &notif.body {
            fields.insert("body".into(), Value::from(body.clone()));
        }
        fields.insert(
            "priority".into(),
            Value::from(match notif.urgency {
                NotificationUrgency::Low => "low".to_string(),
                NotificationUrgency::Normal => "normal".to_string(),
                NotificationUrgency::Critical => "urgent".to_string(),
            }),
        );
        Value::from(fields)
    }
}

#[async_trait]
impl DesktopComponent for PortalNotification {
    fn name(&self) -> &'static str {
        "portal-notification"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Notification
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
        match dbus.name_has_owner(PORTAL_OWNER.try_into().unwrap()).await {
            Ok(true) => ComponentHealth::Healthy,
            Ok(false) => ComponentHealth::Unavailable,
            Err(e) => ComponentHealth::Degraded(format!("{e}")),
        }
    }
}

#[async_trait]
impl NotificationComponent for PortalNotification {
    async fn send_notification(&self, notif: &NotificationSpec) -> Result<u32> {
        let id = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let portal_id = format!("agent-shell-{id}");
        let body = Self::spec_to_portal_body(notif);
        let portal = self.portal().await?;
        let arg: (&str, zbus::zvariant::Value) = (portal_id.as_str(), body);
        let _reply: () = portal
            .call("AddNotification", &arg)
            .await
            .map_err(|e| AgentShellError::DBus(format!("AddNotification: {e}")))?;
        Ok(id)
    }

    async fn close_notification(&self, id: u32) -> Result<()> {
        let portal = self.portal().await?;
        let pid = format!("agent-shell-{id}");
        let arg: (&str,) = (pid.as_str(),);
        let _reply: () = portal
            .call("RemoveNotification", &arg)
            .await
            .map_err(|e| AgentShellError::DBus(format!("RemoveNotification: {e}")))?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::services::NotificationUrgency;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn spec(urgency: NotificationUrgency) -> NotificationSpec {
        NotificationSpec {
            summary: "Build finished".into(),
            body: Some("all green".into()),
            urgency,
            icon: Some("dialog-information".into()),
            timeout_ms: Some(5_000),
            actions: vec![("default".into(), "Open".into())],
        }
    }

    #[test]
    fn urgency_values_match_freedesktop_spec() {
        assert_eq!(urgency_value(NotificationUrgency::Low), 0);
        assert_eq!(urgency_value(NotificationUrgency::Normal), 1);
        assert_eq!(urgency_value(NotificationUrgency::Critical), 2);
    }

    fn portal_fields(spec: &NotificationSpec) -> (String, Option<String>, String) {
        let body = PortalNotification::spec_to_portal_body(spec);
        let inner = match body {
            zbus::zvariant::Value::Value(inner) => *inner,
            other => other,
        };
        let zbus::zvariant::Value::Dict(dict) = inner else {
            panic!("portal body must contain a dict");
        };
        let mut title = None;
        let mut body_text = None;
        let mut priority = None;
        for (key, value) in dict {
            let key = match key {
                zbus::zvariant::Value::Str(text) => text.to_string(),
                other => panic!("non-string key {other:?}"),
            };
            let value = match value {
                zbus::zvariant::Value::Str(text) => text.to_string(),
                zbus::zvariant::Value::Value(inner) => match *inner {
                    zbus::zvariant::Value::Str(text) => text.to_string(),
                    other => panic!("non-string value for {key}: {other:?}"),
                },
                other => panic!("non-string value for {key}: {other:?}"),
            };
            match key.as_str() {
                "title" => title = Some(value),
                "body" => body_text = Some(value),
                "priority" => priority = Some(value),
                _ => {}
            }
        }
        (
            title.expect("title"),
            body_text,
            priority.expect("priority"),
        )
    }

    #[test]
    fn build_hints_carries_urgency_and_desktop_entry() {
        for (urgency, expected) in [
            (NotificationUrgency::Low, 0u8),
            (NotificationUrgency::Normal, 1),
            (NotificationUrgency::Critical, 2),
        ] {
            let hints = build_hints(&spec(urgency));
            assert_eq!(
                hints["urgency"].downcast_ref::<u8>().ok(),
                Some(expected),
                "urgency hint for {urgency:?}"
            );
            assert_eq!(
                hints["desktop-entry"]
                    .downcast_ref::<String>()
                    .ok()
                    .as_deref(),
                Some("agent-shell")
            );
        }
    }

    #[test]
    fn actions_flat_pairs_each_key_with_its_label() {
        assert_eq!(
            actions_flat(&spec(NotificationUrgency::Normal)),
            vec!["default".to_string(), "Open".to_string()]
        );
        let mut empty = spec(NotificationUrgency::Normal);
        empty.actions.clear();
        assert!(actions_flat(&empty).is_empty());
    }

    #[test]
    fn portal_body_maps_title_body_and_priority() {
        let (title, body, priority) = portal_fields(&spec(NotificationUrgency::Critical));
        assert_eq!(title, "Build finished");
        assert_eq!(body.as_deref(), Some("all green"));
        assert_eq!(priority, "urgent");

        let (_, _, low_priority) = portal_fields(&spec(NotificationUrgency::Low));
        assert_eq!(low_priority, "low");

        let mut no_body = spec(NotificationUrgency::Normal);
        no_body.body = None;
        let (title, body, priority) = portal_fields(&no_body);
        assert_eq!(title, "Build finished");
        assert_eq!(body, None);
        assert_eq!(priority, "normal");
    }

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

    /// 私有 session bus：socket 随临时目录清理，daemon 退出不残留文件。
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
                .expect("dbus-daemon must be installed for notification tests");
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

    #[derive(Default)]
    struct NotifyCall {
        app_name: String,
        replaces_id: u32,
        icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        urgency: Option<u8>,
        desktop_entry: Option<String>,
        timeout: i32,
    }

    #[derive(Default)]
    struct NotifyRecord {
        calls: Vec<NotifyCall>,
        closed: Vec<u32>,
        fail: bool,
    }

    struct MockNotifications {
        record: Arc<Mutex<NotifyRecord>>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl MockNotifications {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            app_name: &str,
            replaces_id: u32,
            app_icon: &str,
            summary: &str,
            body: &str,
            actions: Vec<String>,
            hints: HashMap<String, zbus::zvariant::OwnedValue>,
            expire_timeout: i32,
        ) -> zbus::fdo::Result<u32> {
            let mut record = self.record.lock().unwrap();
            if record.fail {
                return Err(zbus::fdo::Error::Failed("mock notify failure".into()));
            }
            record.calls.push(NotifyCall {
                app_name: app_name.into(),
                replaces_id,
                icon: app_icon.into(),
                summary: summary.into(),
                body: body.into(),
                actions,
                urgency: hints
                    .get("urgency")
                    .and_then(|value| u8::try_from(value).ok()),
                desktop_entry: hints
                    .get("desktop-entry")
                    .and_then(|value| <&str>::try_from(value).ok().map(str::to_string)),
                timeout: expire_timeout,
            });
            Ok(42)
        }

        fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
            self.record.lock().unwrap().closed.push(id);
            Ok(())
        }
    }

    struct PortalRecord {
        added: Vec<String>,
        removed: Vec<String>,
        fail: bool,
    }

    struct MockPortal {
        record: Arc<Mutex<PortalRecord>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Notification")]
    impl MockPortal {
        fn add_notification(
            &self,
            id: &str,
            _notification: zbus::zvariant::Value<'_>,
        ) -> zbus::fdo::Result<()> {
            let mut record = self.record.lock().unwrap();
            if record.fail {
                return Err(zbus::fdo::Error::Failed("mock add failure".into()));
            }
            record.added.push(id.to_string());
            Ok(())
        }

        fn remove_notification(&self, id: &str) -> zbus::fdo::Result<()> {
            self.record.lock().unwrap().removed.push(id.to_string());
            Ok(())
        }
    }

    async fn claim(conn: &zbus::Connection, name: &str) {
        conn.request_name(zbus::names::WellKnownName::try_from(name).unwrap())
            .await
            .expect("claim bus name");
    }

    #[tokio::test]
    async fn freedesktop_send_maps_spec_to_notify_arguments() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(NotifyRecord::default()));
        server
            .object_server()
            .at(
                "/org/freedesktop/Notifications",
                MockNotifications {
                    record: Arc::clone(&record),
                },
            )
            .await
            .expect("register notifications");
        claim(&server, OWNER_NAME).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;

        let notification = FreedesktopNotification::new().await.expect("connect");
        let id = notification
            .send_notification(&spec(NotificationUrgency::Low))
            .await
            .expect("notify");
        assert_eq!(id, 42);

        let record = record.lock().unwrap();
        let call = &record.calls[0];
        assert_eq!(call.app_name, "agent-shell");
        assert_eq!(call.replaces_id, 0);
        assert_eq!(call.icon, "dialog-information");
        assert_eq!(call.summary, "Build finished");
        assert_eq!(call.body, "all green");
        assert_eq!(call.actions, vec!["default", "Open"]);
        assert_eq!(call.urgency, Some(0));
        assert_eq!(call.desktop_entry.as_deref(), Some("agent-shell"));
        assert_eq!(call.timeout, 5_000);
    }

    #[tokio::test]
    async fn critical_notification_is_persistent_and_defaults_body_and_icon() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(NotifyRecord::default()));
        server
            .object_server()
            .at(
                "/org/freedesktop/Notifications",
                MockNotifications {
                    record: Arc::clone(&record),
                },
            )
            .await
            .expect("register notifications");
        claim(&server, OWNER_NAME).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;

        let notification = FreedesktopNotification::new().await.expect("connect");
        let mut critical = spec(NotificationUrgency::Critical);
        critical.body = None;
        critical.icon = None;
        notification
            .send_notification(&critical)
            .await
            .expect("notify");
        let record = record.lock().unwrap();
        let call = &record.calls[0];
        assert_eq!(call.timeout, 0, "critical notifications must not expire");
        assert_eq!(call.urgency, Some(2));
        assert_eq!(call.body, "");
        assert_eq!(call.icon, "dialog-information");
    }

    #[tokio::test]
    async fn freedesktop_close_and_failure_paths_are_reported() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(NotifyRecord::default()));
        server
            .object_server()
            .at(
                "/org/freedesktop/Notifications",
                MockNotifications {
                    record: Arc::clone(&record),
                },
            )
            .await
            .expect("register notifications");
        claim(&server, OWNER_NAME).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;

        let notification = FreedesktopNotification::new().await.expect("connect");
        notification.close_notification(7).await.expect("close");
        assert_eq!(record.lock().unwrap().closed, vec![7]);

        record.lock().unwrap().fail = true;
        let err = notification
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect_err("mock notify fails");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("Notifications Notify"), "{err}");
    }

    #[tokio::test]
    async fn freedesktop_health_follows_name_owner() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;

        let notification = FreedesktopNotification::new().await.expect("connect");
        assert_eq!(notification.name(), "freedesktop-notification");
        assert_eq!(notification.component_type(), ComponentType::Notification);
        assert!(notification.is_available());
        assert_eq!(
            notification.health().await,
            ComponentHealth::Degraded("no org.freedesktop.Notifications owner".into())
        );

        claim(&server, OWNER_NAME).await;
        assert_eq!(notification.health().await, ComponentHealth::Healthy);
    }

    #[tokio::test]
    async fn portal_send_close_and_health_use_counter_ids() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let record = Arc::new(Mutex::new(PortalRecord {
            added: Vec::new(),
            removed: Vec::new(),
            fail: false,
        }));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                MockPortal {
                    record: Arc::clone(&record),
                },
            )
            .await
            .expect("register portal");
        claim(&server, PORTAL_OWNER).await;
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;

        let portal = PortalNotification::new().await.expect("connect");
        assert_eq!(portal.name(), "portal-notification");
        assert_eq!(portal.component_type(), ComponentType::Notification);
        assert!(portal.is_available());
        assert_eq!(portal.health().await, ComponentHealth::Healthy);

        let first = portal
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect("add");
        let second = portal
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect("add");
        assert_eq!(
            (first, second),
            (1, 2),
            "ids come from the internal counter"
        );
        assert_eq!(
            record.lock().unwrap().added,
            vec!["agent-shell-1", "agent-shell-2"]
        );

        portal.close_notification(second).await.expect("remove");
        assert_eq!(record.lock().unwrap().removed, vec!["agent-shell-2"]);

        record.lock().unwrap().fail = true;
        let err = portal
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect_err("mock add fails");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("AddNotification"), "{err}");
    }

    #[tokio::test]
    async fn portal_health_is_unavailable_without_owner() {
        let bus = TestBus::start();
        let _env = EnvScope::new(&[("DBUS_SESSION_BUS_ADDRESS", Some(bus.addr.as_str()))]).await;
        let portal = PortalNotification::new().await.expect("connect");
        assert_eq!(portal.health().await, ComponentHealth::Unavailable);
    }
}
