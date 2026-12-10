//! 测试脚手架：私有 D-Bus 总线与环境变量串行化。
//!
//! 只由 `#[cfg(test)] mod testsupport;` 装载，不进入交付产物。

use std::io::Read as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// 私有总线：socket 放在本进程专属临时目录内，Drop 后随目录清理。
pub(crate) struct TestBus {
    addr: String,
    child: Child,
    dir: std::path::PathBuf,
}

impl TestBus {
    pub(crate) fn start() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-a11y-bus-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create bus dir");
        let socket = dir.join("bus");
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address=unix:path={}", socket.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for a11y tests");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut bytes = Vec::new();
        let mut buf = [0u8; 1];
        while let Ok(1) = stdout.read(&mut buf) {
            if buf[0] == b'\n' {
                break;
            }
            bytes.push(buf[0]);
        }
        let addr = String::from_utf8(bytes).expect("UTF-8 address");
        assert!(addr.starts_with("unix:"), "{addr:?}");
        Self { addr, child, dir }
    }

    pub(crate) fn address(&self) -> &str {
        &self.addr
    }

    /// 空的 `XDG_RUNTIME_DIR`：阻断 `$runtime/at-spi/bus_0` 候选，避免
    /// 测试意外连上宿主真实 a11y 总线。
    pub(crate) fn runtime_dir(&self) -> std::path::PathBuf {
        let dir = self.dir.join("runtime");
        std::fs::create_dir_all(&dir).expect("create runtime dir");
        dir
    }

    pub(crate) async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("address parses")
            .build()
            .await
            .expect("connect private bus")
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 进程环境在测试间共享：改动 env 的用例串行并恢复。
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) struct EnvScope {
    _guard: tokio::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvScope {
    pub(crate) async fn new(vars: &[(&'static str, Option<&str>)]) -> Self {
        let guard = ENV_LOCK.lock().await;
        let saved: Vec<(&'static str, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|(key, _)| (*key, std::env::var_os(key)))
            .collect();
        for (key, value) in vars {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self {
            _guard: guard,
            saved,
        }
    }
}

impl Drop for EnvScope {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}
