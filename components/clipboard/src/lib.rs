//! 剪贴板组件（设计文档 §21.3 剪贴板、§21.4 ClipboardComponent）。
//!
//! 路由（§3.1 剪贴板行）：Wayland → `wl-copy`/`wl-paste`；X11 → `xclip`（`xsel -b`
//! 备选）。portal Clipboard 为会话绑定流式接口（KDE/GNOME ✓、DDE/Hyprland ✗），
//! 适合常驻同步场景；本组件按需读写走 CLI，portal 由后续常驻同步任务接入。
//! DDE `org.deepin.dde.Clipboard1` 是历史记录管理器、非内容通道，不在此使用。

use agent_shell_core::component::{
    ClipboardComponent, ComponentHealth, ComponentType, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use async_trait::async_trait;

/// 会话类型探测结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Wayland,
    X11,
    Unknown,
}

fn detect_session() -> SessionKind {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("WAYLAND_SOCKET").is_some()
    {
        return SessionKind::Wayland;
    }
    if std::env::var_os("DISPLAY").is_some() {
        return SessionKind::X11;
    }
    SessionKind::Unknown
}

/// wl-clipboard / xclip 公共剪贴板组件。
pub struct WlClipboard {
    session: SessionKind,
}

impl Default for WlClipboard {
    fn default() -> Self {
        Self {
            session: detect_session(),
        }
    }
}

impl WlClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 显式指定会话类型（backend 装配时已知会话类型时使用）。
    pub fn with_session(session: SessionKind) -> Self {
        Self { session }
    }

    async fn run(
        &self,
        wayland: (&str, Vec<&str>),
        x11: (&str, Vec<&str>),
        stdin: Option<&str>,
    ) -> Result<String> {
        let (bin, args) = match self.session {
            SessionKind::Wayland => wayland,
            SessionKind::X11 => x11,
            SessionKind::Unknown => {
                return Err(AgentShellError::BackendUnavailable(
                    "no WAYLAND_DISPLAY or DISPLAY in environment; cannot pick clipboard tool"
                        .into(),
                ))
            }
        };
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(&args);
        // 关键：wl-copy/xclip 写入后会 fork 后台进程持有选区继续服务；
        // 若 stdout/stderr 是管道，守护进程继承管道写端，`wait_with_output()`
        // 读到 EOF 前会永久阻塞（QA 实测死锁）。写入路径必须置 Stdio::null()
        // 让子进程与管道解耦；读取路径保留 piped 以取回内容。
        if stdin.is_some() {
            cmd.stdin(std::process::Stdio::piped());
            cmd.stdout(std::process::Stdio::null());
            cmd.stderr(std::process::Stdio::null());
            let mut child = cmd
                .spawn()
                .map_err(|e| AgentShellError::BackendUnavailable(format!("{bin}: {e}")))?;
            {
                use tokio::io::AsyncWriteExt;
                let mut si = child
                    .stdin
                    .take()
                    .ok_or_else(|| AgentShellError::Other("stdin unavailable".into()))?;
                si.write_all(stdin.unwrap_or_default().as_bytes())
                    .await
                    .map_err(|e| {
                        AgentShellError::Other(format!("clipboard stdin write: {e}").into())
                    })?;
                // 关闭 stdin 后等待首进程退出（wl-copy 首进程写完即退出，
                // fork 出的选区服务进程已与我们的管道无关）。
                drop(si);
            }
            let status = child
                .wait()
                .await
                .map_err(|e| AgentShellError::Other(format!("{bin}: {e}").into()))?;
            if !status.success() {
                return Err(AgentShellError::BackendUnavailable(format!(
                    "{bin} {:?}: exited with {status}",
                    args
                )));
            }
            return Ok(String::new());
        }
        // 读取路径：stdout piped 取回文本，stderr piped 仅收集错误信息。
        // wl-paste/xclip -o 即读即退，不会驻留，wait_with_output 安全。
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let out = cmd
            .spawn()
            .map_err(|e| AgentShellError::BackendUnavailable(format!("{bin}: {e}")))?
            .wait_with_output()
            .await
            .map_err(|e| AgentShellError::Other(format!("{bin}: {e}").into()))?;
        if !out.status.success() {
            return Err(AgentShellError::BackendUnavailable(format!(
                "{bin} {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

#[async_trait]
impl DesktopComponent for WlClipboard {
    fn name(&self) -> &'static str {
        "wl-x-clipboard"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Clipboard
    }

    fn is_available(&self) -> bool {
        self.session != SessionKind::Unknown
    }

    async fn health(&self) -> ComponentHealth {
        match self.session {
            SessionKind::Wayland => probe_tool("wl-paste", &["--version"]).await,
            SessionKind::X11 => probe_tool("xclip", &["-version"]).await,
            SessionKind::Unknown => ComponentHealth::Degraded(
                "no graphical session detected (WAYLAND_DISPLAY/DISPLAY unset)".into(),
            ),
        }
    }
}

#[async_trait]
impl ClipboardComponent for WlClipboard {
    async fn clipboard_read(&self) -> Result<String> {
        self.run(
            ("wl-paste", vec!["--no-newline"]),
            ("xclip", vec!["-selection", "clipboard", "-o"]),
            None,
        )
        .await
    }

    async fn clipboard_write(&self, text: &str) -> Result<()> {
        self.run(
            ("wl-copy", vec![]),
            ("xclip", vec!["-selection", "clipboard"]),
            Some(text),
        )
        .await?;
        Ok(())
    }
}

/// X11 专用实例（§3.1 X11Generic 行：xclip）。
pub struct XClipboard(pub WlClipboard);

impl XClipboard {
    pub fn new() -> Self {
        Self(WlClipboard::with_session(SessionKind::X11))
    }
}

impl Default for XClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl std::ops::Deref for XClipboard {
    type Target = WlClipboard;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl DesktopComponent for XClipboard {
    fn name(&self) -> &'static str {
        "x-clipboard"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Clipboard
    }

    fn is_available(&self) -> bool {
        self.0.is_available()
    }

    async fn health(&self) -> ComponentHealth {
        self.0.health().await
    }
}

#[async_trait]
impl ClipboardComponent for XClipboard {
    async fn clipboard_read(&self) -> Result<String> {
        self.0.clipboard_read().await
    }

    async fn clipboard_write(&self, text: &str) -> Result<()> {
        self.0.clipboard_write(text).await
    }
}

async fn probe_tool(bin: &str, args: &[&str]) -> ComponentHealth {
    match tokio::process::Command::new(bin).args(args).output().await {
        Ok(o) if o.status.success() => ComponentHealth::Healthy,
        Ok(_) => ComponentHealth::Degraded(format!("{bin} exited non-zero")),
        Err(e) => ComponentHealth::Degraded(format!("{bin}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试临时根目录：优先 TMPDIR；若被配额限制则退到 /dev/shm（Unix socket
    /// 路径长度敏感），最后退到构建目录旁的持久目录。
    fn scratch_root() -> std::path::PathBuf {
        fn writable(dir: &std::path::Path) -> bool {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let probe = dir.join(format!(
                ".agent-shell-probe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::write(&probe, b"probe") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    true
                }
                Err(_) => false,
            }
        }
        if let Some(root) = std::env::var_os("AGENT_SHELL_TEST_TMP") {
            let root = std::path::PathBuf::from(root);
            std::fs::create_dir_all(&root).expect("create AGENT_SHELL_TEST_TMP");
            return root;
        }
        let shm = std::path::PathBuf::from("/dev/shm/agent-shell-tests");
        if std::fs::create_dir_all(&shm).is_ok() && writable(&shm) {
            return shm;
        }
        let tmp = std::env::temp_dir();
        if writable(&tmp) {
            return tmp;
        }
        let fallback = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/agent-shell-test-tmp");
        std::fs::create_dir_all(&fallback).expect("create fallback scratch root");
        fallback
    }
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// PATH 是进程全局状态：会 spawn 工具或改写环境变量的用例串行执行。
    static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// 极简临时目录（crate 无 dev-dependency）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = scratch_root().join(format!(
                "agent-shell-clipboard-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct PathGuard {
        old: Option<OsString>,
    }

    impl PathGuard {
        fn only(dir: &Path) -> Self {
            let old = std::env::var_os("PATH");
            std::env::set_var("PATH", dir);
            Self { old }
        }

        fn prepend(dir: &Path) -> Self {
            let old = std::env::var_os("PATH");
            let mut paths = vec![dir.to_path_buf()];
            if let Some(path) = &old {
                paths.extend(std::env::split_paths(path));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
            Self { old }
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        let mut perms = std::fs::metadata(&path)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod script");
        path
    }

    #[test]
    fn detects_session_kind() {
        // 本进程至少有一种探测结果，不 panic；显式构造优先。
        assert_eq!(
            WlClipboard::with_session(SessionKind::X11).session,
            SessionKind::X11
        );
    }

    #[tokio::test]
    async fn session_detection_prefers_wayland_then_x11() {
        let _guard = PATH_LOCK.lock().await;
        let saved = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
            .map(|key| (key, std::env::var_os(key)));
        for (key, _) in &saved {
            std::env::remove_var(key);
        }
        assert_eq!(detect_session(), SessionKind::Unknown);
        std::env::set_var("DISPLAY", ":0");
        assert_eq!(detect_session(), SessionKind::X11);
        std::env::set_var("WAYLAND_SOCKET", "7");
        assert_eq!(detect_session(), SessionKind::Wayland);
        std::env::remove_var("WAYLAND_SOCKET");
        std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        assert_eq!(detect_session(), SessionKind::Wayland);
        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn availability_depends_on_detected_session() {
        assert!(WlClipboard::with_session(SessionKind::Wayland).is_available());
        assert!(WlClipboard::with_session(SessionKind::X11).is_available());
        assert!(!WlClipboard::with_session(SessionKind::Unknown).is_available());
        assert_eq!(
            WlClipboard::with_session(SessionKind::X11).name(),
            "wl-x-clipboard"
        );
        assert!(matches!(
            WlClipboard::with_session(SessionKind::X11).component_type(),
            ComponentType::Clipboard
        ));
    }

    #[tokio::test]
    async fn wayland_read_returns_tool_stdout() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("wl-read");
        write_script(dir.path(), "wl-paste", "printf 'from-wayland'");
        let _path = PathGuard::prepend(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::Wayland);
        assert_eq!(
            clipboard.clipboard_read().await.expect("read"),
            "from-wayland"
        );
    }

    #[tokio::test]
    async fn wayland_read_failure_surfaces_tool_stderr() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("wl-read-fail");
        write_script(
            dir.path(),
            "wl-paste",
            "echo 'no selection owner' >&2; exit 1",
        );
        let _path = PathGuard::prepend(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::Wayland);
        let err = clipboard.clipboard_read().await.expect_err("non-zero exit");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("no selection owner")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn wayland_write_streams_text_into_tool_stdin() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("wl-write");
        write_script(dir.path(), "wl-copy", "cat > \"$0.stdin\"");
        let _path = PathGuard::prepend(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::Wayland);
        clipboard
            .clipboard_write("copied text")
            .await
            .expect("write");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("wl-copy.stdin")).expect("captured stdin"),
            "copied text"
        );
    }

    #[tokio::test]
    async fn wayland_write_failure_is_backend_unavailable() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("wl-write-fail");
        write_script(dir.path(), "wl-copy", "exit 3");
        let _path = PathGuard::prepend(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::Wayland);
        let err = clipboard
            .clipboard_write("text")
            .await
            .expect_err("non-zero exit");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("wl-copy") && m.contains("exited with")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn unknown_session_refuses_read_and_write() {
        let _guard = PATH_LOCK.lock().await;
        let clipboard = WlClipboard::with_session(SessionKind::Unknown);
        for err in [
            clipboard.clipboard_read().await.expect_err("no session"),
            clipboard
                .clipboard_write("text")
                .await
                .expect_err("no session"),
        ] {
            assert!(
                matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("no WAYLAND_DISPLAY or DISPLAY")),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn missing_clipboard_tool_is_backend_unavailable() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("empty-path");
        let _path = PathGuard::only(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::Wayland);
        let err = clipboard
            .clipboard_read()
            .await
            .expect_err("wl-paste is not installed");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("wl-paste")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn x11_read_and_write_route_through_xclip() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("xclip");
        write_script(
            dir.path(),
            "xclip",
            "if [ \"$1\" = \"-version\" ]; then exit 0; fi\n\
             if [ \"$3\" = \"-o\" ]; then printf 'xclip-text'; else cat > \"$0.stdin\"; fi",
        );
        let _path = PathGuard::prepend(dir.path());
        let clipboard = WlClipboard::with_session(SessionKind::X11);
        assert_eq!(
            clipboard.clipboard_read().await.expect("read"),
            "xclip-text"
        );
        clipboard.clipboard_write("x11 text").await.expect("write");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("xclip.stdin")).expect("captured stdin"),
            "x11 text"
        );
    }

    #[tokio::test]
    async fn health_probes_the_session_specific_tool() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("health-ok");
        write_script(dir.path(), "wl-paste", "exit 0");
        write_script(dir.path(), "xclip", "exit 0");
        let _path = PathGuard::prepend(dir.path());
        assert!(matches!(
            WlClipboard::with_session(SessionKind::Wayland)
                .health()
                .await,
            ComponentHealth::Healthy
        ));
        assert!(matches!(
            WlClipboard::with_session(SessionKind::X11).health().await,
            ComponentHealth::Healthy
        ));
        assert!(matches!(
            WlClipboard::with_session(SessionKind::Unknown)
                .health()
                .await,
            ComponentHealth::Degraded(_)
        ));
    }

    #[tokio::test]
    async fn health_reports_failing_and_missing_tools_as_degraded() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("health-fail");
        write_script(dir.path(), "wl-paste", "exit 2");
        let _path = PathGuard::prepend(dir.path());
        match WlClipboard::with_session(SessionKind::Wayland)
            .health()
            .await
        {
            ComponentHealth::Degraded(reason) => {
                assert!(reason.contains("exited non-zero"), "{reason}")
            }
            other => panic!("expected Degraded, got {other:?}"),
        }

        let empty = TempDir::new("health-missing");
        let _path = PathGuard::only(empty.path());
        match WlClipboard::with_session(SessionKind::X11).health().await {
            ComponentHealth::Degraded(reason) => assert!(reason.contains("xclip"), "{reason}"),
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn x_clipboard_delegates_to_an_x11_session() {
        let _guard = PATH_LOCK.lock().await;
        let dir = TempDir::new("xclipboard");
        write_script(
            dir.path(),
            "xclip",
            "if [ \"$1\" = \"-version\" ]; then exit 0; fi\n\
             if [ \"$3\" = \"-o\" ]; then printf 'delegated'; else cat > \"$0.stdin\"; fi",
        );
        let _path = PathGuard::prepend(dir.path());
        let clipboard = XClipboard::new();
        assert!(clipboard.is_available());
        assert_eq!(clipboard.name(), "x-clipboard");
        assert!(matches!(
            clipboard.component_type(),
            ComponentType::Clipboard
        ));
        assert_eq!(clipboard.clipboard_read().await.expect("read"), "delegated");
        clipboard.clipboard_write("via x11").await.expect("write");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("xclip.stdin")).expect("captured stdin"),
            "via x11"
        );
        assert!(matches!(clipboard.health().await, ComponentHealth::Healthy));
    }
}
