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

    use crate::testsupport::{EnvScope, TestBus};
    use crate::tree::AtspiRole;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Arc, Mutex};

    const BUS: &str = "org.test.AtSpi";

    struct MockAction {
        n_actions: i32,
        accepts: bool,
        last_index: Arc<AtomicI32>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl MockAction {
        #[zbus(property, name = "NActions")]
        fn n_actions(&self) -> i32 {
            self.n_actions
        }

        fn do_action(&self, index: i32) -> bool {
            self.last_index.store(index, Ordering::SeqCst);
            self.accepts
        }
    }

    struct MockComponent {
        rect: (i32, i32, i32, i32),
        grabs_focus: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl MockComponent {
        fn get_extents(&self, _coord_type: u32) -> (i32, i32, i32, i32) {
            self.rect
        }

        fn grab_focus(&self) -> bool {
            self.grabs_focus
        }
    }

    struct MockText {
        count: i32,
        content: String,
        seen: Arc<Mutex<(i32, i32)>>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Text")]
    impl MockText {
        #[zbus(property, name = "CharacterCount")]
        fn character_count(&self) -> i32 {
            self.count
        }

        fn get_text(&self, start: i32, end: i32) -> String {
            *self.seen.lock().unwrap() = (start, end);
            self.content.clone()
        }
    }

    struct MockEditableText {
        accepts: bool,
        written: Arc<Mutex<Option<String>>>,
    }

    #[zbus::interface(name = "org.a11y.atspi.EditableText")]
    impl MockEditableText {
        fn set_text_contents(&self, contents: &str) -> bool {
            *self.written.lock().unwrap() = Some(contents.to_string());
            self.accepts
        }
    }

    #[derive(Default)]
    struct RecordingPointer {
        moves: Mutex<Vec<(i32, i32)>>,
        clicks: Mutex<Vec<MouseButton>>,
    }

    #[async_trait]
    impl PointerInput for RecordingPointer {
        async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
            self.moves.lock().unwrap().push((x, y));
            Ok(())
        }

        async fn mouse_click(&self, button: MouseButton) -> Result<()> {
            self.clicks.lock().unwrap().push(button);
            Ok(())
        }
    }

    fn element_on(bus: &str, path: &str, states: AtspiState) -> ElementNode {
        ElementNode {
            bus_name: bus.into(),
            path: path.into(),
            name: "Control".into(),
            role: AtspiRole {
                code: 43,
                name: "push button".into(),
            },
            states,
        }
    }

    async fn claim(conn: &zbus::Connection, name: &str) {
        conn.request_name(zbus::names::WellKnownName::try_from(name).unwrap())
            .await
            .expect("claim bus name");
    }

    /// 起一条私有总线并把它同时作为 session 与 a11y bus 注入。
    async fn bus_and_env() -> (TestBus, EnvScope) {
        let bus = TestBus::start();
        let runtime = bus.runtime_dir();
        let env = EnvScope::new(&[
            ("DBUS_SESSION_BUS_ADDRESS", Some(bus.address())),
            ("AT_SPI_BUS_ADDRESS", Some(bus.address())),
            ("XDG_RUNTIME_DIR", runtime.to_str()),
        ])
        .await;
        (bus, env)
    }

    #[tokio::test]
    async fn click_prefers_primary_action_over_pointer() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        let index = Arc::new(AtomicI32::new(-1));
        server
            .object_server()
            .at(
                "/btn",
                MockAction {
                    n_actions: 2,
                    accepts: true,
                    last_index: Arc::clone(&index),
                },
            )
            .await
            .expect("register action");
        claim(&server, BUS).await;

        let actions = ElementActions::new(AtspiBridge::deferred());
        let pointer = RecordingPointer::default();
        actions
            .click(&element_on(BUS, "/btn", AtspiState(0)), &pointer)
            .await
            .expect("action click");
        assert_eq!(index.load(Ordering::SeqCst), 0, "primary action index");
        assert!(pointer.moves.lock().unwrap().is_empty());
        assert!(pointer.clicks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn click_falls_back_to_center_when_action_refuses() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        let index = Arc::new(AtomicI32::new(-1));
        server
            .object_server()
            .at(
                "/btn",
                MockAction {
                    n_actions: 1,
                    accepts: false,
                    last_index: Arc::clone(&index),
                },
            )
            .await
            .expect("register action");
        server
            .object_server()
            .at(
                "/btn",
                MockComponent {
                    rect: (100, 50, 40, 20),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        claim(&server, BUS).await;

        let actions = ElementActions::new(AtspiBridge::deferred());
        let pointer = RecordingPointer::default();
        actions
            .click(&element_on(BUS, "/btn", AtspiState(0)), &pointer)
            .await
            .expect("coordinate fallback");
        assert_eq!(index.load(Ordering::SeqCst), 0);
        assert_eq!(*pointer.moves.lock().unwrap(), vec![(120, 60)]);
        assert_eq!(*pointer.clicks.lock().unwrap(), vec![MouseButton::Left]);
    }

    #[tokio::test]
    async fn click_falls_back_when_element_has_no_action_interface() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/plain",
                MockComponent {
                    rect: (10, 20, 8, 6),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        claim(&server, BUS).await;

        let pointer = RecordingPointer::default();
        ElementActions::new(AtspiBridge::deferred())
            .click(&element_on(BUS, "/plain", AtspiState(0)), &pointer)
            .await
            .expect("coordinate fallback");
        assert_eq!(*pointer.moves.lock().unwrap(), vec![(14, 23)]);
        assert_eq!(*pointer.clicks.lock().unwrap(), vec![MouseButton::Left]);
    }

    #[tokio::test]
    async fn click_rejects_empty_geometry_and_names_the_fallback_cause() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/ghost",
                MockComponent {
                    rect: (0, 0, 0, 0),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        let index = Arc::new(AtomicI32::new(-1));
        server
            .object_server()
            .at(
                "/refuse",
                MockAction {
                    n_actions: 1,
                    accepts: false,
                    last_index: Arc::clone(&index),
                },
            )
            .await
            .expect("register action");
        server
            .object_server()
            .at(
                "/refuse",
                MockComponent {
                    rect: (0, 0, 0, 0),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        claim(&server, BUS).await;
        let actions = ElementActions::new(AtspiBridge::deferred());
        let pointer = RecordingPointer::default();

        let err = actions
            .click(&element_on(BUS, "/ghost", AtspiState(0)), &pointer)
            .await
            .expect_err("no usable geometry");
        assert!(matches!(err, AgentShellError::NotSupported(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("/ghost"), "{message}");
        assert!(message.contains("no usable geometry"), "{message}");
        assert!(message.contains("no AT-SPI action interface"), "{message}");

        let err = actions
            .click(&element_on(BUS, "/refuse", AtspiState(0)), &pointer)
            .await
            .expect_err("refused action with no geometry");
        let message = err.to_string();
        assert!(
            message.contains("primary AT-SPI action returned false"),
            "{message}"
        );
        assert!(!message.contains("no AT-SPI action interface"), "{message}");
        assert!(pointer.moves.lock().unwrap().is_empty());
        assert!(pointer.clicks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn interface_probes_and_editable_state_are_reported() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/action",
                MockAction {
                    n_actions: 1,
                    accepts: true,
                    last_index: Arc::new(AtomicI32::new(-1)),
                },
            )
            .await
            .expect("register action");
        server
            .object_server()
            .at(
                "/text",
                MockText {
                    count: 5,
                    content: "hello".into(),
                    seen: Arc::new(Mutex::new((0, 0))),
                },
            )
            .await
            .expect("register text");
        server
            .object_server()
            .at(
                "/editable",
                MockEditableText {
                    accepts: true,
                    written: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .expect("register editable text");
        claim(&server, BUS).await;
        let actions = ElementActions::new(AtspiBridge::deferred());

        assert!(
            actions
                .has_action_interface(&element_on(BUS, "/action", AtspiState(0)))
                .await
        );
        assert!(
            !actions
                .has_action_interface(&element_on(BUS, "/text", AtspiState(0)))
                .await
        );
        assert!(
            actions
                .has_text_interface(&element_on(BUS, "/text", AtspiState(0)))
                .await
        );
        assert!(
            !actions
                .has_text_interface(&element_on(BUS, "/action", AtspiState(0)))
                .await
        );
        assert!(
            !actions
                .is_editable(&element_on(BUS, "/editable", AtspiState(0)))
                .await,
            "EDITABLE state is required"
        );
        assert!(
            actions
                .is_editable(&element_on(BUS, "/editable", AtspiState::EDITABLE))
                .await
        );
        assert!(
            !actions
                .is_editable(&element_on(BUS, "/action", AtspiState::EDITABLE))
                .await,
            "interface is required"
        );
    }

    #[tokio::test]
    async fn focus_prefers_grab_focus_then_falls_back_to_action() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                "/direct",
                MockComponent {
                    rect: (0, 0, 1, 1),
                    grabs_focus: true,
                },
            )
            .await
            .expect("register component");
        let index = Arc::new(AtomicI32::new(-1));
        server
            .object_server()
            .at(
                "/fallback",
                MockComponent {
                    rect: (0, 0, 1, 1),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        server
            .object_server()
            .at(
                "/fallback",
                MockAction {
                    n_actions: 1,
                    accepts: true,
                    last_index: Arc::clone(&index),
                },
            )
            .await
            .expect("register action");
        server
            .object_server()
            .at(
                "/unsupported",
                MockComponent {
                    rect: (0, 0, 1, 1),
                    grabs_focus: false,
                },
            )
            .await
            .expect("register component");
        claim(&server, BUS).await;
        let actions = ElementActions::new(AtspiBridge::deferred());

        actions
            .focus(&element_on(BUS, "/direct", AtspiState(0)))
            .await
            .expect("grab focus");
        actions
            .focus(&element_on(BUS, "/fallback", AtspiState(0)))
            .await
            .expect("action fallback");
        assert_eq!(index.load(Ordering::SeqCst), 0);

        let err = actions
            .focus(&element_on(BUS, "/unsupported", AtspiState(0)))
            .await
            .expect_err("no focus route");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(err.to_string().contains("GrabFocus unsupported"), "{err}");
    }

    #[tokio::test]
    async fn get_text_reads_character_count_as_full_range() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        let seen = Arc::new(Mutex::new((0, 0)));
        server
            .object_server()
            .at(
                "/text",
                MockText {
                    count: 5,
                    content: "hello".into(),
                    seen: Arc::clone(&seen),
                },
            )
            .await
            .expect("register text");
        claim(&server, BUS).await;
        let text = ElementActions::new(AtspiBridge::deferred())
            .get_text(&element_on(BUS, "/text", AtspiState(0)))
            .await
            .expect("get text");
        assert_eq!(text, "hello");
        assert_eq!(*seen.lock().unwrap(), (0, 5));
    }

    #[tokio::test]
    async fn set_text_requires_editable_state_and_reports_refusal() {
        let (bus, _env) = bus_and_env().await;
        let server = bus.connect().await;
        let written = Arc::new(Mutex::new(None));
        server
            .object_server()
            .at(
                "/editable",
                MockEditableText {
                    accepts: true,
                    written: Arc::clone(&written),
                },
            )
            .await
            .expect("register editable text");
        server
            .object_server()
            .at(
                "/refuse",
                MockEditableText {
                    accepts: false,
                    written: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .expect("register editable text");
        claim(&server, BUS).await;
        let actions = ElementActions::new(AtspiBridge::deferred());

        let err = actions
            .set_text(&element_on(BUS, "/editable", AtspiState(0)), "hi")
            .await
            .expect_err("state required");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("is not editable"), "{err}");

        actions
            .set_text(&element_on(BUS, "/editable", AtspiState::EDITABLE), "hi")
            .await
            .expect("set text");
        assert_eq!(written.lock().unwrap().as_deref(), Some("hi"));

        let err = actions
            .set_text(&element_on(BUS, "/refuse", AtspiState::EDITABLE), "no")
            .await
            .expect_err("refused write");
        assert!(matches!(err, AgentShellError::DBus(_)), "{err:?}");
        assert!(
            err.to_string().contains("SetTextContents returned false"),
            "{err}"
        );
    }
}
