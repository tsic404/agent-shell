//! 测试专用设施：环境沙箱、私有 D-Bus session bus、假 CLI 目录。
//!
//! 生产代码无任何引用；仅 `#[cfg(test)]` 编译。私有总线避免依赖（或污染）
//! 测试机的真实 session/system bus；假 `gsettings` 让外观用例不依赖本机
//! GNOME 配置。

#![cfg(test)]

use std::ffi::OsString;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::{Mutex, MutexGuard};

/// `Connection::session()`/`Connection::system()` 读进程环境；本 crate 所有
/// 环境相关用例共用同一把锁，避免并行用例看到半切换的环境。
static ENV_LOCK: Mutex<()> = Mutex::new(());

const ENV_KEYS: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "SWAYSOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "AT_SPI_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "PATH",
];

/// 不存在的 unix socket：zbus 连接立即失败（无总线场景）。
pub const DEAD_BUS: &str = "unix:path=/nonexistent/agent-shell-gnome-test-bus";

/// 环境沙箱：持锁 → 清空 GUI/总线变量 → 用例按需写入 → Drop 恢复原值。
pub struct EnvSandbox {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvSandbox {
    pub fn clean() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let saved: Vec<(&'static str, Option<OsString>)> = ENV_KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        for key in ENV_KEYS {
            std::env::remove_var(key);
        }
        Self { _lock: lock, saved }
    }

    pub fn set(&mut self, key: &'static str, value: &str) {
        std::env::set_var(key, value);
    }

    /// session 与 system bus 都指向同一私有总线（无服务）。
    pub fn point_at(&mut self, bus_addr: &str) {
        self.set("DBUS_SESSION_BUS_ADDRESS", bus_addr);
        self.set("DBUS_SYSTEM_BUS_ADDRESS", bus_addr);
    }

    /// session 与 system bus 都指向不存在的 socket。
    pub fn point_at_dead_bus(&mut self) {
        self.point_at(DEAD_BUS);
    }
}

impl Drop for EnvSandbox {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// 私有 session bus（`dbus-daemon --session --print-address`）。
pub struct TestBus {
    pub addr: String,
    child: Child,
    socket: Option<PathBuf>,
}

impl TestBus {
    /// 启动私有会话总线。
    ///
    /// 持 [`ENV_LOCK`] 再 spawn：`EnvSandbox` 会在其他用例执行期间清空
    /// `PATH`，而 `Command::new("dbus-daemon")` 经 `PATH` 解析；不持锁时并行
    /// 用例会让本函数拿到缺失的 `PATH` 并静默返回 `None`（调用方随即 SKIP，
    /// 测试仍然"通过"却不执行断言）。
    pub fn start() -> Option<Self> {
        let _env = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        Self::spawn()
    }

    fn spawn() -> Option<Self> {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let mut bytes = Vec::new();
        let mut byte = [0u8; 1];
        while let Ok(1) = stdout.read(&mut byte) {
            if byte[0] == b'\n' {
                break;
            }
            bytes.push(byte[0]);
        }
        let addr = String::from_utf8(bytes).ok()?.trim().to_string();
        if !addr.starts_with("unix:") {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let socket = addr
            .strip_prefix("unix:path=")
            .map(|rest| PathBuf::from(rest.split(',').next().unwrap_or(rest)));
        Some(Self {
            addr,
            child,
            socket,
        })
    }

    pub async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("dbus-daemon address must parse")
            .build()
            .await
            .expect("connect to private session bus")
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(socket) = &self.socket {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// 在既有连接上申请 well-known 名。
pub async fn claim_name(conn: &zbus::Connection, name: &str) {
    use zbus::names::WellKnownName;
    let parsed = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
    conn.request_name(parsed)
        .await
        .unwrap_or_else(|e| panic!("claim {name}: {e}"));
}

/// 在既有连接上释放 well-known 名（同步等待 ReleaseName 回复，避免竞态）。
pub async fn release_name(conn: &zbus::Connection, name: &str) {
    use zbus::names::WellKnownName;
    let parsed = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
    conn.release_name(parsed)
        .await
        .unwrap_or_else(|e| panic!("release {name}: {e}"));
}

/// 唯一临时目录（Drop 时递归删除）。
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("agent-shell-{tag}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    /// 写入可执行脚本（`#!/bin/sh` + body，权限 0755）。
    pub fn write_script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write fake script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake script");
    }

    pub fn write_file(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.path.join(name);
        std::fs::write(&path, contents).expect("write temp file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
