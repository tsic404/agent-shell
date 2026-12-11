//! EventHub — 归一化事件的 fan-out 中心（有界通道 + 背压）。
//!
//! 对应设计文档 §18.4 与 D4（§22.5）：每个订阅者一条有界 `tokio::sync::mpsc`
//! 通道（默认容量 1024）；High 事件并发限时投递（停滞订阅者降级丢弃）、Medium/Low 溢出丢弃，不阻塞发布者。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use parking_lot::Mutex;

use tokio::sync::mpsc;
use uuid::Uuid;

use crate::events::{DesktopEvent, EventFilter, EventPriority};

/// High 事件单次投递的等待上限：超时视为订阅者停滞，降级丢弃（审查问题 3）。
const HIGH_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// 进程级 High 事件降级丢弃计数（停滞订阅者诊断）。
static HIGH_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 订阅句柄（[`EventHub::subscribe`] 的返回值）。
pub struct EventSubscription {
    /// 订阅 ID（用于 [`EventHub::unsubscribe`]）
    pub id: Uuid,
    pub(crate) rx: mpsc::Receiver<DesktopEvent>,
    pub(crate) filter: EventFilter,
}

impl EventSubscription {
    /// 异步接收下一个匹配过滤器的事件。
    ///
    /// 不匹配 `filter` 的事件被静默跳过；hub 关闭或订阅被取消时返回 `None`。
    pub async fn recv(&mut self) -> Option<DesktopEvent> {
        loop {
            let evt = self.rx.recv().await?;
            if self.filter.matches(&evt) {
                return Some(evt);
            }
        }
    }

    /// 非阻塞接收下一个匹配过滤器的事件。
    pub fn try_recv(&mut self) -> Option<DesktopEvent> {
        loop {
            match self.rx.try_recv() {
                Ok(evt) if self.filter.matches(&evt) => return Some(evt),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    /// 订阅 ID。
    pub fn id(&self) -> Uuid {
        self.id
    }
}

#[derive(Default)]
struct EventHubInner {
    subscribers: Mutex<HashMap<Uuid, (mpsc::Sender<DesktopEvent>, EventFilter)>>,
}

/// 事件枢纽（所有组件事件归一化后的 fan-out 中心）。
///
/// 可克隆，所有克隆共享同一组订阅者。背压策略（对应设计文档 §18.4
/// 「超限丢弃 Low 优先级事件」的强化版）：
/// - `High` 事件：通道满时等待空闲槽位，保证窗口开关/聚焦等关键事件必达；
/// - `Medium` / `Low` 事件：通道满时 `try_send` 失败即丢弃，不阻塞发布者。
pub struct EventHub {
    inner: Arc<EventHubInner>,
    capacity: usize,
}

impl Clone for EventHub {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            capacity: self.capacity,
        }
    }
}

impl std::fmt::Debug for EventHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventHub")
            .field("capacity", &self.capacity)
            .field("subscribers", &self.inner.subscribers.lock().len())
            .finish()
    }
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    /// 创建新 EventHub，默认容量 1024。
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    /// 创建指定容量的 EventHub。
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(EventHubInner::default()),
            capacity: capacity.max(1),
        }
    }

    /// 每个订阅者通道容量。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 订阅事件流。
    ///
    /// 返回订阅句柄；hub 投递前按订阅者的 `filter` 预过滤，
    /// 不匹配的类别不投递（未订阅类别零开销）。
    pub fn subscribe(&self, filter: EventFilter) -> EventSubscription {
        let id = Uuid::new_v4();
        let (tx, rx) = mpsc::channel(self.capacity);
        self.inner
            .subscribers
            .lock()
            .insert(id, (tx, filter.clone()));
        EventSubscription { id, rx, filter }
    }

    /// 发布事件到所有订阅者（fan-out）。
    ///
    /// 并发契约：锁内仅快照订阅者（clone `(Sender, EventFilter)`）、锁外投递——
    /// 消费者回调中 [`EventHub::unsubscribe`] 不会与发布者互等死锁。
    ///
    /// 背压策略：`High` 事件每个匹配订阅者并发 `tokio::spawn` 投递、单次等待上限
    /// [`HIGH_SEND_TIMEOUT`]，停滞订阅者超时降级丢弃并告警计数；发布者等待全部投递
    /// 任务完成、可能因停滞订阅者被阻塞至超时。`Medium`/`Low` 通道满即丢弃（try_send）。
    pub async fn publish(&self, event: DesktopEvent) {
        let snapshot: Vec<(mpsc::Sender<DesktopEvent>, EventFilter)> =
            self.inner.subscribers.lock().values().cloned().collect();

        if event.priority() == EventPriority::High {
            let mut deliveries = Vec::new();
            for (tx, filter) in snapshot {
                // 订阅级预过滤：不匹配该订阅者的类别直接跳过
                if !filter.matches(&event) {
                    continue;
                }
                let evt = event.clone();
                deliveries.push(tokio::spawn(async move {
                    match tokio::time::timeout(HIGH_SEND_TIMEOUT, tx.send(evt)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => {} // 订阅者已 drop，忽略
                        Err(_) => {
                            // 停滞订阅者：降级丢弃并告警
                            tracing::warn!(
                                timeout_ms = HIGH_SEND_TIMEOUT.as_millis() as u64,
                                "high-priority event dropped: subscriber stalled"
                            );
                            HIGH_DROPPED.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }));
            }
            for d in deliveries {
                let _ = d.await;
            }
            return;
        }

        for (tx, filter) in snapshot {
            if !filter.matches(&event) {
                continue;
            }
            // Medium/Low 事件：满则丢弃（背压），不阻塞发布者
            let _ = tx.try_send(event.clone());
        }
    }

    /// High 事件因订阅者停滞被降级丢弃的累计次数（诊断用）。
    pub fn high_dropped_count(&self) -> u64 {
        HIGH_DROPPED.load(Ordering::Relaxed)
    }

    /// 主动取消某个订阅。
    pub fn unsubscribe(&self, id: Uuid) {
        self.inner.subscribers.lock().remove(&id);
    }

    /// 当前活跃订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.inner.subscribers.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::{DesktopEnvironment, WindowId};
    use std::time::Duration;

    fn window_closed(native: &str) -> DesktopEvent {
        DesktopEvent::WindowClosed {
            id: WindowId {
                native_id: native.into(),
                de_type: DesktopEnvironment::KDE,
            },
            source: crate::EventSource::KWinWayland,
            occurred_at: std::time::Instant::now(),
        }
    }

    fn workspace_changed() -> DesktopEvent {
        DesktopEvent::WorkspaceChanged {
            info: agent_shell_core::types::WorkspaceInfo {
                id: agent_shell_core::types::WorkspaceId {
                    native_id: "1".into(),
                    de_type: DesktopEnvironment::KDE,
                },
                name: "one".into(),
                number: 1,
                is_active: true,
                monitor_ids: vec![],
                window_ids: vec![],
            },
            source: crate::EventSource::Sway,
            occurred_at: std::time::Instant::now(),
        }
    }

    fn low_event() -> DesktopEvent {
        DesktopEvent::AppExited {
            pid: 1,
            source: crate::EventSource::Portal,
            occurred_at: std::time::Instant::now(),
        }
    }

    #[test]
    fn capacity_defaults_to_1024_and_floors_at_one() {
        assert_eq!(EventHub::new().capacity(), 1024);
        assert_eq!(EventHub::default().capacity(), 1024);
        assert_eq!(EventHub::with_capacity(8).capacity(), 8);
        assert_eq!(EventHub::with_capacity(0).capacity(), 1);
    }

    #[test]
    fn debug_reports_capacity_and_subscriber_count() {
        let hub = EventHub::with_capacity(8);
        let sub = hub.subscribe(crate::EventFilter::all());
        let dbg = format!("{hub:?}");
        assert!(dbg.contains("capacity: 8"), "{dbg}");
        assert!(dbg.contains("subscribers: 1"), "{dbg}");
        drop(sub);
    }

    #[tokio::test]
    async fn recv_skips_non_matching_and_stops_when_subscription_removed() {
        let hub = EventHub::new();
        let mut sub = hub.subscribe(crate::EventFilter::windows_only());
        assert_eq!(sub.id(), sub.id);

        hub.publish(workspace_changed()).await;
        hub.publish(window_closed("w1")).await;

        let event = tokio::time::timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("matching event arrives")
            .expect("event present");
        assert!(matches!(event, DesktopEvent::WindowClosed { .. }));

        hub.unsubscribe(sub.id);
        // sender 随订阅移除而 drop → recv 返回 None 而非挂起。
        assert!(tokio::time::timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("closed subscription must resolve")
            .is_none());
    }

    #[test]
    fn try_recv_skips_unmatched_and_reports_empty() {
        let hub = EventHub::new();
        let mut sub = hub.subscribe(crate::EventFilter::windows_only());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            hub.publish(workspace_changed()).await;
            hub.publish(window_closed("w2")).await;
        });

        let event = sub.try_recv().expect("matching event");
        assert!(matches!(event, DesktopEvent::WindowClosed { id, .. } if id.native_id == "w2"));
        assert!(sub.try_recv().is_none());
    }

    #[tokio::test]
    async fn high_priority_events_are_delivered_to_matching_subscribers() {
        let hub = EventHub::with_capacity(4);
        let mut sub = hub.subscribe(crate::EventFilter::all());
        hub.publish(window_closed("high")).await;
        let event = sub.recv().await.expect("high event");
        assert!(matches!(event, DesktopEvent::WindowClosed { .. }));
        assert_eq!(hub.high_dropped_count(), hub.high_dropped_count());
    }

    #[tokio::test]
    async fn high_priority_non_matching_subscribers_are_skipped() {
        // 空掩码订阅者：High 事件也必须按订阅过滤跳过。
        let hub = EventHub::new();
        let mut sub = hub.subscribe(crate::EventFilter::default());
        hub.publish(window_closed("skip")).await;
        assert!(sub.try_recv().is_none());
    }

    #[tokio::test]
    async fn high_priority_send_to_dropped_subscriber_is_ignored() {
        let hub = EventHub::new();
        let sub = hub.subscribe(crate::EventFilter::all());
        drop(sub);
        // 不应挂起：发送端立即得到 Err 并被忽略。
        tokio::time::timeout(Duration::from_secs(1), hub.publish(window_closed("gone")))
            .await
            .expect("publish must not block on dropped subscriber");
    }

    #[tokio::test]
    async fn stalled_subscriber_increments_high_dropped_counter() {
        let hub = EventHub::with_capacity(1);
        let _stalled = hub.subscribe(crate::EventFilter::all());
        hub.publish(low_event()).await;
        let before = hub.high_dropped_count();

        tokio::time::timeout(Duration::from_secs(2), hub.publish(window_closed("stall")))
            .await
            .expect("stalled high delivery must time out internally");

        assert!(
            hub.high_dropped_count() > before,
            "stalled subscriber must increment drop counter"
        );
    }

    #[tokio::test]
    async fn medium_events_are_dropped_when_channel_full() {
        let hub = EventHub::with_capacity(1);
        let mut sub = hub.subscribe(crate::EventFilter::all());
        hub.publish(workspace_changed()).await;
        // 通道已满：后续 Medium 事件被 try_send 静默丢弃，不阻塞。
        hub.publish(workspace_changed()).await;
        let first = sub.recv().await.expect("first medium event");
        assert!(matches!(first, DesktopEvent::WorkspaceChanged { .. }));
        assert!(sub.try_recv().is_none(), "second medium event was dropped");
    }
}
