//! 测试支持：临时目录、进程环境串行化与私有 D-Bus 会话总线。
//!
//! `PATH` / `XDG_RUNTIME_DIR` / `DBUS_SESSION_BUS_ADDRESS` 是进程全局状态，
//! 而 audio 的用例并行运行：必须把「改环境 + spawn 假 CLI」整段串行化，否则
//! 一个用例会把另一个用例的假 `pactl` 目录从 `PATH` 换走；并发 fork 也会让
//! 另一个用例 exec 假脚本时撞上 ETXTBSY。

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

const ENV_KEYS: [&str; 5] = [
    "PATH",
    "XDG_RUNTIME_DIR",
    "PULSE_RUNTIME_PATH",
    "PIPEWIRE_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// 进程环境的独占守卫：持有时禁止其它用例改环境或 spawn 假 CLI。
pub(crate) struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    pub(crate) async fn acquire() -> Self {
        let lock = ENV_LOCK.lock().await;
        let saved = ENV_KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        Self { _lock: lock, saved }
    }

    pub(crate) fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        std::env::set_var(key, value);
    }

    pub(crate) fn unset(&mut self, key: &'static str) {
        std::env::remove_var(key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// 独立临时目录（避免为测试引入额外 dev-dependency）。
pub(crate) struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub(crate) fn new(tag: &str) -> Self {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shell-audio-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// 写可执行假 CLI（0o755）。
    pub(crate) fn write_exe(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.file(name);
        std::fs::write(&path, body).expect("write fake cli");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// shell 单引号转义（脚本里嵌入绝对路径）。
pub(crate) fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGTERM: i32 = 15;

/// 私有 `dbus-daemon` 会话总线（测试隔离，不碰真实 session bus）。
pub(crate) struct SessionBus {
    pub(crate) address: String,
    child: std::process::Child,
}

impl SessionBus {
    pub(crate) fn start() -> Self {
        use std::io::Read as _;
        use std::process::Stdio;

        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for audio tests");
        let mut reader = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0u8; 1];
            match reader.read_exact(&mut buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("read dbus-daemon address: {e}"),
            }
            bytes.push(buf[0]);
            if buf[0] == b'\n' {
                break;
            }
        }
        let address = String::from_utf8(bytes).expect("dbus-daemon address must be UTF-8");
        let address = address.trim_end_matches('\n').to_string();
        assert!(
            address.starts_with("unix:"),
            "dbus-daemon printed unexpected address: {address:?}"
        );
        Self { address, child }
    }

    pub(crate) async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .expect("dbus-daemon address must parse")
            .build()
            .await
            .expect("connect to private session bus")
    }
}

impl Drop for SessionBus {
    fn drop(&mut self) {
        // SIGTERM 让 dbus-daemon 走正常退出路径清理 /tmp socket。
        // SAFETY: `id()` 是存活子进程 PID，发信号无内存安全风险。
        unsafe {
            kill(self.child.id() as i32, SIGTERM);
        }
        let _ = self.child.wait();
    }
}
