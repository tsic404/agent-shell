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
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::Value;

    /// 独立私有 session bus：不与宿主会话或并行用例共享总线/环境变量。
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
                "agent-shell-notif-bus-{}-{}",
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
                .expect("dbus-daemon must be installed for notification tests");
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

    fn freedesktop(conn: zbus::Connection) -> FreedesktopNotification {
        FreedesktopNotification {
            conn,
            available: true,
        }
    }

    fn portal(conn: zbus::Connection) -> PortalNotification {
        PortalNotification {
            conn,
            counter: AtomicU32::new(1),
            available: true,
        }
    }

    fn spec(urgency: NotificationUrgency) -> NotificationSpec {
        NotificationSpec {
            summary: "Build done".to_string(),
            body: Some("all green".to_string()),
            urgency,
            icon: Some("dialog-ok".to_string()),
            timeout_ms: Some(5000),
            actions: vec![
                ("open".to_string(), "Open".to_string()),
                ("dismiss".to_string(), "Dismiss".to_string()),
            ],
        }
    }

    // ── 纯函数 ────────────────────────────────────────────────

    #[test]
    fn urgency_value_maps_each_level_to_spec_code() {
        assert_eq!(urgency_value(NotificationUrgency::Low), 0);
        assert_eq!(urgency_value(NotificationUrgency::Normal), 1);
        assert_eq!(urgency_value(NotificationUrgency::Critical), 2);
    }

    #[test]
    fn build_hints_always_carries_urgency_and_desktop_entry() {
        for (urgency, code) in [
            (NotificationUrgency::Low, 0u8),
            (NotificationUrgency::Normal, 1),
            (NotificationUrgency::Critical, 2),
        ] {
            let hints = build_hints(&spec(urgency));
            assert_eq!(
                hints
                    .get("urgency")
                    .and_then(|v| v.downcast_ref::<u8>().ok()),
                Some(code),
                "urgency hint for {urgency:?}"
            );
            assert_eq!(
                hints
                    .get("desktop-entry")
                    .and_then(|v| v.downcast_ref::<String>().ok())
                    .as_deref(),
                Some("agent-shell")
            );
        }
    }

    #[test]
    fn actions_flat_interleaves_keys_and_labels() {
        assert_eq!(
            actions_flat(&spec(NotificationUrgency::Normal)),
            vec![
                "open".to_string(),
                "Open".to_string(),
                "dismiss".to_string(),
                "Dismiss".to_string()
            ]
        );
        let mut without_actions = spec(NotificationUrgency::Normal);
        without_actions.actions.clear();
        assert!(actions_flat(&without_actions).is_empty());
    }

    #[test]
    fn portal_body_maps_title_body_and_priority() {
        for (urgency, priority) in [
            (NotificationUrgency::Low, "low"),
            (NotificationUrgency::Normal, "normal"),
            (NotificationUrgency::Critical, "urgent"),
        ] {
            let body = PortalNotification::spec_to_portal_body(&spec(urgency));
            assert_eq!(
                text(dict_get(&body, "title")).as_deref(),
                Some("Build done")
            );
            assert_eq!(text(dict_get(&body, "body")).as_deref(), Some("all green"));
            assert_eq!(text(dict_get(&body, "priority")).as_deref(), Some(priority));
        }

        let mut no_body = spec(NotificationUrgency::Normal);
        no_body.body = None;
        let body = PortalNotification::spec_to_portal_body(&no_body);
        assert!(
            dict_get(&body, "body").is_none(),
            "absent body must not be sent as an empty field"
        );
    }

    // ── freedesktop 总线用例 ──────────────────────────────────

    #[derive(Clone)]
    struct NotifyCall {
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        urgency: Option<u8>,
        desktop_entry: Option<String>,
        expire_timeout: i32,
    }

    struct FakeNotifications {
        calls: Arc<Mutex<Vec<NotifyCall>>>,
        closed: Arc<Mutex<Vec<u32>>>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeNotifications {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            app_name: String,
            replaces_id: u32,
            app_icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, Value<'_>>,
            expire_timeout: i32,
        ) -> u32 {
            self.calls.lock().expect("calls mutex").push(NotifyCall {
                app_name,
                replaces_id,
                app_icon,
                summary,
                body,
                actions,
                urgency: hints
                    .get("urgency")
                    .and_then(|v| v.downcast_ref::<u8>().ok()),
                desktop_entry: hints
                    .get("desktop-entry")
                    .and_then(|v| v.downcast_ref::<String>().ok()),
                expire_timeout,
            });
            42
        }

        fn close_notification(&self, id: u32) {
            self.closed.lock().expect("closed mutex").push(id);
        }
    }

    async fn notifications_server(
        bus: &TestBus,
    ) -> (
        zbus::Connection,
        Arc<Mutex<Vec<NotifyCall>>>,
        Arc<Mutex<Vec<u32>>>,
    ) {
        let server = bus.connect().await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(Mutex::new(Vec::new()));
        server
            .object_server()
            .at(
                "/org/freedesktop/Notifications",
                FakeNotifications {
                    calls: calls.clone(),
                    closed: closed.clone(),
                },
            )
            .await
            .expect("register notifications object");
        claim(&server, OWNER_NAME).await;
        (server, calls, closed)
    }

    #[tokio::test]
    async fn freedesktop_notify_sends_spec_fields_and_returns_service_id() {
        let bus = TestBus::start();
        let (_server, calls, _closed) = notifications_server(&bus).await;
        let component = freedesktop(bus.connect().await);
        assert!(component.is_available());
        assert_eq!(component.name(), "freedesktop-notification");
        assert!(matches!(
            component.component_type(),
            ComponentType::Notification
        ));

        let id = component
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect("Notify");
        assert_eq!(id, 42, "service-returned id must be surfaced");

        let calls = calls.lock().expect("calls mutex");
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.app_name, "agent-shell");
        assert_eq!(call.replaces_id, 0);
        assert_eq!(call.app_icon, "dialog-ok");
        assert_eq!(call.summary, "Build done");
        assert_eq!(call.body, "all green");
        assert_eq!(call.actions, vec!["open", "Open", "dismiss", "Dismiss"]);
        assert_eq!(call.urgency, Some(1));
        assert_eq!(call.desktop_entry.as_deref(), Some("agent-shell"));
        assert_eq!(call.expire_timeout, 5000);
    }

    #[tokio::test]
    async fn freedesktop_critical_notification_is_persistent_and_fills_defaults() {
        let bus = TestBus::start();
        let (_server, calls, _closed) = notifications_server(&bus).await;
        let component = freedesktop(bus.connect().await);
        let mut critical = spec(NotificationUrgency::Critical);
        critical.timeout_ms = Some(100);
        critical.icon = None;
        critical.body = None;
        component
            .send_notification(&critical)
            .await
            .expect("Notify");
        let calls = calls.lock().expect("calls mutex");
        let call = &calls[0];
        assert_eq!(call.expire_timeout, 0, "critical urgency must not expire");
        assert_eq!(call.app_icon, "dialog-information");
        assert_eq!(call.body, "");
        assert_eq!(call.urgency, Some(2));
    }

    #[tokio::test]
    async fn freedesktop_notify_maps_call_failure_to_dbus_error() {
        let bus = TestBus::start();
        let component = freedesktop(bus.connect().await);
        let err = component
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect_err("no notifications service");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("Notifications Notify")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn freedesktop_close_notification_forwards_id() {
        let bus = TestBus::start();
        let (_server, _calls, closed) = notifications_server(&bus).await;
        let component = freedesktop(bus.connect().await);
        component
            .close_notification(7)
            .await
            .expect("CloseNotification");
        assert_eq!(*closed.lock().expect("closed mutex"), vec![7]);
    }

    #[tokio::test]
    async fn freedesktop_health_reports_owner_and_missing_owner_states() {
        let bus = TestBus::start();
        let (_server, _calls, _closed) = notifications_server(&bus).await;
        let component = freedesktop(bus.connect().await);
        assert!(matches!(component.health().await, ComponentHealth::Healthy));

        let bus = TestBus::start();
        let component = freedesktop(bus.connect().await);
        match component.health().await {
            ComponentHealth::Degraded(reason) => {
                assert!(
                    reason.contains("no org.freedesktop.Notifications owner"),
                    "{reason}"
                )
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    // ── portal 总线用例 ───────────────────────────────────────

    #[derive(Clone)]
    struct PortalCall {
        id: String,
        body: Value<'static>,
    }

    struct FakePortal {
        added: Arc<Mutex<Vec<PortalCall>>>,
        removed: Arc<Mutex<Vec<String>>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Notification")]
    impl FakePortal {
        fn add_notification(&self, id: String, notification: Value<'_>) {
            self.added.lock().expect("added mutex").push(PortalCall {
                id,
                body: notification
                    .try_to_owned()
                    .expect("notification body must be ownable")
                    .into(),
            });
        }

        fn remove_notification(&self, id: String) {
            self.removed.lock().expect("removed mutex").push(id);
        }
    }

    async fn portal_server(
        bus: &TestBus,
    ) -> (
        zbus::Connection,
        Arc<Mutex<Vec<PortalCall>>>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let server = bus.connect().await;
        let added = Arc::new(Mutex::new(Vec::new()));
        let removed = Arc::new(Mutex::new(Vec::new()));
        server
            .object_server()
            .at(
                "/org/freedesktop/portal/desktop",
                FakePortal {
                    added: added.clone(),
                    removed: removed.clone(),
                },
            )
            .await
            .expect("register portal notification object");
        claim(&server, PORTAL_OWNER).await;
        (server, added, removed)
    }

    #[tokio::test]
    async fn portal_notifications_allocate_incrementing_ids_and_carry_body() {
        let bus = TestBus::start();
        let (_server, added, _removed) = portal_server(&bus).await;
        let component = portal(bus.connect().await);
        assert_eq!(component.name(), "portal-notification");
        assert!(matches!(
            component.component_type(),
            ComponentType::Notification
        ));

        let first = component
            .send_notification(&spec(NotificationUrgency::Low))
            .await
            .expect("AddNotification");
        let second = component
            .send_notification(&spec(NotificationUrgency::Critical))
            .await
            .expect("AddNotification");
        assert_eq!((first, second), (1, 2));

        let added = added.lock().expect("added mutex");
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].id, "agent-shell-1");
        assert_eq!(added[1].id, "agent-shell-2");
        assert_eq!(
            text(dict_get(&added[0].body, "title")).as_deref(),
            Some("Build done")
        );
        assert_eq!(
            text(dict_get(&added[0].body, "priority")).as_deref(),
            Some("low")
        );
        assert_eq!(
            text(dict_get(&added[1].body, "priority")).as_deref(),
            Some("urgent")
        );
    }

    #[tokio::test]
    async fn portal_add_notification_failure_is_mapped_to_dbus_error() {
        let bus = TestBus::start();
        let component = portal(bus.connect().await);
        let err = component
            .send_notification(&spec(NotificationUrgency::Normal))
            .await
            .expect_err("no portal service");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("AddNotification")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn portal_close_notification_removes_prefixed_id() {
        let bus = TestBus::start();
        let (_server, _added, removed) = portal_server(&bus).await;
        let component = portal(bus.connect().await);
        component
            .close_notification(9)
            .await
            .expect("RemoveNotification");
        assert_eq!(
            *removed.lock().expect("removed mutex"),
            vec!["agent-shell-9".to_string()]
        );
    }

    #[tokio::test]
    async fn portal_health_maps_owner_presence_to_healthy_and_unavailable() {
        let bus = TestBus::start();
        let (_server, _added, _removed) = portal_server(&bus).await;
        let component = portal(bus.connect().await);
        assert!(matches!(component.health().await, ComponentHealth::Healthy));

        let bus = TestBus::start();
        let component = portal(bus.connect().await);
        assert!(matches!(
            component.health().await,
            ComponentHealth::Unavailable
        ));
    }

    // ── Value 树读取辅助 ──────────────────────────────────────

    fn dict_get<'a>(value: &'a Value<'a>, key: &str) -> Option<&'a Value<'a>> {
        match value {
            Value::Value(inner) => dict_get(inner, key),
            Value::Dict(dict) => dict.iter().find_map(|(k, v)| {
                (k.downcast_ref::<String>().ok().as_deref() == Some(key)).then_some(v)
            }),
            _ => None,
        }
    }

    fn text(value: Option<&Value<'_>>) -> Option<String> {
        fn unwrap<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
            match value {
                Value::Value(inner) => unwrap(inner),
                other => other,
            }
        }
        value
            .map(unwrap)
            .and_then(|v| v.downcast_ref::<String>().ok())
    }
}
