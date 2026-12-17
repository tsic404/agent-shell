//! 各桌面环境后端组件槽填充矩阵与健康/执行一致性（设计用例 TC-doctor-08，AC-110，P1）。
//!
//! - 场景：应填的槽非空、标为不提供的槽报明确不可用、健康报告与命令执行路径
//!   对同一能力的判定一致
//! - 判据：槽集合与装配契约一致；结构性缺能力明确不可用；就绪能力不返回后端
//!   不可用，不可用能力不静默成功
//! - 执行：`cargo test -p agent-shell-acceptance --test health-report-slots`
//!
//! 无图形 CI 只能建立 TTY 与「夹具合成器」两种装配形态：TTY 的缺能力是结构性
//! 的（C-033），夹具合成器提供窗口/工作区/事件槽。五种目标组合的真实后端装配
//! 需要各自桌面会话，由真机验收覆盖；本用例断言可判定的槽矩阵与两路一致性。

use acceptance::portal::serve_screenshot_portal;
use acceptance::{
    sample_png, window, FakeCompositor, Fixture, PrivateBus, RecordingInput, ScreenshotMock,
    SetupBehaviour,
};
use agent_shell_core::types::DesktopEnvironment;
use agent_shell_rpc::{method, DoctorResult, InfoResult, RpcErrorCode};
use serde_json::json;
use std::time::{Duration, Instant};

fn info(value: serde_json::Value) -> InfoResult {
    serde_json::from_value(value).expect("InfoResult")
}

fn doctor_of(value: serde_json::Value) -> DoctorResult {
    serde_json::from_value(value).expect("DoctorResult")
}

fn capability<'a>(info: &'a InfoResult, name: &str) -> &'a agent_shell_rpc::CapabilityStatus {
    info.capabilities
        .iter()
        .find(|(row, _)| row == name)
        .map(|(_, status)| status)
        .unwrap_or_else(|| panic!("missing capability row {name}"))
}

/// doctor 的合成器顶层行（非子行）。
fn compositor_row(report: &DoctorResult) -> &str {
    report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("合成器"))
        .expect("compositor row")
}

/// 合成器行的状态值：`<前缀> 合成器 : <值>` 冒号后的部分。
fn row_value(row: &str) -> &str {
    row.split_once(':')
        .unwrap_or_else(|| panic!("compositor row must keep the `<label>: <value>` shape: {row}"))
        .1
        .trim()
}

/// info 的后端字段必须与 doctor 合成器行同值：两种报告读同一份 daemon 装配真值。
fn assert_info_backend_tracks_doctor(info: &serde_json::Value, report: &DoctorResult) {
    let backend = info["backend"]
        .as_str()
        .expect("info must report the daemon compositor backend");
    assert_eq!(
        backend,
        row_value(compositor_row(report)),
        "info backend must equal the doctor compositor row value"
    );
}

#[tokio::test]
async fn component_slot_matrix_matches_execution_paths() {
    // TTY：窗口/工作区/捕获/输入/无障碍全部结构性不可用；执行路径同判。
    let mut tty = Fixture::start().await;
    let info_value = tty.call_ok(method::INFO, None).await;
    let caps = info(info_value.clone());
    for name in [
        "window_management",
        "workspace_management",
        "window_events",
        "workspace_events",
        "monitor_layout",
        "native_input",
        "native_capture",
    ] {
        assert_eq!(
            capability(&caps, name),
            &agent_shell_rpc::CapabilityStatus::Disabled,
            "TTY slot {name} must be explicitly disabled"
        );
    }
    for (name, call) in [
        ("windows", method::WINDOWS_LIST),
        ("workspaces", method::WORKSPACES_LIST),
    ] {
        let error = tty.call_err(call, None).await;
        assert_eq!(
            error.code,
            RpcErrorCode::BackendUnavailable as i32,
            "{name} must fail with backend unavailable in TTY, not silently succeed"
        );
    }
    let error = tty
        .call_err(
            method::SCREENSHOT_CAPTURE,
            Some(json!({"output_path": "/tmp/never.png"})),
        )
        .await;
    assert_eq!(error.code, RpcErrorCode::BackendUnavailable as i32);
    let error = tty
        .call_err(method::A11Y_QUERY, Some(json!({"role": "push button"})))
        .await;
    assert_eq!(error.code, RpcErrorCode::BackendUnavailable as i32);

    let value = tty.call_ok(method::DOCTOR, None).await;
    let report = doctor_of(value);
    let compositor = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("合成器"))
        .expect("compositor row");
    assert!(
        compositor.starts_with("✗") && compositor.contains("unavailable in this session"),
        "structural capability absence must be explicit: {compositor}"
    );
    // 后端身份与合成器行同源：TTY 无合成器槽，两处一致报告本会话不可用。
    assert_info_backend_tracks_doctor(&info_value, &report);
    assert!(
        report.lines.iter().all(|line| !line.contains("Shell 扩展")),
        "non-GNOME sessions must not render the GNOME extension slot"
    );

    // 夹具合成器 + portal + 输入链：应填的槽非空，执行路径不再报后端不可用。
    let bus = PrivateBus::start();
    let portal_dir = tempfile::tempdir().expect("portal temp");
    let mock = ScreenshotMock::new(portal_dir.path().to_path_buf(), sample_png());
    let _portal = serve_screenshot_portal(&bus, mock).await;
    let mut filled =
        Fixture::start_with_env(&[("DBUS_SESSION_BUS_ADDRESS", bus.address().to_string())]).await;
    let compositor = FakeCompositor::named("kwin-compositor");
    filled.install_compositor(&compositor, DesktopEnvironment::KDE);
    filled
        .set_input_chain(
            DesktopEnvironment::KDE,
            vec![Box::new(RecordingInput::new("record"))],
        )
        .await;

    let caps = info(filled.call_ok(method::INFO, None).await);
    for name in [
        "window_management",
        "workspace_management",
        "virtual_desktops",
        "native_capture",
    ] {
        assert_eq!(
            capability(&caps, name),
            &agent_shell_rpc::CapabilityStatus::Enabled,
            "filled slot {name} must report enabled"
        );
    }
    for name in ["window_events", "workspace_events"] {
        assert_eq!(
            capability(&caps, name),
            &agent_shell_rpc::CapabilityStatus::Enabled,
            "enabled event slot {name} must report enabled (lazy only applies before activation)"
        );
    }
    assert_eq!(
        capability(&caps, "monitor_layout"),
        &agent_shell_rpc::CapabilityStatus::Disabled,
        "monitor layout is structurally not provided (C-034 ⑥)"
    );
    assert_eq!(
        capability(&caps, "native_input"),
        &agent_shell_rpc::CapabilityStatus::Disabled,
        "fixture compositor does not provide native input; the input chain is a separate slot"
    );
    let windows = filled.call_ok(method::WINDOWS_LIST, None).await;
    assert!(windows.get("windows").is_some());
    let workspaces = filled.call_ok(method::WORKSPACES_LIST, None).await;
    assert!(workspaces.get("workspaces").is_some());
    // 输入槽由独立组件填充：info 的 native_input 位不参与，但执行路径可用。
    filled
        .call_ok(
            method::INPUT_SEND,
            Some(json!({"kind": "key", "payload": {"combo": "a"}})),
        )
        .await;
    let out_dir = tempfile::tempdir().expect("out");
    let shot = filled
        .call_ok(
            method::SCREENSHOT_CAPTURE,
            Some(json!({"output_path": out_dir.path().join("x.ppm").display().to_string()})),
        )
        .await;
    assert!(shot.get("width").is_some());
    // 懒启动槽在首次订阅后建立：订阅成功即该能力被激活，不静默失败。
    filled.call_ok(method::EVENTS_SUBSCRIBE, None).await;

    // 环境信息的后端字段取自 daemon 装配真值（KDE 组合：夹具代持 KWin 身份）：
    // 与 doctor 合成器行同值，常量实现会在这里与装配脱钩。
    let report = doctor_of(filled.call_ok(method::DOCTOR, None).await);
    let info_value = filled.call_ok(method::INFO, None).await;
    assert_info_backend_tracks_doctor(&info_value, &report);

    // GNOME 会话独有的 Shell 扩展槽：显式状态，不静默省略（此时夹具目录尚未
    // 安装扩展，只断言槽存在且带明确状态；安装后的真值断言见下方 AC-110 段）。
    let _desktop = EnvGuard::set("XDG_CURRENT_DESKTOP", "GNOME");

    // GNOME 组合：换上代持 Mutter 身份的合成器。若后端字段仍是 CLI 侧常量，
    // KWin 名不可能同时匹配两个夹具——两组合的一致断言即是对常量的反证。
    filled.install_compositor(
        &FakeCompositor::named("mutter-compositor"),
        DesktopEnvironment::GNOME,
    );
    let report = doctor_of(filled.call_ok(method::DOCTOR, None).await);
    let info_value = filled.call_ok(method::INFO, None).await;
    assert_info_backend_tracks_doctor(&info_value, &report);

    let value = filled.call_ok(method::DOCTOR, None).await;
    let report = doctor_of(value);
    let extension = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("Shell 扩展"))
        .expect("GNOME session must render the extension slot");
    assert!(
        ["✓", "⚠", "✗"].iter().any(|p| extension.starts_with(p)),
        "extension slot must carry an explicit status: {extension}"
    );

    // 扩展的版本白名单边界（AC-110：GNOME 组合的合成器槽必须装配成功）。
    // metadata.json 的 shell-version 是 GNOME 的装载白名单，不在列即拒绝加载——
    // 槽随之变空、窗口命令报 1002。两侧都要可判定，且版本不符的提示本身保留。
    let versions = embedded_shell_versions();
    let running = running_shell_major().map(|m| m.to_string());
    assert!(
        versions.iter().any(|v| v == SUPPORTED_SHELL_MAJOR),
        "shell-version {versions:?} must cover the supported GNOME {SUPPORTED_SHELL_MAJOR}"
    );
    if let Some(running) = running.as_deref() {
        assert!(
            versions
                .iter()
                .any(|v| v.split('.').next() == Some(running)),
            "shell-version {versions:?} does not cover the running GNOME Shell {running}"
        );
    }

    // 生产装载判据（install 落盘 + status 提示）：覆盖的版本可加载且不报 mismatch；
    // 白名单之外的版本仍如实报 mismatch（提示保留，不静默成功）。
    let data = tempfile::tempdir().expect("extension data home");
    let _data_home = EnvGuard::set("XDG_DATA_HOME", data.path());
    let _shell = EnvGuard::set("GNOME_SHELL_VERSION", format!("{SUPPORTED_SHELL_MAJOR}.1"));
    filled.call_ok(method::EXTENSION_INSTALL, None).await;
    let status = extension_status(&mut filled).await;
    assert!(
        status.installed,
        "GNOME {SUPPORTED_SHELL_MAJOR} must load the installed extension: {status:?}"
    );
    assert!(
        !status
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("shell-version mismatch"),
        "a covered shell version must not report mismatch: {:?}",
        status.note
    );

    // AC-110 的就绪判据：安装生效后医生行必须读安装真值，不得再报「未安装」
    // （就绪能力不返回后端不可用）。⚠ installed but not enabled 与 ✓ 都接受——
    // 取决于 dconf 真值，两者都证明槽读的是安装结果而非空装配。
    //
    // 执行路径（windows.list 不返回 1002）要真实 GNOME 扩展通道才有判定面：夹具
    // 合成器是 KDE 假合成器，扩展通道不在本夹具可达范围；该面由 extension.js 的
    // 分派用例（四条授权分支）与真机验收覆盖。
    let value = filled.call_ok(method::DOCTOR, None).await;
    let report = doctor_of(value);
    let extension = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("Shell 扩展"))
        .expect("GNOME session must render the extension slot");
    assert!(
        !extension.contains("not installed"),
        "installed extension must not be reported as missing: {extension}"
    );
    assert!(
        extension.starts_with('⚠') || extension.starts_with('✓'),
        "extension slot must report the installed state: {extension}"
    );

    let undeclared = format!("{}.1", highest_shell_major(&versions) + 1);
    let _undeclared = EnvGuard::set("GNOME_SHELL_VERSION", &undeclared);
    let status = extension_status(&mut filled).await;
    assert!(
        !status.installed,
        "an undeclared shell major must not be reported loadable: {status:?}"
    );
    assert!(
        status
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("shell-version mismatch"),
        "version mismatch hint must be kept for undeclared majors: {:?}",
        status.note
    );

    // ── AC-110 / C-034①：输入健康报告与命令执行路径对同一能力同判 ──
    // libei 的会话是惰性建立的：portal 在场但 EIS 会话尚未建立时，命令路径
    // 仍在等授权。体检不得报「选中即可用」——必须显示降级与根因。
    let lazy_input = RecordingInput::new("libei")
        .with_degraded("portal present but EIS session not yet established (lazy)")
        .with_setup(SetupBehaviour::Hang);
    filled
        .set_input_chain(
            DesktopEnvironment::GNOME,
            vec![Box::new(lazy_input) as Box<dyn agent_shell_input::InputService>],
        )
        .await;
    let report = doctor_of(filled.call_ok(method::DOCTOR, None).await);
    let input_row = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
        .expect("input row");
    assert!(
        !input_row.starts_with('✓'),
        "a not-yet-established input channel must not be reported ready: {input_row}"
    );
    assert!(
        input_row.starts_with('⚠') && input_row.contains("EIS session not yet established"),
        "degraded input row must carry the session-state reason: {input_row}"
    );

    // 同一会话、同一条链：建立过程挂起时 input.send 必须在命令预算内显式失败。
    // 缩短预算（测试可注入，默认 4s < C-154 的 5s）以确定性覆盖超时分支。
    filled.daemon_mut().input_budget = Duration::from_millis(50);
    let started = Instant::now();
    let hang = filled
        .call_err(
            method::INPUT_SEND,
            Some(json!({"kind": "key", "payload": {"combo": "a"}})),
        )
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "input.send must return within its budget instead of hanging: {:?}",
        started.elapsed()
    );
    assert_eq!(
        hang.code,
        RpcErrorCode::BackendError as i32,
        "budget exhaustion must be an explicit backend error: {hang:?}"
    );
    assert!(
        hang.message.contains("did not complete within")
            && hang.message.contains("portal RemoteDesktop/EIS"),
        "timeout must name the establishment path: {}",
        hang.message
    );
}

/// AC-110 / C-024 / C-055：授权待确认时首选候选保留可恢复，而由降级候选
/// 完成注入时成功回执与 doctor 选中名必须指向实际后端，不能继续标成首选。
#[tokio::test]
async fn pending_authorization_reports_the_backend_that_injected() {
    let mut fixture = Fixture::start().await;
    let libei = RecordingInput::new("libei").with_setup(SetupBehaviour::PendingThenReady);
    let uinput = RecordingInput::new("uinput");
    fixture
        .set_input_chain(
            DesktopEnvironment::GNOME,
            vec![
                Box::new(libei.clone()) as Box<dyn agent_shell_input::InputService>,
                Box::new(uinput.clone()) as Box<dyn agent_shell_input::InputService>,
            ],
        )
        .await;

    let key = Some(json!({"kind": "key", "payload": {"combo": "a"}}));

    // 第一条命令：libei 等授权返回 Pending，uinput 在剩余预算内完成注入。
    let first = fixture.call_ok(method::INPUT_SEND, key.clone()).await;
    assert_eq!(
        first["backend"], "uinput",
        "success receipt must name the backend that actually injected: {first}"
    );
    assert_eq!(uinput.calls().len(), 1);
    assert!(libei.calls().is_empty(), "pending backend must not inject");
    assert_eq!(
        fixture.input_chain_names(),
        vec!["libei", "uinput"],
        "pending candidate must stay on the chain for recovery"
    );

    // doctor 同判：选中 uinput，同时说明 libei 仍待授权，不得报成就绪。
    let report = doctor_of(fixture.call_ok(method::DOCTOR, None).await);
    let input_row = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
        .expect("input row");
    assert!(
        input_row.contains("选中 uinput") && input_row.contains("libei 待授权确认"),
        "doctor must name the actual backend and the recoverable candidate: {input_row}"
    );
    assert!(
        input_row.starts_with('⚠'),
        "a working fallback with a pending candidate must be a degraded row: {input_row}"
    );

    // 第二条命令：用户已确认授权，libei 接续该会话并完成注入。
    let second = fixture.call_ok(method::INPUT_SEND, key).await;
    assert_eq!(
        second["backend"], "libei",
        "the recovered candidate must serve the next command: {second}"
    );
    assert_eq!(libei.calls().len(), 1);
    assert_eq!(uinput.calls().len(), 1, "fallback must not be reused");

    let report = doctor_of(fixture.call_ok(method::DOCTOR, None).await);
    let input_row = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
        .expect("input row");
    assert!(
        input_row.starts_with('✓') && input_row.contains("选中 libei"),
        "after recovery the selected backend must be libei: {input_row}"
    );
}

/// 环境变量守卫：Drop 时恢复原值——断言 panic 时同样生效，不把指向已删除
/// tempdir 的值留在进程环境里。
struct EnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

/// 当前受支持的最大 GNOME Shell 主版本：与 metadata.json 的 shell-version 同步上移。
const SUPPORTED_SHELL_MAJOR: &str = "51";

/// 内嵌 metadata.json 的 shell-version 白名单（安装与打包的唯一来源）。
fn embedded_shell_versions() -> Vec<String> {
    let meta: serde_json::Value =
        serde_json::from_str(agent_shell_compositor_mutter::EXTENSION_METADATA)
            .expect("extension metadata must be valid JSON");
    meta["shell-version"]
        .as_array()
        .expect("shell-version array")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// 白名单里的最高主版本（边界外的判据取它加一）。
fn highest_shell_major(versions: &[String]) -> u32 {
    versions
        .iter()
        .filter_map(|v| v.split('.').next()?.parse::<u32>().ok())
        .max()
        .expect("shell-version must name at least one major")
}

/// 本机安装的 GNOME Shell 主版本（与生产装载判据同源命令）；非 GNOME 环境为 None。
fn running_shell_major() -> Option<u32> {
    let out = std::process::Command::new("gnome-shell")
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    text.split_whitespace()
        .next_back()?
        .split('.')
        .next()?
        .parse()
        .ok()
}

async fn extension_status(fixture: &mut Fixture) -> agent_shell_rpc::ExtensionStatus {
    serde_json::from_value(fixture.call_ok(method::EXTENSION_STATUS, None).await)
        .expect("ExtensionStatus")
}

/// AC-110 / C-034①：daemon 先于会话组件就绪时，空槽在首次使用时恢复，
/// 无需重启 daemon；恢复后 doctor、info 与命令路径读同一装配真值。
#[tokio::test]
async fn late_session_components_recover_on_first_use() {
    let boot_reason = "org.gnome.Shell.Eval unavailable";
    let mut fixture = Fixture::start().await;
    let compositor = FakeCompositor::with_windows(vec![window(
        "w1",
        "terminal",
        "org.gnome.Terminal",
        10,
        20,
        800,
        600,
    )]);
    fixture.stage_compositor_recovery(&compositor, DesktopEnvironment::GNOME, boot_reason);
    fixture
        .stage_input_recovery(
            DesktopEnvironment::GNOME,
            vec![Box::new(RecordingInput::new("libei"))],
            boot_reason,
        )
        .await;

    // 启动快照：两个槽都为空（装配失败），但组件随后已就绪。
    assert!(!fixture.daemon().has_compositor());
    assert!(fixture.daemon().input.is_none());

    // 首次使用时按需装配成功——不需要重启 daemon。
    let windows = fixture.call_ok(method::WINDOWS_LIST, None).await;
    assert_eq!(
        windows["windows"][0]["native_id"], "w1",
        "windows.list must recover on first use: {windows}"
    );
    let sent = fixture
        .call_ok(
            method::INPUT_SEND,
            Some(json!({"kind": "key", "payload": {"combo": "a"}})),
        )
        .await;
    assert_eq!(
        sent["backend"], "libei",
        "input.send must recover on first use: {sent}"
    );
    assert!(fixture.daemon().input_error.is_none());

    // 健康报告与执行路径同源：doctor 行就绪，info 后端与 doctor 同值。
    let info_value = fixture.call_ok(method::INFO, None).await;
    let report = doctor_of(fixture.call_ok(method::DOCTOR, None).await);
    assert!(
        compositor_row(&report).starts_with("✓ 合成器"),
        "recovered compositor must be reported ready: {:?}",
        report.lines
    );
    assert_info_backend_tracks_doctor(&info_value, &report);
    let input_row = report
        .lines
        .iter()
        .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
        .expect("input row");
    assert!(
        input_row.starts_with("✓ 输入后端") && input_row.contains("选中 libei"),
        "recovered input must be reported ready: {input_row}"
    );
}
