//! xdotool 后端（设计文档 §12.1「再降级」行）。
//!
//! 最后兜底命令封装：XTest 探测失败（或 x11rb 连接异常）但 `xdotool` 可执行存在时
//! 的最后通道。xdotool 自身走 XTest，但独立进程 + 独立连接，对扩展版本协商差异更
//! 容忍。`DISPLAY` 存在即由 dispatcher 压入；XWayland 下经 XTest 注入（部分合成器
//! 允许），注入失败透传——不 panic、不重复降级重放。

use std::time::Duration;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{Key, KeyCombo, KeyName, MouseButton};
use async_trait::async_trait;
use tokio::process::Command;

use super::dispatcher::{InputService, INPUT_RETRIES, INPUT_TIMEOUT};

/// xdotool 命令封装后端。
#[derive(Debug, Default)]
pub struct XdotoolInput {
    /// xdotool 可执行路径（构造时 which 解析）。
    bin: Option<std::path::PathBuf>,
}

impl XdotoolInput {
    pub fn new() -> Self {
        Self {
            bin: which::which("xdotool").ok(),
        }
    }

    fn ensure_bin(&self) -> Result<&std::path::Path> {
        self.bin
            .as_deref()
            .ok_or_else(|| AgentShellError::BackendUnavailable("xdotool binary not found".into()))
    }

    /// 运行 xdotool 子命令（§19：超时 1s、重试共 3 次）。
    async fn run_cmd(&self, args: &[&str]) -> Result<()> {
        let bin = self.ensure_bin()?;
        let mut last_err = String::new();
        for attempt in 0..INPUT_RETRIES {
            match run_once(bin, args).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!(attempt, args = %args.join(" "), "xdotool failed: {e}");
                    last_err = e;
                    if attempt + 1 < INPUT_RETRIES {
                        tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                    }
                }
            }
        }
        Err(AgentShellError::Input(format!(
            "xdotool {} failed after {INPUT_RETRIES} attempts: {last_err}",
            args.first().unwrap_or(&"")
        )))
    }

    /// 命名键 → xdotool keysym 名。
    fn named_keysym(name: KeyName) -> Option<&'static str> {
        use KeyName::*;
        Some(match name {
            Return => "Return",
            Escape => "Escape",
            BackSpace => "BackSpace",
            Tab => "Tab",
            Space => "space",
            Left => "Left",
            Right => "Right",
            Up => "Up",
            Down => "Down",
            Home => "Home",
            End => "End",
            PageUp => "Page_Up",
            PageDown => "Page_Down",
            Insert => "Insert",
            Delete => "Delete",
            Menu => "Menu",
            F1 => "F1",
            F2 => "F2",
            F3 => "F3",
            F4 => "F4",
            F5 => "F5",
            F6 => "F6",
            F7 => "F7",
            F8 => "F8",
            F9 => "F9",
            F10 => "F10",
            F11 => "F11",
            F12 => "F12",
        })
    }

    /// 修饰键前缀（`key`/`type` 的 modifier 参数序）。
    fn modifier_prefix(combo: &KeyCombo) -> Vec<String> {
        let mut m = Vec::new();
        if combo.modifiers.ctrl {
            m.push("ctrl".into());
        }
        if combo.modifiers.alt {
            m.push("alt".into());
        }
        if combo.modifiers.shift {
            m.push("shift".into());
        }
        if combo.modifiers.meta {
            m.push("meta".into());
        }
        m
    }

    fn mouse_button_code(b: MouseButton) -> &'static str {
        match b {
            MouseButton::Left => "1",
            MouseButton::Middle => "2",
            MouseButton::Right => "3",
            MouseButton::Back => "8",
            MouseButton::Forward => "9",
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
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

#[async_trait]
impl InputService for XdotoolInput {
    fn name(&self) -> &'static str {
        "xdotool"
    }

    async fn is_available(&self) -> bool {
        self.bin.is_some() && std::env::var_os("DISPLAY").is_some()
    }

    async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        let mut args: Vec<String> = vec!["key".into()];
        args.extend(Self::modifier_prefix(combo));
        for key in &combo.keys {
            match key {
                Key::Named(n) => {
                    let sym = Self::named_keysym(*n).ok_or_else(|| {
                        AgentShellError::Input(format!("no keysym mapped for {n:?}"))
                    })?;
                    args.push(sym.into());
                }
                Key::Char(c) => args.push(c.to_string()),
            }
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_cmd(&arg_refs).await
    }

    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        // `type --delay <ms> text…`；文本作为单参数传递避免 shell 解析。
        let delay = delay_ms.to_string();
        self.run_cmd(&["type", "--delay", &delay, text]).await
    }

    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.run_cmd(&["mousemove", &x.to_string(), &y.to_string()])
            .await
    }

    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.run_cmd(&["click", Self::mouse_button_code(button)])
            .await
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        // dy>0 向下（button 5）、dy<0 向上（4）；dx 走 7/6。
        let steps_v = dy.unsigned_abs();
        let steps_h = dx.unsigned_abs();
        let v_btn: &str = if dy > 0 { "5" } else { "4" };
        let h_btn: &str = if dx > 0 { "7" } else { "6" };
        // V/H 轴独立循环：max 合并会让短轴多点击 |Δsteps| 格。
        for _ in 0..steps_v {
            self.run_cmd(&["click", v_btn]).await?;
        }
        for _ in 0..steps_h {
            self.run_cmd(&["click", h_btn]).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::ModifierMask;

    #[test]
    fn mouse_button_codes_match_xdotool_convention() {
        assert_eq!(XdotoolInput::mouse_button_code(MouseButton::Left), "1");
        assert_eq!(XdotoolInput::mouse_button_code(MouseButton::Right), "3");
        assert_eq!(XdotoolInput::mouse_button_code(MouseButton::Back), "8");
        assert_eq!(XdotoolInput::mouse_button_code(MouseButton::Forward), "9");
    }

    #[test]
    fn named_keysym_mapping_is_total_over_keyname() {
        use KeyName::*;
        let all = [
            Return, Escape, BackSpace, Tab, Space, Left, Right, Up, Down, Home, End, PageUp,
            PageDown, Insert, Delete, Menu, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
        ];
        for n in all {
            assert!(XdotoolInput::named_keysym(n).is_some(), "{n:?} unmapped");
        }
    }

    #[test]
    fn modifier_prefix_order_is_stable() {
        let combo = KeyCombo {
            keys: vec![],
            modifiers: ModifierMask {
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
            },
        };
        assert_eq!(XdotoolInput::modifier_prefix(&combo), vec!["ctrl", "shift"]);
    }

    #[tokio::test]
    async fn injection_without_binary_reports_backend_unavailable() {
        let x = XdotoolInput { bin: None };
        let err = x.type_text("hi", 5).await.unwrap_err();
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
        assert!(!x.is_available().await);
    }

    /// 可执行假 xdotool：脚本体由用例给出，不依赖真机 X server。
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
            "xdotool",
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
        use agent_shell_core::types::Key;
        let dir = tempfile::tempdir().expect("tempdir");
        let capture = dir.path().join("args");
        let x = XdotoolInput {
            bin: Some(capture_script(&dir, &capture)),
        };
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return), Key::Char('a')],
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                shift: true,
                meta: true,
            },
        };
        x.send_key(&combo).await.expect("send_key");
        x.type_text("hi", 5).await.expect("type_text");
        x.mouse_move(3, 4).await.expect("mouse_move");
        x.mouse_click(MouseButton::Forward).await.expect("click");
        x.mouse_scroll(-1, 2).await.expect("scroll");
        x.mouse_scroll(0, 0).await.expect("zero scroll");

        let lines = captured(&capture);
        assert_eq!(lines[0], "key ctrl alt shift meta Return a");
        assert_eq!(lines[1], "type --delay 5 hi");
        assert_eq!(lines[2], "mousemove 3 4");
        assert_eq!(lines[3], "click 9");
        assert_eq!(
            &lines[4..],
            &["click 5", "click 5", "click 6"],
            "two wheel-down clicks then one wheel-left click"
        );
        assert_eq!(lines.len(), 7, "zero scroll emits nothing");
    }

    #[tokio::test]
    async fn failing_binary_is_retried_and_reports_stderr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let x = XdotoolInput {
            bin: Some(fake_bin(&dir, "xdotool", "echo 'boom' >&2\nexit 1\n")),
        };
        let combo = KeyCombo {
            keys: vec![agent_shell_core::types::Key::Named(KeyName::Return)],
            modifiers: ModifierMask::NONE,
        };
        let started = std::time::Instant::now();
        let err = x.send_key(&combo).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m)
                if m.contains("xdotool key failed after 3 attempts") && m.contains("boom")),
            "got: {err:?}"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "retries use 50ms+100ms backoff"
        );
    }

    #[tokio::test]
    async fn slow_binary_times_out_inside_one_second() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_bin(&dir, "xdotool", "sleep 2\nexit 0\n");
        let started = std::time::Instant::now();
        let err = run_once(&bin, &["key"]).await.expect_err("timeout");
        assert_eq!(err, "timed out after 1s");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn missing_binary_path_reports_spawn_error() {
        let err = run_once(std::path::Path::new("/nonexistent/xdotool"), &["key"])
            .await
            .expect_err("spawn must fail");
        assert!(
            err.contains("No such file") || err.contains("os error"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn default_health_degrades_without_binary() {
        use agent_shell_core::component::ComponentHealth;
        let x = XdotoolInput { bin: None };
        assert_eq!(x.name(), "xdotool");
        assert!(!x.is_available().await);
        assert!(matches!(
            &x.health().await,
            ComponentHealth::Degraded(m) if m.contains("probe failed at health check")
        ));
    }

    #[test]
    fn mouse_button_codes_cover_every_button() {
        let cases = [
            (MouseButton::Left, "1"),
            (MouseButton::Middle, "2"),
            (MouseButton::Right, "3"),
            (MouseButton::Back, "8"),
            (MouseButton::Forward, "9"),
        ];
        for (button, code) in cases {
            assert_eq!(XdotoolInput::mouse_button_code(button), code);
        }
    }

    #[test]
    fn modifier_prefix_lists_all_modifiers_in_fixed_order() {
        let combo = KeyCombo {
            keys: Vec::new(),
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                shift: true,
                meta: true,
            },
        };
        assert_eq!(
            XdotoolInput::modifier_prefix(&combo),
            vec!["ctrl", "alt", "shift", "meta"]
        );
        let none = KeyCombo {
            keys: Vec::new(),
            modifiers: ModifierMask::NONE,
        };
        assert!(XdotoolInput::modifier_prefix(&none).is_empty());
    }
}
