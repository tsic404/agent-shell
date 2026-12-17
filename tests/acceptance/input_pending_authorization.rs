//! 授权待确认候选的让位、健康呈现与恢复（设计用例 TC-input-09，AC-122，P1；
//! ADR-018 选项 B）。
//!
//! - 模块：M-4
//! - 场景：常驻服务中一个输入候选的授权为待确认，后续候选及后续授权确认的
//!   回执与活动后端。
//! - 判据：待确认候选可安全让位；命令结果与输入健康行分别表达本次是否注入、
//!   当前活动后端与仍待确认的候选；只有候选实际注入成功才切换活动后端；
//!   已成功的输入不得因稍后授权确认而重放。
//! - 执行：`cargo test -p agent-shell-acceptance --test input-pending-authorization`
//!
//! 判定面是真实 `input.send` → 真实 dispatcher → 受控候选链，以及真实 CLI 对
//! daemon 1004 回执的退出码。确认时序分命令返回前与返回后两种：前者由降级
//! 候选的注入同步点清除首候选的待确认标记，后者在首条命令返回后再确认。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use acceptance::{
    serve_remote_desktop, workspace_root, EisKey, FakeEis, Fixture, PrivateBus, RecordedOp,
    RemoteDesktopMock,
};
use agent_shell_core::component::ComponentHealth;
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{DesktopEnvironment, Key, KeyCombo, ModifierMask, MouseButton};
use agent_shell_input::{InputService, Op, SetupFailure};
use agent_shell_rpc::{method, DoctorResult, RpcErrorCode};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::os::unix::net::UnixStream;

/// 受控候选：可切换「授权待确认 / 已确认」「建立失败」「注入失败」，记录每次
/// 建立尝试与真正注入的操作载荷——让位、重试与不重放都按这些记录判定。
#[derive(Clone)]
struct ProbeInput {
    name: &'static str,
    pending: Arc<AtomicBool>,
    fail_setup: Arc<AtomicBool>,
    fail_injection: Arc<AtomicBool>,
    setup_attempts: Arc<AtomicUsize>,
    injected: Arc<Mutex<Vec<RecordedOp>>>,
    /// 注入时清除另一个候选的待确认标记：模拟用户在命令返回前确认授权。
    confirm_peer_on_inject: Option<Arc<AtomicBool>>,
    /// 受控同步点确实在注入时观察到了待确认状态并完成确认。
    confirmed_during_injection: Arc<AtomicBool>,
}

impl ProbeInput {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            pending: Arc::new(AtomicBool::new(false)),
            fail_setup: Arc::new(AtomicBool::new(false)),
            fail_injection: Arc::new(AtomicBool::new(false)),
            setup_attempts: Arc::new(AtomicUsize::new(0)),
            injected: Arc::new(Mutex::new(Vec::new())),
            confirm_peer_on_inject: None,
            confirmed_during_injection: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 授权待确认：建立返回 Pending，直到 [`Self::confirm`]。
    fn pending(name: &'static str) -> Self {
        let input = Self::new(name);
        input.pending.store(true, Ordering::SeqCst);
        input
    }

    /// 建立必然不可用：让位路径走完后仍无候选完成注入。
    fn unavailable(name: &'static str) -> Self {
        let input = Self::new(name);
        input.fail_setup.store(true, Ordering::SeqCst);
        input
    }

    fn confirm(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    fn fail_injection(&self, fail: bool) {
        self.fail_injection.store(fail, Ordering::SeqCst);
    }

    fn pending_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.pending)
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// 在本候选注入时清除 `peer` 的待确认标记（命令返回前确认的同步点）。
    fn confirm_peer_on_inject(&mut self, peer: Arc<AtomicBool>) {
        self.confirm_peer_on_inject = Some(peer);
    }

    fn confirmed_during_injection(&self) -> bool {
        self.confirmed_during_injection.load(Ordering::SeqCst)
    }

    fn setup_attempts(&self) -> usize {
        self.setup_attempts.load(Ordering::SeqCst)
    }

    fn injections(&self) -> Vec<RecordedOp> {
        self.injected.lock().expect("injection log").clone()
    }

    fn record(&self, op: RecordedOp) -> Result<()> {
        if self.fail_injection.load(Ordering::SeqCst) {
            return Err(AgentShellError::Permission(
                "fixture injection refused".into(),
            ));
        }
        if let Some(peer) = &self.confirm_peer_on_inject {
            if peer.swap(false, Ordering::SeqCst) {
                self.confirmed_during_injection
                    .store(true, Ordering::SeqCst);
            }
        }
        self.injected.lock().expect("injection log").push(op);
        Ok(())
    }
}

#[async_trait]
impl InputService for ProbeInput {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn health(&self) -> ComponentHealth {
        if self.pending.load(Ordering::SeqCst) {
            ComponentHealth::Degraded(
                "portal RemoteDesktop 授权待确认（会话已保留，下一条命令可接续）".into(),
            )
        } else {
            ComponentHealth::Healthy
        }
    }

    async fn pending_authorization(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    async fn ensure_ready(&self, _op: Op<'_>) -> std::result::Result<(), SetupFailure> {
        self.setup_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_setup.load(Ordering::SeqCst) {
            return Err(SetupFailure::Unavailable(AgentShellError::Permission(
                "fixture candidate rejected".into(),
            )));
        }
        if self.pending.load(Ordering::SeqCst) {
            return Err(SetupFailure::Pending(AgentShellError::Permission(
                "fixture portal authorization pending".into(),
            )));
        }
        Ok(())
    }

    async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        self.record(RecordedOp::Key(combo.clone()))
    }

    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        self.record(RecordedOp::Text(text.to_string(), delay_ms))
    }

    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.record(RecordedOp::Move(x, y))
    }

    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.record(RecordedOp::Click(button))
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.record(RecordedOp::Scroll(dx, dy))
    }
}

fn key_params(key: &str) -> Option<Value> {
    Some(json!({ "kind": "key", "payload": { "combo": key } }))
}

fn expected_key(ch: char) -> RecordedOp {
    RecordedOp::Key(KeyCombo {
        keys: vec![Key::Char(ch)],
        modifiers: ModifierMask::NONE,
    })
}

async fn doctor(fixture: &mut Fixture) -> DoctorResult {
    serde_json::from_value(fixture.call_ok(method::DOCTOR, None).await).expect("DoctorResult")
}

fn input_row(report: &DoctorResult) -> &str {
    report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
        .expect("doctor input row")
}

/// 三个分支：返回后确认、返回前确认、全链无成功且无可用活动后端；另验证
/// 失败分支的真实 CLI 退出码。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_authorization_reports_receipt_and_health_across_confirmation_timings() {
    // (A) 命令返回后确认：低位候选先完成注入，健康行同时给出活动后端与待确认
    //     候选；确认后下一条命令使用已授权候选，已成功输入不重放。
    {
        let mut fixture = Fixture::start().await;
        let preferred = ProbeInput::pending("libei");
        let fallback = ProbeInput::new("uinput");
        fixture
            .set_input_chain(
                DesktopEnvironment::KDE,
                vec![
                    Box::new(preferred.clone()) as Box<dyn InputService>,
                    Box::new(fallback.clone()) as Box<dyn InputService>,
                ],
            )
            .await;

        let first = fixture.call_ok(method::INPUT_SEND, key_params("a")).await;
        assert_eq!(
            first["backend"], "uinput",
            "the fallback that actually injected must be reported: {first}"
        );
        assert_eq!(
            preferred.injections(),
            Vec::<RecordedOp>::new(),
            "the pending candidate must not inject"
        );
        assert_eq!(fallback.injections(), vec![expected_key('a')]);
        assert_eq!(
            fallback.setup_attempts(),
            1,
            "a pending candidate falls through within the same command"
        );

        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('⚠'),
            "a working fallback with a pending candidate is a degraded row: {row}"
        );
        assert!(row.contains("选中 uinput"), "{row}");
        assert!(row.contains("libei 待授权确认"), "{row}");

        // 返回后确认；先让已授权候选的第一次注入失败：活动后端保留 uinput，
        // 失败的操作不得被记录，也不得让后备输入重放。
        preferred.confirm();
        preferred.fail_injection(true);
        let failed = fixture.call_err(method::INPUT_SEND, key_params("x")).await;
        assert_eq!(
            failed.code,
            RpcErrorCode::Denied as i32,
            "an injection authorization failure must stay 1004: {failed:?}"
        );
        assert!(
            preferred.injections().is_empty(),
            "the failed injection must not be recorded as delivered"
        );
        assert_eq!(
            fallback.injections(),
            vec![expected_key('a')],
            "the failed candidate must not replay the fallback input"
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.contains("选中 uinput"),
            "the active backend must stay uinput until libei actually injects: {row}"
        );

        preferred.fail_injection(false);
        let second = fixture.call_ok(method::INPUT_SEND, key_params("b")).await;
        assert_eq!(
            second["backend"], "libei",
            "the authorized candidate must serve the next command: {second}"
        );
        assert_eq!(
            preferred.injections(),
            vec![expected_key('b')],
            "the next command sends its own key, never the failed or earlier one"
        );
        assert_eq!(
            fallback.injections(),
            vec![expected_key('a')],
            "the earlier successful uinput input must not be replayed"
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✓') && row.contains("选中 libei"),
            "after the first successful injection the selected backend is libei: {row}"
        );
    }

    // (B) 命令返回前确认：降级候选注入时清除首候选待确认标记。成功回执仍指向
    //     实际注入的后备；下一条命令使用已授权候选，且只发送新按键。
    {
        let mut fixture = Fixture::start().await;
        let preferred = ProbeInput::pending("libei");
        let mut fallback = ProbeInput::new("uinput");
        fallback.confirm_peer_on_inject(Arc::clone(&preferred.pending_flag()));
        fixture
            .set_input_chain(
                DesktopEnvironment::KDE,
                vec![
                    Box::new(preferred.clone()) as Box<dyn InputService>,
                    Box::new(fallback.clone()) as Box<dyn InputService>,
                ],
            )
            .await;

        let first = fixture.call_ok(method::INPUT_SEND, key_params("a")).await;
        assert_eq!(first["backend"], "uinput", "{first}");
        assert!(
            fallback.confirmed_during_injection(),
            "the confirmation must happen while the command is still in flight"
        );
        assert!(
            !preferred.is_pending(),
            "authorization must be confirmed before the command returns"
        );
        assert_eq!(preferred.injections(), Vec::<RecordedOp>::new());
        assert_eq!(fallback.injections(), vec![expected_key('a')]);
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(row.contains("选中 uinput"), "{row}");

        let second = fixture.call_ok(method::INPUT_SEND, key_params("b")).await;
        assert_eq!(second["backend"], "libei", "{second}");
        assert_eq!(
            preferred.injections(),
            vec![expected_key('b')],
            "the authorized candidate gets the new key, not a replay of 'a'"
        );
        assert_eq!(
            fallback.injections(),
            vec![expected_key('a')],
            "the earlier fallback input must not be replayed"
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✓') && row.contains("选中 libei"),
            "after confirmation the selected backend is libei: {row}"
        );
    }

    // (C) 没有任何候选成功注入且授权仍待确认；没有可用活动后端 → 回执 1004，
    //     输入行不可用并说明授权待确认，健康体检不健康（C-024/C-020）。
    {
        let mut fixture = Fixture::start().await;
        let preferred = ProbeInput::pending("libei");
        let fallback = ProbeInput::unavailable("uinput");
        fixture
            .set_input_chain(
                DesktopEnvironment::KDE,
                vec![
                    Box::new(preferred.clone()) as Box<dyn InputService>,
                    Box::new(fallback.clone()) as Box<dyn InputService>,
                ],
            )
            .await;

        let err = fixture.call_err(method::INPUT_SEND, key_params("a")).await;
        assert_eq!(
            err.code,
            RpcErrorCode::Denied as i32,
            "authorization pending without a successful injection must be 1004: {err:?}"
        );
        assert!(
            err.message.contains("authorization pending"),
            "the receipt must say authorization is pending: {}",
            err.message
        );
        assert_eq!(preferred.setup_attempts(), 1);
        assert_eq!(
            fallback.setup_attempts(),
            1,
            "the pending request must still try lower candidates"
        );
        assert!(preferred.injections().is_empty());
        assert!(fallback.injections().is_empty());

        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✗'),
            "with no usable active backend the input row must be unavailable: {row}"
        );
        assert!(
            row.contains("libei") && row.contains("授权待确认"),
            "the unavailable row must name the pending candidate and reason: {row}"
        );
        assert!(
            !report.healthy,
            "an unavailable input row must make the report unhealthy: {:?}",
            report.lines
        );

        let again = fixture.call_err(method::INPUT_SEND, key_params("b")).await;
        assert_eq!(again.code, RpcErrorCode::Denied as i32);
        assert_eq!(
            preferred.setup_attempts(),
            2,
            "the pending candidate stays on the chain for the next command"
        );
        assert_eq!(
            fallback.setup_attempts(),
            2,
            "the next command walks the same chain"
        );
        assert!(preferred.injections().is_empty() && fallback.injections().is_empty());
    }

    // (D) 授权会话预算耗尽、请求被撤回后：健康行不得继续报待授权；下一次
    //     命令必须重新发起授权请求并恢复「待授权确认」语义。
    {
        use agent_shell_input::LibeiInput;
        use zbus::zvariant::OwnedFd;

        const SESSION_BUDGET: Duration = Duration::from_millis(900);
        const COMMAND_BUDGET: Duration = Duration::from_millis(150);

        let bus = PrivateBus::start();
        let client = bus.connect().await;
        let (portal_side, eis_side) = UnixStream::pair().expect("socketpair");
        let std_fd: std::os::fd::OwnedFd = portal_side.into();
        let portal = RemoteDesktopMock::new(OwnedFd::from(std_fd), true);
        let _server = serve_remote_desktop(&bus, portal.clone()).await;
        let _eis = FakeEis::start(eis_side);
        let libei = LibeiInput::from_bus_with_budgets(client, SESSION_BUDGET, COMMAND_BUDGET)
            .await
            .expect("probe the fixture portal");

        let mut fixture = Fixture::start().await;
        fixture
            .set_input_chain(DesktopEnvironment::GNOME, vec![Box::new(libei)])
            .await;

        let err = fixture.call_err(method::INPUT_SEND, key_params("a")).await;
        assert_eq!(
            err.code,
            RpcErrorCode::Denied as i32,
            "the first command must report pending authorization: {err:?}"
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✗') && row.contains("授权待确认"),
            "a live authorization request must be reported as unavailable/pending: {row}"
        );

        // 会话预算到期：后台 expiration 任务撤回请求和授权界面。
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && portal.calls().request_closes == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            portal.calls().request_closes >= 1,
            "budget exhaustion must withdraw the authorization request: {:?}",
            portal.calls()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && portal.held_starts() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            portal.held_starts(),
            0,
            "the withdrawn authorization UI must be gone"
        );

        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            !row.contains("授权待确认") && !row.contains("待授权确认"),
            "a withdrawn request must not be reported as awaiting confirmation: {row}"
        );

        // 下一次命令重新发起授权（CreateSession/Start 各一次新的），并重新
        // 进入待授权确认语义。
        let err = fixture.call_err(method::INPUT_SEND, key_params("b")).await;
        assert_eq!(err.code, RpcErrorCode::Denied as i32, "{err:?}");
        assert_eq!(
            portal.calls().creates,
            2,
            "the next command must create a fresh portal session: {:?}",
            portal.calls()
        );
        assert_eq!(
            portal.calls().starts,
            2,
            "the next command must prompt for authorization again: {:?}",
            portal.calls()
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✗') && row.contains("授权待确认"),
            "the reissued request must be reported as pending again: {row}"
        );
    }

    // (E) 用户已确认但下一条输入尚未到达：受控 portal 发出成功 Start.Response
    //     后，doctor 不得把本地 AwaitingStart 当作尚未确认，也不得提前切换
    //     活动后端；下一条输入复用同一授权、不重弹、不重放，仅在成功注入后
    //     切换活动后端。
    {
        use agent_shell_input::LibeiInput;
        use zbus::zvariant::OwnedFd;

        const SESSION_BUDGET: Duration = Duration::from_secs(5);
        const COMMAND_BUDGET: Duration = Duration::from_millis(150);

        let bus = PrivateBus::start();
        let client = bus.connect().await;
        let (portal_side, eis_side) = UnixStream::pair().expect("socketpair");
        let std_fd: std::os::fd::OwnedFd = portal_side.into();
        let portal = RemoteDesktopMock::new(OwnedFd::from(std_fd), true);
        let _server = serve_remote_desktop(&bus, portal.clone()).await;
        let eis = FakeEis::start(eis_side);
        let libei = LibeiInput::from_bus_with_budgets(client, SESSION_BUDGET, COMMAND_BUDGET)
            .await
            .expect("probe the fixture portal");
        let fallback = ProbeInput::new("uinput");

        let mut fixture = Fixture::start().await;
        fixture
            .set_input_chain(
                DesktopEnvironment::GNOME,
                vec![
                    Box::new(libei) as Box<dyn InputService>,
                    Box::new(fallback.clone()) as Box<dyn InputService>,
                ],
            )
            .await;

        // 第一条命令：libei 授权待确认，由低位候选完成注入并成为活动后端。
        let first = fixture.call_ok(method::INPUT_SEND, key_params("a")).await;
        assert_eq!(first["backend"], "uinput", "{first}");
        assert_eq!(fallback.injections(), vec![expected_key('a')]);
        assert_eq!(portal.calls().creates, 1);
        assert_eq!(portal.calls().starts, 1);
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(row.contains("选中 uinput"), "{row}");
        assert!(
            row.contains("待授权确认"),
            "a live authorization request must be reported as pending: {row}"
        );

        // 用户确认弹窗：成功回执已由 libei 的订阅流接收，下一次输入尚未到达。
        assert_eq!(portal.release_start().await, 1, "one held Start response");
        // 等待私有总线把 Response 信号送入订阅流。
        tokio::time::sleep(Duration::from_millis(100)).await;

        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            !row.contains("待授权确认") && !row.contains("授权待确认"),
            "a confirmed response must not stay pending before the next input: {row}"
        );
        assert!(
            row.contains("选中 uinput"),
            "confirmed authorization must not switch the active backend before injection: {row}"
        );
        assert_eq!(portal.calls().creates, 1);
        assert_eq!(portal.calls().starts, 1);
        assert_eq!(
            portal.calls().connects,
            0,
            "health must not establish the EIS session early"
        );
        assert!(
            eis.log().key_events.is_empty(),
            "no key may be injected before the next command: {:?}",
            eis.log()
        );

        // 下一条输入复用同一授权：不重弹、不重放已成功的 a，仅注入 b。
        let second = fixture.call_ok(method::INPUT_SEND, key_params("b")).await;
        assert_eq!(second["backend"], "libei", "{second}");
        assert_eq!(
            portal.calls().creates,
            1,
            "resume must reuse the authorized portal session"
        );
        assert_eq!(
            portal.calls().starts,
            1,
            "resume must not raise another authorization dialog"
        );
        assert_eq!(portal.calls().connects, 1);
        assert_eq!(
            fallback.injections(),
            vec![expected_key('a')],
            "the earlier successful input must not be replayed"
        );
        assert!(
            eis.wait_for_keys(2, Duration::from_secs(2)),
            "the new key must reach the EIS peer: {:?}",
            eis.log()
        );
        // evdev KEY_B = 48；序列必须恰为新 b 的按下与抬起，重放旧 a（30）会失败。
        const EVDEV_B: u32 = 48;
        let eis_log = eis.log();
        assert_eq!(
            eis_log.key_events,
            vec![
                EisKey {
                    code: EVDEV_B,
                    pressed: true,
                },
                EisKey {
                    code: EVDEV_B,
                    pressed: false,
                },
            ],
            "the next command must inject exactly b press/release (evdev {EVDEV_B}) \
             and never replay a: {:?}",
            eis_log
        );
        assert_eq!(
            fallback.setup_attempts(),
            1,
            "the confirmed candidate serves the next command without touching the fallback"
        );
        let report = doctor(&mut fixture).await;
        let row = input_row(&report);
        assert!(
            row.starts_with('✓') && row.contains("选中 libei"),
            "the active backend switches only after a successful injection: {row}"
        );
    }

    // (F) 失败分支的退出码：真实 CLI 对 daemon 的 1004 回执必须以 2 退出（C-003）。

    let bin = tokio::task::spawn_blocking(build_cli)
        .await
        .expect("join CLI build");
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("fake-daemon.sock");
    let server = serve_pending_response(&socket, "portal RemoteDesktop 授权未在本次命令预算内确认");
    let output = Command::new(&bin)
        .args([
            "--socket",
            socket.to_str().expect("socket path"),
            "input",
            "key",
            "a",
        ])
        .env("XDG_RUNTIME_DIR", dir.path())
        .env_remove("AGENT_SHELL_SOCKET")
        .output()
        .expect("run agent-shell input key");
    server.join().expect("fake daemon thread");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "authorization pending must exit 2; stderr: {stderr}"
    );
    assert!(
        stderr.contains("1004") && stderr.contains("授权未在本次命令预算内确认"),
        "the receipt must keep the authorization-pending reason: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a rejected input must not report an injected backend: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// 构建真实 CLI 二进制（与既有验收目标同口径的增量构建）。
fn build_cli() -> PathBuf {
    let root = workspace_root();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let release = !cfg!(debug_assertions);
    let mut build = Command::new(cargo);
    build.current_dir(&root).args([
        "build",
        "--quiet",
        "--offline",
        "-p",
        "agent-shell-cli",
        "--bin",
        "agent-shell",
    ]);
    if release {
        build.arg("--release");
    }
    let output = build.output().expect("run cargo build for the CLI");
    assert!(
        output.status.success(),
        "building the CLI must succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut dir = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                dir
            } else {
                root.join(dir)
            }
        }
        None => root.join("target"),
    };
    dir.push(if release { "release" } else { "debug" });
    let bin = dir.join("agent-shell");
    assert!(bin.is_file(), "expected {}", bin.display());
    bin
}

/// 单连接假 daemon：在测试预算内接受连接，核对 CLI 发来的方法/参数后回固定
/// 1004 错误；退出码由真实 CLI 决定。
fn serve_pending_response(socket: &Path, message: &'static str) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket).expect("bind fake daemon socket");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "fake daemon must accept the CLI connection within the test budget"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("fake daemon accept: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read request");
        let request: Value = serde_json::from_str(&line).expect("request json");
        assert_eq!(
            request["method"], "input.send",
            "unexpected CLI request: {request}"
        );
        assert_eq!(request["params"]["kind"], "key", "{request}");
        assert_eq!(request["params"]["payload"]["combo"], "a", "{request}");
        let id = request
            .get("id")
            .and_then(Value::as_u64)
            .expect("request id");
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": RpcErrorCode::Denied as i32, "message": message },
        });
        let mut writer = stream;
        writer
            .write_all(format!("{response}\n").as_bytes())
            .expect("write response");
        writer.flush().expect("flush response");
    })
}
