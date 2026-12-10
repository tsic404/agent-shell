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

    #[cfg(unix)]
    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        // 先写临时文件再 rename：避免其他线程 fork 时继承写句柄，
        // 让随后 spawn 命中 ETXTBSY（Text file busy）。
        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, body).expect("write fake command");
        let mut permissions = std::fs::metadata(&tmp)
            .expect("fake command metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tmp, permissions).expect("mark fake command executable");
        std::fs::rename(&tmp, &path).expect("install fake command");
        path
    }

    #[cfg(unix)]
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("agent-shell-x11-cmd-{tag}-{}", std::process::id()))
    }

    #[cfg(unix)]
    /// 记录全部调用参数的假 CLI：每次调用追加一行 `$*`。
    fn recording(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let args = dir.join(format!("{name}.args"));
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            args.display()
        );
        write_script(dir, name, &body)
    }

    #[cfg(unix)]
    fn recorded(dir: &std::path::Path, name: &str) -> Vec<String> {
        std::fs::read_to_string(dir.join(format!("{name}.args")))
            .expect("args file")
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// 新落盘的脚本在高并发下 exec 可能瞬时命中 ETXTBSY；对可重入的调用
    /// 做有界重试，避免测试因执行器负载出现假失败。
    async fn call_retrying<T, F, Fut>(mut f: F) -> Result<T, AgentShellError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, AgentShellError>>,
    {
        for _ in 0..8 {
            match f().await {
                Ok(value) => return Ok(value),
                Err(AgentShellError::Other(boxed)) => {
                    let busy = boxed
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy);
                    if !busy {
                        return Err(AgentShellError::Other(boxed));
                    }
                    tokio::task::yield_now().await;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("CLI spawn repeatedly reported ETXTBSY")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wmctrl_takes_priority_for_activate_and_close() {
        let dir = tmp_dir("wmctrl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let wmctrl = recording(&dir, "wmctrl");
        let xdotool = recording(&dir, "xdotool");
        let cmds = X11Commands {
            xdotool: Some(xdotool),
            wmctrl: Some(wmctrl.clone()),
        };
        call_retrying(|| cmds.activate_window("0x1234"))
            .await
            .expect("activate");
        call_retrying(|| cmds.close_window("0x1234"))
            .await
            .expect("close");
        assert_eq!(
            recorded(&dir, "wmctrl"),
            vec!["-i -a 0x1234", "-i -c 0x1234"]
        );
        assert!(
            dir.join("xdotool.args").exists() == false,
            "wmctrl path must not invoke xdotool"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn xdotool_fallback_when_wmctrl_absent() {
        let dir = tmp_dir("xdotool");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let xdotool = recording(&dir, "xdotool");
        let cmds = X11Commands {
            xdotool: Some(xdotool),
            wmctrl: None,
        };
        call_retrying(|| cmds.activate_window("0x1234"))
            .await
            .expect("activate");
        call_retrying(|| cmds.close_window("0x1234"))
            .await
            .expect("close");
        assert_eq!(
            recorded(&dir, "xdotool"),
            vec!["windowactivate 0x1234", "windowclose 0x1234"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn switch_workspace_prefers_wmctrl_then_xdotool() {
        let dir = tmp_dir("switch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let wmctrl = recording(&dir, "wmctrl");
        let wmctrl_cmds = X11Commands {
            xdotool: None,
            wmctrl: Some(wmctrl),
        };
        call_retrying(|| wmctrl_cmds.switch_workspace(2))
            .await
            .expect("wmctrl switch");
        assert_eq!(recorded(&dir, "wmctrl"), vec!["-s 2"]);

        let dir2 = tmp_dir("switch-xdotool");
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).expect("fixture dir");
        let xdotool = recording(&dir2, "xdotool");
        let xdotool_cmds = X11Commands {
            xdotool: Some(xdotool),
            wmctrl: None,
        };
        call_retrying(|| xdotool_cmds.switch_workspace(2))
            .await
            .expect("xdotool switch");
        assert_eq!(recorded(&dir2, "xdotool"), vec!["set_desktop 2"]);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn switch_workspace_without_tools_is_backend_unavailable() {
        let cmds = X11Commands {
            xdotool: None,
            wmctrl: None,
        };
        let err = cmds.switch_workspace(1).await.expect_err("no tools");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn move_resize_runs_windowsize_then_windowmove_with_sync() {
        let dir = tmp_dir("move-resize");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let xdotool = recording(&dir, "xdotool");
        let cmds = X11Commands {
            xdotool: Some(xdotool),
            wmctrl: None,
        };
        call_retrying(|| cmds.move_resize_window("0x9", 11, 22, 333, 444))
            .await
            .expect("move resize");
        assert_eq!(
            recorded(&dir, "xdotool"),
            vec![
                "windowsize --sync 0x9 333 444",
                "windowmove --sync 0x9 11 22"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn move_resize_without_xdotool_fails() {
        let cmds = X11Commands {
            xdotool: None,
            wmctrl: None,
        };
        let err = cmds
            .move_resize_window("0x9", 1, 2, 3, 4)
            .await
            .expect_err("no xdotool");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn minimize_uses_xdotool_and_requires_it() {
        let dir = tmp_dir("minimize");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let xdotool = recording(&dir, "xdotool");
        let cmds = X11Commands {
            xdotool: Some(xdotool),
            wmctrl: None,
        };
        call_retrying(|| cmds.minimize_window("0x5"))
            .await
            .expect("minimize");
        assert_eq!(recorded(&dir, "xdotool"), vec!["windowminimize 0x5"]);
        let _ = std::fs::remove_dir_all(&dir);

        let cmds = X11Commands {
            xdotool: None,
            wmctrl: Some(std::path::PathBuf::from("/nonexistent/wmctrl")),
        };
        let err = call_retrying(|| cmds.minimize_window("0x5"))
            .await
            .expect_err("no xdotool");
        assert!(matches!(err, AgentShellError::BackendUnavailable(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn move_to_workspace_requires_wmctrl() {
        let dir = tmp_dir("move-ws");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let wmctrl = recording(&dir, "wmctrl");
        let cmds = X11Commands {
            xdotool: None,
            wmctrl: Some(wmctrl),
        };
        call_retrying(|| cmds.move_to_workspace("0x5", 3))
            .await
            .expect("move to workspace");
        assert_eq!(recorded(&dir, "wmctrl"), vec!["-i -r 0x5 -t 3"]);
        let _ = std::fs::remove_dir_all(&dir);

        let cmds = X11Commands {
            xdotool: Some(std::path::PathBuf::from("/nonexistent/xdotool")),
            wmctrl: None,
        };
        let err = call_retrying(|| cmds.move_to_workspace("0x5", 3))
            .await
            .expect_err("wmctrl required");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_failure_reports_first_stderr_line() {
        let dir = tmp_dir("failure");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let bin = write_script(
            &dir,
            "wmctrl",
            "#!/bin/sh\nprintf 'boom\nsecond line\n' >&2\nexit 1\n",
        );
        let cmds = X11Commands {
            xdotool: None,
            wmctrl: Some(bin),
        };
        let err = call_retrying(|| cmds.activate_window("0x1"))
            .await
            .expect_err("exit 1");
        match &err {
            AgentShellError::Other(boxed) => {
                let text = boxed.to_string();
                assert!(text.contains("boom"), "{text}");
                assert!(!text.contains("second line"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_timeout_is_enforced_instead_of_hanging() {
        let dir = tmp_dir("timeout");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let bin = write_script(&dir, "xdotool", "#!/bin/sh\nexec sleep 30\n");
        let cmds = X11Commands {
            xdotool: Some(bin),
            wmctrl: None,
        };
        let started = std::time::Instant::now();
        let err = call_retrying(|| cmds.minimize_window("0x1"))
            .await
            .expect_err("timeout");
        assert!(matches!(err, AgentShellError::Timeout(_)), "{err:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "must not wait for the hanging CLI: {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_binary_reports_spawn_error() {
        let cmds = X11Commands {
            xdotool: Some(std::path::PathBuf::from("/nonexistent/agent-shell-xdotool")),
            wmctrl: None,
        };
        let err = cmds
            .minimize_window("0x1")
            .await
            .expect_err("spawn failure");
        assert!(matches!(err, AgentShellError::Other(_)), "{err:?}");
    }
}
