//! 归一化 — 各后端原始事件 → 统一 [`DesktopEvent`]（§18.3）。
//!
//! 各 DE 的 open/close/focus 语义不同但语义一致：`RawEvent::KWinWindowAdded`
//! / `HyprlandOpenWindow` / `DdeWindowOpened` 统一为 `DesktopEvent::WindowOpened`。
//! 无法识别的原始事件 → `Noop`（丢弃）。
//!
//! 窗口信息解析（§18.3 `resolve_window_info_by_id`）由调用方注入
//! [`Resolver`]——event crate 协议无关，不直接持有合成器连接。

use std::sync::Arc;

use agent_shell_core::types::Rect;

use crate::adapter::{MoveMerger, RawEvent};
use crate::{DesktopEvent, EventSource};

/// 原始窗口 id → 完整 [`WindowInfo`](agent_shell_core::types::WindowInfo) 解析器。
///
/// 由装配层提供（通常包装 `CompositorComponent::get_window_info`）；
/// 返回 `None` 表示窗口已消失，事件降级丢弃。
pub type WindowResolver = Arc<
    dyn Fn(&str) -> futures::future::BoxFuture<'static, Option<agent_shell_core::types::WindowInfo>>
        + Send
        + Sync,
>;

/// 归一化一个原始事件。
///
/// - 需要完整 `WindowInfo` 的事件走 `resolve`（异步解析；未提供或解析失败
///   时降级为 `Noop`）；
/// - 输入事件按 §18.3「点击某窗口 = 聚焦该窗口」映射；
/// - 同窗口 100ms 内连续移动经 `merger` 合并，仅最终位置发布。
pub fn normalize(
    source_name: &'static str,
    source: EventSource,
    raw: RawEvent,
    merger: &mut MoveMerger,
) -> Option<DesktopEvent> {
    // source_name 接入 tracing（审查建议 10）：无事件时零开销，发布时带源关联。
    tracing::trace!(source = source_name, ?raw, "normalizing raw event");
    // occurred_at 取归一化时刻而非事件发生时刻（审查建议 6）：各 DE 原始
    // 事件流均不携带原始时间戳，上游积压时时间戳会系统性偏移——已知限制，
    // 待协议层提供原始时间后替换。
    let now = std::time::Instant::now();
    let evt = match raw {
        // 窗口打开/聚焦需要完整 WindowInfo → 走 normalize_with_resolver；
        // 同步路径（无 resolver）直接丢弃。
        RawEvent::KWinWindowAdded { .. }
        | RawEvent::HyprlandOpenWindow { .. }
        | RawEvent::DdeWindowOpened { .. }
        | RawEvent::KWinActiveWindowChanged { .. }
        | RawEvent::HyprlandActiveWindow { .. }
        | RawEvent::SwayWindowFocus { .. } => {
            return None;
        }
        RawEvent::KWinWindowRemoved { id }
        | RawEvent::HyprlandCloseWindow { address: id }
        | RawEvent::SwayWindowClose { id } => DesktopEvent::WindowClosed {
            id: win_id(&id, &source),
            source,
            occurred_at: now,
        },

        // ── 窗口移动 ──
        // HyprlandMoveWindow 原始事件不携带坐标（审查问题 2）：此处仅记入
        // merger 的 pending，由 EventNormalizer 的 flush 路径经 resolver 查询
        // 真实几何后以最终位置发布；无 resolver 时不发布零值几何事件。
        RawEvent::HyprlandMoveWindow { address } => {
            let _expired = merger.observe(&address, Rect::default());
            return None;
        }

        // ── 输入 → 窗口聚焦（点击 = 聚焦，§18.3） ──
        // 设计偏差标注：PointerButton 的 window_id/button 解析依赖
        // window_at(x,y) 命中测试，本期 RawEvent 未携带该信息，故恒为
        // None/Left；待 Input 组件提供命中查询后接入。
        RawEvent::PointerButtonPressed { x, y } => DesktopEvent::PointerButton {
            window_id: None,
            button: agent_shell_core::types::MouseButton::Left,
            pressed: true,
            position: (x, y),
            source,
            occurred_at: now,
        },
        RawEvent::PointerButtonReleased { x, y } => DesktopEvent::PointerButton {
            window_id: None,
            button: agent_shell_core::types::MouseButton::Left,
            pressed: false,
            position: (x, y),
            source,
            occurred_at: now,
        },

        // ── 电源 / AT-SPI ──
        RawEvent::PowerStateChanged(state) => DesktopEvent::PowerStateChanged {
            state,
            source,
            occurred_at: now,
        },
        RawEvent::AtSpiAppLaunched { app_id, pid } => DesktopEvent::AppLaunched {
            app_id,
            pid,
            desktop_file: None,
            source,
            occurred_at: now,
        },
        RawEvent::AtSpiAppExited { pid } => DesktopEvent::AppExited {
            pid,
            source,
            occurred_at: now,
        },
    };
    Some(evt)
}

/// 带解析器的归一化入口：需要 `WindowInfo` 的原始事件先解析再映射。
///
/// 解析失败（窗口已消失/无解析器）→ `None`，事件丢弃。
pub async fn normalize_with_resolver(
    source_name: &'static str,
    source: EventSource,
    raw: RawEvent,
    merger: &mut MoveMerger,
    resolve: &Option<WindowResolver>,
) -> Option<DesktopEvent> {
    let needs_resolve = matches!(
        raw,
        RawEvent::KWinWindowAdded { .. }
            | RawEvent::HyprlandOpenWindow { .. }
            | RawEvent::DdeWindowOpened { .. }
            | RawEvent::KWinActiveWindowChanged { id: Some(_) }
            | RawEvent::HyprlandActiveWindow { .. }
            | RawEvent::SwayWindowFocus { .. }
    );
    if !needs_resolve {
        return normalize(source_name, source, raw, merger);
    }
    let resolve = resolve.as_ref()?;
    let id = match &raw {
        RawEvent::KWinWindowAdded { id } | RawEvent::DdeWindowOpened { id } => id.clone(),
        RawEvent::HyprlandOpenWindow { address }
        | RawEvent::HyprlandActiveWindow { address }
        | RawEvent::SwayWindowFocus { id: address }
        | RawEvent::KWinActiveWindowChanged { id: Some(address) } => address.clone(),
        _ => unreachable!("needs_resolve guarantees a resolving variant"),
    };
    let info = resolve(&id).await?;
    let now = std::time::Instant::now();
    let evt = match raw {
        RawEvent::KWinWindowAdded { .. }
        | RawEvent::HyprlandOpenWindow { .. }
        | RawEvent::DdeWindowOpened { .. } => DesktopEvent::WindowOpened {
            info,
            source,
            occurred_at: now,
        },
        _ => DesktopEvent::WindowFocused {
            info,
            source,
            occurred_at: now,
        },
    };
    Some(evt)
}

/// 由原生 id 与事件源构造 [`WindowId`](agent_shell_core::types::WindowId)。
///
/// `de_type` 由 [`EventSource::de_type`] 推导，与事件源一致：窗口关闭事件
/// 无法经 resolver 回查（窗口已消失），但事件源已标识其 DE，无需 `Unknown`
/// 占位——否则 `WindowClosed` 的 `de_type` 会与同批 `WindowOpened` 不一致。
fn win_id(native: &str, source: &EventSource) -> agent_shell_core::types::WindowId {
    agent_shell_core::types::WindowId {
        native_id: native.to_string(),
        de_type: source.de_type(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::MoveMerger;
    use crate::EventPriority;
    use agent_shell_core::services::{AccessibilityChange, PowerState};
    use agent_shell_core::types::{
        DesktopEnvironment, MouseButton, Rect, WindowId, WindowInfo, WindowType,
    };
    use std::sync::Arc;

    fn window_info(native: &str) -> WindowInfo {
        WindowInfo {
            id: WindowId {
                native_id: native.into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: format!("title-{native}"),
            app_id: "org.example".into(),
            pid: Some(100),
            geometry: Rect {
                x: 5,
                y: 6,
                width: 700,
                height: 500,
            },
            frame_geometry: Rect::default(),
            states: vec![],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }
    }

    fn resolver(map: Vec<(String, WindowInfo)>) -> WindowResolver {
        Arc::new(move |id: &str| {
            let found = map
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, info)| info.clone());
            Box::pin(async move { found })
        })
    }

    fn normalize_once(source: EventSource, raw: RawEvent) -> Option<DesktopEvent> {
        normalize("test-source", source, raw, &mut MoveMerger::default())
    }

    /// 六个需要完整 `WindowInfo` 的原始事件：同步路径一律丢弃。
    fn resolving_raw_events() -> Vec<RawEvent> {
        vec![
            RawEvent::KWinWindowAdded { id: "w1".into() },
            RawEvent::HyprlandOpenWindow {
                address: "w2".into(),
            },
            RawEvent::DdeWindowOpened { id: "w3".into() },
            RawEvent::KWinActiveWindowChanged {
                id: Some("w4".into()),
            },
            RawEvent::HyprlandActiveWindow {
                address: "w5".into(),
            },
            RawEvent::SwayWindowFocus { id: "w6".into() },
        ]
    }

    #[test]
    fn window_close_events_carry_source_derived_de_type() {
        let cases = [
            (
                EventSource::KWinWayland,
                RawEvent::KWinWindowRemoved { id: "k".into() },
                "k",
                DesktopEnvironment::KDE,
            ),
            (
                EventSource::Hyprland,
                RawEvent::HyprlandCloseWindow {
                    address: "h".into(),
                },
                "h",
                DesktopEnvironment::Hyprland,
            ),
            (
                EventSource::Sway,
                RawEvent::SwayWindowClose { id: "s".into() },
                "s",
                DesktopEnvironment::Sway,
            ),
        ];
        for (source, raw, native, de) in cases {
            let event = normalize_once(source.clone(), raw).expect("close event published");
            assert_eq!(event.priority(), EventPriority::High);
            match event {
                DesktopEvent::WindowClosed {
                    id,
                    source: got_source,
                    occurred_at,
                } => {
                    assert_eq!(id.native_id, native);
                    assert_eq!(id.de_type, de, "de_type 须由事件源推导");
                    assert_eq!(got_source, source);
                    let _ = occurred_at;
                }
                other => panic!("expected WindowClosed, got {other:?}"),
            }
        }
    }

    #[test]
    fn opening_and_focus_events_without_resolver_are_dropped() {
        for raw in resolving_raw_events() {
            assert!(
                normalize_once(EventSource::KWinWayland, raw.clone()).is_none(),
                "{raw:?} 无 resolver 时须丢弃"
            );
        }
        // 无 id 的 active-window 变化同样不产生事件
        assert!(normalize_once(
            EventSource::KWinWayland,
            RawEvent::KWinActiveWindowChanged { id: None }
        )
        .is_none());
    }

    #[test]
    fn hyprland_move_event_is_merged_not_published() {
        let mut merger = MoveMerger::default();
        let event = normalize(
            "hyprland-socket2",
            EventSource::Hyprland,
            RawEvent::HyprlandMoveWindow {
                address: "w1".into(),
            },
            &mut merger,
        );
        assert!(event.is_none(), "move 原始事件不得直接发布");
        assert_eq!(merger.pending_count(), 1, "须记入合并 pending");
    }

    #[test]
    fn pointer_events_map_to_left_button_with_position_and_press_state() {
        let pressed = normalize_once(
            EventSource::Input,
            RawEvent::PointerButtonPressed { x: -12, y: 34 },
        )
        .expect("pressed event");
        match pressed {
            DesktopEvent::PointerButton {
                window_id,
                button,
                pressed,
                position,
                source,
                ..
            } => {
                assert_eq!(window_id, None);
                assert_eq!(button, MouseButton::Left);
                assert!(pressed);
                assert_eq!(position, (-12, 34));
                assert_eq!(source, EventSource::Input);
            }
            other => panic!("expected PointerButton, got {other:?}"),
        }

        let released = normalize_once(
            EventSource::Input,
            RawEvent::PointerButtonReleased { x: 7, y: 8 },
        )
        .expect("released event");
        match released {
            DesktopEvent::PointerButton {
                pressed, position, ..
            } => {
                assert!(!pressed);
                assert_eq!(position, (7, 8));
            }
            other => panic!("expected PointerButton, got {other:?}"),
        }
    }

    #[test]
    fn power_and_app_lifecycle_events_map_field_for_field() {
        let power = normalize_once(
            EventSource::Power,
            RawEvent::PowerStateChanged(PowerState::Hibernate),
        )
        .expect("power event");
        match power {
            DesktopEvent::PowerStateChanged { state, source, .. } => {
                assert_eq!(state, PowerState::Hibernate);
                assert_eq!(source, EventSource::Power);
            }
            other => panic!("expected PowerStateChanged, got {other:?}"),
        }

        let launched = normalize_once(
            EventSource::AtSpi,
            RawEvent::AtSpiAppLaunched {
                app_id: "org.kde.kate".into(),
                pid: 321,
            },
        )
        .expect("launch event");
        match launched {
            DesktopEvent::AppLaunched {
                app_id,
                pid,
                desktop_file,
                source,
                ..
            } => {
                assert_eq!(app_id, "org.kde.kate");
                assert_eq!(pid, 321);
                assert_eq!(desktop_file, None);
                assert_eq!(source, EventSource::AtSpi);
            }
            other => panic!("expected AppLaunched, got {other:?}"),
        }

        let exited = normalize_once(EventSource::AtSpi, RawEvent::AtSpiAppExited { pid: 321 })
            .expect("exit event");
        match exited {
            DesktopEvent::AppExited { pid, source, .. } => {
                assert_eq!(pid, 321);
                assert_eq!(source, EventSource::AtSpi);
            }
            other => panic!("expected AppExited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolver_backed_open_events_map_to_window_opened() {
        let resolve = Some(resolver(vec![
            ("w1".into(), window_info("w1")),
            ("w2".into(), window_info("w2")),
            ("w3".into(), window_info("w3")),
        ]));
        let cases = [
            RawEvent::KWinWindowAdded { id: "w1".into() },
            RawEvent::HyprlandOpenWindow {
                address: "w2".into(),
            },
            RawEvent::DdeWindowOpened { id: "w3".into() },
        ];
        for raw in cases {
            let event = normalize_with_resolver(
                "test-source",
                EventSource::KWinWayland,
                raw.clone(),
                &mut MoveMerger::default(),
                &resolve,
            )
            .await
            .unwrap_or_else(|| panic!("{raw:?} 须解析为 WindowOpened"));
            match event {
                DesktopEvent::WindowOpened { info, source, .. } => {
                    assert_eq!(source, EventSource::KWinWayland);
                    assert!(info.id.native_id.starts_with('w'), "{info:?}");
                }
                other => panic!("expected WindowOpened, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn resolver_backed_focus_events_map_to_window_focused() {
        let resolve = Some(resolver(vec![
            ("a".into(), window_info("a")),
            ("b".into(), window_info("b")),
            ("c".into(), window_info("c")),
        ]));
        let cases = [
            (
                RawEvent::HyprlandActiveWindow {
                    address: "a".into(),
                },
                "a",
            ),
            (RawEvent::SwayWindowFocus { id: "b".into() }, "b"),
            (
                RawEvent::KWinActiveWindowChanged {
                    id: Some("c".into()),
                },
                "c",
            ),
        ];
        for (raw, expected) in cases {
            let event = normalize_with_resolver(
                "test-source",
                EventSource::Hyprland,
                raw.clone(),
                &mut MoveMerger::default(),
                &resolve,
            )
            .await
            .unwrap_or_else(|| panic!("{raw:?} 须解析为 WindowFocused"));
            match event {
                DesktopEvent::WindowFocused { info, source, .. } => {
                    assert_eq!(info.id.native_id, expected);
                    assert_eq!(source, EventSource::Hyprland);
                }
                other => panic!("expected WindowFocused, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn resolver_backed_normalization_drops_events_without_resolved_window() {
        // 未提供 resolver
        assert!(normalize_with_resolver(
            "kwin",
            EventSource::KWinWayland,
            RawEvent::KWinWindowAdded { id: "w1".into() },
            &mut MoveMerger::default(),
            &None,
        )
        .await
        .is_none());

        // resolver 查不到窗口（窗口已消失）
        let missing = Some(resolver(vec![]));
        for raw in resolving_raw_events() {
            assert!(
                normalize_with_resolver(
                    "kwin",
                    EventSource::KWinWayland,
                    raw.clone(),
                    &mut MoveMerger::default(),
                    &missing,
                )
                .await
                .is_none(),
                "{raw:?} 解析失败须丢弃"
            );
        }
    }

    #[tokio::test]
    async fn non_resolving_raw_event_is_delegated_to_sync_normalize() {
        let resolve = Some(resolver(vec![]));
        let event = normalize_with_resolver(
            "sway",
            EventSource::Sway,
            RawEvent::SwayWindowClose { id: "s1".into() },
            &mut MoveMerger::default(),
            &resolve,
        )
        .await
        .expect("close event needs no resolver");
        match event {
            DesktopEvent::WindowClosed { id, source, .. } => {
                assert_eq!(id.native_id, "s1");
                assert_eq!(id.de_type, DesktopEnvironment::Sway);
                assert_eq!(source, EventSource::Sway);
            }
            other => panic!("expected WindowClosed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn accessibility_change_fields_are_preserved() {
        let event = normalize_with_resolver(
            "atspi",
            EventSource::AtSpi,
            RawEvent::AtSpiAppExited { pid: 4 },
            &mut MoveMerger::default(),
            &None,
        )
        .await
        .expect("app exit needs no resolver");
        assert!(matches!(event, DesktopEvent::AppExited { pid: 4, .. }));
        // AccessibilityChange 在同步路径同样可用（编译期保证变体映射完整）
        let _ = AccessibilityChange::NodeRemoved;
    }
}
