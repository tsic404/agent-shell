//! TC-capture-01（AC-40，P0）确认预算与同一条请求的确认等待。
//!
//! - 场景：`wait_ms` 是确认界面的等待预算；静默 Screenshot 立即受理请求，
//!   用户点击确认后才发 Response
//! - 判据：确认预算内完成时由**同一条请求**落盘正确 PNG；确认未完成时返回
//!   可区分的授权未确认、无产物；两种情形都不得再发第二条 Screenshot
//!   （portal 对同一调用方串行化，第二条会排在确认界面之后，永远等不到
//!   Response——KDE 6.8 实测）
//! - 执行：`cargo test -p agent-shell-acceptance --test TC-capture-01-gnome-min-wait`
//!
//! 判定面是真实捕获链：daemon → capture 模块 → portal Screenshot 客户端，
//! 私有 session bus 上的 mock 提供真实的 Request/Response 生命周期。两条腿
//! 共用一次进程级环境设置，故顺序执行。

use std::path::Path;
use std::time::{Duration, Instant};

use acceptance::portal::serve_screenshot_portal;
use acceptance::{late_png, sample_png, Fixture, PortalBehaviour, PrivateBus, ScreenshotMock};
use agent_shell_rpc::{method, RpcErrorCode};
use serde_json::json;

fn capture_params(output: &Path, wait_ms: u64) -> serde_json::Value {
    json!({
        "window": null,
        "area": null,
        "output_path": output.display().to_string(),
        "wait_ms": wait_ms,
    })
}

/// 一套私有总线上的 Screenshot portal 与夹具。
///
/// 总线句柄、portal 连接与落盘目录必须与夹具同寿命：任何一个提前释放都会
/// 让捕获链瞬间不可达，判定面就不再是确认等待。
struct PortalFixture {
    _bus: PrivateBus,
    _portal_dir: tempfile::TempDir,
    _portal: zbus::Connection,
    mock: ScreenshotMock,
    fixture: Fixture,
}

/// 静默请求受理后 `delay` 才发成功 Response（确认界面在等用户）。
async fn confirming_fixture(delay: Duration) -> PortalFixture {
    let portal_dir = tempfile::tempdir().expect("portal temp");
    let bus = PrivateBus::start();
    let mock = ScreenshotMock::new(portal_dir.path().to_path_buf(), sample_png());
    mock.set_behaviour(PortalBehaviour::LateSuccess(delay));
    mock.set_late_png(late_png());
    let portal = serve_screenshot_portal(&bus, mock.clone()).await;
    let fixture = Fixture::start_with_env(&[
        ("DBUS_SESSION_BUS_ADDRESS", bus.address().to_string()),
        ("WAYLAND_DISPLAY", "wayland-acceptance".to_string()),
    ])
    .await;
    PortalFixture {
        _bus: bus,
        _portal_dir: portal_dir,
        _portal: portal,
        mock,
        fixture,
    }
}

#[tokio::test]
async fn confirmation_budget_governs_the_request_that_awaits_it() {
    // 腿一：确认在预算内完成。产物来自同一条请求（late_png 与 sample_png
    // 不同），而不是另行发起的交互级。
    let mut confirmed = confirming_fixture(Duration::from_millis(200)).await;
    let out_dir = tempfile::tempdir().expect("output temp");
    let output = out_dir.path().join("confirmed.png");
    let started = Instant::now();
    confirmed
        .fixture
        .call_ok(
            method::SCREENSHOT_CAPTURE,
            Some(capture_params(&output, 800)),
        )
        .await;
    let elapsed = started.elapsed();
    assert_eq!(
        confirmed.mock.calls(),
        1,
        "the confirmation must complete on the request already awaiting it"
    );
    assert_eq!(
        confirmed.mock.interactive_calls(),
        0,
        "no second Screenshot request may be issued while one awaits confirmation"
    );
    assert_eq!(
        std::fs::read(&output).expect("confirmed capture output"),
        late_png(),
        "the artifact must come from the request that asked for confirmation"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the confirmation budget governs the wait: {elapsed:?}"
    );

    // 腿二：同样受理请求，但预算内没有确认。收场是可区分的授权未确认，
    // 无产物，且只有一条请求（不重试、不叠第二个授权界面）。
    let mut unconfirmed = confirming_fixture(Duration::from_secs(30)).await;
    let out_dir = tempfile::tempdir().expect("output temp");
    let output = out_dir.path().join("unconfirmed.png");
    let error = unconfirmed
        .fixture
        .call_err(
            method::SCREENSHOT_CAPTURE,
            Some(capture_params(&output, 500)),
        )
        .await;
    assert_eq!(error.code, RpcErrorCode::Denied as i32, "{}", error.message);
    assert!(
        error.message.contains("authorization was not confirmed"),
        "the budget expiry must be reported as an unconfirmed authorization: {}",
        error.message
    );
    assert!(
        !error.message.contains("unreachable or denied"),
        "the confirmation wait must not be lost to backend unavailability: {}",
        error.message
    );
    assert_eq!(
        unconfirmed.mock.calls(),
        1,
        "an unconfirmed budget must not trigger a second request"
    );
    assert_eq!(
        unconfirmed.mock.interactive_calls(),
        0,
        "an unconfirmed budget must not issue an interactive request"
    );
    assert!(
        !output.exists(),
        "an unconfirmed capture must not leave an artifact"
    );
}
