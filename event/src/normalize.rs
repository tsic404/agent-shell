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
    use crate::adapter::MOVE_MERGE_WINDOW;
    use crate::DesktopEvent;
    use agent_shell_core::services::PowerState;
    use agent_shell_core::types::{DesktopEnvironment, WindowInfo};
    use parking_lot::Mutex;
    use std::sync::Arc;

    fn window_info(native_id: &str) -> WindowInfo {
        WindowInfo {
            id: agent_shell_core::types::WindowId {
                native_id: native_id.into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: "title".into(),
            app_id: "app".into(),
            pid: 5,
            geometry: Rect {
                x: 10,
                y: 20,
                width: 300,
                height: 200,
            },
            frame_geometry: Rect::default(),
            states: vec![],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: agent_shell_core::types::WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }
    }

    fn resolver(info: Option<WindowInfo>, seen: Arc<Mutex<Vec<String>>>) -> Option<WindowResolver> {
        Some(Arc::new(move |id: &str| {
            seen.lock().push(id.to_string());
            let info = info.clone();
            Box::pin(async move { info })
        }))
    }

    #[test]
    fn resolver_requiring_events_are_dropped_on_sync_path() {
        let mut merger = MoveMerger::default();
        for raw in [
            RawEvent::KWinWindowAdded { id: "1".into() },
            RawEvent::HyprlandOpenWindow {
                address: "0x1".into(),
            },
            RawEvent::DdeWindowOpened { id: "2".into() },
            RawEvent::KWinActiveWindowChanged {
                id: Some("3".into()),
            },
            RawEvent::KWinActiveWindowChanged { id: None },
            RawEvent::HyprlandActiveWindow {
                address: "0x3".into(),
            },
            RawEvent::SwayWindowFocus { id: "4".into() },
        ] {
            assert!(
                normalize("src", EventSource::KWinWayland, raw, &mut merger).is_none(),
                "resolver-requiring event must not produce a sync event"
            );
        }
    }

    #[test]
    fn close_events_carry_source_derived_de_type() {
        let cases = [
            (
                RawEvent::KWinWindowRemoved { id: "kwin".into() },
                EventSource::KWinX11,
                "kwin",
                DesktopEnvironment::KDE,
            ),
            (
                RawEvent::HyprlandCloseWindow {
                    address: "0xabc".into(),
                },
                EventSource::Hyprland,
                "0xabc",
                DesktopEnvironment::Hyprland,
            ),
            (
                RawEvent::SwayWindowClose { id: "sway".into() },
                EventSource::Sway,
                "sway",
                DesktopEnvironment::Sway,
            ),
        ];
        let mut merger = MoveMerger::default();
        for (raw, source, native, de) in cases {
            let event = normalize("src", source.clone(), raw, &mut merger).expect("close event");
            match event {
                DesktopEvent::WindowClosed {
                    id,
                    source: got_source,
                    occurred_at,
                } => {
                    assert_eq!(id.native_id, native);
                    assert_eq!(id.de_type, de);
                    assert_eq!(got_source, source);
                    assert!(occurred_at.elapsed() < std::time::Duration::from_secs(5));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn move_events_only_become_pending_without_emitting_zero_geometry() {
        let mut merger = MoveMerger::default();
        let event = normalize(
            "hyprland",
            EventSource::Hyprland,
            RawEvent::HyprlandMoveWindow {
                address: "0x1".into(),
            },
            &mut merger,
        );
        assert!(event.is_none());
        assert_eq!(merger.pending_count(), 1);
        assert!(MOVE_MERGE_WINDOW > std::time::Duration::ZERO);
    }

    #[test]
    fn pointer_buttons_map_to_left_button_events() {
        let mut merger = MoveMerger::default();
        let pressed = normalize(
            "libei",
            EventSource::Input,
            RawEvent::PointerButtonPressed { x: 7, y: 8 },
            &mut merger,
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
                assert!(window_id.is_none());
                assert_eq!(button, agent_shell_core::types::MouseButton::Left);
                assert!(pressed);
                assert_eq!(position, (7, 8));
                assert_eq!(source, EventSource::Input);
            }
            other => panic!("unexpected {other:?}"),
        }

        let released = normalize(
            "libei",
            EventSource::Input,
            RawEvent::PointerButtonReleased { x: 9, y: 10 },
            &mut merger,
        )
        .expect("released event");
        match released {
            DesktopEvent::PointerButton {
                pressed, position, ..
            } => {
                assert!(!pressed);
                assert_eq!(position, (9, 10));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn power_and_atspi_events_map_to_system_events() {
        let mut merger = MoveMerger::default();
        let power = normalize(
            "upower",
            EventSource::Power,
            RawEvent::PowerStateChanged(PowerState::Hibernate),
            &mut merger,
        )
        .expect("power event");
        assert!(matches!(
            power,
            DesktopEvent::PowerStateChanged {
                state: PowerState::Hibernate,
                ..
            }
        ));

        let launched = normalize(
            "atspi",
            EventSource::AtSpi,
            RawEvent::AtSpiAppLaunched {
                app_id: "org.kde.kate".into(),
                pid: 700,
            },
            &mut merger,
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
                assert_eq!(pid, 700);
                assert!(desktop_file.is_none());
                assert_eq!(source, EventSource::AtSpi);
            }
            other => panic!("unexpected {other:?}"),
        }

        let exited = normalize(
            "atspi",
            EventSource::AtSpi,
            RawEvent::AtSpiAppExited { pid: 701 },
            &mut merger,
        )
        .expect("exit event");
        match exited {
            DesktopEvent::AppExited { pid, source, .. } => {
                assert_eq!(pid, 701);
                assert_eq!(source, EventSource::AtSpi);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolver_path_maps_open_and_focus_variants() {
        let mut merger = MoveMerger::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let resolver = resolver(Some(window_info("resolved")), seen.clone());

        let opened = normalize_with_resolver(
            "kwin",
            EventSource::KWinWayland,
            RawEvent::KWinWindowAdded { id: "1".into() },
            &mut merger,
            &resolver,
        )
        .await
        .expect("open event");
        assert!(matches!(opened, DesktopEvent::WindowOpened { .. }));

        let dde = normalize_with_resolver(
            "treeland",
            EventSource::Treeland,
            RawEvent::DdeWindowOpened { id: "2".into() },
            &mut merger,
            &resolver,
        )
        .await
        .expect("dde open event");
        assert!(matches!(dde, DesktopEvent::WindowOpened { .. }));

        let hypr = normalize_with_resolver(
            "hyprland",
            EventSource::Hyprland,
            RawEvent::HyprlandOpenWindow {
                address: "0x3".into(),
            },
            &mut merger,
            &resolver,
        )
        .await
        .expect("hypr open event");
        assert!(matches!(hypr, DesktopEvent::WindowOpened { .. }));

        for raw in [
            RawEvent::HyprlandActiveWindow {
                address: "0x4".into(),
            },
            RawEvent::SwayWindowFocus { id: "5".into() },
            RawEvent::KWinActiveWindowChanged {
                id: Some("6".into()),
            },
        ] {
            let focused = normalize_with_resolver(
                "src",
                EventSource::KWinWayland,
                raw,
                &mut merger,
                &resolver,
            )
            .await
            .expect("focus event");
            match focused {
                DesktopEvent::WindowFocused { info, .. } => {
                    assert_eq!(info.id.native_id, "resolved");
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        assert_eq!(seen.lock().as_slice(), ["1", "2", "0x3", "0x4", "5", "6"]);
    }

    #[tokio::test]
    async fn resolver_path_delegates_non_resolving_variants() {
        let mut merger = MoveMerger::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let resolver = resolver(Some(window_info("x")), seen.clone());
        let event = normalize_with_resolver(
            "libei",
            EventSource::Input,
            RawEvent::PointerButtonPressed { x: 1, y: 2 },
            &mut merger,
            &resolver,
        )
        .await
        .expect("delegated event");
        assert!(matches!(event, DesktopEvent::PointerButton { .. }));
        assert!(
            seen.lock().is_empty(),
            "non-resolving event must not query resolver"
        );
    }

    #[tokio::test]
    async fn resolver_missing_or_window_gone_drops_event() {
        let mut merger = MoveMerger::default();
        let raw = RawEvent::KWinWindowAdded { id: "1".into() };
        assert!(
            normalize_with_resolver("kwin", EventSource::KWinWayland, raw, &mut merger, &None)
                .await
                .is_none()
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let resolver = resolver(None, seen.clone());
        assert!(normalize_with_resolver(
            "kwin",
            EventSource::KWinWayland,
            RawEvent::KWinWindowAdded { id: "1".into() },
            &mut merger,
            &resolver
        )
        .await
        .is_none());
        assert_eq!(seen.lock().as_slice(), ["1"]);
    }

    #[tokio::test]
    async fn active_window_change_without_id_uses_sync_path() {
        let mut merger = MoveMerger::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let resolver = resolver(Some(window_info("x")), seen.clone());
        assert!(normalize_with_resolver(
            "kwin",
            EventSource::KWinWayland,
            RawEvent::KWinActiveWindowChanged { id: None },
            &mut merger,
            &resolver
        )
        .await
        .is_none());
        assert!(seen.lock().is_empty());
    }
}
