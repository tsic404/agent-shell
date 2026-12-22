//! 测试专用：为 X11 用例拉起私有 Xvfb 显示。
//!
//! 用例不得连接宿主桌面：继承的 `DISPLAY` 可能指向真实桌面会话，对这些连接
//! 设置 EWMH root 属性或注入 XTest 输入会改动用户环境。本夹具用 `Xvfb` 起一个
//! 独立 display，用例通过 [`PrivateDisplay::connect`] 显式连接，结束后关闭。
//!
//! 跨进程归属：候选编号的存在性检查与 Xvfb 取号无法原子化，两个进程可能挑到
//! 同一个编号。Xvfb 自己用 `/tmp/.X<n>-lock`（内容为本进程 PID）做排他，
//! 因此夹具只在 lock 的 PID 等于自己拉起的子进程时才认为显示属于自己；
//! 输了竞争就换号，**绝不**连接或清理别人的 socket/lock。
//!
//! 机器没有 `Xvfb` 时返回 `None`，由用例跳过并说明原因；`Xvfb` 存在但起不来则
//! panic——夹具不可用时不得静默退化成宿主显示。

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::X11DisplayServer;

/// 私有 display 的启动在整个进程内串行：候选编号的存在性检查与 `Xvfb` 启动
/// 之间不能插入另一个用例的启动，否则两个用例会抢同一个编号。
static START_GUARD: Mutex<()> = Mutex::new(());

/// 一个只属于当前进程树的 Xvfb 显示；`Drop` 只清理自己拥有的 lock/socket。
pub struct PrivateDisplay {
    name: String,
    number: u32,
    pid: u32,
    child: Child,
}

impl PrivateDisplay {
    /// 启动私有显示；没有 `Xvfb` 时返回 `None`。
    pub fn start() -> Option<Self> {
        let _serial = START_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Command::new("Xvfb")
            .arg("-help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return None;
        }
        let mut last = String::new();
        for _ in 0..16 {
            let number = free_display_number();
            let name = format!(":{number}");
            let socket = format!("/tmp/.X11-unix/X{number}");
            let child = Command::new("Xvfb")
                .args(["-screen", "0", "1280x1024x24", "-nolisten", "tcp"])
                .arg(&name)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap_or_else(|error| panic!("Xvfb 无法启动私有显示：{error}"));
            let pid = child.id();
            let mut display = Self {
                name,
                number,
                pid,
                child,
            };
            if display.wait_owned(&socket) {
                return Some(display);
            }
            // 输掉取号竞争或启动失败：只放弃本候选，别人的文件一概不碰。
            let _ = display.child.kill();
            let _ = display.child.wait();
            last = format!(":{}", display.number);
        }
        panic!("Xvfb 存在但无法在候选 display 上启动（最后一次 {last}）");
    }

    /// 私有显示名（`:N`），供 `connect_to(Some(name))` 显式使用。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 暂停 X server 进程，模拟同步 `reply()` 长时间得不到响应。
    pub fn suspend(&self) {
        // SAFETY: self.pid 来自本夹具拉起的子进程，SIGSTOP 不涉及内存安全。
        let rc = unsafe { libc::kill(self.pid as i32, libc::SIGSTOP) };
        assert_eq!(
            rc,
            0,
            "SIGSTOP private Xvfb: {}",
            std::io::Error::last_os_error()
        );
    }

    /// 恢复被 [`Self::suspend`] 暂停的 X server。
    pub fn resume(&self) {
        // SAFETY: 同 suspend；只向本夹具拥有的子进程发送 SIGCONT。
        let rc = unsafe { libc::kill(self.pid as i32, libc::SIGCONT) };
        assert_eq!(
            rc,
            0,
            "SIGCONT private Xvfb: {}",
            std::io::Error::last_os_error()
        );
    }

    /// 连接本显示。刚启动的 Xvfb 可能短暂 reset 新连接（CI 上已观测到
    /// `Connection reset by peer`），按预算重试；超时即报错，不退回宿主显示。
    pub fn connect(&self) -> X11DisplayServer {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match X11DisplayServer::connect_to(Some(self.name.as_str())) {
                Ok(server) => return server,
                Err(error) => {
                    assert!(Instant::now() < deadline, "连接私有 Xvfb 显示失败：{error}");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    /// 等 lock 文件的 PID 变成自己的子进程：那是 Xvfb 的排他取号结果。
    fn wait_owned(&mut self, socket: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match read_lock_pid(self.number) {
                Some(pid) if pid == self.pid => {
                    if Path::new(socket).exists() {
                        return true;
                    }
                }
                Some(_) => return false,
                None => {
                    if matches!(self.child.try_wait(), Ok(Some(_))) {
                        return false;
                    }
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for PrivateDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // 只清理属于自己的显示：lock 的 PID 仍是我们才删；否则放手。
        if read_lock_pid(self.number) != Some(self.pid) {
            return;
        }
        let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.number));
        let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.number));
    }
}

/// 读 `/tmp/.X<n>-lock` 里 X server 的 PID（Xvfb 用它做编号排他）。
fn read_lock_pid(number: u32) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/tmp/.X{number}-lock")).ok()?;
    text.split_whitespace().next()?.parse().ok()
}

/// 选一个既没有 lock 文件也没有 socket 的 display 编号。
fn free_display_number() -> u32 {
    let mut used: Vec<u32> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/tmp/.X11-unix") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix('X') {
                if let Ok(number) = rest.parse() {
                    used.push(number);
                }
            }
        }
    }
    (120..400u32)
        .find(|number| {
            !used.contains(number) && !Path::new(&format!("/tmp/.X{number}-lock")).exists()
        })
        .expect("120..400 内没有空闲 display 编号")
}
