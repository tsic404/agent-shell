//! Executor 单元测试——mock CompositorComponent / dispatcher 注入。
//!
//! 覆盖验收标准：
//! - FocusWindow(ByAppId) 命中正确窗口并调用 focus；无命中返回 WindowNotFound
//! - ByTitle 四种 TitleMatchMode 各有正反例；Regex 非法表达式不 panic 且视为不匹配
//! - WaitForWindow：窗口出现前超时返回 Timeout，出现后立即成功（可编程 mock）
//! - TypeText 降级：a11y set_text 失败时最终走 input.type_text 并返回 Success

use parking_lot::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::security::ConfirmMode;
use agent_shell_core::types::{
    CaptureTarget, DesktopEnvironment, Key, KeyCombo, MonitorInfo, MouseButton, Rect,
    SemanticTarget, TitleMatchMode, WindowId, WindowInfo, WorkspaceId, WorkspaceInfo,
};
use async_trait::async_trait;

use crate::command::{Command, CommandResult};
use crate::dispatcher::{A11yElement, CaptureDispatcher, ElementActions, InputDispatcher};
use crate::executor::Executor;
use crate::executor::POLL_STEP as _POLL_STEP_WITNESS;
use crate::test_support::{Sandbox, TestSecurity};

// ───────────────────────── mock 合成器 ─────────────────────────

/// 可编程合成器 mock：窗口列表可运行期切换（WaitForWindow 测试用），
/// focus 调用被记录供断言。
struct MockCompositor {
    windows: Mutex<Vec<WindowInfo>>,
    workspaces: Vec<WorkspaceInfo>,
    focused: Arc<Mutex<Vec<String>>>,
    ops: Arc<Mutex<Vec<String>>>,
}

impl MockCompositor {
    fn new(windows: Vec<WindowInfo>) -> Self {
        Self {
            windows: Mutex::new(windows),
            workspaces: Vec::new(),
            focused: Arc::new(Mutex::new(Vec::new())),
            ops: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_workspaces(windows: Vec<WindowInfo>, workspaces: Vec<WorkspaceInfo>) -> Self {
        Self {
            workspaces,
            ..Self::new(windows)
        }
    }
}

fn win(native_id: &str, title: &str, app_id: &str) -> WindowInfo {
    WindowInfo {
        id: WindowId {
            native_id: native_id.into(),
            de_type: DesktopEnvironment::KDE,
        },
        title: title.into(),
        app_id: app_id.into(),
        pid: 1000,
        geometry: Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 600,
        },
        frame_geometry: Rect {
            x: 8,
            y: 18,
            width: 804,
            height: 604,
        },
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

#[async_trait]
impl DesktopComponent for MockCompositor {
    fn name(&self) -> &'static str {
        "mock-compositor"
    }
    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }
    fn is_available(&self) -> bool {
        true
    }
    async fn health(&self) -> ComponentHealth {
        ComponentHealth::Healthy
    }
}

#[async_trait]
impl CompositorComponent for MockCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.windows.lock().clone())
    }
    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        Ok(self.windows.lock().first().cloned())
    }
    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        self.focused.lock().push(id.native_id.clone());
        self.ops.lock().push(format!("focus:{}", id.native_id));
        Ok(())
    }
    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        self.ops
            .lock()
            .push(format!("move:{}:{x}:{y}", id.native_id));
        Ok(())
    }
    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        self.ops
            .lock()
            .push(format!("resize:{}:{w}:{h}", id.native_id));
        Ok(())
    }
    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        self.ops.lock().push(format!("minimize:{}", id.native_id));
        Ok(())
    }
    async fn unminimize_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn maximize_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn close_window(&self, id: &WindowId) -> Result<()> {
        self.ops.lock().push(format!("close:{}", id.native_id));
        Ok(())
    }
    async fn set_window_geometry(&self, id: &WindowId, _geo: Rect) -> Result<()> {
        self.ops.lock().push(format!("geometry:{}", id.native_id));
        Ok(())
    }
    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        self.windows
            .lock()
            .iter()
            .find(|w| w.id == *id)
            .cloned()
            .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))
    }
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        Ok(self.workspaces.clone())
    }
    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        self.ops.lock().push(format!("activate:{}", id.native_id));
        Ok(())
    }
    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        self.ops
            .lock()
            .push(format!("move_ws:{}:{}", wid.native_id, ws.native_id));
        Ok(())
    }
    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        Ok(vec![])
    }
    async fn subscribe(&self) -> Result<Box<dyn agent_shell_core::event::EventStream>> {
        Err(AgentShellError::NotImplemented("mock event stream".into()))
    }
}

/// 合成器 mock：`list_windows` 恒失败——驱动失败路径的执行审计断言。
struct FailingListCompositor;

#[async_trait]
impl DesktopComponent for FailingListCompositor {
    fn name(&self) -> &'static str {
        "failing-list-compositor"
    }
    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }
    fn is_available(&self) -> bool {
        true
    }
    async fn health(&self) -> ComponentHealth {
        ComponentHealth::Healthy
    }
}

#[async_trait]
impl CompositorComponent for FailingListCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Err(AgentShellError::BackendUnavailable(
            "mock compositor down".into(),
        ))
    }
    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        Ok(None)
    }
    async fn focus_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn move_window(&self, _id: &WindowId, _x: i32, _y: i32) -> Result<()> {
        Ok(())
    }
    async fn resize_window(&self, _id: &WindowId, _w: i32, _h: i32) -> Result<()> {
        Ok(())
    }
    async fn minimize_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn unminimize_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn maximize_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn close_window(&self, _id: &WindowId) -> Result<()> {
        Ok(())
    }
    async fn set_window_geometry(&self, _id: &WindowId, _geo: Rect) -> Result<()> {
        Ok(())
    }
    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        Err(AgentShellError::WindowNotFound(id.native_id.clone()))
    }
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        Ok(vec![])
    }
    async fn activate_workspace(&self, _id: &WorkspaceId) -> Result<()> {
        Ok(())
    }
    async fn move_window_to_workspace(&self, _wid: &WindowId, _ws: &WorkspaceId) -> Result<()> {
        Ok(())
    }
    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        Ok(vec![])
    }
    async fn subscribe(&self) -> Result<Box<dyn agent_shell_core::event::EventStream>> {
        Err(AgentShellError::NotImplemented("mock event stream".into()))
    }
}

// ───────────────────────── mock 输入 ─────────────────────────

#[derive(Default)]
struct MockInput {
    typed: Mutex<Vec<String>>,
    sent: Mutex<usize>,
    moves: Mutex<Vec<(i32, i32)>>,
    clicks: Mutex<Vec<MouseButton>>,
    scrolls: Mutex<Vec<(i32, i32)>>,
}

#[async_trait]
impl InputDispatcher for MockInput {
    async fn type_text(&self, text: &str, _delay_us: u64) -> Result<()> {
        self.typed.lock().push(text.to_string());
        Ok(())
    }
    async fn send_key_combo(&self, _keys: &[Key]) -> Result<()> {
        *self.sent.lock() += 1;
        Ok(())
    }
    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.moves.lock().push((x, y));
        Ok(())
    }
    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.clicks.lock().push(button);
        Ok(())
    }
    async fn scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.scrolls.lock().push((dx, dy));
        Ok(())
    }
}

// ───────────────────────── mock 截图 ─────────────────────────

struct MockCapture;

#[async_trait]
impl CaptureDispatcher for MockCapture {
    async fn capture_png(&self, target: &CaptureTarget) -> Result<Vec<u8>> {
        assert!(matches!(target, CaptureTarget::Screen));
        Ok(b"png-bytes".to_vec())
    }
}

// ───────────────────────── mock a11y ─────────────────────────

/// set_text 永远失败的元素——驱动 TypeText 降级路径。
struct FailingElement;

#[async_trait]
impl A11yElement for FailingElement {
    async fn set_text(&self, _text: &str) -> Result<()> {
        Err(AgentShellError::Input("set_text rejected".into()))
    }
    async fn text(&self) -> Result<String> {
        Ok(String::new())
    }
    async fn find_parent_window_name(&self) -> Result<String> {
        Ok("mock-window".into())
    }
}

/// 定位成功但 set_text 失败的 a11y 封装。
struct FailingSetTextA11y;

#[async_trait]
impl ElementActions for FailingSetTextA11y {
    async fn locate(&self, _target: &SemanticTarget) -> Result<Vec<Arc<dyn A11yElement>>> {
        Ok(vec![Arc::new(FailingElement)])
    }
}

// ───────────────────────── 构造辅助 ─────────────────────────

/// 测试基座：安全入口与审计路径落一次性沙箱（见 [`crate::test_support`]）。
/// 返回值中的夹具必须活到测试结束——它是沙箱的所有者。
fn make_executor(
    compositor: MockCompositor,
) -> (
    Executor,
    Arc<Mutex<Vec<String>>>,
    Arc<MockInput>,
    TestSecurity,
) {
    let input = Arc::new(MockInput::default());
    let focused = compositor.focused.clone();
    let test_security = TestSecurity::new();
    let ex = Executor::new(
        Box::new(compositor),
        input.clone(),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        test_security.security(),
        "*".into(),
    );
    (ex, focused, input, test_security)
}

// ───────────────────────── FocusWindow(ByAppId) ─────────────────────────

#[tokio::test]
async fn focus_window_by_app_id_hits_and_focuses() {
    let comp = MockCompositor::new(vec![
        win("w1", "Editor", "org.kde.kate"),
        win("w2", "终端", "konsole"),
    ]);
    let (ex, focused, _, _security) = make_executor(comp);

    let res = ex
        .execute(Command::FocusWindow {
            target: SemanticTarget::ByAppId("konsole".into()),
        })
        .await
        .expect("focus should succeed");

    match res {
        CommandResult::Window(w) => {
            assert_eq!(w.id.native_id, "w2");
            assert_eq!(w.title, "终端");
        }
        other => panic!("expected Window, got {other:?}"),
    }
    assert_eq!(focused.lock().as_slice(), ["w2"]);
}

#[tokio::test]
async fn focus_window_by_app_id_miss_returns_window_not_found() {
    let comp = MockCompositor::new(vec![win("w1", "Editor", "kate")]);
    let (ex, _, _, _security) = make_executor(comp);

    let err = ex
        .execute(Command::FocusWindow {
            target: SemanticTarget::ByAppId("nonexistent".into()),
        })
        .await
        .expect_err("should fail");

    assert!(
        matches!(&err, AgentShellError::WindowNotFound(m) if m.contains("nonexistent")),
        "got {err:?}"
    );
}

// ───────────────────────── ByTitle 四种模式正反例 ─────────────────────────

#[tokio::test]
async fn by_title_four_match_modes_positive_and_negative() {
    let windows = vec![
        win("a", "Untitled Document — Kate", "kate"),
        win("b", "终端 — Konsole", "konsole"),
    ];

    struct Case {
        pattern: &'static str,
        mode: TitleMatchMode,
        hit: &'static str,
        miss_pattern: &'static str,
    }
    let cases = [
        Case {
            pattern: "Konsole",
            mode: TitleMatchMode::Substring,
            hit: "b",
            miss_pattern: "GIMP",
        },
        Case {
            pattern: "终端 — Konsole",
            mode: TitleMatchMode::Exact,
            hit: "b",
            miss_pattern: "终端",
        },
        Case {
            pattern: "^Unt.*Kate$",
            mode: TitleMatchMode::Regex,
            hit: "a",
            miss_pattern: "^\\d+$",
        },
        Case {
            pattern: "*Document*",
            mode: TitleMatchMode::Glob,
            hit: "a",
            miss_pattern: "*.pdf",
        },
    ];

    for c in cases {
        let (ex, _, _, _security) = make_executor(MockCompositor::new(windows.clone()));
        let got = ex
            .resolve_target(&SemanticTarget::ByTitle(c.pattern.into(), c.mode))
            .await
            .unwrap_or_else(|e| panic!("'{}' ({:?}) should hit: {e}", c.pattern, c.mode));
        assert_eq!(got.id.native_id, c.hit, "'{}' {:?}", c.pattern, c.mode);

        let err = ex
            .resolve_target(&SemanticTarget::ByTitle(c.miss_pattern.into(), c.mode))
            .await
            .expect_err("negative case should miss");
        assert!(
            matches!(err, AgentShellError::WindowNotFound(_)),
            "got {err:?}"
        );
    }
}

#[tokio::test]
async fn regex_invalid_expression_no_panic_treated_as_mismatch() {
    // 非法正则 `([` 不 panic，按「不匹配」处理 → WindowNotFound。
    let comp = MockCompositor::new(vec![win("a", "anything", "app")]);
    let (ex, _, _, _security) = make_executor(comp);

    let result = ex
        .resolve_target(&SemanticTarget::ByTitle(
            "([ bad".into(),
            TitleMatchMode::Regex,
        ))
        .await;

    match result {
        Err(AgentShellError::WindowNotFound(m)) => assert!(m.contains("([")),
        other => panic!("expected WindowNotFound, got {other:?}"),
    }
}

// ───────────────────────── WaitForWindow ─────────────────────────

#[tokio::test]
async fn wait_for_window_times_out_when_absent() {
    // 步进 100ms，250ms 预算内至少轮询两次，保证覆盖「出现前」路径。
    assert!(Duration::from_millis(250) > _POLL_STEP_WITNESS);
    let comp = MockCompositor::new(vec![win("a", "other", "other-app")]);
    let (ex, _, _, _security) = make_executor(comp);

    let err = ex
        .execute(Command::WaitForWindow {
            app_id: "ghost".into(),
            timeout: Duration::from_millis(250),
        })
        .await
        .expect_err("absent window should time out");

    assert!(
        matches!(&err, AgentShellError::Timeout(m) if m.contains("ghost")),
        "got {err:?}"
    );
}

#[tokio::test]
async fn wait_for_window_succeeds_immediately_when_present() {
    let comp = MockCompositor::new(vec![win("a", "term", "konsole")]);
    let (ex, _, _, _security) = make_executor(comp);

    let res = ex
        .execute(Command::WaitForWindow {
            app_id: "konsole".into(),
            timeout: Duration::from_secs(1),
        })
        .await
        .expect("present window should succeed immediately");

    assert!(matches!(res, CommandResult::Success));
}

/// 可编程 mock：list_windows 结果在 N 次调用后切换——验证「出现即成功」。
struct AppearingCompositor {
    inner: MockCompositor,
    calls: AtomicUsize,
    appear_after: usize,
}

#[async_trait]
impl DesktopComponent for AppearingCompositor {
    fn name(&self) -> &'static str {
        "appearing-compositor"
    }
    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }
    fn is_available(&self) -> bool {
        true
    }
    async fn health(&self) -> ComponentHealth {
        ComponentHealth::Healthy
    }
}

#[async_trait]
impl CompositorComponent for AppearingCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= self.appear_after {
            Ok(vec![win("late", "late term", "konsole")])
        } else {
            self.inner.list_windows().await
        }
    }
    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        self.inner.get_active_window().await
    }
    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        self.inner.focus_window(id).await
    }
    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        self.inner.move_window(id, x, y).await
    }
    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        self.inner.resize_window(id, w, h).await
    }
    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        self.inner.minimize_window(id).await
    }
    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        self.inner.unminimize_window(id).await
    }
    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        self.inner.maximize_window(id).await
    }
    async fn close_window(&self, id: &WindowId) -> Result<()> {
        self.inner.close_window(id).await
    }
    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        self.inner.set_window_geometry(id, geo).await
    }
    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        self.inner.get_window_info(id).await
    }
    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }
    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        self.inner.activate_workspace(id).await
    }
    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        self.inner.move_window_to_workspace(wid, ws).await
    }
    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        self.inner.list_monitors().await
    }
    async fn subscribe(&self) -> Result<Box<dyn agent_shell_core::event::EventStream>> {
        self.inner.subscribe().await
    }
}

#[tokio::test]
async fn wait_for_window_succeeds_once_window_appears() {
    let comp = AppearingCompositor {
        inner: MockCompositor::new(vec![win("x", "other", "other")]),
        calls: AtomicUsize::new(0),
        appear_after: 3,
    };
    let input = Arc::new(MockInput::default());
    let test_security = TestSecurity::new();
    let ex = Executor::new(
        Box::new(comp),
        input.clone(),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        test_security.security(),
        "*".into(),
    );

    let res = ex
        .execute(Command::WaitForWindow {
            app_id: "konsole".into(),
            timeout: Duration::from_secs(5),
        })
        .await
        .expect("window appears after 3 polls");

    assert!(matches!(res, CommandResult::Success));
}

// ───────────────────────── TypeText 降级 ─────────────────────────

#[tokio::test]
async fn type_text_falls_back_to_input_when_a11y_set_text_fails() {
    let comp = MockCompositor::new(vec![win("a", "t", "app")]);
    let input = Arc::new(MockInput::default());
    let test_security = TestSecurity::new();
    let ex = Executor::new(
        Box::new(comp),
        input.clone(),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        test_security.security(),
        "*".into(),
    );

    let res = ex
        .execute(Command::TypeText {
            text: "hello fallback".into(),
            target: Some(SemanticTarget::ByTitle("t".into(), TitleMatchMode::Exact)),
        })
        .await
        .expect("degraded type should succeed");

    assert!(matches!(res, CommandResult::Success));
    assert_eq!(input.typed.lock().as_slice(), ["hello fallback"]);
}

#[tokio::test]
async fn denied_command_short_circuits_before_execution() {
    // 黑名单命中 → execute 入口返回 Permission，不触达 backend。
    let sandbox = Sandbox::new();
    let security = Arc::new(sandbox.security_with(|config| {
        config.permissions.deny.insert("input.send".into(), true);
    }));

    let comp = MockCompositor::new(vec![win("w", "t", "app")]);
    let input = Arc::new(MockInput::default());
    let ex = Executor::new(
        Box::new(comp),
        input.clone(),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security,
        "*".into(),
    );

    let err = ex
        .execute(Command::SendKey {
            combo: KeyCombo {
                keys: vec![Key::Char('a')],
                modifiers: Default::default(),
            },
        })
        .await
        .expect_err("denied command must fail");
    assert!(matches!(err, AgentShellError::Permission(_)));
    assert_eq!(*input.sent.lock(), 0, "no key must be injected");
}

#[tokio::test]
async fn confirm_override_returns_confirmation_required() {
    // 操作确认覆盖命中 → 纯后端阶段返回 ConfirmationRequired 占位。
    let sandbox = Sandbox::new();
    let security = Arc::new(sandbox.security_with(|config| {
        config
            .operations
            .confirm
            .insert("input.send".into(), ConfirmMode::Always);
    }));

    let comp = MockCompositor::new(vec![win("w", "t", "app")]);
    let ex = Executor::new(
        Box::new(comp),
        Arc::new(MockInput::default()),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security,
        "*".into(),
    );

    let err = ex
        .execute(Command::SendKey {
            combo: KeyCombo {
                keys: vec![Key::Char('b')],
                modifiers: Default::default(),
            },
        })
        .await
        .expect_err("confirm override must gate");
    assert!(matches!(err, AgentShellError::ConfirmationRequired(_)));
}

#[tokio::test]
async fn allow_command_records_execution_outcome() {
    // router 门禁放行后须在命令返回后落执行结果审计——
    // 门禁判定记录 result=false + 执行结果记录 result=true，二者独立有序。
    let test_security = TestSecurity::new();
    let security = test_security.security();

    let ex = Executor::new(
        Box::new(MockCompositor::new(vec![])),
        Arc::new(MockInput::default()),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security.clone(),
        "*".into(),
    );

    ex.execute(Command::GetDesktopInfo)
        .await
        .expect("system.desktop_info must succeed");

    let op_entries: Vec<_> = security
        .audit
        .read_all()
        .into_iter()
        .filter(|e| e.op == "system.desktop_info")
        .collect();
    assert_eq!(
        op_entries.len(),
        2,
        "gate allow + execution outcome: {op_entries:?}"
    );
    assert!(
        op_entries.iter().any(|e| !e.result),
        "gate record must be result=false: {op_entries:?}"
    );
    assert!(
        op_entries.iter().any(|e| e.result),
        "execution record must be result=true: {op_entries:?}"
    );
}

#[tokio::test]
async fn allow_command_failure_still_records_execution_outcome() {
    // `?` 提前返回不得绕过执行结果审计——失败路径同样落
    // 门禁 allow+false + 执行结果 false 两条记录，与 daemon 侧契约一致。
    let test_security = TestSecurity::new();
    let security = test_security.security();

    let ex = Executor::new(
        Box::new(FailingListCompositor),
        Arc::new(MockInput::default()),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security.clone(),
        "*".into(),
    );

    let err = ex
        .execute(Command::ListWindows { filter: None })
        .await
        .expect_err("backend failure must propagate");
    assert!(matches!(err, AgentShellError::BackendUnavailable(_)));

    let op_entries: Vec<_> = security
        .audit
        .read_all()
        .into_iter()
        .filter(|e| e.op == "windows.list")
        .collect();
    assert_eq!(
        op_entries.len(),
        2,
        "gate allow + failed execution outcome: {op_entries:?}"
    );
    assert!(
        op_entries.iter().all(|e| !e.result),
        "both records must be result=false on failure: {op_entries:?}"
    );
}

#[tokio::test]
async fn injected_caller_id_propagates_to_security_gate_and_audit() {
    // caller_id 经 `Executor::new` 注入后，门禁判定与执行
    // 审计均携带该身份而非硬编码 `"*"`——router 未来持真实会话身份时，
    // 白名单按 agent 匹配而非 `"*"` 通配兜底。
    let test_security = TestSecurity::new();
    let security = test_security.security();

    let ex = Executor::new(
        Box::new(MockCompositor::new(vec![])),
        Arc::new(MockInput::default()),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security.clone(),
        "agent-x".into(),
    );

    ex.execute(Command::GetDesktopInfo)
        .await
        .expect("system.desktop_info must succeed");

    let op_entries: Vec<_> = security
        .audit
        .read_all()
        .into_iter()
        .filter(|e| e.op == "system.desktop_info")
        .collect();
    assert_eq!(
        op_entries.len(),
        2,
        "gate + execution outcome: {op_entries:?}"
    );
    assert!(
        op_entries.iter().all(|e| e.agent_id == "agent-x"),
        "both audit records must carry injected caller_id: {op_entries:?}"
    );
}

#[tokio::test]
async fn audit_stays_out_of_host_state_dir() {
    // 标记只用在本用例内：宿主审计文件出现它，必然是本次判定写进去的。
    // 带 pid + 纳秒避免历史遗留记录造成假红。
    let marker = format!(
        "router-audit-isolation-probe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos()
    );
    let host_audit = agent_shell_core::audit::state_dir().join("audit.jsonl");
    let test_security = TestSecurity::new();
    let security = test_security.security();

    let ex = Executor::new(
        Box::new(MockCompositor::new(vec![])),
        Arc::new(MockInput::default()),
        Arc::new(MockCapture),
        Arc::new(FailingSetTextA11y),
        security,
        marker.clone(),
    );
    ex.execute(Command::GetDesktopInfo)
        .await
        .expect("system.desktop_info must succeed");

    let sandbox = test_security.sandbox().audit_text();
    assert!(
        sandbox.contains(&marker),
        "沙箱内应有本次判定的审计记录：{sandbox:?}"
    );
    let host = crate::test_support::audit_text_at(&host_audit);
    assert!(
        !host.contains(&marker),
        "单测不得向宿主状态目录写审计记录：{}",
        host_audit.display()
    );
}

#[tokio::test]
async fn resolve_target_by_id_direct_query() {
    let comp = MockCompositor::new(vec![win("direct", "d", "app")]);
    let (ex, _, _, _security) = make_executor(comp);

    let got = ex
        .resolve_target(&SemanticTarget::ById(WindowId {
            native_id: "direct".into(),
            de_type: DesktopEnvironment::KDE,
        }))
        .await
        .expect("ById direct query");

    assert_eq!(got.app_id, "app");
}

// ───────────────────────── 全命令覆盖 ─────────────────────────

fn by_id(native: &str) -> SemanticTarget {
    SemanticTarget::ById(WindowId {
        native_id: native.into(),
        de_type: DesktopEnvironment::KDE,
    })
}

fn workspace(native: &str) -> WorkspaceId {
    WorkspaceId {
        native_id: native.into(),
        de_type: DesktopEnvironment::KDE,
    }
}

fn workspace_info(native: &str) -> WorkspaceInfo {
    WorkspaceInfo {
        id: workspace(native),
        name: native.into(),
        number: 1,
        is_active: true,
        monitor_ids: vec![],
        window_ids: vec![],
    }
}

/// 可配置文本/父窗口/写入结果的 AT-SPI 元素。
struct TextElement {
    text: String,
    parent: Option<String>,
    set_text_ok: bool,
}

#[async_trait]
impl A11yElement for TextElement {
    async fn set_text(&self, _text: &str) -> Result<()> {
        if self.set_text_ok {
            Ok(())
        } else {
            Err(AgentShellError::Input("set_text rejected".into()))
        }
    }

    async fn text(&self) -> Result<String> {
        Ok(self.text.clone())
    }

    async fn find_parent_window_name(&self) -> Result<String> {
        self.parent
            .clone()
            .ok_or_else(|| AgentShellError::NotImplemented("no parent window".into()))
    }
}

struct StaticA11y {
    elements: Vec<Arc<dyn A11yElement>>,
}

impl StaticA11y {
    fn with_element(element: TextElement) -> Self {
        Self {
            elements: vec![Arc::new(element)],
        }
    }

    fn empty() -> Self {
        Self { elements: vec![] }
    }
}

#[async_trait]
impl ElementActions for StaticA11y {
    async fn locate(&self, _target: &SemanticTarget) -> Result<Vec<Arc<dyn A11yElement>>> {
        Ok(self.elements.clone())
    }
}

fn executor_with(
    comp: MockCompositor,
    a11y: Arc<dyn ElementActions>,
) -> (
    Executor,
    Arc<Mutex<Vec<String>>>,
    Arc<MockInput>,
    TestSecurity,
) {
    let input = Arc::new(MockInput::default());
    let ops = comp.ops.clone();
    let security = TestSecurity::new();
    let ex = Executor::new(
        Box::new(comp),
        input.clone(),
        Arc::new(MockCapture),
        a11y,
        security.security(),
        "*".into(),
    );
    (ex, ops, input, security)
}

fn a11y_stub() -> Arc<dyn ElementActions> {
    Arc::new(StaticA11y::empty())
}

#[tokio::test]
async fn list_windows_filters_by_app_id_and_workspace() {
    let mut konsole = win("w2", "Term", "konsole");
    konsole.workspace_id = Some(workspace("2"));
    let comp = MockCompositor::new(vec![win("w1", "Editor", "kate"), konsole]);
    let (ex, _, _, _security) = executor_with(comp, a11y_stub());

    let all = ex
        .execute(Command::ListWindows { filter: None })
        .await
        .expect("unfiltered list");
    assert!(matches!(all, CommandResult::Window(w) if w.id.native_id == "w1"));

    let by_app = ex
        .execute(Command::ListWindows {
            filter: Some(agent_shell_core::types::WindowFilter {
                app_id: Some("konsole".into()),
                workspace: None,
            }),
        })
        .await
        .expect("app filter");
    assert!(matches!(by_app, CommandResult::Window(w) if w.id.native_id == "w2"));

    let by_workspace = ex
        .execute(Command::ListWindows {
            filter: Some(agent_shell_core::types::WindowFilter {
                app_id: None,
                workspace: Some(2),
            }),
        })
        .await
        .expect("workspace filter");
    assert!(matches!(by_workspace, CommandResult::Window(w) if w.id.native_id == "w2"));

    for filter in [
        agent_shell_core::types::WindowFilter {
            app_id: Some("ghost".into()),
            workspace: None,
        },
        agent_shell_core::types::WindowFilter {
            app_id: None,
            workspace: Some(9),
        },
    ] {
        let err = ex
            .execute(Command::ListWindows {
                filter: Some(filter),
            })
            .await
            .expect_err("no window should match");
        assert!(
            matches!(&err, AgentShellError::WindowNotFound(m) if m == "no window matched filter"),
            "got {err:?}"
        );
    }
}

#[tokio::test]
async fn get_active_window_returns_first_or_not_found() {
    let (ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![win("w1", "t", "app")]),
        a11y_stub(),
    );
    let active = ex.execute(Command::GetActiveWindow).await.expect("active");
    assert!(matches!(active, CommandResult::Window(w) if w.id.native_id == "w1"));

    let (empty, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = empty
        .execute(Command::GetActiveWindow)
        .await
        .expect_err("empty desktop");
    assert!(matches!(&err, AgentShellError::WindowNotFound(m) if m == "no active"));
}

#[tokio::test]
async fn window_geometry_commands_dispatch_to_backend() {
    let comp = MockCompositor::new(vec![win("w1", "t", "app")]);
    let (ex, ops, _, _security) = executor_with(comp, a11y_stub());

    let moved = ex
        .execute(Command::MoveWindow {
            target: by_id("w1"),
            x: 5,
            y: 6,
        })
        .await
        .expect("move");
    assert!(matches!(moved, CommandResult::Window(w) if w.id.native_id == "w1"));

    let resized = ex
        .execute(Command::ResizeWindow {
            target: by_id("w1"),
            w: 800,
            h: 600,
        })
        .await
        .expect("resize");
    assert!(matches!(resized, CommandResult::Window(_)));

    assert!(matches!(
        ex.execute(Command::MinimizeWindow {
            target: by_id("w1")
        })
        .await
        .expect("minimize"),
        CommandResult::Success
    ));
    assert!(matches!(
        ex.execute(Command::CloseWindow {
            target: by_id("w1")
        })
        .await
        .expect("close"),
        CommandResult::Success
    ));
    assert!(matches!(
        ex.execute(Command::SetWindowGeometry {
            target: by_id("w1"),
            rect: Rect::default(),
        })
        .await
        .expect("geometry"),
        CommandResult::Window(_)
    ));

    assert_eq!(
        ops.lock().as_slice(),
        [
            "move:w1:5:6",
            "resize:w1:800:600",
            "minimize:w1",
            "close:w1",
            "geometry:w1"
        ]
    );
}

#[tokio::test]
async fn workspace_commands_dispatch_and_report_missing_workspace() {
    let comp =
        MockCompositor::with_workspaces(vec![win("w1", "t", "app")], vec![workspace_info("2")]);
    let (ex, ops, _, _security) = executor_with(comp, a11y_stub());

    let listed = ex.execute(Command::ListWorkspaces).await.expect("list");
    assert!(matches!(listed, CommandResult::File(id) if id == "2"));

    assert!(matches!(
        ex.execute(Command::SwitchWorkspace { id: workspace("2") })
            .await
            .expect("switch"),
        CommandResult::Success
    ));

    let moved = ex
        .execute(Command::MoveWindowToWorkspace {
            window: by_id("w1"),
            workspace: workspace("2"),
        })
        .await
        .expect("move to workspace");
    assert!(matches!(moved, CommandResult::Window(_)));
    assert_eq!(ops.lock().as_slice(), ["activate:2", "move_ws:w1:2"]);

    let (empty, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = empty
        .execute(Command::ListWorkspaces)
        .await
        .expect_err("no workspaces");
    assert!(matches!(&err, AgentShellError::Other(m) if m.to_string().contains("no workspace")));
}

#[tokio::test]
async fn input_commands_route_through_dispatcher() {
    let (ex, _, input, _security) = executor_with(
        MockCompositor::new(vec![win("w1", "t", "app")]),
        a11y_stub(),
    );

    assert!(matches!(
        ex.execute(Command::SendKey {
            combo: KeyCombo {
                keys: vec![Key::Char('a')],
                modifiers: Default::default(),
            },
        })
        .await
        .expect("send key"),
        CommandResult::Success
    ));
    assert_eq!(*input.sent.lock(), 1);

    ex.execute(Command::MouseMove { x: 3, y: 4 })
        .await
        .expect("move");
    ex.execute(Command::Scroll { dx: 0, dy: -2 })
        .await
        .expect("scroll");
    ex.execute(Command::MouseClick {
        button: MouseButton::Right,
        target: None,
    })
    .await
    .expect("click");

    // 带目标的点击先移动到窗口几何中心（10+800/2, 20+600/2）。
    ex.execute(Command::MouseClick {
        button: MouseButton::Left,
        target: Some(by_id("w1")),
    })
    .await
    .expect("click target");

    assert_eq!(input.moves.lock().as_slice(), [(3, 4), (410, 320)]);
    assert_eq!(
        input.clicks.lock().as_slice(),
        [MouseButton::Right, MouseButton::Left]
    );
    assert_eq!(input.scrolls.lock().as_slice(), [(0, -2)]);
}

#[tokio::test]
async fn screenshot_writes_capture_bytes_and_default_filename() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shot.png");
    let (ex, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());

    let result = ex
        .execute(Command::Screenshot {
            target: CaptureTarget::Screen,
            output: Some(path.display().to_string()),
        })
        .await
        .expect("screenshot");
    assert!(matches!(&result, CommandResult::File(p) if p == &path.display().to_string()));
    assert_eq!(std::fs::read(&path).expect("written file"), b"png-bytes");

    let default = ex
        .execute(Command::Screenshot {
            target: CaptureTarget::Screen,
            output: None,
        })
        .await
        .expect("default screenshot");
    match default {
        CommandResult::File(name) => {
            assert!(name.starts_with("screenshot_"), "{name}");
            assert!(name.ends_with(".png"), "{name}");
            std::fs::remove_file(&name).expect("cleanup default screenshot");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn get_element_text_returns_text_or_not_found() {
    let (ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![]),
        Arc::new(StaticA11y::with_element(TextElement {
            text: "hello".into(),
            parent: Some("win".into()),
            set_text_ok: false,
        })),
    );
    let text = ex
        .execute(Command::GetElementText {
            target: by_id("w1"),
        })
        .await
        .expect("element text");
    assert!(matches!(text, CommandResult::File(t) if t == "hello"));

    let (empty, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = empty
        .execute(Command::GetElementText {
            target: by_id("w1"),
        })
        .await
        .expect_err("no element");
    assert!(
        matches!(&err, AgentShellError::WindowNotFound(m) if m.contains("a11y element")),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a11y_tree_query_reports_not_implemented() {
    let (ex, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = ex
        .execute(Command::GetA11yTree { target: None })
        .await
        .expect_err("tree query unimplemented");
    assert!(
        matches!(&err, AgentShellError::NotImplemented(m) if m == "router: a11y tree query"),
        "got {err:?}"
    );
}

#[tokio::test]
async fn type_text_uses_a11y_when_set_text_succeeds() {
    let (ex, _, input, _security) = executor_with(
        MockCompositor::new(vec![]),
        Arc::new(StaticA11y::with_element(TextElement {
            text: String::new(),
            parent: Some("win".into()),
            set_text_ok: true,
        })),
    );
    let result = ex
        .execute(Command::TypeText {
            text: "semantic".into(),
            target: Some(by_id("w1")),
        })
        .await
        .expect("a11y type");
    assert!(matches!(result, CommandResult::Success));
    assert!(input.typed.lock().is_empty());

    ex.execute(Command::TypeText {
        text: "raw".into(),
        target: None,
    })
    .await
    .expect("raw type");
    assert_eq!(input.typed.lock().as_slice(), ["raw"]);
}

#[tokio::test]
async fn wait_for_text_succeeds_on_match_and_times_out_on_absence() {
    let (ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![]),
        Arc::new(StaticA11y::with_element(TextElement {
            text: "hello world".into(),
            parent: Some("win".into()),
            set_text_ok: false,
        })),
    );
    let result = ex
        .execute(Command::WaitForText {
            text: "hello".into(),
            timeout: Duration::from_secs(1),
        })
        .await
        .expect("text appears");
    assert!(matches!(result, CommandResult::Success));

    let (empty, _, _, _security) = executor_with(
        MockCompositor::new(vec![]),
        Arc::new(StaticA11y::with_element(TextElement {
            text: "unrelated".into(),
            parent: Some("win".into()),
            set_text_ok: false,
        })),
    );
    let err = empty
        .execute(Command::WaitForText {
            text: "missing".into(),
            timeout: Duration::ZERO,
        })
        .await
        .expect_err("text never appears");
    assert!(
        matches!(&err, AgentShellError::Timeout(m) if m.contains("missing")),
        "got {err:?}"
    );
}

#[tokio::test]
async fn backend_status_reports_health_debug() {
    let (ex, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let result = ex
        .execute(Command::GetBackendStatus)
        .await
        .expect("backend status");
    match result {
        CommandResult::File(text) => assert!(text.contains("Healthy"), "{text}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn resolve_target_active_and_unsupported_variants() {
    let (ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![win("w1", "t", "app")]),
        a11y_stub(),
    );
    let active = ex
        .resolve_target(&SemanticTarget::Active)
        .await
        .expect("active");
    assert_eq!(active.id.native_id, "w1");

    for target in [
        SemanticTarget::ByPid(1000),
        SemanticTarget::ByDesktopFile("app.desktop".into()),
        SemanticTarget::ByCoordinate { x: 1, y: 2 },
        SemanticTarget::ByRegion(Rect::default()),
    ] {
        let err = ex
            .resolve_target(&target)
            .await
            .expect_err("unsupported target");
        assert!(
            matches!(&err, AgentShellError::NotImplemented(m) if m.contains("router: target resolution")),
            "got {err:?}"
        );
    }

    let (empty, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = empty
        .resolve_target(&SemanticTarget::Active)
        .await
        .expect_err("no active window");
    assert!(matches!(&err, AgentShellError::WindowNotFound(m) if m == "no active"));
}

#[tokio::test]
async fn resolve_target_by_accessibility_matches_app_id_or_title() {
    let a11y = |parent: &str| -> Arc<dyn ElementActions> {
        Arc::new(StaticA11y::with_element(TextElement {
            text: String::new(),
            parent: Some(parent.into()),
            set_text_ok: false,
        }))
    };

    let (ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![
            win("kate", "Kate", "org.kde.kate"),
            win("term", "Term", "konsole"),
        ]),
        a11y("konsole"),
    );
    let by_app_id = ex
        .resolve_target(&SemanticTarget::ByAccessibility {
            role: None,
            name: Some("x".into()),
            parent_role: None,
            parent_name: None,
        })
        .await
        .expect("matched by app_id");
    assert_eq!(by_app_id.id.native_id, "term");

    let (title_ex, _, _, _security) = executor_with(
        MockCompositor::new(vec![win("vim", "My Terminal - vim session", "vim")]),
        a11y("Terminal - vim"),
    );
    let by_title = title_ex
        .resolve_target(&SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: None,
            parent_name: None,
        })
        .await
        .expect("matched by title");
    assert_eq!(by_title.id.native_id, "vim");

    let (miss, _, _, _security) = executor_with(
        MockCompositor::new(vec![win("w1", "Other", "other")]),
        a11y("zzz"),
    );
    let err = miss
        .resolve_target(&SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: None,
            parent_name: None,
        })
        .await
        .expect_err("no window matches AT-SPI name");
    assert!(matches!(&err, AgentShellError::WindowNotFound(m) if m == "AT-SPI window"));

    let (no_element, _, _, _security) = executor_with(MockCompositor::new(vec![]), a11y_stub());
    let err = no_element
        .resolve_target(&SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: None,
            parent_name: None,
        })
        .await
        .expect_err("no AT-SPI element");
    assert!(matches!(&err, AgentShellError::WindowNotFound(m) if m == "AT-SPI element"));

    let no_parent = Arc::new(StaticA11y::with_element(TextElement {
        text: String::new(),
        parent: None,
        set_text_ok: false,
    })) as Arc<dyn ElementActions>;
    let (no_parent_ex, _, _, _security) = executor_with(MockCompositor::new(vec![]), no_parent);
    let err = no_parent_ex
        .resolve_target(&SemanticTarget::ByAccessibility {
            role: None,
            name: None,
            parent_role: None,
            parent_name: None,
        })
        .await
        .expect_err("parent window lookup fails");
    assert!(matches!(err, AgentShellError::NotImplemented(_)));
}
