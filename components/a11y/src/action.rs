//! 元素操作封装（设计文档 §14.4 `a11y::action`）。
//!
//! click 优先 AT-SPI Action 接口（`DoAction(0)`，实测 GTK/Qt 的动作名
//! 均为 "Click"/"press"）；元素无 Action 能力时降级为中心坐标点击，
//! 经 [`PointerInput`] trait 注入——与输入子系统之间以 trait
//! 依赖解耦（设计 §14.4「以 trait 依赖而非硬编码实例」）。
//!
//! 指针通道由调用方（daemon）按会话装配结果传入：组件自身不持有输入后端，
//! 避免「本会话没有输入链」与「元素没有几何」这两类失败被同一个占位实现
//! 冒充（前者是后端不可用，后者是元素无法定位）。

use crate::atspi_bridge::AtspiBridge;
use crate::tree::{AtspiState, ElementNode};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{MouseButton, Rect};
use async_trait::async_trait;

/// 指针注入抽象（输入子系统实现此 trait 后接入）。
#[async_trait]
pub trait PointerInput: Send + Sync {
    /// 移动指针到屏幕绝对坐标。
    async fn mouse_move(&self, x: i32, y: i32) -> Result<()>;
    /// 在当前位置点击指定按键。
    async fn mouse_click(&self, button: MouseButton) -> Result<()>;
}

/// 坐标降级的触发原因。两种原因都会走到坐标点击，但失败时的可观察文案
/// 必须分开：把「有动作接口但主动作执行失败」说成「没有动作接口」是与
/// 本类缺陷同一方向的错误归因（C-103）。
#[derive(Clone, Copy, Debug)]
enum FallbackCause {
    /// 元素没有 AT-SPI Action 接口，或 `NActions` 为 0。
    NoActionInterface,
    /// 元素有 Action 接口，但 `DoAction(0)` 返回 `false`。
    ActionRefused,
}

impl FallbackCause {
    /// 失败文案里的原因短语（与「没有可用几何」「指针后端不可用」并列）。
    fn describe(self) -> &'static str {
        match self {
            Self::NoActionInterface => "no AT-SPI action interface",
            Self::ActionRefused => "primary AT-SPI action returned false",
        }
    }
}

/// 元素操作封装。
pub struct ElementActions {
    bridge: AtspiBridge,
}

impl ElementActions {
    pub fn new(bridge: AtspiBridge) -> Self {
        Self { bridge }
    }

    pub fn bridge(&self) -> &AtspiBridge {
        &self.bridge
    }

    // ───────────────────── 接口能力探测 ─────────────────────

    /// 元素是否实现 AT-SPI Action 接口。
    pub async fn has_action_interface(&self, element: &ElementNode) -> bool {
        self.bridge
            .has_interface_public(&element.bus_name, &element.path, "org.a11y.atspi.Action")
            .await
    }

    /// 元素是否实现 Text 接口。
    pub async fn has_text_interface(&self, element: &ElementNode) -> bool {
        self.bridge
            .has_interface_public(&element.bus_name, &element.path, "org.a11y.atspi.Text")
            .await
    }

    /// 元素是否实现 EditableText 接口且处于可编辑状态。
    pub async fn is_editable(&self, element: &ElementNode) -> bool {
        if !element.states.contains(AtspiState::EDITABLE) {
            return false;
        }
        self.bridge
            .has_interface_public(
                &element.bus_name,
                &element.path,
                "org.a11y.atspi.EditableText",
            )
            .await
    }

    // ───────────────────── 设计 §14.4 四操作 ─────────────────────

    /// 点击元素：优先 AT-SPI Action 接口，降级中心坐标点击。
    ///
    /// 降级要求元素有可用几何：宽高非正的包围盒（未映射/已移出屏幕）会让
    /// 中心点落到 (0,0) 一类无意义坐标，注入后表现为「点到了别处」的静默
    /// 成功——C-074 明确禁止，故此处以「元素没有可用几何」拒绝，与指针通道
    /// 缺失（后端不可用）分属两种原因。
    pub async fn click(&self, element: &ElementNode, pointer: &dyn PointerInput) -> Result<()> {
        let mut cause = FallbackCause::NoActionInterface;
        if self.has_action_interface(element).await {
            let p = self
                .bridge
                .proxy_for(
                    element.bus_name.as_str(),
                    element.path.as_str(),
                    "org.a11y.atspi.Action",
                )
                .await?;
            let n_actions: i32 = p
                .get_property("NActions")
                .await
                .map_err(|e| AgentShellError::DBus(format!("Action.NActions: {e}")))?;
            if n_actions > 0 {
                let ok: bool = AtspiBridge::call_checked(
                    &p,
                    "DoAction",
                    &(0,), // index 0 = 主动作（GTK "Click" / Qt "press"）
                    "Action.DoAction",
                )
                .await?;
                if ok {
                    return Ok(());
                }
                tracing::warn!(
                    path = %element.path,
                    "DoAction returned false; falling back to coordinate click"
                );
                cause = FallbackCause::ActionRefused;
            }
        }
        // 降级：中心坐标 → 移动 + 左键点击
        let rect = self
            .bridge
            .get_extents(&element.bus_name, &element.path)
            .await
            .map_err(|e| match e {
                // 总线不可达是会话级失败，不能被说成「这个元素没有几何」
                AgentShellError::BackendUnavailable(msg) => {
                    AgentShellError::BackendUnavailable(msg)
                }
                other => AgentShellError::NotSupported(format!(
                    "element {} is not clickable by AT-SPI action ({}) and its geometry is \
                     unreadable: {other}",
                    element.path,
                    cause.describe()
                )),
            })?;
        let (cx, cy) = click_point(rect, &element.path, cause)?;
        pointer.mouse_move(cx, cy).await?;
        pointer.mouse_click(MouseButton::Left).await
    }

    /// 聚焦元素：AT-SPI Component.GrabFocus；失败降级 Action.DoAction(0)。
    pub async fn focus(&self, element: &ElementNode) -> Result<()> {
        let component = self
            .bridge
            .proxy_for(
                element.bus_name.as_str(),
                element.path.as_str(),
                "org.a11y.atspi.Component",
            )
            .await?;
        let ok: bool =
            AtspiBridge::call_checked(&component, "GrabFocus", &(), "Component.GrabFocus").await?;
        if ok {
            return Ok(());
        }
        // 降级：有 Action 的元素触发主动作通常等效聚焦
        if self.has_action_interface(element).await {
            let action = self
                .bridge
                .proxy_for(
                    element.bus_name.as_str(),
                    element.path.as_str(),
                    "org.a11y.atspi.Action",
                )
                .await?;
            return AtspiBridge::call_checked(
                &action,
                "DoAction",
                &(0,),
                "Action.DoAction(focus fallback)",
            )
            .await
            .and_then(|ok| {
                if ok {
                    Ok(())
                } else {
                    Err(AgentShellError::DBus("focus fallback failed".into()))
                }
            });
        }
        Err(AgentShellError::DBus(format!(
            "GrabFocus unsupported for {}",
            element.path
        )))
    }

    /// 获取元素文本：`GetText(0, CharacterCount)` 取全文——CharacterCount
    /// 语义等价全文；Qt atspi 对负值区间按字面处理实测不可靠，故不用
    /// -1 作终点。
    pub async fn get_text(&self, element: &ElementNode) -> Result<String> {
        let text = self
            .bridge
            .proxy_for(
                element.bus_name.as_str(),
                element.path.as_str(),
                "org.a11y.atspi.Text",
            )
            .await?;
        // 终点偏移用 CharacterCount 而非 -1：Qt atspi 按字面区间处理负值会出错
        let count: i32 = text
            .get_property("CharacterCount")
            .await
            .map_err(|e| AgentShellError::DBus(format!("Text.CharacterCount: {e}")))?;
        // 实测 GTK atspi GetText 只返回 s（无 start/end offset 附加值）
        let content: String =
            AtspiBridge::call_checked(&text, "GetText", &(0, count), "Text.GetText").await?;
        Ok(content)
    }

    /// 输入文本：EditableText.SetTextContents 整体覆写。
    pub async fn set_text(&self, element: &ElementNode, contents: &str) -> Result<()> {
        if !self.is_editable(element).await {
            return Err(AgentShellError::BackendUnavailable(format!(
                "element {} is not editable (missing EditableText or EDITABLE state)",
                element.path
            )));
        }
        let editable = self
            .bridge
            .proxy_for(
                element.bus_name.as_str(),
                element.path.as_str(),
                "org.a11y.atspi.EditableText",
            )
            .await?;
        let ok: bool = AtspiBridge::call_checked(
            &editable,
            "SetTextContents",
            &(contents,),
            "EditableText.SetTextContents",
        )
        .await?;
        if ok {
            Ok(())
        } else {
            Err(AgentShellError::DBus(
                "SetTextContents returned false".into(),
            ))
        }
    }
}

/// 坐标降级的目标点：空包围盒（宽或高非正）不可点击。
///
/// 空包围盒的元素（未映射、滚动出可视区、toolkit 不实现 Component）在
/// 屏幕上没有可命中的像素；按中心注入会落到 (0,0) 或负坐标，表现为点了
/// 别处的静默成功。降级原因随 `cause` 分别成句——「没有动作接口」与
/// 「主动作执行失败」不是同一种元素能力缺失。
fn click_point(rect: Rect, path: &str, cause: FallbackCause) -> Result<(i32, i32)> {
    if rect.width <= 0 || rect.height <= 0 {
        return Err(AgentShellError::NotSupported(format!(
            "element {path} has no usable geometry ({}x{} at {},{}); it is not clickable by \
             AT-SPI action ({}), so there is nothing to click",
            rect.width,
            rect.height,
            rect.x,
            rect.y,
            cause.describe()
        )));
    }
    Ok(ElementNode::center_of(rect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atspi_bridge::testkit::{MockBus, MockNode, APP_BUS};
    use crate::tree::{AtspiRole, AtspiState};
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[test]
    fn click_point_uses_rect_center() {
        let rect = Rect {
            x: 100,
            y: 50,
            width: 40,
            height: 20,
        };
        assert_eq!(
            click_point(rect, "/x", FallbackCause::NoActionInterface).unwrap(),
            (120, 60)
        );
    }

    /// 空包围盒必须报「元素没有几何」，而不是把 (0,0) 当作可点击目标；
    /// 两种降级原因分别成句，不再一律说成「没有动作接口」。
    #[test]
    fn click_point_rejects_empty_geometry() {
        for cause in [
            FallbackCause::NoActionInterface,
            FallbackCause::ActionRefused,
        ] {
            for (width, height) in [(0, 20), (40, 0), (0, 0), (-1, 20)] {
                let rect = Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                };
                let err = click_point(rect, "/org/example/ghost", cause).unwrap_err();
                assert!(
                    matches!(err, AgentShellError::NotSupported(_)),
                    "empty geometry must be a not-supported error, got {err:?}"
                );
                let message = err.to_string();
                assert!(
                    message.contains("/org/example/ghost")
                        && message.contains("no usable geometry"),
                    "message must name the element and the cause: {message}"
                );
                assert!(
                    message.contains(cause.describe()),
                    "message must carry the actual fallback cause ({:?}): {message}",
                    cause
                );
                assert!(
                    !message.contains("pointer input backend"),
                    "element geometry failure must not be blamed on the pointer backend: {message}"
                );
            }
        }
        // 「主动作执行失败」不得被说成「没有动作接口」（同一缺陷的反向归因）。
        let err = click_point(
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            "/org/example/refuse",
            FallbackCause::ActionRefused,
        )
        .unwrap_err();
        assert!(
            !err.to_string().contains("no AT-SPI action interface"),
            "a refused primary action must not be reported as a missing action interface: {err}"
        );
    }

    fn skip(what: &str) {
        eprintln!("SKIP: dbus-daemon unavailable; {what}");
    }

    fn element(path: &str) -> ElementNode {
        ElementNode {
            bus_name: APP_BUS.to_string(),
            path: path.to_string(),
            name: "e".to_string(),
            role: AtspiRole {
                code: 43,
                name: "push button".to_string(),
            },
            // 元素视图来自调用方（query 结果）：默认带 EDITABLE，便于编辑路径。
            states: AtspiState(1 << 7),
        }
    }

    /// 记录指针注入调用的假后端。
    #[derive(Default)]
    struct RecordingPointer {
        moves: Mutex<Vec<(i32, i32)>>,
        clicks: Mutex<Vec<MouseButton>>,
    }

    impl RecordingPointer {
        fn moves(&self) -> Vec<(i32, i32)> {
            self.moves.lock().expect("moves lock").clone()
        }

        fn clicks(&self) -> Vec<MouseButton> {
            self.clicks.lock().expect("clicks lock").clone()
        }
    }

    #[async_trait]
    impl PointerInput for RecordingPointer {
        async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
            self.moves.lock().expect("moves lock").push((x, y));
            Ok(())
        }

        async fn mouse_click(&self, button: MouseButton) -> Result<()> {
            self.clicks.lock().expect("clicks lock").push(button);
            Ok(())
        }
    }

    /// 有 Action 接口且 DoAction 成功：不得再走坐标路径。
    #[tokio::test]
    async fn click_uses_primary_action_without_pointer_input() {
        let Some(mock) = MockBus::start().await else {
            skip("click_uses_primary_action_without_pointer_input");
            return;
        };
        mock.setup_basic().await;
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/btn");

        assert!(actions.has_action_interface(&el).await);
        assert!(actions.has_text_interface(&el).await);
        assert!(actions.is_editable(&el).await);

        let pointer = RecordingPointer::default();
        actions.click(&el, &pointer).await.expect("primary action");
        assert!(pointer.moves().is_empty(), "no coordinate fallback");
        assert!(pointer.clicks().is_empty(), "no coordinate fallback");
    }

    /// NActions=0：降级为中心坐标点击（元素中心而非左上角）。
    #[tokio::test]
    async fn click_falls_back_to_element_center_when_no_actions() {
        let Some(mock) = MockBus::start().await else {
            skip("click_falls_back_to_element_center_when_no_actions");
            return;
        };
        mock.setup_basic().await;
        mock.set_node(
            "/app/win/btn",
            MockNode {
                n_actions: 0,
                extents: (10, 20, 30, 40),
                ..MockNode::default()
            },
        );
        let actions = ElementActions::new(mock.bridge().await);

        let pointer = RecordingPointer::default();
        actions
            .click(&element("/app/win/btn"), &pointer)
            .await
            .expect("coordinate fallback");
        assert_eq!(pointer.moves(), vec![(25, 40)]);
        assert_eq!(pointer.clicks(), vec![MouseButton::Left]);
    }

    /// DoAction 返回 false：仍可降级点击；几何不可用时文案必须点名「动作被拒」，
    /// 不能说成「没有动作接口」。
    #[tokio::test]
    async fn click_falls_back_when_primary_action_refused() {
        let Some(mock) = MockBus::start().await else {
            skip("click_falls_back_when_primary_action_refused");
            return;
        };
        mock.setup_basic().await;
        mock.set_node(
            "/app/win/btn",
            MockNode {
                n_actions: 1,
                action_result: false,
                extents: (0, 0, 10, 10),
                ..MockNode::default()
            },
        );
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/btn");

        let pointer = RecordingPointer::default();
        actions.click(&el, &pointer).await.expect("fallback click");
        assert_eq!(pointer.moves(), vec![(5, 5)]);
        assert_eq!(pointer.clicks(), vec![MouseButton::Left]);

        mock.set_node(
            "/app/win/btn",
            MockNode {
                n_actions: 1,
                action_result: false,
                extents: (0, 0, 0, 0),
                ..MockNode::default()
            },
        );
        let pointer = RecordingPointer::default();
        let err = actions
            .click(&el, &pointer)
            .await
            .expect_err("empty geometry after refusal must fail");
        assert!(matches!(err, AgentShellError::NotSupported(_)), "{err:?}");
        let message = err.to_string();
        assert!(
            message.contains("primary AT-SPI action returned false"),
            "{message}"
        );
        assert!(
            !message.contains("no AT-SPI action interface"),
            "refused action must not be reported as a missing interface: {message}"
        );
        assert!(pointer.moves().is_empty());
    }

    /// 无 Action 接口：几何可用则坐标点击，几何为空则报「没有动作接口」。
    #[tokio::test]
    async fn click_without_action_interface_uses_geometry_or_reports_cause() {
        let Some(mock) = MockBus::start().await else {
            skip("click_without_action_interface_uses_geometry_or_reports_cause");
            return;
        };
        mock.setup_basic().await;
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/ghost");
        assert!(!actions.has_action_interface(&el).await);

        let pointer = RecordingPointer::default();
        let err = actions
            .click(&el, &pointer)
            .await
            .expect_err("ghost has no geometry");
        assert!(matches!(err, AgentShellError::NotSupported(_)), "{err:?}");
        assert!(
            err.to_string().contains("no AT-SPI action interface"),
            "{err}"
        );
        assert!(pointer.moves().is_empty(), "no click without geometry");

        mock.set_node(
            "/app/win/ghost",
            MockNode {
                extents: (5, 6, 7, 8),
                ..MockNode::default()
            },
        );
        let pointer = RecordingPointer::default();
        actions
            .click(&el, &pointer)
            .await
            .expect("geometry fallback");
        assert_eq!(pointer.moves(), vec![(8, 10)]);
        assert_eq!(pointer.clicks(), vec![MouseButton::Left]);
    }

    /// 空包围盒在注入指针之前就被拒绝：不能把 (0,0) 当可点击目标。
    #[tokio::test]
    async fn click_rejects_empty_geometry_without_touching_pointer() {
        let Some(mock) = MockBus::start().await else {
            skip("click_rejects_empty_geometry_without_touching_pointer");
            return;
        };
        mock.setup_basic().await;
        mock.set_node(
            "/app/win/btn",
            MockNode {
                n_actions: 0,
                extents: (0, 0, 0, 0),
                ..MockNode::default()
            },
        );
        let actions = ElementActions::new(mock.bridge().await);

        let pointer = RecordingPointer::default();
        let err = actions
            .click(&element("/app/win/btn"), &pointer)
            .await
            .expect_err("empty geometry is not clickable");
        assert!(matches!(err, AgentShellError::NotSupported(_)), "{err:?}");
        assert!(err.to_string().contains("no usable geometry"), "{err}");
        assert!(pointer.moves().is_empty());
        assert!(pointer.clicks().is_empty());
    }

    /// 几何读取失败（节点不实现 Component/调用出错）→ NotSupported 且保留
    /// 降级原因；不能误报成指针后端不可用。
    #[tokio::test]
    async fn click_maps_unreadable_geometry_to_not_supported() {
        let Some(mock) = MockBus::start().await else {
            skip("click_maps_unreadable_geometry_to_not_supported");
            return;
        };
        mock.setup_basic().await;
        mock.set_node(
            "/app/win/btn",
            MockNode {
                n_actions: 0,
                fail: Some("GetExtents".to_string()),
                ..MockNode::default()
            },
        );
        let actions = ElementActions::new(mock.bridge().await);

        let pointer = RecordingPointer::default();
        let err = actions
            .click(&element("/app/win/btn"), &pointer)
            .await
            .expect_err("unreadable geometry must fail");
        assert!(matches!(err, AgentShellError::NotSupported(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("geometry is unreadable"), "{message}");
        assert!(message.contains("no AT-SPI action interface"), "{message}");
        assert!(
            !message.contains("pointer input backend"),
            "geometry failure must not blame the pointer backend: {message}"
        );
        assert!(pointer.moves().is_empty());
    }

    /// focus：GrabFocus 优先，失败降级 DoAction(0)，两者都不可用才报错。
    #[tokio::test]
    async fn focus_prefers_component_grab_focus_then_action() {
        let Some(mock) = MockBus::start().await else {
            skip("focus_prefers_component_grab_focus_then_action");
            return;
        };
        mock.setup_basic().await;
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/btn");

        actions.focus(&el).await.expect("GrabFocus");

        mock.set_node(
            "/app/win/btn",
            MockNode {
                focus_result: false,
                action_result: true,
                ..MockNode::default()
            },
        );
        actions.focus(&el).await.expect("action fallback");

        mock.set_node(
            "/app/win/btn",
            MockNode {
                focus_result: false,
                action_result: false,
                ..MockNode::default()
            },
        );
        let err = actions.focus(&el).await.expect_err("refused fallback");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("focus fallback failed"), "{err}");

        let ghost = element("/app/win/ghost");
        let err = actions
            .focus(&ghost)
            .await
            .expect_err("ghost has no action fallback");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("GrabFocus unsupported for /app/win/ghost"),
            "{err}"
        );
    }

    /// GetText 的区间终点必须是 CharacterCount（不是 -1）：mock 对错误区间报错。
    #[tokio::test]
    async fn get_text_reads_full_character_range() {
        let Some(mock) = MockBus::start().await else {
            skip("get_text_reads_full_character_range");
            return;
        };
        mock.setup_basic().await;
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/btn");

        assert_eq!(actions.get_text(&el).await.unwrap(), "hello");

        mock.set_node(
            "/app/win/btn",
            MockNode {
                text_count: 0,
                text: String::new(),
                ..MockNode::default()
            },
        );
        assert_eq!(actions.get_text(&el).await.unwrap(), "");

        mock.set_node(
            "/app/win/btn",
            MockNode {
                text_count: 9,
                text: "hello".to_string(),
                ..MockNode::default()
            },
        );
        assert_eq!(
            actions.get_text(&el).await.unwrap(),
            "hello",
            "GetText must use CharacterCount as the end offset"
        );
    }

    /// set_text：必须同时满足 EDITABLE 状态与 EditableText 接口；写入结果
    /// 为 false 时如实报错。
    #[tokio::test]
    async fn set_text_requires_editable_state_and_interface() {
        let Some(mock) = MockBus::start().await else {
            skip("set_text_requires_editable_state_and_interface");
            return;
        };
        mock.setup_basic().await;
        let actions = ElementActions::new(mock.bridge().await);
        let el = element("/app/win/btn");

        actions
            .set_text(&el, "typed")
            .await
            .expect("editable write");

        mock.set_node(
            "/app/win/btn",
            MockNode {
                states: vec![1 << 7],
                expected_text: Some("typed".to_string()),
                set_text_result: false,
                ..MockNode::default()
            },
        );
        let err = actions
            .set_text(&el, "typed")
            .await
            .expect_err("refused write must fail");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(
            err.to_string().contains("SetTextContents returned false"),
            "{err}"
        );

        // 有 EditableText 接口但状态不是 EDITABLE：不可编辑。
        let not_editable = ElementNode {
            states: AtspiState(0),
            ..element("/app/win/btn")
        };
        let err = actions
            .set_text(&not_editable, "typed")
            .await
            .expect_err("missing EDITABLE state must fail");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("is not editable"), "{err}");

        // 状态可编辑但没有 EditableText 接口：同样不可编辑。
        mock.set_node(
            "/app/win/ghost",
            MockNode {
                states: vec![1 << 7],
                ..MockNode::default()
            },
        );
        let err = actions
            .set_text(&element("/app/win/ghost"), "typed")
            .await
            .expect_err("missing EditableText interface must fail");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }
}
