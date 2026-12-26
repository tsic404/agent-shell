//! TC-capture-01（AC-40，P0）回归：确认预算结束后 portal 仍写出 PNG 的竞态。
//!
//! - 场景：交互 Screenshot 立即返回 Request 路径（确认界面已弹出），但在确认
//!   预算之后才写出 PNG 并发出成功 Response
//! - 判据：预算内没有确认时本次捕获以授权未确认失败、不产出文件，也不重发
//!   第二条请求；晚到的门户源文件被清理，目录不残留未跟踪文件；被放弃的
//!   Request 收到有界 Close
//! - 执行：`cargo test -p agent-shell-acceptance --test capture_discards_png_written_after_confirm_budget`
//!   （`--no-default-features` 同样覆盖）
//!
//! 判定面是真实捕获链：daemon → capture 模块 → portal Screenshot 客户端，
//! 私有 session bus 上的 mock 提供真实的 Request/Response 生命周期。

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

fn file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .count()
}

#[tokio::test]
async fn abandoned_confirmation_cleans_late_portal_file() {
    let portal_dir = tempfile::tempdir().expect("portal temp");
    let out_dir = tempfile::tempdir().expect("output temp");
    let bus = PrivateBus::start();
    let late = late_png();
    let mock = ScreenshotMock::new(portal_dir.path().to_path_buf(), sample_png());
    mock.set_late_png(late.clone());
    // 确认预算（800ms）到期后 portal 才落盘：正是本次放宽确认等待覆盖的窗口。
    mock.set_behaviour(PortalBehaviour::LateSuccess(Duration::from_millis(1500)));
    let _portal = serve_screenshot_portal(&bus, mock.clone()).await;
    let mut fixture = Fixture::start_with_env(&[
        ("DBUS_SESSION_BUS_ADDRESS", bus.address().to_string()),
        ("WAYLAND_DISPLAY", "wayland-acceptance".to_string()),
    ])
    .await;

    let output = out_dir.path().join("late-shot.png");
    let started = Instant::now();
    let error = fixture
        .call_err(
            method::SCREENSHOT_CAPTURE,
            Some(capture_params(&output, 800)),
        )
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "capture must stay within the command budget: {:?}",
        started.elapsed()
    );

    // 预算内没有确认：失败点名授权未确认，且不得把晚到的静默图当作结果。
    assert_eq!(error.code, RpcErrorCode::Denied as i32, "{}", error.message);
    assert!(
        error.message.contains("authorization was not confirmed"),
        "the expired confirmation budget must be reported as an unconfirmed authorization: {}",
        error.message
    );
    assert!(
        !output.exists(),
        "an unconfirmed capture must not leave an artifact"
    );
    assert_eq!(
        mock.calls(),
        1,
        "the confirmation must not be reissued as a second request"
    );
    assert_eq!(
        mock.interactive_calls(),
        1,
        "the capture's single request must be the interactive one"
    );

    // 先确认晚到图确实写过（否则清理断言没有区分力），再等清理完成。
    let deadline = Instant::now() + Duration::from_secs(6);
    while mock.late_writes() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        mock.late_writes() >= 1,
        "the portal must have produced the late silent image"
    );
    while file_count(portal_dir.path()) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        file_count(portal_dir.path()),
        0,
        "an abandoned confirmation must not leave an untracked portal file"
    );
    assert!(
        mock.request_close_attempts() >= 1,
        "the abandoned portal Request must be closed within the cleanup budget"
    );
}
