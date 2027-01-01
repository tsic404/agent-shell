//! 进程级 Wayland 会话共享与有界 registry 探测（C-030 / C-034 / C-036）。
//!
//! `WAYLAND_SOCKET` 只能被取走一次：检测阶段若消费继承端点后直接丢弃连接，
//! 随后的合成器装配便无从 reconnect。这里只缓存继承端点建立的那条客户端连接
//! 与 globals 快照，装配方复用同一连接；普通 `WAYLAND_DISPLAY` 端点每次探测与
//! 装配都建立新连接，断线后同名端点恢复即可重新装配。
//! 探测本身包含 `registry_queue_init` 内部的首次同步，必须整体落在预算内：
//! 连接阶段受总截止时间约束，服务端接受连接但不回包时通过关闭底层 socket
//! 唤醒阻塞的 worker 并回收线程。

use std::ffi::OsString;
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalList, GlobalListContents};
use wayland_client::protocol::wl_registry::{Event, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle};

/// 共享窗口协议接口名（C-036）。
pub const SHARED_WINDOW_PROTOCOL: &str = "zwlr_foreign_toplevel_manager_v1";

/// 整次 registry 探测（连接后的首次同步 + globals 收集）预算。
/// 与 daemon 的窗口刷新探测预算同量级，落在 C-034/C-150 健康检查预算内。
pub const PROBE_BUDGET: Duration = Duration::from_millis(1000);

/// 整次合成器装配（建连 + registry 初始化 + 协议绑定同步）的默认预算。
/// 与服务端不回包时的探测预算同口径，避免检测成功后装配无限期等待。
pub const ASSEMBLY_BUDGET: Duration = Duration::from_millis(1000);

/// 继承的 `WAYLAND_SOCKET` 被 `connect_to_env` 消费并从环境移除后，摘要与装配
/// 仍需按 Wayland 会话归类；只记录继承端点，不能把普通 `WAYLAND_DISPLAY`
/// 会话固化到后续无关的 X11/TTY 环境里。
static INHERITED_SOCKET_SEEN: AtomicBool = AtomicBool::new(false);

static PROBE_GATE: Mutex<()> = Mutex::new(());
static CACHE: OnceLock<Mutex<Option<CachedSession>>> = OnceLock::new();
static ACTIVE_PROBES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct CachedSession {
    display: Option<OsString>,
    connection: Connection,
    globals: Arc<GlobalList>,
    shared_window_advertised: bool,
}

/// 供装配方复用的 Wayland 会话视图。`Connection::clone` 共享同一后端状态。
#[derive(Clone)]
pub struct WaylandSession {
    pub connection: Connection,
    pub globals: Arc<GlobalList>,
    pub shared_window_advertised: bool,
}

fn cache() -> &'static Mutex<Option<CachedSession>> {
    CACHE.get_or_init(|| Mutex::new(None))
}

fn named_endpoint_path() -> Option<PathBuf> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    if display.is_absolute() {
        return Some(display);
    }
    let mut path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !path.is_absolute() {
        return None;
    }
    path.push(display);
    Some(path)
}

/// 记录继承的 `WAYLAND_SOCKET` 端点正在被本进程消费。
pub fn mark_inherited_socket_seen() {
    INHERITED_SOCKET_SEEN.store(true, Ordering::SeqCst);
}

/// 本进程是否消费过继承的 `WAYLAND_SOCKET` 端点。
pub fn inherited_socket_seen() -> bool {
    INHERITED_SOCKET_SEEN.load(Ordering::SeqCst)
}

/// 从环境建立 Wayland 连接；返回是否消费了继承的 `WAYLAND_SOCKET`。
pub fn connect_environment() -> Result<(Connection, bool), wayland_client::ConnectError> {
    let inherited = std::env::var("WAYLAND_SOCKET").is_ok();
    if inherited {
        mark_inherited_socket_seen();
    }
    Connection::connect_to_env().map(|connection| (connection, inherited))
}

/// 复取当前继承会话；继承端点再次出现或显示端点变化后丢弃旧缓存。
pub fn cached_session() -> Option<WaylandSession> {
    let mut guard = cache().lock().ok()?;
    let session = guard.as_ref()?;
    if std::env::var_os("WAYLAND_SOCKET").is_some()
        || std::env::var_os("WAYLAND_DISPLAY") != session.display
    {
        *guard = None;
        return None;
    }
    Some(WaylandSession {
        connection: session.connection.clone(),
        globals: Arc::clone(&session.globals),
        shared_window_advertised: session.shared_window_advertised,
    })
}

/// 仅丢弃给定连接对应的缓存会话；继承端点失效后由装配方回落到同名端点。
pub fn forget_session(connection: &Connection) {
    if let Ok(mut guard) = cache().lock() {
        if guard
            .as_ref()
            .is_some_and(|session| &session.connection == connection)
        {
            *guard = None;
        }
    }
}

/// 当前环境是否提供了可供重新建连的具名端点。
pub fn named_endpoint_available() -> bool {
    named_endpoint_path().is_some()
}

/// 只有继承的 `WAYLAND_SOCKET` 连接需要缓存；普通端点保持每次独立连接。
pub fn remember_session(connection: Connection, globals: Arc<GlobalList>, inherited: bool) -> bool {
    let shared_window_advertised = globals
        .contents()
        .clone_list()
        .iter()
        .any(|g| g.interface == SHARED_WINDOW_PROTOCOL);
    if inherited {
        store_session(
            connection,
            globals,
            shared_window_advertised,
            std::env::var_os("WAYLAND_DISPLAY"),
        );
    }
    shared_window_advertised
}

fn store_session(
    connection: Connection,
    globals: Arc<GlobalList>,
    shared_window_advertised: bool,
    display: Option<OsString>,
) {
    if let Ok(mut guard) = cache().lock() {
        *guard = Some(CachedSession {
            display,
            connection,
            globals,
            shared_window_advertised,
        });
    }
}

fn acquire_probe_gate(deadline: Instant) -> Option<std::sync::MutexGuard<'static, ()>> {
    loop {
        match PROBE_GATE.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.checked_duration_since(Instant::now())?;
                if remaining.is_zero() {
                    return None;
                }
                thread::sleep(remaining.min(Duration::from_millis(2)));
            }
        }
    }
}

/// 非阻塞 connect 并在总预算内等待可写；对端 accept 队列满时也不会阻塞线程。
fn connect_named_within(path: &Path, deadline: Instant) -> Result<Connection, String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| format!("wayland connect to {} timed out", path.display()))?;
    let address = socket2::SockAddr::unix(path)
        .map_err(|e| format!("wayland endpoint {}: {e}", path.display()))?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
        .map_err(|e| format!("wayland socket: {e}"))?;
    socket.connect_timeout(&address, remaining).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ) {
            format!("wayland connect to {} timed out", path.display())
        } else {
            format!("wayland connect to {}: {e}", path.display())
        }
    })?;
    let stream: UnixStream = socket.into();
    Connection::from_socket(stream).map_err(|e| format!("wayland connect: {e}"))
}

/// 在截止时间内建立端点连接；返回连接、是否消费继承端点与建立连接时的显示名。
pub fn connect_endpoint_within(
    deadline: Instant,
) -> Result<(Connection, bool, Option<OsString>), String> {
    if std::env::var("WAYLAND_SOCKET").is_ok() {
        let display = std::env::var_os("WAYLAND_DISPLAY");
        let (connection, inherited) =
            connect_environment().map_err(|e| format!("wayland connect: {e}"))?;
        return Ok((connection, inherited, display));
    }
    let path = named_endpoint_path().ok_or_else(|| {
        "wayland endpoint unavailable: WAYLAND_DISPLAY/XDG_RUNTIME_DIR not set".to_string()
    })?;
    let connection = connect_named_within(&path, deadline)?;
    Ok((connection, false, None))
}

/// 当前 Wayland 会话是否公告共享窗口协议。继承端点成功后缓存供装配复用。
pub fn shared_window_protocol() -> bool {
    shared_window_protocol_within(PROBE_BUDGET)
}

fn shared_window_protocol_within(budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    if let Some(session) = cached_session() {
        return session.shared_window_advertised;
    }
    let Some(_gate) = acquire_probe_gate(deadline) else {
        return false;
    };
    if let Some(session) = cached_session() {
        return session.shared_window_advertised;
    }
    let Ok((connection, inherited, display)) = connect_endpoint_within(deadline) else {
        return false;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    let Some((connection, globals, shared_window_advertised)) =
        probe_connection(connection, remaining)
    else {
        return false;
    };
    if inherited {
        store_session(connection, globals, shared_window_advertised, display);
    }
    shared_window_advertised
}

struct ProbeState;

impl Dispatch<WlRegistry, GlobalListContents> for ProbeState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

struct ActiveProbe;

impl ActiveProbe {
    fn new() -> Self {
        ACTIVE_PROBES.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ActiveProbe {
    fn drop(&mut self) {
        ACTIVE_PROBES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 在预算内完成一次 registry 初始化；超时后关闭 socket 并回收 worker。
fn probe_connection(
    connection: Connection,
    budget: Duration,
) -> Option<(Connection, Arc<GlobalList>, bool)> {
    let worker_connection = connection.clone();
    run_blocking_within(&connection, Instant::now() + budget, move || {
        wayland_client::globals::registry_queue_init::<ProbeState>(&worker_connection)
            .ok()
            .map(|(globals, _queue)| {
                let shared_window_advertised = globals
                    .contents()
                    .clone_list()
                    .iter()
                    .any(|g| g.interface == SHARED_WINDOW_PROTOCOL);
                (
                    worker_connection,
                    Arc::new(globals),
                    shared_window_advertised,
                )
            })
    })
    .flatten()
}

/// 在截止时间内执行阻塞的 Wayland 请求；超时关闭底层 socket 唤醒 worker 并回收线程。
pub fn run_blocking_within<T: Send + 'static>(
    connection: &Connection,
    deadline: Instant,
    task: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let budget = deadline.checked_duration_since(Instant::now())?;
    if budget.is_zero() {
        return None;
    }
    let shutdown_fd = connection.as_fd().try_clone_to_owned().ok()?;
    let shutdown_socket = UnixStream::from(shutdown_fd);
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("wayland-worker".into())
        .spawn(move || {
            let _active = ActiveProbe::new();
            let _ = tx.send(task());
        })
        .ok()?;

    match rx.recv_timeout(budget) {
        Ok(result) => {
            let _ = handle.join();
            Some(result)
        }
        Err(RecvTimeoutError::Timeout) => {
            let _ = shutdown_socket.shutdown(Shutdown::Both);
            let _ = handle.join();
            None
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_peer_probe_returns_within_budget_and_reaps_workers() {
        let (_server, client) = UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("client connection");
        let started = Instant::now();
        let result = probe_connection(connection, Duration::from_millis(120));
        let elapsed = started.elapsed();
        assert!(result.is_none(), "silent server must not produce a session");
        assert!(
            elapsed >= Duration::from_millis(100),
            "returned too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "probe exceeded budget: {elapsed:?}"
        );
        assert_eq!(
            ACTIVE_PROBES.load(Ordering::SeqCst),
            0,
            "worker must be reaped"
        );
        for _ in 0..3 {
            let (_server, client) = UnixStream::pair().expect("socketpair");
            let connection = Connection::from_socket(client).expect("client connection");
            assert!(probe_connection(connection, Duration::from_millis(40)).is_none());
            assert_eq!(ACTIVE_PROBES.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn probe_gate_wait_respects_budget_and_never_connects() {
        use std::os::unix::net::UnixListener;

        let saved_display = std::env::var_os("WAYLAND_DISPLAY");
        let saved_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let saved_socket = std::env::var_os("WAYLAND_SOCKET");
        std::env::remove_var("WAYLAND_SOCKET");
        let runtime = tempfile::tempdir().expect("tempdir");
        let path = runtime.path().join("wayland-gated");
        let listener = UnixListener::bind(&path).expect("bind gated endpoint");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
        std::env::set_var("WAYLAND_DISPLAY", "wayland-gated");
        if let Ok(mut guard) = cache().lock() {
            *guard = None;
        }

        let held_gate = PROBE_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let started = Instant::now();
        let advertised = shared_window_protocol_within(Duration::from_millis(120));
        let elapsed = started.elapsed();
        drop(held_gate);

        match saved_display {
            Some(value) => std::env::set_var("WAYLAND_DISPLAY", value),
            None => std::env::remove_var("WAYLAND_DISPLAY"),
        }
        match saved_runtime {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        match saved_socket {
            Some(value) => std::env::set_var("WAYLAND_SOCKET", value),
            None => std::env::remove_var("WAYLAND_SOCKET"),
        }

        assert!(!advertised);
        assert!(
            elapsed >= Duration::from_millis(100),
            "returned too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "gate wait exceeded total budget: {elapsed:?}"
        );
        assert!(
            matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "gate timeout must not reach the connect phase"
        );
    }
}
