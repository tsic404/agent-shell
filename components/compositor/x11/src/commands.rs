//! xdotool/wmctrl 命令封装（设计文档 §11 模块结构表 `commands.rs`，降级层）。
//!
//! **仅当原生 EWMH/XTest 路径失败时**兜底使用；CLI 工具为非必需依赖，[`X11Commands::new`]
//! 用 `which` 探测、缺失返回 `None` 字段、不阻塞初始化。xdotool 走 XTest（独立进程 +
//! 独立连接，对扩展版本协商差异更容忍），wmctrl 走 EWMH ClientMessage。

use std::time::Duration;

use agent_shell_core::error::{AgentShellError, Result};

/// CLI 工具保底封装（`cmd: Option<X11Commands>`）。
///
/// `xdotool` / `wmctrl` 各自独立探测：某个缺失不影响另一个的使用。
#[derive(Debug, Default)]
pub struct X11Commands {
    xdotool: Option<std::path::PathBuf>,
    wmctrl: Option<std::path::PathBuf>,
}

impl X11Commands {
    /// 探测 xdotool/wmctrl 可执行路径；缺失的工具对应字段为 `None`。
    pub fn new() -> Self {
        Self {
            xdotool: which::which("xdotool").ok(),
            wmctrl: which::which("wmctrl").ok(),
        }
    }

    /// xdotool 是否可用。
    pub fn has_xdotool(&self) -> bool {
        self.xdotool.is_some()
    }

    /// wmctrl 是否可用。
    pub fn has_wmctrl(&self) -> bool {
        self.wmctrl.is_some()
    }

    /// 至少一个 CLI 工具可用。
    pub fn is_usable(&self) -> bool {
        self.has_xdotool() || self.has_wmctrl()
    }

    // ───────────────────────── 窗口操作（wmctrl 优先，xdotool 补充） ─────────────────────────

    /// 聚焦窗口（wmctrl `-a`，失败回退 xdotool `windowactivate`）。
    pub async fn activate_window(&self, window_id: &str) -> Result<()> {
        if let Some(bin) = &self.wmctrl {
            run_cmd(bin, &["-i", "-a", window_id]).await?;
            return Ok(());
        }
        if let Some(bin) = &self.xdotool {
            run_cmd(bin, &["windowactivate", window_id]).await?;
            return Ok(());
        }
        Err(AgentShellError::BackendUnavailable(
            "no CLI fallback (xdotool/wmctrl) available".into(),
        ))
    }

    /// 关闭窗口（wmctrl `-c`，失败回退 xdotool `windowclose`）。
    pub async fn close_window(&self, window_id: &str) -> Result<()> {
        if let Some(bin) = &self.wmctrl {
            run_cmd(bin, &["-i", "-c", window_id]).await?;
            return Ok(());
        }
        if let Some(bin) = &self.xdotool {
            run_cmd(bin, &["windowclose", window_id]).await?;
            return Ok(());
        }
        Err(AgentShellError::BackendUnavailable(
            "no CLI fallback (xdotool/wmctrl) available".into(),
        ))
    }

    /// 移动/缩放窗口（xdotool `windowsize --sync` + `windowmove --sync`）。
    pub async fn move_resize_window(
        &self,
        window_id: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<()> {
        let bin = self.xdotool.as_deref().ok_or_else(|| {
            AgentShellError::BackendUnavailable("xdotool not available for move/resize".into())
        })?;
        let w = w.to_string();
        let h = h.to_string();
        run_cmd(bin, &["windowsize", "--sync", window_id, &w, &h]).await?;
        let x = x.to_string();
        let y = y.to_string();
        run_cmd(bin, &["windowmove", "--sync", window_id, &x, &y]).await
    }

    /// 最小化窗口（xdotool `windowminimize`）。
    pub async fn minimize_window(&self, window_id: &str) -> Result<()> {
        let bin = self.xdotool.as_deref().ok_or_else(|| {
            AgentShellError::BackendUnavailable("xdotool not available for minimize".into())
        })?;
        run_cmd(bin, &["windowminimize", window_id]).await
    }

    /// 切换工作区（wmctrl `-s`，失败回退 xdotool `set_desktop`）。
    pub async fn switch_workspace(&self, desktop: u32) -> Result<()> {
        let d = desktop.to_string();
        if let Some(bin) = &self.wmctrl {
            run_cmd(bin, &["-s", &d]).await?;
            return Ok(());
        }
        if let Some(bin) = &self.xdotool {
            run_cmd(bin, &["set_desktop", &d]).await?;
            return Ok(());
        }
        Err(AgentShellError::BackendUnavailable(
            "no CLI fallback for switch_workspace".into(),
        ))
    }

    /// 移窗口到工作区（wmctrl `-r` + `-t`）。
    pub async fn move_to_workspace(&self, window_id: &str, desktop: u32) -> Result<()> {
        let d = desktop.to_string();
        let bin = self.wmctrl.as_deref().ok_or_else(|| {
            AgentShellError::BackendUnavailable("wmctrl not available for move_to_workspace".into())
        })?;
        run_cmd(bin, &["-i", "-r", window_id, "-t", &d]).await
    }
}

const CLI_TIMEOUT: Duration = Duration::from_secs(3);

/// 运行 CLI 子命令（超时 3s，失败返回 stderr 首行）。
async fn run_cmd(bin: &std::path::Path, args: &[&str]) -> Result<()> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(CLI_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AgentShellError::Timeout(format!("cli timeout: {}", bin.display())))?
        .map_err(|e| AgentShellError::Other(Box::new(e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.lines().next().unwrap_or("unknown cli error");
        return Err(AgentShellError::Other(
            format!("{}: {msg}", bin.display()).into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_detects_tools_without_panic() {
        // 无论环境是否安装 xdotool/wmctrl，探测必须不 panic。
        let cmds = X11Commands::new();
        // is_usable 取决于环境，但字段访问安全。
        let _ = cmds.has_xdotool();
        let _ = cmds.has_wmctrl();
        let _ = cmds.is_usable();
    }

    #[tokio::test]
    async fn activate_without_tools_returns_unavailable() {
        // 两个工具都不存在时，激活必须返回结构化错误而非 panic。
        let cmds = X11Commands {
            xdotool: None,
            wmctrl: None,
        };
        let err = cmds.activate_window("0x1234567").await.unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got: {err:?}"
        );
    }

    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// 串行化「写脚本 + 执行脚本」：多线程测试中，一个线程 fork/exec 时
    /// 会继承另一线程尚未关闭的写句柄，触发 ETXTBSY（Text file busy）。
    static CLI_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch_dir(tag: &str) -> (PathBuf, std::sync::MutexGuard<'static, ()>) {
        let guard = CLI_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-x11-cli-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        (dir, guard)
    }

    /// 假 CLI 工具：把收到的参数逐行追加到 `log`，按需写 stderr 并返回退出码。
    fn fake_tool(dir: &Path, name: &str, log: &Path, exit: i32, stderr: &str) -> PathBuf {
        let path = dir.join(name);
        let mut script = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display());
        if !stderr.is_empty() {
            script.push_str(&format!("printf '%b' '{}' >&2\n", stderr));
        }
        script.push_str(&format!("exit {exit}\n"));
        std::fs::write(&path, script).expect("write fake tool");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tool");
        path
    }

    fn log_lines(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn activate_prefers_wmctrl_over_xdotool() {
        let (dir, _guard) = scratch_dir("activate");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: Some(fake_tool(&dir, "wmctrl", &log, 0, "")),
        };
        cmds.activate_window("0x1").await.expect("activate");
        assert_eq!(log_lines(&log), ["-i -a 0x1"]);
        assert!(cmds.has_wmctrl() && cmds.has_xdotool());
        assert!(cmds.is_usable());
    }

    #[tokio::test]
    async fn activate_falls_back_to_xdotool_without_wmctrl() {
        let (dir, _guard) = scratch_dir("activate-fallback");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: None,
        };
        cmds.activate_window("0x2").await.expect("activate");
        assert_eq!(log_lines(&log), ["windowactivate 0x2"]);
        assert!(!cmds.has_wmctrl());
    }

    #[tokio::test]
    async fn close_prefers_wmctrl() {
        let (dir, _guard) = scratch_dir("close");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: Some(fake_tool(&dir, "wmctrl", &log, 0, "")),
        };
        cmds.close_window("0x3").await.expect("close");
        assert_eq!(log_lines(&log), ["-i -c 0x3"]);
    }

    #[tokio::test]
    async fn move_resize_issues_size_then_move() {
        let (dir, _guard) = scratch_dir("move-resize");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: None,
        };
        cmds.move_resize_window("0x4", 10, 20, 100, 50)
            .await
            .expect("move+resize");
        assert_eq!(
            log_lines(&log),
            [
                "windowsize --sync 0x4 100 50",
                "windowmove --sync 0x4 10 20"
            ]
        );
    }

    #[tokio::test]
    async fn minimize_uses_xdotool_and_requires_it() {
        let (dir, _guard) = scratch_dir("minimize");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: None,
        };
        cmds.minimize_window("0x5").await.expect("minimize");
        assert_eq!(log_lines(&log), ["windowminimize 0x5"]);

        let no_tools = X11Commands::default();
        let err = no_tools
            .minimize_window("0x5")
            .await
            .expect_err("xdotool required");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
        assert!(!no_tools.is_usable());
    }

    #[tokio::test]
    async fn switch_workspace_prefers_wmctrl_then_xdotool() {
        let (dir, _guard) = scratch_dir("switch");
        let log = dir.join("calls.log");
        let both = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: Some(fake_tool(&dir, "wmctrl", &log, 0, "")),
        };
        both.switch_workspace(2).await.expect("wmctrl switch");
        assert_eq!(log_lines(&log), ["-s 2"]);

        let xdotool_only = X11Commands {
            xdotool: Some(dir.join("xdotool")),
            wmctrl: None,
        };
        xdotool_only
            .switch_workspace(3)
            .await
            .expect("xdotool switch");
        assert_eq!(log_lines(&log), ["-s 2", "set_desktop 3"]);
    }

    #[tokio::test]
    async fn move_to_workspace_requires_wmctrl() {
        let (dir, _guard) = scratch_dir("move-ws");
        let log = dir.join("calls.log");
        let with_wmctrl = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 0, "")),
            wmctrl: Some(fake_tool(&dir, "wmctrl", &log, 0, "")),
        };
        with_wmctrl
            .move_to_workspace("0x6", 3)
            .await
            .expect("move to workspace");
        assert_eq!(log_lines(&log), ["-i -r 0x6 -t 3"]);

        let xdotool_only = X11Commands {
            xdotool: Some(dir.join("xdotool")),
            wmctrl: None,
        };
        let err = xdotool_only
            .move_to_workspace("0x6", 3)
            .await
            .expect_err("wmctrl required");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn without_tools_all_fallbacks_report_unavailable() {
        let cmds = X11Commands::default();
        for result in [
            cmds.activate_window("0x1").await,
            cmds.close_window("0x1").await,
            cmds.switch_workspace(1).await,
            cmds.move_resize_window("0x1", 0, 0, 10, 10).await,
        ] {
            assert!(
                matches!(result, Err(AgentShellError::BackendUnavailable(_))),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn failing_cli_surfaces_first_stderr_line() {
        let (dir, _guard) = scratch_dir("failure");
        let log = dir.join("calls.log");
        let cmds = X11Commands {
            xdotool: Some(fake_tool(&dir, "xdotool", &log, 1, "boom\\nmore\\n")),
            wmctrl: None,
        };
        let err = cmds
            .minimize_window("0x7")
            .await
            .expect_err("non-zero exit must fail");
        assert!(matches!(err, AgentShellError::Other(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("boom"), "{message}");
        assert!(!message.contains("more"), "{message}");
    }

    #[test]
    fn new_reflects_probe_results_consistently() {
        let cmds = X11Commands::new();
        assert_eq!(cmds.is_usable(), cmds.has_xdotool() || cmds.has_wmctrl());
    }
}
