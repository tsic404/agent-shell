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
    use crate::{DesktopEvent, EventFilter, EventSource};
    use agent_shell_core::services::PowerState;
    use agent_shell_core::types::{DesktopEnvironment, MouseButton, WindowId};
    use std::time::{Duration, Instant};

    fn closed(native: &str) -> DesktopEvent {
        DesktopEvent::WindowClosed {
            id: WindowId {
                native_id: native.into(),
                de_type: DesktopEnvironment::KDE,
            },
            source: EventSource::KWinWayland,
            occurred_at: Instant::now(),
        }
    }

    fn click() -> DesktopEvent {
        DesktopEvent::PointerButton {
            window_id: None,
            button: MouseButton::Left,
            pressed: true,
            position: (1, 2),
            source: EventSource::Input,
            occurred_at: Instant::now(),
        }
    }

    fn exited() -> DesktopEvent {
        DesktopEvent::AppExited {
            pid: 9,
            source: EventSource::AtSpi,
            occurred_at: Instant::now(),
        }
    }

    #[test]
    fn default_capacity_is_1024_and_capacity_is_clamped_to_one() {
        assert_eq!(EventHub::new().capacity(), 1024);
        assert_eq!(EventHub::default().capacity(), 1024);
        assert_eq!(EventHub::with_capacity(0).capacity(), 1);
        assert_eq!(EventHub::with_capacity(7).capacity(), 7);
    }

    #[test]
    fn subscriptions_register_and_unsubscribe_remove_handles() {
        let hub = EventHub::with_capacity(4);
        assert_eq!(hub.subscriber_count(), 0);

        let sub_a = hub.subscribe(EventFilter::all());
        let sub_b = hub.subscribe(EventFilter::windows_only());
        assert_eq!(hub.subscriber_count(), 2);
        assert_ne!(sub_a.id(), sub_b.id(), "订阅 ID 必须唯一");
        assert_eq!(sub_a.id(), sub_a.id());

        let debug = format!("{hub:?}");
        assert!(debug.contains("capacity: 4"), "{debug}");
        assert!(debug.contains("subscribers: 2"), "{debug}");

        hub.unsubscribe(sub_a.id());
        assert_eq!(hub.subscriber_count(), 1);
        hub.unsubscribe(Uuid::new_v4());
        assert_eq!(hub.subscriber_count(), 1, "未知 ID 不影响现有订阅");
    }

    #[tokio::test]
    async fn publish_fans_out_only_to_matching_subscribers() {
        let hub = EventHub::with_capacity(8);
        let mut windows = hub.subscribe(EventFilter::windows_only());
        let mut everything = hub.subscribe(EventFilter::all());

        hub.publish(click()).await;
        assert!(windows.try_recv().is_none(), "窗口订阅不得收到输入事件");
        assert!(matches!(
            everything.try_recv(),
            Some(DesktopEvent::PointerButton { .. })
        ));

        hub.publish(closed("w1")).await;
        assert!(matches!(
            windows.try_recv(),
            Some(DesktopEvent::WindowClosed { id, .. }) if id.native_id == "w1"
        ));
        assert!(matches!(
            everything.try_recv(),
            Some(DesktopEvent::WindowClosed { .. })
        ));
        assert!(windows.try_recv().is_none(), "通道已空");
    }

    #[tokio::test]
    async fn medium_event_is_dropped_when_subscriber_channel_is_full() {
        let hub = EventHub::with_capacity(1);
        let mut sub = hub.subscribe(EventFilter::all());

        hub.publish(click()).await;
        hub.publish(click()).await; // 通道满 → try_send 失败即丢弃，不阻塞发布者

        assert!(matches!(
            sub.try_recv(),
            Some(DesktopEvent::PointerButton { .. })
        ));
        assert!(sub.try_recv().is_none(), "第二条 Medium 事件应被丢弃");
    }

    #[tokio::test]
    async fn low_event_is_dropped_when_subscriber_channel_is_full() {
        let hub = EventHub::with_capacity(1);
        let mut sub = hub.subscribe(EventFilter::all());

        hub.publish(exited()).await;
        hub.publish(exited()).await;

        assert!(matches!(
            sub.try_recv(),
            Some(DesktopEvent::AppExited { pid: 9, .. })
        ));
        assert!(sub.try_recv().is_none(), "第二条 Low 事件应被丢弃");
    }

    #[tokio::test]
    async fn high_event_times_out_and_counts_drop_for_stalled_subscriber() {
        let hub = EventHub::with_capacity(1);
        let mut sub = hub.subscribe(EventFilter::all());
        hub.publish(click()).await; // 占满唯一槽位，订阅者不再读取

        let before = hub.high_dropped_count();
        let started = Instant::now();
        hub.publish(closed("stalled")).await;
        let waited = started.elapsed();

        assert!(
            waited >= HIGH_SEND_TIMEOUT - Duration::from_millis(10),
            "High 事件须等待投递超时才降级：{waited:?}"
        );
        assert!(
            hub.high_dropped_count() > before,
            "停滞订阅者须计入降级丢弃：{before} -> {}",
            hub.high_dropped_count()
        );
        assert!(matches!(
            sub.try_recv(),
            Some(DesktopEvent::PointerButton { .. })
        ));
        assert!(sub.try_recv().is_none(), "被丢弃的 High 事件不得入队");
    }

    #[tokio::test]
    async fn high_event_is_delivered_when_slot_is_available() {
        let hub = EventHub::with_capacity(4);
        let mut sub = hub.subscribe(EventFilter::all());
        let before = hub.high_dropped_count();

        hub.publish(closed("w2")).await;
        assert_eq!(hub.high_dropped_count(), before, "有空槽位时不得丢弃");
        assert!(matches!(
            sub.try_recv(),
            Some(DesktopEvent::WindowClosed { id, .. }) if id.native_id == "w2"
        ));

        // 订阅者已 drop：High 投递须静默忽略（Ok(Err(_)) 分支）
        let id = sub.id();
        drop(sub);
        hub.publish(closed("w3")).await;
        assert_eq!(hub.subscriber_count(), 1, "drop 不自动摘除注册表");
        hub.unsubscribe(id);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn subscription_skips_events_outside_its_own_filter() {
        let hub = EventHub::with_capacity(4);
        let mut sub = hub.subscribe(EventFilter::all());
        // hub 已按 all 预过滤并入队；收紧句柄过滤器后，句柄须自行跳过不匹配事件。
        sub.filter = EventFilter::windows_only();

        hub.publish(click()).await;
        hub.publish(closed("w4")).await;
        assert!(
            matches!(
                sub.try_recv(),
                Some(DesktopEvent::WindowClosed { id, .. }) if id.native_id == "w4"
            ),
            "try_recv 须跳过不匹配事件"
        );

        hub.publish(click()).await;
        hub.publish(exited()).await;
        hub.publish(closed("w5")).await;
        let event = tokio::time::timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("recv within timeout")
            .expect("hub open");
        assert!(
            matches!(event, DesktopEvent::WindowClosed { ref id, .. } if id.native_id == "w5"),
            "recv 须跳过不匹配事件，得到 {event:?}"
        );
    }

    #[tokio::test]
    async fn recv_returns_none_after_hub_is_dropped() {
        let hub = EventHub::new();
        let mut sub = hub.subscribe(EventFilter::all());
        drop(hub);
        assert!(sub.recv().await.is_none());
        assert!(sub.try_recv().is_none());
    }

    #[tokio::test]
    async fn cloned_hub_shares_subscribers_and_capacity() {
        let hub = EventHub::with_capacity(3);
        let clone = hub.clone();
        assert_eq!(clone.capacity(), 3);
        let mut sub = clone.subscribe(EventFilter::all());
        assert_eq!(hub.subscriber_count(), 1, "克隆共享订阅表");

        hub.publish(closed("w6")).await;
        assert!(matches!(
            sub.try_recv(),
            Some(DesktopEvent::WindowClosed { .. })
        ));

        // 未使用 power 事件，仅为确认 crate 类型可用
        let _ = PowerState::On;
    }
}
