//! `--socket` 显式端点生命周期 e2e：真实 daemon 二进制、无图形会话。
//!
//! 绑定细节（权限、残留回收、活跃端点拒绝、非 socket 路径拒绝）由 `serve.rs` 单测
//! 覆盖；这里钉住只有完整进程才能观察的契约：空闲退出回收绑定路径，空闲退出与连接
//! 存续的关系，以及活跃端点上的二次绑定在进程层面的表现（退出码 + stderr）。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// 每次探测的上限；daemon 装配（compositor/portal/a11y 探测）后才服务请求。
const READY_TIMEOUT: Duration = Duration::from_secs(60);

fn daemon_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agent-shell-daemon"))
}

/// 起一个显式端点 daemon（私有锁，不碰会话级锁；抹掉图形会话痕迹）。
fn spawn_daemon(dir: &Path, socket: &Path, lock: &Path, idle_secs: u64) -> Child {
    spawn_daemon_with_stdin(dir, socket, lock, idle_secs, Stdio::null())
}

/// [`spawn_daemon`] 的 stdin 可配置版本。
///
/// socket 形态的 stdin 不是协议通道，`Stdio::null()` 上 `poll(events=0)` 永远收不到
/// POLLHUP——用例需要以管道启动并主动挂断，才能覆盖「挂断不得终止 socket 形态」。
fn spawn_daemon_with_stdin(
    dir: &Path,
    socket: &Path,
    lock: &Path,
    idle_secs: u64,
    stdin: Stdio,
) -> Child {
    spawn_daemon_with_env(dir, socket, lock, idle_secs, stdin, &[])
}

/// [`spawn_daemon_with_stdin`] 加额外环境变量：`envs` 在默认清理之后应用，把会话
/// 总线等指向夹具（覆盖装配期停服）。
fn spawn_daemon_with_env(
    dir: &Path,
    socket: &Path,
    lock: &Path,
    idle_secs: u64,
    stdin: Stdio,
    envs: &[(&str, std::ffi::OsString)],
) -> Child {
    let mut command = Command::new(daemon_bin());
    command
        .arg("--socket")
        .arg(socket)
        .arg("--lock-path")
        .arg(lock)
        .arg("--idle-timeout-secs")
        .arg(idle_secs.to_string())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XDG_CURRENT_DESKTOP")
        // 配置目录与调用方身份落确定位置：装配期阻塞用例要按 `$HOME/.config` 放夹具。
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("AGENT_SHELL_AGENT_ID")
        .env("XDG_SESSION_TYPE", "tty")
        // 用户目录三件套落临时目录：用例驱动的 RPC 会写审计，不得落到开发者 HOME。
        .env("HOME", dir)
        .env("XDG_STATE_HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .current_dir(dir)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.spawn().expect("spawn agent-shell-daemon")
}

/// 一次行分隔 JSON-RPC 往返：`Ok(result_json)` 或错误描述。
fn request(socket: &Path, method: &str) -> Result<String, String> {
    let stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
    rpc_on(stream, method)
}

fn rpc_on(stream: UnixStream, method: &str) -> Result<String, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut stream = BufReader::new(stream);
    stream
        .get_mut()
        .write_all(format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{method}\"}}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    stream.read_line(&mut line).map_err(|e| e.to_string())?;
    if !line.contains("\"result\"") {
        return Err(format!("unexpected response: {line}"));
    }
    Ok(line)
}

/// 连接并保持打开，直到返回的 `UnixStream` 被 Drop。
fn open_connection(socket: &Path) -> UnixStream {
    let stream = UnixStream::connect(socket).expect("connect endpoint");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    stream
}

/// 在已连接的 socket 上发一条请求，返回 `result` 对象。
fn call(stream: UnixStream, method: &str) -> serde_json::Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{method}\"}}\n").as_bytes())
        .expect("write request");
    let mut line = String::new();
    reader.read_line(&mut line).expect("read response");
    let msg: serde_json::Value = serde_json::from_str(&line).expect("JSON-RPC line");
    msg.get("result")
        .cloned()
        .unwrap_or_else(|| panic!("{method} failed: {line}"))
}

/// `daemon.status` 上报的活跃订阅者数。
fn subscribers(socket: &Path) -> u64 {
    let stream = UnixStream::connect(socket).expect("connect endpoint");
    call(stream, "daemon.status")["subscribers"]
        .as_u64()
        .expect("subscribers in daemon.status")
}

/// 订阅事件并**保持连接**：返回 (subscriber_id, 持有连接的 reader)。
/// 连接随返回值的 Drop 断开——用来模拟「订阅客户端被杀」。
fn subscribe_keeping_open(socket: &Path) -> (String, BufReader<UnixStream>) {
    let mut reader = BufReader::new(open_connection(socket));
    reader
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\"}\n")
        .expect("write subscribe");
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read subscribe response");
    let msg: serde_json::Value = serde_json::from_str(&line).expect("JSON-RPC line");
    let id = msg["result"]["subscriber_id"]
        .as_str()
        .unwrap_or_else(|| panic!("subscribe failed: {line}"))
        .to_string();
    (id, reader)
}

fn wait_until_serving(socket: &Path) {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut last = String::new();
    while Instant::now() < deadline {
        match request(socket, "info.show") {
            Ok(_) => return,
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!(
        "daemon did not serve info.show on {} within {READY_TIMEOUT:?}: {last}",
        socket.display()
    );
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// 向 daemon 发信号：与 `systemd --user stop`（SIGTERM）和 Ctrl-C（SIGINT）一致。
fn send_signal(child: &Child, signal: libc::c_int) {
    // SAFETY: `child.id()` 是存活子进程 PID，只发信号、不涉及内存。
    let rc = unsafe { libc::kill(child.id() as i32, signal) };
    assert_eq!(
        rc,
        0,
        "send signal {signal}: {}",
        std::io::Error::last_os_error()
    );
}

fn wait_for_exit(child: &mut Child, within: Duration) -> ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() >= deadline {
            // 别把挂住的 daemon 留给后续断言与测试进程。
            kill(child);
            panic!("daemon must exit within {within:?} after the stop signal");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 沉默的 D-Bus 会话总线：accept 后不回包。daemon 装配期的首个会话总线往返因此
/// 挂住——与 KDE Wayland registry 往返无应答同一形态。
fn silent_session_bus(path: &Path) {
    let listener = std::os::unix::net::UnixListener::bind(path).expect("bind silent session bus");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
    });
}
/// 建 FIFO：打开它的同步 `open` 会一直等对端，是「执行器被同步阻塞」的夹具。
fn make_fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path without NUL");
    // SAFETY: `c_path` 以 NUL 结尾且指向本进程内存；mkfifo 只创建文件系统对象。
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// 进程是否有线程正卡在 FIFO 的同步 `open` 上（wchan = wait_for_partner）。
///
/// 只看调用方侧的返回值无法区分「请求进了处理但还没被调度」与「已同步阻塞在
/// 系统调用里」；扫描 `/proc/<pid>/task/*/wchan` 是内核给出的在途中状态，是后者
/// 的直接证据——单 worker 下被占住的正是执行器线程。
fn wait_until_blocked_on_fifo(pid: u32, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let dir = std::fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap_or_else(|e| panic!("read /proc/{pid}/task: {e}"));
        let wchans: Vec<String> = dir
            .flatten()
            .map(|task| std::fs::read_to_string(task.path().join("wchan")).unwrap_or_default())
            .collect();
        if wchans.iter().any(|w| w.contains("wait_for_partner")) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon {pid} never entered a synchronous FIFO open (wchans: {wchans:?})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_until_endpoint_exists(socket: &Path) {
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        if socket.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "daemon did not bind {} within {READY_TIMEOUT:?}",
        socket.display()
    );
}

/// 端点此刻是否已有应答方：200ms 内取不到响应即视为仍在装配。
fn endpoint_answers(socket: &Path) -> bool {
    let Ok(stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut stream = BufReader::new(stream);
    if stream
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"info.show\"}\n")
        .is_err()
    {
        return false;
    }
    let mut line = String::new();
    stream.read_line(&mut line).is_ok() && !line.is_empty()
}

/// 锁文件不再被持有：非阻塞排他 `flock` 能立即取得（等价 `flock -n`）。
fn assert_lock_free(lock: &Path) {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .expect("open lock file");
    // SAFETY: `file` 持有打开的可读写 fd，`flock` 只对其施加文件锁。
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(
        rc,
        0,
        "lock must be free after stop: {}",
        std::io::Error::last_os_error()
    );
}

/// 空闲超时退出只在没有客户端连着时成立：长连接（订阅流）存续期间端点必须活着。
#[test]
fn idle_exit_waits_for_open_connections_to_finish() {
    const IDLE_SECS: u64 = 2;
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let mut child = spawn_daemon(dir.path(), &socket, &lock, IDLE_SECS);
    wait_until_serving(&socket);

    // 持有连接的客户端：超过空闲窗口后端点仍须可用（第二条连接照常服务）。
    let held = open_connection(&socket);
    std::thread::sleep(Duration::from_secs(IDLE_SECS * 2));
    assert!(
        request(&socket, "info.show").is_ok(),
        "endpoint must stay alive while a client is connected"
    );

    // 关掉长连接后，空闲窗口一到端点自行退出（clean exit，无残留）。
    // 用 `try_wait` 判定：轮询 socket 本身会刷新活动时钟，反而让端点不死。
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(IDLE_SECS * 4 + 5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "endpoint must idle-exit after the last connection closes"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(status.success(), "idle exit must be clean, got {status}");
    assert!(
        !socket.exists(),
        "clean idle exit must unlink the bound socket path"
    );
    kill(&mut child);
}

/// 订阅客户端被杀（Ctrl-C / SIGKILL）后必须回收：hub 订阅表项与转发任务都不再持有
/// （`daemon status.subscribers` 回落 0），且死订阅不得把端点续命——随后仍按空闲超时退出。
#[test]
fn dead_subscriber_is_reclaimed_and_does_not_keep_the_endpoint_alive() {
    const IDLE_SECS: u64 = 2;
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let mut child = spawn_daemon(dir.path(), &socket, &lock, IDLE_SECS);
    wait_until_serving(&socket);

    let (subscriber_id, subscriber) = subscribe_keeping_open(&socket);
    assert!(
        !subscriber_id.is_empty(),
        "subscribe must hand out a subscriber_id"
    );
    assert_eq!(subscribers(&socket), 1, "live subscriber must be visible");

    // 杀掉订阅客户端：丢弃连接（等价于进程被 Ctrl-C / SIGKILL）。
    drop(subscriber);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count = subscribers(&socket);
        if count == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dead subscriber leaked: subscribers still reports {count}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // 死订阅不得续命端点：轮询本身会刷新活动时钟，退出判定用 try_wait。
    let deadline = Instant::now() + Duration::from_secs(IDLE_SECS * 4 + 5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "endpoint must idle-exit once no client is connected"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(status.success(), "idle exit must be clean, got {status}");
    kill(&mut child);
}

/// 活跃端点上的二次绑定：进程退出非零、stderr 说明端点已被占用，原 daemon 继续服务。
#[test]
fn second_daemon_on_live_endpoint_fails_without_disturbing_the_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let mut first = spawn_daemon(dir.path(), &socket, &dir.path().join("first.lock"), 60);
    wait_until_serving(&socket);

    let out = Command::new(daemon_bin())
        .arg("--socket")
        .arg(&socket)
        .arg("--lock-path")
        .arg(dir.path().join("second.lock"))
        .arg("--idle-timeout-secs")
        .arg("60")
        .env("HOME", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run second daemon");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "second daemon must fail on a live endpoint"
    );
    assert!(
        stderr.contains("already listening") && stderr.contains(&socket.display().to_string()),
        "stderr must name the live endpoint: {stderr}"
    );
    assert!(
        request(&socket, "info.show").is_ok(),
        "first daemon must keep serving after the refused second bind"
    );
    kill(&mut first);
}

/// socket 形态的 stdin 不是协议通道：写端关闭（内核置 POLLHUP）不得终止 daemon——
/// 端点必须继续服务请求，并按空闲超时自行退出。
///
/// 看门狗只在 stdio 形态安装（`main.rs` 的 `args.socket.is_none()` gating）。既有
/// socket 用例全部以 `Stdio::null()` 启动，误装看门狗也拦不住；本用例以 piped stdin
/// 启动并主动挂断，正是该 gating 的回归保护。
#[test]
fn stdin_hangup_does_not_stop_socket_mode_daemon() {
    const IDLE_SECS: u64 = 2;
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let mut child = spawn_daemon_with_stdin(dir.path(), &socket, &lock, IDLE_SECS, Stdio::piped());
    wait_until_serving(&socket);

    // 客户端挂断：关闭 stdin 写端。
    drop(child.stdin.take());
    // 端点必须继续服务——把挂断当作瞬态客户端消亡就会 exit(0)，后续请求失败。
    assert!(
        request(&socket, "info.show").is_ok(),
        "socket daemon must keep serving after stdin hangup"
    );
    assert!(
        request(&socket, "info.show").is_ok(),
        "socket daemon must keep serving on further requests after stdin hangup"
    );

    // 收尾：挂断不改变空闲退出语义——超时后进程自行正常退出，不留残留。
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "clean idle exit expected, got {status:?}");
                break;
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                kill(&mut child);
                panic!("daemon must idle-exit after stdin hangup, not stay resident");
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }
}

/// 停服信号（systemd 的 SIGTERM、终端的 SIGINT）走与空闲退出同一收尾：端点按
/// dev/ino 复核后回收、单实例锁释放、进程以 0 退出；同一路径与锁随后可立即重新
/// 启动并服务（AC-120：停服后环境回到可再次启动的状态）。
///
/// 只发 SIGTERM 而不处理时，进程被信号终止、析构不执行：端点文件残留，退出状态
/// 也不是 0（`Restart=on-failure` 下会被当成故障重启），故本用例的断言能拒绝它。
#[test]
fn stop_signal_reclaims_endpoint_and_releases_lock() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("agent-shell.sock");
        let lock = dir.path().join("agent-shell.lock");
        let mut child = spawn_daemon(dir.path(), &socket, &lock, 60);
        wait_until_serving(&socket);
        assert!(socket.exists(), "endpoint must exist while serving");

        send_signal(&child, signal);
        let status = wait_for_exit(&mut child, Duration::from_secs(15));
        assert!(
            status.success(),
            "signal {signal} must end with exit 0, got {status}"
        );
        assert!(
            !socket.exists(),
            "signal {signal} must unlink the bound endpoint"
        );
        assert_lock_free(&lock);

        let mut restarted = spawn_daemon(dir.path(), &socket, &lock, 60);
        wait_until_serving(&socket);
        kill(&mut restarted);
    }
}

/// 停服信号落在装配期（端点已绑定、同步探测未返回）也必须收尾：放弃装配、按身份
/// 回收端点、以 0 退出，锁随进程退出释放，随后同路径同锁可以重新启动。
///
/// 夹具把会话总线换成只 accept、不回包的沉默端点，装配期的首个总线往返因此挂住——
/// 与 KDE Wayland registry 往返无应答同一形态。先等装配完成再收信号会撞上 systemd
/// 的停服窗口：强杀后端点文件残留、锁滞留。
#[test]
fn stop_signal_during_assembly_reclaims_endpoint_and_releases_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let bus = dir.path().join("silent-session-bus");
    silent_session_bus(&bus);
    let bus_address = std::ffi::OsString::from(format!("unix:path={}", bus.display()));

    let mut child = spawn_daemon_with_env(
        dir.path(),
        &socket,
        &lock,
        1800,
        Stdio::null(),
        &[("DBUS_SESSION_BUS_ADDRESS", bus_address)],
    );
    wait_until_endpoint_exists(&socket);
    assert!(
        !endpoint_answers(&socket),
        "assembly must still be unfinished (the silent bus keeps the probes waiting)"
    );

    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "stop during assembly must exit 0, got {status}"
    );
    assert!(
        !socket.exists(),
        "stop during assembly must unlink the bound endpoint"
    );
    assert_lock_free(&lock);

    // 同路径同锁重启（正常环境）：装配完成并服务。
    let mut restarted = spawn_daemon(dir.path(), &socket, &lock, 1800);
    wait_until_serving(&socket);
    kill(&mut restarted);
}

/// 装配期的同步阻塞（单 worker 被占住）不得拖住停服：端点已绑定、装配卡在同步
/// 读上（FIFO 无写端），此时异步信号驱动根本跑不起来——KDE Wayland registry
/// 往返无应答即是同一形态。停服看门狗须按 dev/ino 回收端点并以 0 退出，锁随进程
/// 退出释放，同路径同锁随后可重新启动。
#[test]
fn stop_signal_during_synchronously_blocked_assembly_reclaims_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let config_dir = dir.path().join(".config/agent-shell");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    make_fifo(&config_dir.join("config.toml"));

    let mut child = spawn_daemon_with_env(
        dir.path(),
        &socket,
        &lock,
        1800,
        Stdio::null(),
        &[("TOKIO_WORKER_THREADS", std::ffi::OsString::from("1"))],
    );
    wait_until_endpoint_exists(&socket);
    assert!(
        !endpoint_answers(&socket),
        "assembly must be blocked on the config FIFO before serving"
    );
    wait_until_blocked_on_fifo(child.id(), Duration::from_secs(10));

    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(
        status.success(),
        "stop while assembly is synchronously blocked must exit 0, got {status}"
    );
    assert!(
        !socket.exists(),
        "stop must unlink the bound endpoint while assembly is blocked"
    );
    assert_lock_free(&lock);

    // 同路径同锁重启（阻塞夹具撤掉）：装配完成并服务。
    std::fs::remove_file(config_dir.join("config.toml")).expect("remove fifo");
    let mut restarted = spawn_daemon(dir.path(), &socket, &lock, 1800);
    wait_until_serving(&socket);
    kill(&mut restarted);
}

/// 在途请求已进入处理且同步阻塞（单 worker 被占住、请求还持有状态锁）时，停服仍
/// 须在期限内回收端点、释放锁并退出：FIFO 让 `security.grant` 的配置持久化同步
/// 卡在 `open` 上，请求已越过分派、占着状态锁；此时异步侧的信号驱动推进不了。
#[test]
fn stop_signal_during_synchronously_blocked_request_reclaims_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent-shell.sock");
    let lock = dir.path().join("agent-shell.lock");
    let config_dir = dir.path().join(".config/agent-shell");
    std::fs::create_dir_all(&config_dir).expect("config dir");

    let mut child = spawn_daemon_with_env(
        dir.path(),
        &socket,
        &lock,
        1800,
        Stdio::null(),
        &[("TOKIO_WORKER_THREADS", std::ffi::OsString::from("1"))],
    );
    wait_until_serving(&socket);

    // 持久化的临时文件换成无人读的 FIFO：写端 `open` 同步阻塞，即请求已进入处理。
    let tmp = config_dir.join(format!("config.toml.{}.tmp", child.id()));
    make_fifo(&tmp);
    let mut request = UnixStream::connect(&socket).expect("connect endpoint");
    request
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"security.grant\",\
              \"params\":{\"agent_id\":\"probe\",\"level\":\"L1\"}}\n",
        )
        .expect("write request");
    wait_until_blocked_on_fifo(child.id(), Duration::from_secs(10));

    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(
        status.success(),
        "stop with an in-flight synchronously blocked request must exit 0, got {status}"
    );
    assert!(
        !socket.exists(),
        "stop must unlink the endpoint while the request is in flight"
    );
    assert_lock_free(&lock);
    drop(request);

    // 同路径同锁重启：阻塞夹具撤掉后可立即再启动并服务。
    std::fs::remove_file(&tmp).expect("remove fifo");
    let mut restarted = spawn_daemon(dir.path(), &socket, &lock, 1800);
    wait_until_serving(&socket);
    kill(&mut restarted);
}
