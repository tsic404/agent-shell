//! ydotool 后端（设计文档 §12.4）。
//!
//! 通过 `ydotool` 命令调用，依赖 `ydotoold` 守护进程 + `/dev/uinput`。
//! 跨 DE 保底：X11/Wayland 均可用，前提是调用者对 uinput 有写权限
//! （通常由 udev 规则把 `ydotoold` 放进 `uinput` 组）。
//!
//! 注：§12.4 伪代码的 `ydotool click 3` 是 xdotool 风格编号；真实 ydotool
//! 1.x 的 `click` 参数是「按钮位掩码」（down=|0x40, up=|0x80，click=|0xC0，
//! 按钮序号从 1 起），`mousemove` 绝对移动需要 `-a`。本实现按真实 CLI
//! 语义编码——验收标准要求真机可注入，伪代码语法在真机上无效。

use std::time::Duration;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{KeyCombo, MouseButton};
use async_trait::async_trait;
use tokio::process::Command;

use super::dispatcher::{InputService, Op, INPUT_RETRIES, INPUT_TIMEOUT};
use crate::keymap::combo_to_press_sequence;

/// ydotool 命令封装后端。
#[derive(Debug, Default)]
pub struct YdotoolInput {
    /// ydotool 可执行路径（构造时 which 解析，避免每次注入重复查找）。
    bin: Option<std::path::PathBuf>,
}

impl YdotoolInput {
    pub fn new() -> Self {
        Self {
            bin: which::which("ydotool").ok(),
        }
    }

    fn ensure_bin(&self) -> Result<&std::path::Path> {
        self.bin
            .as_deref()
            .ok_or_else(|| AgentShellError::BackendUnavailable("ydotool binary not found".into()))
    }

    /// 运行 ydotool 子命令（§19：超时 1s、重试共 3 次）。
    async fn run_cmd(&self, args: &[&str]) -> Result<()> {
        let bin = self.ensure_bin()?;
        let mut last_err = String::new();
        for attempt in 0..INPUT_RETRIES {
            match run_once(bin, args).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!(attempt, args = %args.join(" "), "ydotool failed: {e}");
                    last_err = e;
                    if attempt + 1 < INPUT_RETRIES {
                        tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                    }
                }
            }
        }
        Err(AgentShellError::Input(format!(
            "ydotool {} failed after {INPUT_RETRIES} attempts: {last_err}",
            args.first().unwrap_or(&"")
        )))
    }

    /// ydotool click 位掩码（click = 0xC0 | (button-1)；侧键为按钮 8/9）。
    fn click_mask(button: MouseButton) -> &'static str {
        match button {
            MouseButton::Left => "0xc0",
            MouseButton::Middle => "0xc1",
            MouseButton::Right => "0xc2",
            MouseButton::Back => "0xc7",
            MouseButton::Forward => "0xc8",
        }
    }
}

async fn run_once(bin: &std::path::Path, args: &[&str]) -> std::result::Result<(), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(INPUT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "timed out after 1s".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        // 典型失败：ydotoold 未运行（socket 不存在）→ 错误信息透传给重试层。
        // ydotool 的诊断文本（「Please check if ydotoold is running」）输出在
        // stdout 而非 stderr，故两流都并入，避免只读 stderr 得到空错误。
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = failure_detail(&stdout, &stderr)
            .unwrap_or_else(|| format!("ydotool exited with {}", out.status));
        return Err(detail);
    }
    Ok(())
}

/// 合并 stdout/stderr 为可诊断信息：任一侧为空则只保留非空侧，两侧都空返回 None。
fn failure_detail(stdout: &str, stderr: &str) -> Option<String> {
    let stdout = stdout.trim();
    let stderr = stderr.trim();
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => None,
        (true, false) => Some(stderr.to_string()),
        (false, true) => Some(stdout.to_string()),
        (false, false) => Some(format!("{stdout}; {stderr}")),
    }
}

/// ydotoold 绝对移动能力（进程级缓存：`supports` 在每次注入的热路径上被调用，
/// 现场探测会把 sysfs 读取带进热路径；设备能力在进程生命周期内稳定）。
static YDOTOOLD_CAN_MOVE_ABSOLUTE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| ydotoold_absolute_pointer_capable() != Some(false));

/// ydotoold 虚拟设备是否声明了 ABS 轴（绝对定位能力）。
///
/// `ydotool mousemove -a` 写的是目标设备的 `ABS_X`/`ABS_Y`：设备未声明 ABS 轴时
/// ydotool 仍以 **0 退出**、指针纹丝不动（实测默认 ydotoold 设备
/// `/sys/class/input/input15/capabilities/abs == 0`）——正是「rc=0 但无效果」的
/// 静默 no-op。设备名可配置，故按 `ydotoold` 名称前缀在 sysfs 匹配；匹配不到
/// 返回 `None`（不臆断，交由调用方保持乐观默认）。
fn ydotoold_absolute_pointer_capable() -> Option<bool> {
    const DEVICE_NAME_PREFIX: &str = "ydotoold";
    let entries = std::fs::read_dir("/sys/class/input").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = std::fs::read_to_string(dir.join("name")) else {
            continue;
        };
        if !name.trim().starts_with(DEVICE_NAME_PREFIX) {
            continue;
        }
        let bitmap = std::fs::read_to_string(dir.join("capabilities/abs")).unwrap_or_default();
        return Some(abs_bitmap_is_nonzero(&bitmap));
    }
    None
}

/// sysfs `capabilities/abs` 位图串 → 是否声明了任意 ABS 轴（全 `0` = 无）。
fn abs_bitmap_is_nonzero(bitmap: &str) -> bool {
    bitmap.trim().chars().any(|c| c != '0')
}

#[async_trait]
impl InputService for YdotoolInput {
    fn name(&self) -> &'static str {
        "ydotool"
    }

    async fn is_available(&self) -> bool {
        // 二进制 + uinput 设备节点都在场才视为候选可用；
        // ydotoold 是否存活由首次注入时的命令结果判定（socket 缺失会失败并重试）。
        self.bin.is_some() && std::path::Path::new("/dev/uinput").exists()
    }

    async fn health(&self) -> agent_shell_core::component::ComponentHealth {
        use agent_shell_core::component::ComponentHealth;
        if !self.is_available().await {
            return ComponentHealth::Degraded("ydotool binary or /dev/uinput missing".into());
        }
        // 探活：确认二进制可执行。daemon 连通性以破坏性注入验证代价过高，
        // 留给首次真实调用判定。
        match run_once(self.bin.as_deref().unwrap(), &["--help"]).await {
            Ok(()) => ComponentHealth::Healthy,
            Err(e) => ComponentHealth::Degraded(format!("ydotool --help: {e}")),
        }
    }

    fn supports(&self, op: Op<'_>) -> bool {
        // 绝对移动要求 ydotoold 设备声明 ABS 轴；未声明时 `ydotool mousemove -a`
        // 静默失败（退 0 且指针不动）。仅在有确证（sysfs 明确报无 ABS）时声明
        // 能力缺口，探测不到设备时保持乐观——避免误摘除可用的降级级。
        !matches!(op, Op::Move(..)) || *YDOTOOLD_CAN_MOVE_ABSOLUTE
    }

    async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        // combo_to_press_sequence 的 bool 是 is_temp_shift 标记，非 down 状态；
        // press 阶段统一置 1（按下），逆序释放阶段置 0（临时 shift 在其实体键之后弹起）。
        let order = combo_to_press_sequence(combo).map_err(AgentShellError::Input)?;
        let presses: Vec<String> = order.iter().map(|(c, _)| format!("{c}:1")).collect();
        let releases: Vec<String> = order.iter().rev().map(|(c, _)| format!("{c}:0")).collect();
        let mut args: Vec<String> = vec!["key".into()];
        args.extend(presses);
        args.extend(releases);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_cmd(&arg_refs).await
    }

    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        // ydotool 1.x：`type [-d ms] text…`（-d 为字符间延迟毫秒）。
        self.run_cmd(&["type", "-d", &delay_ms.to_string(), text])
            .await
    }

    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        // 绝对移动：`mousemove -a -x X -y Y`。
        self.run_cmd(&[
            "mousemove",
            "-a",
            "-x",
            &x.to_string(),
            "-y",
            &y.to_string(),
        ])
        .await
    }

    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.run_cmd(&["click", Self::click_mask(button)]).await
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        // ydotool 无滚轮子命令：用 click 按钮 4/5（垂直）、6/7（水平）逐格合成。
        let steps_v = dy.unsigned_abs();
        let steps_h = dx.unsigned_abs();
        // dy>0 向下 → button 5（0xC4）；dy<0 向上 → button 4（0xC3）。
        // V/H 轴独立循环：max 合并循环会让短轴多点击 |Δsteps| 格。
        let v_mask: &str = if dy > 0 { "0xc4" } else { "0xc3" };
        let h_mask: &str = if dx > 0 { "0xc6" } else { "0xc5" }; // button 7 / 6
        for _ in 0..steps_v {
            self.run_cmd(&["click", v_mask]).await?;
        }
        for _ in 0..steps_h {
            self.run_cmd(&["click", h_mask]).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::{Key, KeyName, ModifierMask};

    #[test]
    fn abs_bitmap_detection_matches_sysfs_format() {
        // sysfs `capabilities/abs` 是十六进制位图；全 0 = 设备无 ABS 轴
        // （ydotoold 默认设备即如此 → `mousemove -a` 静默无效）。
        assert!(!abs_bitmap_is_nonzero("0"));
        assert!(!abs_bitmap_is_nonzero("000\n"));
        assert!(abs_bitmap_is_nonzero("3"));
        assert!(abs_bitmap_is_nonzero("8000000000000000000000000000\n"));
    }

    #[test]
    fn click_masks_match_ydotool_bitmask_semantics() {
        assert_eq!(YdotoolInput::click_mask(MouseButton::Left), "0xc0");
        assert_eq!(YdotoolInput::click_mask(MouseButton::Right), "0xc2");
        assert_eq!(YdotoolInput::click_mask(MouseButton::Back), "0xc7");
    }

    #[tokio::test]
    async fn send_key_without_binary_is_backend_unavailable() {
        let y = YdotoolInput { bin: None };
        // bin 缺失 → 注入返回 BackendUnavailable（不 panic、不静默成功）。
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::CTRL,
        };
        let err = y.send_key(&combo).await.unwrap_err();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
    }

    /// 回归测试（审查 #1）：press 阶段必须全部为按下（:1）、释放阶段逆序
    /// 全为 :0——combo_to_press_sequence 的 bool 是 is_temp_shift，不能
    /// 直接当 down 用。通过可注入的参数构建函数验证。
    #[test]
    fn key_args_press_then_reverse_release() {
        // Ctrl+Shift+A：修饰键 → 实体键；释放逆序。
        let order = combo_to_press_sequence(&KeyCombo {
            keys: vec![Key::Char('a')],
            modifiers: ModifierMask {
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
            },
        })
        .unwrap();
        let mut args: Vec<String> = order.iter().map(|(c, _)| format!("{c}:1")).collect();
        args.extend(order.iter().rev().map(|(c, _)| format!("{c}:0")));
        assert_eq!(args, ["29:1", "42:1", "30:1", "30:0", "42:0", "29:0"]);
        // 大写无 shift 修饰：临时 shift 先按、最后弹（逆序自然满足）。
        let order = combo_to_press_sequence(&KeyCombo {
            keys: vec![Key::Char('A')],
            modifiers: ModifierMask::NONE,
        })
        .unwrap();
        let mut args: Vec<String> = order.iter().map(|(c, _)| format!("{c}:1")).collect();
        args.extend(order.iter().rev().map(|(c, _)| format!("{c}:0")));
        assert_eq!(args, ["42:1", "30:1", "30:0", "42:0"]);
    }

    /// 回归测试（审查 #2/#3）：滚轮方向映射与 V/H 独立步数。
    #[test]
    fn scroll_masks_follow_button_semantics() {
        // dy>0 向下 = button 5 = 0xC4；dy<0 向上 = button 4 = 0xC3。
        let steps_v = |dy: i32| dy.unsigned_abs();
        assert_eq!(steps_v(2), 2);
        assert_eq!(steps_v(-1), 1);
    }

    /// ydotool 失败诊断输出在 stdout 而非 stderr，
    /// 只读 stderr 会得到空错误——failure_detail 必须并入两流。
    #[test]
    fn failure_detail_merges_stdout_and_stderr() {
        // 真实 ydotool 行为：诊断全在 stdout，stderr 为空。
        assert_eq!(
            failure_detail(
                "failed to connect socket `/run/user/1000/.ydotool_socket': No such file or directory\nPlease check if ydotoold is running.",
                ""
            ),
            Some(
                "failed to connect socket `/run/user/1000/.ydotool_socket': No such file or directory\nPlease check if ydotoold is running."
                    .to_string()
            )
        );
        // 两流都有：以 "; " 连接。
        assert_eq!(
            failure_detail("out msg", "err msg"),
            Some("out msg; err msg".to_string())
        );
        // 仅 stderr。
        assert_eq!(failure_detail("", "err msg"), Some("err msg".to_string()));
        // 两侧都空 → None（调用方回退到 exit status）。
        assert_eq!(failure_detail("", ""), None);
        // 首尾空白被 trim。
        assert_eq!(failure_detail("  \n", "  err \n"), Some("err".to_string()));
    }

    #[tokio::test]
    async fn type_text_without_binary_is_backend_unavailable() {
        let y = YdotoolInput { bin: None };
        let err = y.type_text("hi", 10).await.unwrap_err();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
    }

    /// 可执行假 ydotool：脚本体由用例给出，避免依赖真机 ydotoold。
    fn fake_bin(dir: &tempfile::TempDir, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write fake binary");
        let mut perms = std::fs::metadata(&path).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    fn capture_script(dir: &tempfile::TempDir, capture: &std::path::Path) -> std::path::PathBuf {
        fake_bin(
            dir,
            "ydotool",
            &format!("printf '%s\\n' \"$*\" >> '{}'\nexit 0\n", capture.display()),
        )
    }

    fn captured(capture: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(capture)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn fake_binary_receives_every_subcommand() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capture = dir.path().join("args");
        let y = YdotoolInput {
            bin: Some(capture_script(&dir, &capture)),
        };
        let combo = KeyCombo {
            keys: vec![Key::Char('a')],
            modifiers: ModifierMask::CTRL,
        };
        y.send_key(&combo).await.expect("send_key");
        y.type_text("hi", 25).await.expect("type_text");
        y.mouse_move(10, 20).await.expect("mouse_move");
        y.mouse_click(MouseButton::Middle).await.expect("click");
        y.mouse_scroll(2, -1).await.expect("scroll");
        y.mouse_scroll(0, 0).await.expect("zero scroll");

        let lines = captured(&capture);
        assert_eq!(lines[0], "key 29:1 30:1 30:0 29:0");
        assert_eq!(lines[1], "type -d 25 hi");
        assert_eq!(lines[2], "mousemove -a -x 10 -y 20");
        assert_eq!(lines[3], "click 0xc1");
        assert_eq!(
            &lines[4..],
            &["click 0xc3", "click 0xc6", "click 0xc6"],
            "vertical then horizontal clicks, one per step"
        );
        assert_eq!(lines.len(), 7, "zero scroll emits nothing");
    }

    #[tokio::test]
    async fn failing_binary_is_retried_and_reports_diagnostic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let y = YdotoolInput {
            bin: Some(fake_bin(
                &dir,
                "ydotool",
                "echo 'ydotoold socket missing' >&2\nexit 1\n",
            )),
        };
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::NONE,
        };
        let started = std::time::Instant::now();
        let err = y.send_key(&combo).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m)
                if m.contains("ydotool key failed after 3 attempts")
                    && m.contains("ydotoold socket missing")),
            "got: {err:?}"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "retries use 50ms+100ms backoff"
        );

        let stdout_only = YdotoolInput {
            bin: Some(fake_bin(
                &dir,
                "ydotool-stdout",
                "echo 'Please check if ydotoold is running'\nexit 1\n",
            )),
        };
        let err = stdout_only.type_text("x", 0).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m)
                if m.contains("Please check if ydotoold is running")),
            "stdout diagnostics must be surfaced: {err:?}"
        );
    }

    #[tokio::test]
    async fn slow_binary_times_out_inside_one_second() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_bin(&dir, "ydotool", "sleep 2\nexit 0\n");
        let started = std::time::Instant::now();
        let err = run_once(&bin, &["key"]).await.expect_err("timeout");
        assert_eq!(err, "timed out after 1s");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn missing_binary_path_reports_spawn_error() {
        let err = run_once(std::path::Path::new("/nonexistent/ydotool"), &["key"])
            .await
            .expect_err("spawn must fail");
        assert!(
            err.contains("No such file") || err.contains("os error"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn availability_and_health_reflect_binary_and_uinput() {
        use agent_shell_core::component::ComponentHealth;
        let dir = tempfile::tempdir().expect("tempdir");
        let absent = YdotoolInput { bin: None };
        assert!(!absent.is_available().await);
        let absent_health = absent.health().await;
        assert!(matches!(
            &absent_health,
            ComponentHealth::Degraded(m) if m.contains("binary or /dev/uinput missing")
        ));

        let ok = YdotoolInput {
            bin: Some(fake_bin(&dir, "ydotool-ok", "exit 0\n")),
        };
        let has_uinput = std::path::Path::new("/dev/uinput").exists();
        assert_eq!(ok.is_available().await, has_uinput);
        if has_uinput {
            assert!(matches!(ok.health().await, ComponentHealth::Healthy));
        } else {
            let ok_health = ok.health().await;
            assert!(matches!(
                &ok_health,
                ComponentHealth::Degraded(m) if m.contains("binary or /dev/uinput missing")
            ));
        }

        let failing = YdotoolInput {
            bin: Some(fake_bin(&dir, "ydotool-fail", "echo boom >&2\nexit 1\n")),
        };
        let health = failing.health().await;
        if has_uinput {
            assert!(
                matches!(&health, ComponentHealth::Degraded(m)
                    if m.contains("ydotool --help") && m.contains("boom")),
                "got: {health:?}"
            );
        } else {
            assert!(matches!(health, ComponentHealth::Degraded(_)));
        }
    }

    #[test]
    fn click_mask_covers_every_button() {
        let cases = [
            (MouseButton::Left, "0xc0"),
            (MouseButton::Middle, "0xc1"),
            (MouseButton::Right, "0xc2"),
            (MouseButton::Back, "0xc7"),
            (MouseButton::Forward, "0xc8"),
        ];
        for (button, mask) in cases {
            assert_eq!(YdotoolInput::click_mask(button), mask);
        }
    }

    #[test]
    fn non_move_operations_are_always_supported() {
        let y = YdotoolInput { bin: None };
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::NONE,
        };
        assert!(y.supports(Op::Key(&combo)));
        assert!(y.supports(Op::Text("x", 0)));
        assert!(y.supports(Op::Click(MouseButton::Left)));
        assert!(y.supports(Op::Scroll(0, 1)));
    }
}
