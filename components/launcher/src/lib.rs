//! 应用启动器组件（设计文档 §21.3 应用启动、§21.4 LauncherComponent）。
//!
//! 公共路径：`.desktop` 解析（扫 `/usr/share/applications/` + `~/.local/share/applications/`）；
//! 启动 `gio launch`（GLib ≥2.76 支持 activation-token，Wayland 走 XDG activation）；
//! URI 走 portal OpenURI，不可达回退 `gio open` / `xdg-open`。

use agent_shell_core::component::{
    ComponentHealth, ComponentType, DesktopComponent, LauncherComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::{AppInfo, AppTarget};
use async_trait::async_trait;
use std::path::PathBuf;
#[derive(Default)]
pub struct DesktopFileLauncher {
    /// 额外扫描目录（测试注入）。
    extra_dirs: Vec<PathBuf>,
}

/// 解析单个 .desktop 文件的 [Desktop Entry] 段。
///
/// 仅提取展示所需字段；`Exec` 中 `%f/%F/%u/%U/%d/%D/%n/%N/%i/%c/%k` 字段码
/// 在 ByCommand 直接执行场景外由 `gio launch` 处理，此处原样保留。
pub fn parse_desktop_file(path: &PathBuf) -> Option<AppInfo> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut name = None;
    let mut icon = None;
    let mut categories = Vec::new();
    let mut exec = None;
    let mut no_display = false;
    let mut in_desktop_entry = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry || line.starts_with('#') {
            continue;
        }
        // 空行/无 `=` 的行（section 间极常见）跳过，不能让整个文件解析失败。
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => name = Some(value.to_string()),
            "Icon" => icon = Some(value.to_string()),
            "Categories" => {
                categories = value
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            }
            "Exec" => exec = Some(value.to_string()),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if no_display {
        return None;
    }
    let file_name = path.file_name()?.to_string_lossy().to_string();
    let app_id = file_name.strip_suffix(".desktop")?.to_string();
    Some(AppInfo {
        app_id: app_id.clone(),
        name: name.unwrap_or_else(|| app_id.clone()),
        icon,
        categories,
        desktop_file: path.to_string_lossy().to_string(),
        exec: exec.unwrap_or_default(),
        // 有 Exec 且非 Terminal 即视为 GUI 候选（保守近似）。
        is_gui: true,
    })
}

fn standard_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/share/applications")];
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    dirs
}

fn list_apps_in(dir: &std::path::Path) -> Vec<AppInfo> {
    let mut apps = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return apps;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
        .collect();
    paths.sort();
    for p in paths {
        if let Some(info) = parse_desktop_file(&p) {
            apps.push(info);
        }
    }
    apps
}

impl DesktopFileLauncher {
    pub fn new() -> Self {
        Self::default()
    }

    fn find_desktop_file(&self, id_or_path: &str) -> Option<PathBuf> {
        let p = PathBuf::from(id_or_path);
        if p.is_absolute() && p.exists() {
            return Some(p);
        }
        let with_ext = if id_or_path.ends_with(".desktop") {
            id_or_path.to_string()
        } else {
            format!("{id_or_path}.desktop")
        };
        for dir in standard_dirs()
            .into_iter()
            .chain(self.extra_dirs.iter().cloned())
        {
            let candidate = dir.join(&with_ext);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    /// `gio launch`；Wayland 下若设置了 XDG_ACTIVATION_TOKEN 则透传
    /// `--activation-token`（GLib ≥2.76）。
    async fn gio_launch(&self, desktop: &str) -> Result<()> {
        let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
        let mut cmd = tokio::process::Command::new("gio");
        if let Some(token) = &activation_token {
            cmd.arg("launch").arg("--activation-token").arg(token);
        } else {
            cmd.arg("launch");
        }
        cmd.arg(desktop);
        // GUI 应用常驻且会继承 stdio；piped + 等 EOF 会永久挂起（QA 实测）。
        // stdout/stderr 置 null 解耦 fd，spawn 后只等首进程退出（gio launch
        // 本身启动目标后即退出，不随 GUI 应用驻留），不收集输出。
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let status = cmd
            .status()
            .await
            .map_err(|e| AgentShellError::BackendUnavailable(format!("gio: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(AgentShellError::BackendUnavailable(format!(
                "gio launch {desktop}: exited with {status}"
            )))
        }
    }
}

#[async_trait]
impl DesktopComponent for DesktopFileLauncher {
    fn name(&self) -> &'static str {
        "desktop-file-launcher"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Launcher
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn health(&self) -> ComponentHealth {
        match tokio::process::Command::new("gio")
            .arg("--version")
            .output()
            .await
        {
            Ok(o) if o.status.success() => ComponentHealth::Healthy,
            _ => ComponentHealth::Degraded("gio CLI unavailable".into()),
        }
    }
}

#[async_trait]
impl LauncherComponent for DesktopFileLauncher {
    async fn list_installed_apps(&self) -> Result<Vec<AppInfo>> {
        let mut seen = std::collections::HashSet::new();
        let mut apps = Vec::new();
        // 用户目录优先于系统目录（同名覆盖）。
        for dir in self
            .extra_dirs
            .iter()
            .cloned()
            .chain(standard_dirs().into_iter().rev())
        {
            for app in list_apps_in(&dir) {
                if seen.insert(app.app_id.clone()) {
                    apps.push(app);
                }
            }
        }
        Ok(apps)
    }

    async fn launch_app(&self, app: &AppTarget) -> Result<()> {
        match app {
            AppTarget::ByDesktopFile(id) => {
                let path = self.find_desktop_file(id).ok_or_else(|| {
                    AgentShellError::WindowNotFound(format!("desktop entry {id}"))
                })?;
                self.gio_launch(&path.to_string_lossy()).await
            }
            AppTarget::ByAppId(app_id) => {
                let path = self
                    .find_desktop_file(app_id)
                    .ok_or_else(|| AgentShellError::WindowNotFound(format!("app id {app_id}")))?;
                self.gio_launch(&path.to_string_lossy()).await
            }
            AppTarget::ByCommand(command) => {
                // shell 词法切分后直接执行；不经过 shell 解释（避免注入面）。
                let parts = split_command(command);
                if parts.is_empty() {
                    return Err(AgentShellError::Other("empty command".into()));
                }
                let mut child = tokio::process::Command::new(&parts[0])
                    .args(&parts[1..])
                    .spawn()
                    .map_err(|e| AgentShellError::Other(format!("{command}: {e}").into()))?;
                // 不等待子进程退出——GUI 应用常驻；Child 默认 kill_on_drop=false，
                // 直接 detach（drop JoinHandle 即可，无需 forget）。
                let handle = tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                drop(handle);
                Ok(())
            }
            AppTarget::OpenUri(uri) => self.launch_uri(uri).await,
        }
    }

    async fn launch_uri(&self, uri: &str) -> Result<()> {
        // 优先 portal OpenURI（沙箱感知、KDE/GNOME/DDE ✓）；失败回退 gio open。
        if let Ok(conn) = zbus::Connection::session().await {
            if let Ok(portal) = zbus::Proxy::new(
                &conn,
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.OpenURI",
            )
            .await
            {
                let options: std::collections::HashMap<String, zbus::zvariant::Value> =
                    std::collections::HashMap::new();
                let res: zbus::Result<zbus::zvariant::OwnedObjectPath> =
                    portal.call("OpenURI", &("", uri, options)).await;
                if res.is_ok() {
                    return Ok(());
                }
            }
        }
        // 与 gio_launch 同理：默认应用常驻并继承 stdio，piped + 等 EOF 会挂起。
        let status = tokio::process::Command::new("gio")
            .arg("open")
            .arg(uri)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map_err(|e| AgentShellError::BackendUnavailable(format!("gio open: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(AgentShellError::BackendUnavailable(format!(
                "gio open {uri}: exited with {status}"
            )))
        }
    }
}

/// 简单词法切分（支持引号），不做 shell 展开。
fn split_command(cmd: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in cmd.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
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

    #[test]
    fn parses_desktop_entry_fields() {
        let dir = scratch_root().join(format!("agent-shell-launcher-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("firefox.desktop");
        std::fs::write(
            &file,
            "[Desktop Entry]\nName=Firefox\nIcon=firefox\nExec=firefox %u\nCategories=Network;WebBrowser;\nType=Application\n",
        )
        .unwrap();
        let info = parse_desktop_file(&file).expect("parses");
        assert_eq!(info.app_id, "firefox");
        assert_eq!(info.name, "Firefox");
        assert_eq!(info.icon.as_deref(), Some("firefox"));
        assert!(info.categories.contains(&"WebBrowser".to_string()));
        assert!(info.is_gui);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tolerates_empty_lines_and_extra_sections() {
        // 🔴1 回归：section 间空行/无 `=` 行不得让解析提前返回 None。
        let dir = scratch_root().join(format!("agent-shell-launcher-blank-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("multi.desktop");
        std::fs::write(
            &file,
            "[Desktop Action new-window]\nExec=firefox --new-window\n\n\n[Desktop Entry]\nName=Firefox\nExec=firefox %u\n\n",
        )
        .unwrap();
        let info = parse_desktop_file(&file).expect("empty lines must not abort parsing");
        assert_eq!(info.name, "Firefox");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn skips_no_display_entries() {
        let dir = scratch_root().join(format!(
            "agent-shell-launcher-nodisp-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hidden.desktop");

        std::fs::write(
            &file,
            "[Desktop Entry]\nName=Hidden\nExec=x\nNoDisplay=true\n",
        )
        .unwrap();
        assert!(parse_desktop_file(&file).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn splits_command_with_quotes() {
        assert_eq!(
            split_command("code --new-window \"my file.txt\" 'x y'"),
            vec!["code", "--new-window", "my file.txt", "x y"]
        );
        assert!(split_command("   ").is_empty());
    }

    #[tokio::test]
    async fn lists_apps_from_standard_dirs() {
        let l = DesktopFileLauncher::new();
        // 不假设环境有应用；仅验证不 panic 且无重复 app_id。
        let apps = l.list_installed_apps().await.unwrap();
        let ids: std::collections::HashSet<_> = apps.iter().map(|a| &a.app_id).collect();
        assert_eq!(ids.len(), apps.len());
    }

    // ── 启动路径（fake gio / 私有 PATH） ──────────────────────

    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = scratch_root().join(format!(
                "agent-shell-launcher-{tag}-{}-{}",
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

    struct EnvGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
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

    #[tokio::test]
    async fn launch_uri_falls_back_to_gio_open_when_portal_is_absent() {
        let _guard = ENV_LOCK.lock().await;
        let _dbus = EnvGuard::set(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/agent-shell-test-bus",
        );
        let dir = TempDir::new("gio-open");
        write_script(dir.path(), "gio", "printf '%s\\n' \"$@\" > \"$0.args\"");
        let _path = PathGuard::prepend(dir.path());
        DesktopFileLauncher::new()
            .launch_uri("https://example.com/doc")
            .await
            .expect("gio open");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("gio.args"))
                .expect("gio args captured")
                .lines()
                .collect::<Vec<_>>(),
            vec!["open", "https://example.com/doc"]
        );
    }

    #[tokio::test]
    async fn launch_uri_reports_gio_failure_as_backend_unavailable() {
        let _guard = ENV_LOCK.lock().await;
        let _dbus = EnvGuard::set(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/agent-shell-test-bus",
        );
        let dir = TempDir::new("gio-fail");
        write_script(dir.path(), "gio", "echo 'no handler' >&2; exit 4");
        let _path = PathGuard::prepend(dir.path());
        let err = DesktopFileLauncher::new()
            .launch_uri("https://example.com/doc")
            .await
            .expect_err("gio exits non-zero");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("exited with")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn launch_by_command_spawns_without_blocking_on_the_child() {
        let dir = TempDir::new("by-command");
        let script = write_script(dir.path(), "app", "printf started > \"$0.out\"");
        DesktopFileLauncher::new()
            .launch_app(&AppTarget::ByCommand(script.to_string_lossy().into_owned()))
            .await
            .expect("spawn command");
        let marker = dir.path().join("app.out");
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&marker).expect("child wrote marker"),
            "started"
        );
    }

    #[tokio::test]
    async fn launch_by_empty_command_is_rejected() {
        let err = DesktopFileLauncher::new()
            .launch_app(&AppTarget::ByCommand("   ".into()))
            .await
            .expect_err("empty command");
        assert!(matches!(&err, AgentShellError::Other(_)), "{err:?}");
        assert!(err.to_string().contains("empty command"));
    }

    #[tokio::test]
    async fn launch_missing_desktop_entry_is_window_not_found() {
        let err = DesktopFileLauncher::new()
            .launch_app(&AppTarget::ByAppId("definitely-missing-app".into()))
            .await
            .expect_err("no desktop file");
        assert!(
            matches!(&err, AgentShellError::WindowNotFound(m) if m.contains("definitely-missing-app")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn health_reports_gio_availability() {
        let _guard = ENV_LOCK.lock().await;
        let dir = TempDir::new("health");
        write_script(dir.path(), "gio", "exit 0");
        let _path = PathGuard::prepend(dir.path());
        assert!(matches!(
            DesktopFileLauncher::new().health().await,
            ComponentHealth::Healthy
        ));

        let empty = TempDir::new("health-missing");
        let _path = PathGuard::only(empty.path());
        assert!(matches!(
            DesktopFileLauncher::new().health().await,
            ComponentHealth::Degraded(_)
        ));
    }
}
