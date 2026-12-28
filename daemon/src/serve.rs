//! daemon 请求服务循环（§22.2 激活策略）。
//!
//! 两种接入形态共用同一循环（逐行读请求 → dispatch → 逐行写响应）：
//! - stdio：CLI/MCP fork/exec 的瞬态子进程，stdin EOF 或空闲超时退出；
//! - Unix socket（`--socket`）：常驻显式端点，多连接并发接入、请求在 daemon
//!   状态锁上串行执行，无请求达空闲超时即退出。

use crate::dispatch;
use crate::path_guard::describe_file_type;
use crate::state::Daemon;
use agent_shell_core::security::SecurityManager;
use agent_shell_rpc::{Notification, Request, Response};
use std::future::Future;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;
use uuid::Uuid;

/// 监听模式的空闲检查间隔：只决定退出判定精度（最多晚一个 tick），不参与协议时序。
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// accept 报错后的退避：避免 EMFILE 等持续错误把监听循环打成忙等。
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// 退出前等待在途审计追加的上限：不让一次慢写拖住进程退出。
const EXIT_AUDIT_FLUSH: Duration = Duration::from_millis(300);

/// 停服收尾的等待上限：端点已摘掉，收尾只剩组件释放与审计刷新。
///
/// 请求正在处理时会一直占着状态锁；等它归还就可能拖过 systemd 的停服窗口，进程与
/// 单实例锁因此滞留到强杀（停服后环境不再可立即再启动）。超预算即放弃组件释放，
/// 进程照常以 0 退出，锁由内核在退出时释放。
const STOP_TEARDOWN_BUDGET: Duration = Duration::from_secs(5);

/// 看门狗等软收尾的额外宽限：异步侧超预算后还要收尾当前语句，硬收尾不能抢在它
/// 前面把进程结束在半路。
const STOP_WATCHDOG_GRACE: Duration = Duration::from_secs(2);

/// 监听模式的活动时钟：连入与每个请求都刷新，监听循环据此判定空闲退出。
struct ActivityClock {
    last: StdMutex<Instant>,
}

impl ActivityClock {
    fn new() -> Self {
        Self {
            last: StdMutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        *last = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

/// 端点身份（dev/ino）：回收端点前复核，避免摘掉后来者重建的端点。
///
/// 软收尾（[`BoundSocket`] 析构）与硬收尾（停服看门狗线程）共用这一处复核。
#[derive(Debug)]
pub struct EndpointIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl EndpointIdentity {
    /// 按身份复核后回收端点；路径已不存在或已被替换（dev/ino 不符）时不动手。
    pub fn reclaim(&self) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(&self.path) else {
            return false;
        };
        if (meta.dev(), meta.ino()) != (self.dev, self.ino) {
            return false;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(socket = %self.path.display(), "cannot unlink socket endpoint: {e}");
                false
            }
        }
    }
}

/// 绑定成功后的显式端点：listener + 绑定路径身份（dev/ino）。
///
/// Drop 时按身份复核后回收 socket 文件：空闲超时退出、停服收尾与 panic 展开（含
/// 装配期 panic）都不留残留端点。执行器被同步阻塞、软收尾推进不了时，停服看门狗
/// 用同一身份直接回收（见 [`StopSignals`]）；未被接管的信号（SIGKILL）与致命信号
/// 默认处置（SIGQUIT/SIGABRT 等）都跳过析构，仍会留下文件——由下次 `bind_socket`
/// 的连通性探测接管。
#[derive(Debug)]
pub struct BoundSocket {
    listener: UnixListener,
    identity: Arc<EndpointIdentity>,
}

impl BoundSocket {
    /// 绑定路径的身份：停服看门狗按同一身份做硬收尾。
    pub fn identity(&self) -> Arc<EndpointIdentity> {
        Arc::clone(&self.identity)
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        self.identity.reclaim();
    }
}

/// 绑定监听 socket（显式端点）。
///
/// 路径已存在时按文件类型分流：**非 socket 对象（普通文件/目录/符号链接）一律拒绝**
/// ——`--socket` 指向用户数据时不得为了绑定而删除它；socket 文件则连一下判定：能连上
/// 说明有 daemon 正在服务该端点（拒绝启动，不抢活跃端点），连不上说明是上次崩溃留下的
/// 文件，回收后重新绑定。权限收紧到 0600——该 socket 即桌面控制面，不能放同机其他用户接入。
pub fn bind_socket(path: &Path) -> Result<BoundSocket, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(format!(
                        "another daemon is already listening on {}",
                        path.display()
                    ))
                }
                Err(_) => {
                    std::fs::remove_file(path).map_err(|e| {
                        format!("cannot remove stale socket {}: {e}", path.display())
                    })?;
                }
            }
        }
        Ok(meta) => {
            return Err(format!(
                "refusing to bind {}: existing path is a {}, not a unix socket \
                 (choose a different --socket path, or remove it yourself)",
                path.display(),
                describe_file_type(&meta.file_type())
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "cannot inspect socket path {}: {e}",
                path.display()
            ))
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create socket dir {}: {e}", parent.display()))?;
        }
    }
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("cannot bind socket {}: {e}", path.display()))?;
    // 先取身份再收紧权限：此后任何失败路径都由守卫 Drop 回收文件，不留半成品端点。
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        format!(
            "cannot read identity of bound socket {}: {e}",
            path.display()
        )
    })?;
    let identity = Arc::new(EndpointIdentity {
        path: path.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
    });
    let bound = BoundSocket { listener, identity };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict socket {}: {e}", path.display()))?;
    Ok(bound)
}

/// 停服信号写端 fd：处理器只做一次异步信号安全的 `write`。
static STOP_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

/// SIGTERM/SIGINT 处理器：把一次信号写进自管道，不做任何别的工作。
extern "C" fn notify_stop(_signal: libc::c_int) {
    let fd = STOP_PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: 只对创建时保存的管道写端 write(2)；写端非阻塞，处理器不会阻塞。
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

/// 安装停服信号（自管道 + 异步信号安全处理器），不依赖 tokio。
///
/// `systemctl --user stop` 的 SIGTERM 可能落在同步阻塞里（KDE Wayland 的 registry
/// 往返、同步文件读取等）：执行器不推进时，异步 select 与 tokio 信号驱动都跑不到。
/// 这里由独立 OS 线程接管收尾，须在绑定端点前安装。
pub fn watch_stop_signals() -> Result<StopSignals, String> {
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 只写这两个 int；O_NONBLOCK 让处理器里的 write 永不阻塞。
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!(
            "cannot create stop pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: 两个 fd 都由本进程刚创建、未移交他人；OwnedFd 负责关闭。
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    STOP_PIPE_WRITE.store(write.as_raw_fd(), Ordering::SeqCst);
    // 只有写端需要非阻塞（处理器里不能等读者）；读端恢复阻塞语义，看门狗线程据此
    // 等信号，而不是空转。
    // SAFETY: read 是本进程刚创建的管道读端 fd。
    unsafe {
        let flags = libc::fcntl(read.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0
        {
            return Err(format!(
                "cannot configure stop pipe: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    // SAFETY: 处理器只做 write(2)；sa_mask 清零、SA_RESTART 让无关系统调用继续。
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = notify_stop as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(format!(
                    "cannot install stop signal handler: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(StopSignals {
        read,
        _write: write,
    })
}

/// 已安装的停服信号；绑定端点后 [`Self::start`] 启动看门狗。
pub struct StopSignals {
    read: OwnedFd,
    _write: OwnedFd,
}

impl StopSignals {
    /// 启动停服看门狗（独立 OS 线程，不占 tokio 执行器）。
    ///
    /// 收到信号先通知异步收尾（关闭 portal 会话、刷新审计）；预算耗尽仍未完成就按
    /// dev/ino 回收端点并以 0 退出——锁由内核在进程退出时释放，systemd 停服不会因
    /// 信号终止状态触发重启。
    ///
    /// 线程起不来即启动错误：没有线程消费停服管道时 SIGTERM/SIGINT 换不来任何收尾
    /// （端点与锁只能等 systemd 强杀），后果与安装不了信号处置相同——调用方不得在
    /// 这种情况下占用端点继续服务。
    pub fn start(self, identity: Arc<EndpointIdentity>) -> Result<StopController, String> {
        self.start_with(identity, |name, body| {
            std::thread::Builder::new()
                .name(name)
                .spawn(body)
                .map(|_| ())
        })
    }

    /// [`Self::start`] 的可注入版本：用例用固定失败的 spawner 验证失败传播。
    fn start_with(
        self,
        identity: Arc<EndpointIdentity>,
        spawn: impl FnOnce(String, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> Result<StopController, String> {
        let (stop_tx, stop) = tokio::sync::mpsc::unbounded_channel();
        let done = Arc::new(AtomicBool::new(false));
        let watchdog_done = Arc::clone(&done);
        let read = self.read;
        let write = self._write;
        let body: Box<dyn FnOnce() + Send> = Box::new(move || {
            // 两端都留在本线程：管道生命周期跟随看门狗，写入不会被提前关闭。
            let _write = write;
            let mut byte = [0u8; 1];
            loop {
                // SAFETY: 只读本进程的管道读端。
                let n = unsafe { libc::read(read.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
                if n > 0 {
                    break;
                }
                if n == 0 {
                    return;
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return;
                }
            }
            // 软收尾优先：异步侧按预算关闭组件、刷新审计。
            let _ = stop_tx.send(());
            let deadline = Instant::now() + STOP_TEARDOWN_BUDGET + STOP_WATCHDOG_GRACE;
            while Instant::now() < deadline {
                if watchdog_done.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if watchdog_done.load(Ordering::SeqCst) {
                return;
            }
            // 硬收尾：执行器被同步阻塞时异步侧推进不了。端点已摘，锁随进程退出
            // 释放，停服后的环境可立即再启动。
            identity.reclaim();
            crate::log_exit("stop watchdog: teardown did not finish in budget; endpoint reclaimed");
            std::process::exit(0);
        });
        spawn("stop-watchdog".to_string(), body)
            .map_err(|e| format!("cannot start stop watchdog: {e}"))?;
        Ok(StopController { stop, done })
    }
}

/// 停服控制器：异步侧等待停服请求，收尾完成时通知看门狗不必兜底。
pub struct StopController {
    stop: tokio::sync::mpsc::UnboundedReceiver<()>,
    done: Arc<AtomicBool>,
}

impl StopController {
    /// 等待停服请求。可反复创建：消息在通道里排队，重复调用不会丢。
    pub async fn requested(&mut self) {
        let _ = self.stop.recv().await;
    }

    /// 标记软收尾已完成（进程即将退出）；看门狗不再兜底。
    pub fn finish(&self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

/// stdio 形态：单连接，stdin EOF 或空闲超时退出。
pub async fn serve_stdio(daemon: Daemon, idle_timeout: Duration) {
    let gate = Gate::new(&daemon.security, &daemon.caller_id);
    let daemon = Arc::new(Mutex::new(daemon));
    let out = Arc::new(Mutex::new(tokio::io::stdout()));
    serve_stream(
        &daemon,
        &gate,
        tokio::io::stdin(),
        out,
        Some(idle_timeout),
        None,
        true,
    )
    .await;
    // 瞬态形态：本连接结束即进程退出，退出日志走非阻塞写（见 [`exit_info`]）。
    crate::log_exit("stdio session ended; exiting");
    shutdown(&daemon).await;
}

/// 装配与停服请求并行等待；停服先到返回 `None`，端点随本次调用返回/守卫析构按
/// dev/ino 回收。
///
/// 装配不响应信号——同步探测可能长时间无应答（KDE Wayland 的 registry 往返没有
/// 超时）。不能等装配完成再收信号：systemd 停服窗口一过就强杀，端点文件会残留。
pub async fn assemble_serving(
    endpoint: BoundSocket,
    connect: impl Future<Output = Daemon>,
    stop: impl Future<Output = ()>,
) -> Option<(BoundSocket, Daemon)> {
    tokio::select! {
        daemon = connect => Some((endpoint, daemon)),
        _ = stop => None,
    }
}

/// 监听形态：每条连接一个任务，共享同一 daemon 状态；无请求且无连接达空闲超时、
/// 或 `stop` 就绪即退出。
///
/// `stop` 是停服请求（进程入口把 SIGTERM/SIGINT 接进来）：与空闲退出共用同一收尾
/// ——先按 dev/ino 复核摘端点，再在预算内释放组件（见 [`STOP_TEARDOWN_BUDGET`]）。
/// 停服因此不留残留端点，也不会被在途请求拖到强杀，不以信号终止的退出状态触发
/// `Restart=on-failure`。
pub async fn serve_socket(
    bound: BoundSocket,
    daemon: Daemon,
    idle_timeout: Duration,
    stop: impl Future<Output = ()>,
) {
    let gate = Arc::new(Gate::new(&daemon.security, &daemon.caller_id));
    let daemon = Arc::new(Mutex::new(daemon));
    let activity = Arc::new(ActivityClock::new());
    let connections = Arc::new(AtomicUsize::new(0));
    let mut tick = tokio::time::interval(IDLE_CHECK_INTERVAL);
    let mut stop = std::pin::pin!(stop);
    loop {
        // `biased` + stop 首查：装配期到达的停服信号在服务首条连接之前就生效。
        tokio::select! {
            biased;
            _ = stop.as_mut() => {
                tracing::info!("stop requested; exiting");
                break;
            }
            _ = tick.tick() => {
                if should_exit(activity.idle_for(), idle_timeout, connections.load(Ordering::SeqCst)) {
                    tracing::info!("idle timeout reached; exiting");
                    break;
                }
            }
            accepted = bound.listener.accept() => match accepted {
                Ok((stream, _addr)) => {
                    activity.touch();
                    spawn_connection(
                        &daemon,
                        &gate,
                        stream,
                        Arc::clone(&activity),
                        Arc::clone(&connections),
                    );
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                }
            },
        }
    }
    // 先摘端点（关 fd + 回收路径）再做收尾：portal Close 可能要等 D-Bus 往返，
    // 期间留着「文件在、却无人接受」的假端点，客户端会连上后无限等待。
    drop(bound);
    // 收尾必须有界：执行中的请求占着状态锁时，等它归还会让进程与单实例锁滞留到
    // systemd 强杀。超预算即退出——端点已回收，锁由内核在进程退出时释放。
    if tokio::time::timeout(STOP_TEARDOWN_BUDGET, shutdown(&daemon))
        .await
        .is_err()
    {
        tracing::warn!("stop teardown budget exhausted; exiting without component release");
    }
}

/// 空闲退出判定：无请求达 `timeout` **且**没有客户端连着才退。
///
/// 连接存续本身也是理由——`events subscribe` 这类长连接在两次事件之间不发请求，
/// 若只看请求时间戳，端点会在订阅者等待期间自己退出，订阅者拿到 EOF、后续命令
/// 也找不到端点。
fn should_exit(idle_for: Duration, timeout: Duration, active_connections: usize) -> bool {
    active_connections == 0 && idle_for >= timeout
}

/// 连接计数守卫：连接任务存续期间计数 +1，任务结束（含 panic/取消）时 -1。
struct ConnectionGuard(Arc<AtomicUsize>);

impl ConnectionGuard {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 单条 socket 连接：读半交给请求循环，写半共享给订阅转发任务。
fn spawn_connection(
    daemon: &Arc<Mutex<Daemon>>,
    gate: &Arc<Gate>,
    stream: UnixStream,
    activity: Arc<ActivityClock>,
    connections: Arc<AtomicUsize>,
) {
    let (reader, writer) = stream.into_split();
    let daemon = Arc::clone(daemon);
    let gate = Arc::clone(gate);
    let out = Arc::new(Mutex::new(writer));
    tokio::spawn(async move {
        let _alive = ConnectionGuard::acquire(&connections);
        serve_stream(&daemon, &gate, reader, out, None, Some(activity), false).await;
    });
}

/// 退出临近的连接日志：瞬态 stdio 连接结束后进程即退出，日志走非阻塞
/// [`crate::log_exit`]——调用方 stderr 管道写满或无读者时，阻塞写会把
/// `std::process::exit` 拖住，进程带着单实例锁残留；socket 连接为 `false`，
/// daemon 继续服务其它连接，保持 tracing 结构化输出与级别过滤。
fn exit_info(transient: bool, msg: &str) {
    if transient {
        crate::log_exit(msg);
    } else {
        tracing::info!("{msg}");
    }
}

/// [`exit_info`] 的 warn 级别版本（瞬态形态只有纯文本行，无级别概念）。
fn exit_warn(transient: bool, msg: &str) {
    if transient {
        crate::log_exit(msg);
    } else {
        tracing::warn!("{msg}");
    }
}

/// 连接级门禁句柄：与 `dispatch` 共用同一份策略真值，外加调用方身份。
///
/// 存活探测不取业务状态锁（长命令占锁时仍须应答），但探测本身是一条已登记的
/// 远程方法：黑名单与确认覆盖对它同样生效。身份与策略在这里做成连接级句柄，
/// 快路径才能在不等待状态锁的前提下调用同一个 [`dispatch::gate`]。
/// `SecurityManager` 的克隆共享同一份配置（`Arc<RwLock<_>>`），`security.grant`
/// / `revoke` 的变更因此对快路径立即可见；调用方身份由 `AGENT_SHELL_AGENT_ID`
/// 在进程装配时注入、此后不变，连接建立时取快照与逐请求读取等价。
#[derive(Clone)]
pub(crate) struct Gate {
    caller_id: String,
    security: SecurityManager,
}

impl Gate {
    pub(crate) fn new(security: &SecurityManager, caller_id: &str) -> Self {
        Self {
            caller_id: caller_id.to_string(),
            security: security.clone(),
        }
    }

    /// 探测应答：门禁 → 结果 → 执行结果审计，与完整分派同源。
    fn answer_ping(&self, req: &Request) -> Response {
        match dispatch::gate(&self.security, &self.caller_id, req) {
            Ok(op) => {
                if let Some(op) = op {
                    self.security.record_execution(&self.caller_id, &op, true);
                }
                Response::ok(req.id, dispatch::daemon_ping_payload())
            }
            Err(refusal) => *refusal,
        }
    }
}

/// 请求服务循环：逐行读 → dispatch → 逐行写。连接 EOF 退出；`idle_timeout`
/// 为 `Some` 时本连接空闲超时退出（stdio 形态，监听形态的空闲退出在监听循环）。
///
/// 响应与通知共用同一 writer 行流；订阅转发任务独立 spawn，必须共享一个互斥
/// writer，否则并发写入会交织半行。本连接创建的订阅在退出时逐个从 hub 注销。
///
/// `transient`：本连接结束即进程退出（CLI/MCP fork/exec 的 stdio 形态）——退出
/// 临近的日志必须非阻塞，见 [`exit_info`]。
async fn serve_stream<R, W>(
    daemon: &Arc<Mutex<Daemon>>,
    gate: &Gate,
    reader: R,
    out: Arc<Mutex<W>>,
    idle_timeout: Option<Duration>,
    activity: Option<Arc<ActivityClock>>,
    transient: bool,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(reader);
    // 跨重试保留的行缓冲：`read_line` 被空闲计时取消时，已读进流的半条帧会随它
    // 自己的 String 一起丢掉（tokio 先 `mem::take` 再逐轮追加）。把缓冲放在连接
    // 级、用 `read_until` 续读，分段写入的请求前缀就不会被截成两半。
    let mut buf: Vec<u8> = Vec::new();
    // 本连接创建的订阅 id：连接结束即注销（见函数末尾）。
    let mut subscription_ids: Vec<Uuid> = Vec::new();
    // 在途长请求（截图确认等待）：不占读循环，但连接结束时不等待它们——截图没
    // 完成也要先关闭连接、注销订阅（C-162 第 6 条）。
    let mut long_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // 连接级收尾信号：任何写失败（本循环响应、截图应答、事件转发）都置位并唤醒
    // 读循环，让它走同一段收尾；置位后读到的新请求不再分派、不再登记订阅。
    let closed = Arc::new(AtomicBool::new(false));
    let close_signal = Arc::new(tokio::sync::Notify::new());
    loop {
        // 空闲超时退出（§22.2 激活策略）：连接上无请求达 idle_timeout 即退，
        // systemd `Restart=on-failure` 语义下正常退出不重启。
        let read = match idle_timeout {
            Some(timeout) => tokio::select! {
                biased;
                _ = close_signal.notified() => {
                    tracing::debug!("connection write failed; closing connection");
                    break;
                }
                result = tokio::time::timeout(timeout, lines.read_until(b'\n', &mut buf)) => {
                    match result {
                        Ok(result) => result,
                        Err(_elapsed) => {
                            // 有在途长请求时连接不算空闲：确认等待中的截图仍在服务，
                            // 它的等待本身有 `--wait` 上限。半条帧不再延长寿命——对端
                            // 停发后连接按 idle 退出，与旧版一致。
                            if long_tasks.iter().any(|task| !task.is_finished()) {
                                continue;
                            }
                            exit_info(transient, "idle timeout reached");
                            break;
                        }
                    }
                }
            },
            None => tokio::select! {
                biased;
                _ = close_signal.notified() => {
                    tracing::debug!("connection write failed; closing connection");
                    break;
                }
                result = lines.read_until(b'\n', &mut buf) => result,
            },
        };
        let n = match read {
            Ok(n) => n,
            Err(e) => {
                exit_warn(transient, &format!("read error: {e}"));
                break;
            }
        };
        if n == 0 {
            exit_info(transient, "connection closed");
            break;
        }
        // 写失败已置位、但同一轮读先拿到一行：丢弃该行，不再分派、不再登记订阅
        // （C-162 第 6 条：写失败后送来的请求不能登记订阅）。
        if closed.load(Ordering::SeqCst) {
            break;
        }
        if let Some(clock) = activity.as_ref() {
            clock.touch();
        }

        // 处理完一帧即清空缓冲；严格的 UTF-8 校验——非法字节不能被替换成 U+FFFD
        // 再送进分派（同名参数里的路径会被改写成另一个合法路径），按解析失败回。
        let line = match String::from_utf8(std::mem::take(&mut buf)) {
            Ok(line) => line,
            Err(e) => {
                let resp = Response::err(
                    0,
                    agent_shell_rpc::RpcErrorCode::ParseError,
                    format!("request line is not valid UTF-8: {e}"),
                );
                if let Err(e) = write_line(&out, &resp.to_line()).await {
                    tracing::debug!("response write failed ({e}); closing connection");
                    break;
                }
                continue;
            }
        };
        let req = match Request::from_line(&line) {
            Ok(r) => r,
            Err(e) => {
                // 解析失败：id 不可知，回 id=0 的 ParseError（规范允许）。
                let resp = Response::err(0, agent_shell_rpc::RpcErrorCode::ParseError, e);
                if let Err(e) = write_line(&out, &resp.to_line()).await {
                    tracing::debug!("response write failed ({e}); closing connection");
                    break;
                }
                continue;
            }
        };
        // 存活探测不取状态锁：一条长命令（最多一整条命令预算）占着锁时，
        // 默认入口的可应答判定仍必须得到回答，否则会被误判为不可应答而
        // 另起瞬态实例（ADR-017）。免锁不等于免门禁：`daemon.ping` 是已
        // 登记的远程方法，黑名单、确认覆盖与审计规则与 dispatch 同一份
        // （C-104 / C-105 / C-107），由 [`Gate`] 承载。
        if req.method == agent_shell_rpc::method::DAEMON_PING {
            let resp = gate.answer_ping(&req);
            if let Err(e) = write_line(&out, &resp.to_line()).await {
                tracing::debug!("response write failed ({e}); closing connection");
                break;
            }
            continue;
        }
        // `screenshot.capture` 会等门户确认界面，最长到 `--wait` 上限。这条长请求
        // 只在锁内取门禁结论与 capture 句柄（[`dispatch::dispatch_screenshot`]），
        // 确认等待不占状态锁：同一会话的另一条连接（其它 CLI 命令）仍能在自身
        // 预算内应答（AC-116、C-023/C-024 要求待确认时健康行仍可读）。响应按 id
        // 归属；截图不产生订阅，因此不走订阅取走路径。
        if req.method == agent_shell_rpc::method::SCREENSHOT_CAPTURE {
            let daemon = Arc::clone(daemon);
            let out = Arc::clone(&out);
            let closed = Arc::clone(&closed);
            let close_signal = Arc::clone(&close_signal);
            long_tasks.retain(|task| !task.is_finished());
            long_tasks.push(tokio::spawn(async move {
                let resp = dispatch::dispatch_screenshot(&daemon, &req).await;
                if let Err(e) = write_line(&out, &resp.to_line()).await {
                    // C-089 / C-162 第 6 条：应答写失败按连接级收尾——读循环据此
                    // 结束整条连接，收尾里注销全部订阅并关闭读写两侧。
                    tracing::debug!("screenshot response write failed ({e}); closing connection");
                    closed.store(true, Ordering::SeqCst);
                    close_signal.notify_one();
                }
            }));
            continue;
        }
        // dispatch 与订阅取走必须在同一把状态锁内：多连接下若在两步之间让出，
        // 另一条连接的订阅句柄会被本连接转发到错误的 writer。
        let (resp, subs) = {
            let mut daemon = daemon.lock().await;
            let resp = dispatch::dispatch(&mut daemon, &req).await;
            let subs = std::mem::take(&mut daemon.subscriptions);
            (resp, subs)
        };
        // 先登记 id 再写响应：响应写失败会走下面的 break，函数末尾的注销据此覆盖这批
        // 订阅。若登记点在写之后，「响应已写失败而 id 未登记」会留下永久幽灵表项。
        for sub in &subs {
            subscription_ids.push(sub.id());
        }
        // dispatch 期间连接可能已被别处的写失败关闭：不再写出响应、不再 spawn
        // 转发任务；已登记的 id 由收尾统一注销。
        if closed.load(Ordering::SeqCst) {
            break;
        }
        if let Err(e) = write_line(&out, &resp.to_line()).await {
            tracing::debug!("response write failed ({e}); closing connection");
            break;
        }

        // events.subscribe 的返回订阅句柄被 dispatch 暂存在 daemon；此处取走
        // 并 spawn 转发任务。订阅句柄 channel 关闭（unsubscribe）时任务退出。
        for mut sub in subs {
            let out = Arc::clone(&out);
            let clock = activity.clone();
            let daemon = Arc::clone(daemon);
            let closed = Arc::clone(&closed);
            let close_signal = Arc::clone(&close_signal);
            tokio::spawn(async move {
                let id = sub.id();
                while let Some(evt) = sub.recv().await {
                    let params = match serde_json::to_value(evt) {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("event serialize failed: {e}");
                            continue;
                        }
                    };
                    if let Err(e) = write_line(&out, &Notification::event(params).to_line()).await {
                        // 对端写不动了：这是连接级收尾，不是单条订阅的局部失败——
                        // 置位关闭信号唤醒读循环，由收尾注销全部订阅并关闭两侧。
                        // 自己的 hub 表项先摘掉，不必等读循环排到（对端只关读方向
                        // 时读循环本来还在等下一行）。
                        tracing::debug!("event write failed ({e}); closing connection");
                        closed.store(true, Ordering::SeqCst);
                        close_signal.notify_one();
                        daemon.lock().await.hub.unsubscribe(id);
                        break;
                    }
                    // 事件写出同样是活动：订阅流活跃的端点不得按「无请求」判定空闲。
                    if let Some(clock) = clock.as_ref() {
                        clock.touch();
                    }
                }
            });
        }
    }

    // 连接结束（EOF / 读错误 / 空闲 / 任何写失败）：统一收尾，且不等待在途截图
    // （C-162 第 6 条）。
    //
    // 顺序是固定的：先置位关闭标志（此后读到的行不再分派），再立即注销本连接创建
    // 的全部订阅，然后 abort 在途长请求并关闭写侧——注销与关闭都不得等截图完成。
    // 把注销排在截图等待之后，hub 表项会占到门户确认结束，另一条连接读到的
    // subscribers 跟着虚高；写侧迟迟不关，只收不发的客户端也观察不到服务结束。
    // 订阅客户端被 Ctrl-C 或 SIGKILL 时同样走这里：注销即 drop sender，转发任务
    // 随之收到 None 退出。
    closed.store(true, Ordering::SeqCst);
    // 读半随 `lines` drop 关闭：对端之后的写入不会再被本连接读取或登记。
    drop(lines);
    if !subscription_ids.is_empty() {
        let daemon = daemon.lock().await;
        for id in subscription_ids.drain(..) {
            daemon.hub.unsubscribe(id);
        }
    }
    // 在途长请求：abort 后其 future 被丢弃、释放持有的 `out` 克隆。不 await——
    // 等它们就把关闭写侧拖到截图结束之后，正是 C-162 第 6 条禁止的。
    for task in long_tasks.drain(..) {
        task.abort();
    }
    // 关闭写方向：对端读侧立即观察到 EOF（连接的读半已在上方 drop）。
    {
        let mut out = out.lock().await;
        if let Err(e) = out.shutdown().await {
            tracing::debug!("closing connection write side failed: {e}");
        }
    }
}

/// 退出前收尾：关闭 portal ScreenCast 会话（D-Bus Close，审查项 #6）。
///
/// 长驻事件脚本不随本进程退出卸载：CLI 每条命令一个瞬态 daemon，退出即卸载
/// 会让 doctor 的事件脚本行在任何后续进程里恒为「未加载」——订阅过也报成
/// 从未装配。脚本实例留在 KWin 侧，装配状态跨进程可观察；实例堆积由下次
/// 装载前的固定名卸载（`unload_event_monitor`）收敛，同一时刻至多一个。
async fn shutdown(daemon: &Arc<Mutex<Daemon>>) {
    let daemon = daemon.lock().await;
    if let Some(capture) = daemon.capture.as_deref() {
        capture.shutdown().await;
    }
    drop(daemon);
    // 审计按进程独占分段同步追加：每次判定返回前记录已写进本进程的分段文件，
    // 退出没有跨文件迁移或内存队列要交接（C-107）。这里只等仍在途的追加写完，
    // 等待有墙钟上限，不把退出拖在慢盘上。
    if !agent_shell_core::audit::flush_pending(EXIT_AUDIT_FLUSH) {
        tracing::warn!("audit appends still in flight at exit; shutdown budget exhausted");
    }
}

/// 写一行并 flush。返回写结果——调用方据此判定连接是否还在：对端消失后既不得
/// 继续读循环，也不得再刷新空闲时钟（死订阅者续命端点的问题根源）。
async fn write_line<W: AsyncWrite + Unpin>(out: &Mutex<W>, line: &str) -> std::io::Result<()> {
    let mut out = out.lock().await;
    out.write_all(line.as_bytes()).await?;
    out.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDaemon;
    use agent_shell_core::security::ConfirmMode;
    use agent_shell_rpc::{method, RpcErrorCode};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    /// 测试用排他 `flock` 持有者：独立打开描述符模拟「另一个进程的写者」。
    ///
    /// daemon 测试直接调 `libc::flock` 造文件锁——被测的正是跨描述符/
    /// 跨进程争用，用同一套内核语义才等价。
    struct ExclusiveFlock {
        file: std::fs::File,
    }

    impl ExclusiveFlock {
        fn acquire(path: &std::path::Path) -> Self {
            use std::os::unix::io::AsRawFd;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(path)
                .expect("open audit holder");
            // SAFETY: flock 只作用于本描述符，参数与返回值均无指针解引用。
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            assert_eq!(rc, 0, "flock LOCK_EX on audit log");
            Self { file }
        }
    }

    impl Drop for ExclusiveFlock {
        fn drop(&mut self) {
            use std::os::unix::io::AsRawFd;
            // SAFETY: 同上，关闭锁随描述符释放，这里显式解锁让断言更直观。
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }

    /// 在一条真实 `serve_stream` 连接上跑一条请求并带回响应。
    ///
    /// 用 duplex 传输：编解码、读循环、门禁与写响应都是生产路径，只有字节
    /// 来源被替换，免得为一条探测拉起整个 socket 监听。
    async fn respond_once(daemon: Arc<Mutex<Daemon>>, gate: Gate, request: &str) -> Response {
        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn(async move {
            serve_stream(&daemon, &gate, reader, out, None, None, false).await;
        });
        client
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("read response");
        let response = Response::from_line(&line).expect("response json");
        drop(client);
        serving.await.expect("serve task");
        response
    }

    /// `security.status` 对同一操作的结论：快路径与判定查询必须同源。
    async fn status_decision(daemon: &Arc<Mutex<Daemon>>, operation: &str) -> String {
        let mut d = daemon.lock().await;
        let resp = dispatch::dispatch(
            &mut d,
            &Request::new(
                99,
                method::SECURITY_STATUS,
                json!({ "operation": operation }),
            ),
        )
        .await;
        let result = resp.result.expect("security.status result");
        result["check"]["decision"]
            .as_str()
            .expect("decision string")
            .to_string()
    }

    /// 快路径必须走与 dispatch 同一门禁：黑名单命中时返回拒绝、审计留 deny、
    /// `security.status` 给同一结论（C-104 / C-105 / C-107）。
    #[tokio::test]
    async fn ping_fast_path_denies_like_dispatch_and_audits() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon
            .security
            .write_config()
            .permissions
            .deny
            .insert("daemon.ping".into(), true);
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let resp = respond_once(
            Arc::clone(&daemon),
            gate,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"daemon.ping\"}\n",
        )
        .await;
        assert_eq!(resp.id, 1);
        assert_eq!(
            resp.error.expect("denied ping must return an error").code,
            RpcErrorCode::Denied as i32
        );
        assert_eq!(status_decision(&daemon, "daemon.ping").await, "deny");

        let d = daemon.lock().await;
        let denies = d.security.audit.query("", "daemon.ping", "deny", None);
        assert_eq!(denies.len(), 1, "deny must be recorded once: {denies:?}");
        let executions = d.security.audit.query("", "daemon.ping", "allow", None);
        assert!(
            executions.is_empty(),
            "denied ping must not leave an execution record: {executions:?}"
        );
    }

    /// 确认覆盖对快路径同样生效：回执是「需确认」，判定查询与审计一致。
    #[tokio::test]
    async fn ping_fast_path_requires_confirmation_like_dispatch() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon
            .security
            .write_config()
            .operations
            .confirm
            .insert("daemon.ping".into(), ConfirmMode::Always);
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let resp = respond_once(
            Arc::clone(&daemon),
            gate,
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"daemon.ping\"}\n",
        )
        .await;
        assert_eq!(resp.id, 2);
        assert_eq!(
            resp.error
                .expect("confirm override must short-circuit")
                .code,
            RpcErrorCode::ConfirmationRequired as i32
        );
        assert_eq!(status_decision(&daemon, "daemon.ping").await, "confirm");

        let d = daemon.lock().await;
        let confirms = d.security.audit.query("", "daemon.ping", "confirm", None);
        assert_eq!(
            confirms.len(),
            1,
            "confirm decision must be recorded once: {confirms:?}"
        );
    }

    /// 放行路径与 dispatch 一样双记录：门禁 allow + 执行 allow(result=true)。
    #[tokio::test]
    async fn ping_fast_path_allows_and_records_execution() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let resp = respond_once(
            Arc::clone(&daemon),
            gate,
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"daemon.ping\"}\n",
        )
        .await;
        assert_eq!(resp.id, 3);
        let result = resp.result.expect("allowed ping result");
        assert_eq!(result["service"], "agent-shell-daemon");
        assert_eq!(status_decision(&daemon, "daemon.ping").await, "allow");

        let d = daemon.lock().await;
        let entries = d.security.audit.query("", "daemon.ping", "allow", None);
        assert_eq!(entries.len(), 2, "gate + execution: {entries:?}");
        assert!(
            entries.iter().any(|e| !e.result),
            "gate record: {entries:?}"
        );
        assert!(
            entries.iter().any(|e| e.result),
            "execution record: {entries:?}"
        );
    }

    /// 门禁判定不依赖业务状态锁：锁被长命令占着时，deny 仍须在探测预算内
    /// 返回，且证据与 `security.status` 一致。
    #[tokio::test]
    async fn ping_gate_runs_while_state_lock_is_held() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon
            .security
            .write_config()
            .permissions
            .deny
            .insert("daemon.ping".into(), true);
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });

        let guard = daemon.lock().await;
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_millis(300),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("gate must answer while the state lock is held")
        .expect("read ping response");
        drop(guard);

        let resp = Response::from_line(&line).expect("ping response");
        assert_eq!(
            resp.error.expect("denied ping must return an error").code,
            RpcErrorCode::Denied as i32
        );
        drop(client);
        serving.await.expect("serve task");
    }

    /// 在 `connections` 条真实 `serve_stream` 连接上并发各发 `per_connection`
    /// 条 ping；返回后才允许断言，保证所有审计写入已经完成。
    async fn ping_over_concurrent_connections(
        daemon: &Arc<Mutex<Daemon>>,
        gate: &Gate,
        connections: usize,
        per_connection: usize,
    ) {
        let mut tasks = Vec::new();
        for connection in 0..connections {
            let daemon = Arc::clone(daemon);
            let gate = gate.clone();
            tasks.push(tokio::spawn(async move {
                let (server, mut client) = tokio::io::duplex(64 * 1024);
                let (reader, writer) = tokio::io::split(server);
                let out = Arc::new(Mutex::new(writer));
                let serving = tokio::spawn(async move {
                    serve_stream(&daemon, &gate, reader, out, None, None, false).await;
                });
                for i in 0..per_connection {
                    let request = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"daemon.ping\"}}\n",
                        connection * per_connection + i + 1
                    );
                    client
                        .write_all(request.as_bytes())
                        .await
                        .expect("write ping");
                    let mut line = String::new();
                    BufReader::new(&mut client)
                        .read_line(&mut line)
                        .await
                        .expect("read ping response");
                    Response::from_line(&line).expect("ping response");
                }
                drop(client);
                serving.await.expect("serve task");
            }));
        }
        for task in tasks {
            task.await.expect("connection task");
        }
    }

    /// 全部审计文件（旧主日志 + 各进程分段）的非空行必须逐行可解析——拼行会
    /// 在这里显形。
    fn assert_audit_lines_parse(path: &std::path::Path, expected: usize) {
        let mut lines = 0;
        for file in agent_shell_core::audit::audit_files(path) {
            let raw = std::fs::read_to_string(&file).expect("read audit log");
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                serde_json::from_str::<agent_shell_core::audit::AuditEntry>(line)
                    .unwrap_or_else(|e| panic!("不可解析的审计行 {line:?}: {e}"));
                lines += 1;
            }
        }
        assert_eq!(lines, expected, "审计记录条数不符（拼行或丢失）");
    }

    /// 多连接并发落审计时每条记录独占一行、查询不丢。
    ///
    /// 三态各跑一轮并发连接：deny / confirm 每请求一条，allow 为「门禁 allow
    /// + 执行 allow」各一条；每轮都核对原始行可解析与 `security.audit` 过滤
    /// 结果，覆盖门禁与执行记录在不同 runtime 线程交错落盘的路径（C-107）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_connections_keep_audit_records_whole() {
        let (daemon, sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let audit_path = sandbox.audit_path();
        let connections = 3;
        let per_connection = 40;

        // deny：每请求一条 deny，无执行记录。
        {
            let d = daemon.lock().await;
            d.security
                .write_config()
                .permissions
                .deny
                .insert("daemon.ping".into(), true);
        }
        ping_over_concurrent_connections(&daemon, &gate, connections, per_connection).await;
        assert_audit_lines_parse(&audit_path, connections * per_connection);
        {
            let d = daemon.lock().await;
            assert_eq!(
                d.security
                    .audit
                    .query("", "daemon.ping", "deny", None)
                    .len(),
                connections * per_connection,
                "deny 每请求一条且查询不丢"
            );
            assert!(d
                .security
                .audit
                .query("", "daemon.ping", "allow", None)
                .is_empty());
        }

        // confirm：每请求一条 confirm。
        {
            let d = daemon.lock().await;
            let mut config = d.security.write_config();
            config.permissions.deny.clear();
            config
                .operations
                .confirm
                .insert("daemon.ping".into(), ConfirmMode::Always);
        }
        ping_over_concurrent_connections(&daemon, &gate, connections, per_connection).await;
        assert_audit_lines_parse(&audit_path, connections * per_connection * 2);
        {
            let d = daemon.lock().await;
            assert_eq!(
                d.security
                    .audit
                    .query("", "daemon.ping", "confirm", None)
                    .len(),
                connections * per_connection,
                "confirm 每请求一条且查询不丢"
            );
        }

        // allow：每请求两条（门禁判定 + 执行结果），查询不丢。
        {
            let d = daemon.lock().await;
            let mut config = d.security.write_config();
            config.operations.confirm.clear();
        }
        ping_over_concurrent_connections(&daemon, &gate, connections, per_connection).await;
        assert_audit_lines_parse(&audit_path, connections * per_connection * 4);
        {
            let d = daemon.lock().await;
            let entries = d.security.audit.query("", "daemon.ping", "allow", None);
            assert_eq!(
                entries.len(),
                connections * per_connection * 2,
                "allow 两步记录都在且查询不丢"
            );
            assert_eq!(
                entries.iter().filter(|e| !e.result).count(),
                connections * per_connection,
                "门禁判定各一条"
            );
            assert_eq!(
                entries.iter().filter(|e| e.result).count(),
                connections * per_connection,
                "执行结果各一条"
            );
            assert_eq!(
                d.security
                    .audit
                    .query("", "daemon.ping", "deny", None)
                    .len()
                    + d.security
                        .audit
                        .query("", "daemon.ping", "confirm", None)
                        .len(),
                connections * per_connection * 2,
                "前两轮记录也仍在文件中"
            );
        }
    }

    /// 客户端在订阅响应写出之前消失时，订阅仍必须被回收。
    ///
    /// 这条路径走的是「响应写失败 → break」：若能留下未登记的订阅，hub 表项永久
    /// 残留（`daemon status.subscribers` 虚高、事件继续被投递给无人接收的通道）。
    /// 用 duplex 造确定性场景：对端先写入请求再立即关闭，daemon 侧读得到请求、
    /// 写响应必然 BrokenPipe。
    #[tokio::test]
    async fn subscription_is_reclaimed_when_response_write_fails() {
        // 沙箱随本测试存活：`serve_stream` 期间的门禁审计落沙箱内。
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, mut client) = tokio::io::duplex(4096);
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\"}\n")
            .await
            .expect("write subscribe");
        // 对端消失：daemon 的响应写失败，连接循环走 break 路径。
        drop(client);

        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        // `transient = false`：本用例关心订阅注销，不涉及退出日志形态。
        serve_stream(&daemon, &gate, reader, out, None, None, false).await;

        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "订阅必须在连接退出时注销（响应写失败也不例外）"
        );
    }

    /// 默认入口的可应答判定（ADR-017）：一条长命令占着状态锁时，ping 仍须
    /// 立即应答。若探测也排在同一把锁后面，端点会被误判为不可应答，
    /// 命令转而派生瞬态实例——同一用户会话里出现第二个服务实例。
    #[tokio::test]
    async fn ping_answers_while_state_lock_is_held() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });

        // 模拟长命令：状态锁在整个判定窗口内被占用。
        let guard = daemon.lock().await;
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        let read = tokio::time::timeout(
            Duration::from_millis(300),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("ping must be answered while the state lock is held")
        .expect("read ping response");
        drop(guard);
        assert_ne!(read, 0, "connection closed before ping response");

        let resp = Response::from_line(&line).expect("ping response");
        assert_eq!(resp.id, 7);
        assert_eq!(
            resp.result.as_ref().and_then(|v| v.get("service")),
            Some(&serde_json::json!("agent-shell-daemon"))
        );
        drop(client);
        serving.await.expect("serve task");
    }

    /// 旧主日志被另一个进程/描述符持锁时，`daemon.ping` 仍须在探测预算内应答，
    /// 且记录立刻落到本进程自己的分段里（不丢记录、也不等旧锁）。
    ///
    /// CLI 的「可应答」判定只有 500 ms（[`RESIDENT_PROBE_TIMEOUT`]）。审计排在
    /// ping 应答路径上；若退回共享主日志 + 文件锁，另一实例短暂持锁就会让健康
    /// 常驻实例错过窗口、被误判为不可应答而派生瞬态——默认入口的行为漂移
    /// （C-154 同类约束）。本用例同时覆盖与既有 `audit.jsonl` 的共存。
    #[tokio::test]
    async fn ping_answers_and_keeps_audit_when_foreign_lock_is_held() {
        let (daemon, sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let audit_path = sandbox.audit_path();
        let daemon = Arc::new(Mutex::new(daemon));

        // 独立打开描述符持排他锁：与另一个进程的写者等价（flock 按描述符）。
        let guard = ExclusiveFlock::acquire(&audit_path);

        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":41,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        let read = tokio::time::timeout(
            Duration::from_millis(500),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("ping must answer within the probe budget while the audit lock is held")
        .expect("read ping response");
        assert_ne!(read, 0, "connection closed before ping response");
        let resp = Response::from_line(&line).expect("ping response");
        assert_eq!(resp.id, 41);
        assert_eq!(
            resp.result.as_ref().and_then(|v| v.get("service")),
            Some(&serde_json::json!("agent-shell-daemon"))
        );
        drop(client);
        serving.await.expect("serve task");

        // 记录在判定返回前已同步追加到本进程分段：不用等旧锁释放。
        let entries = daemon.lock().await.security.audit.read_all();
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.op == "daemon.ping" && e.decision == "allow")
                .count(),
            2,
            "旧锁被持住时门禁与执行记录仍须完整落盘: {entries:?}"
        );
        assert!(
            std::fs::metadata(&audit_path).is_ok_and(|meta| meta.len() == 0),
            "新机制不得向被锁住的旧主日志追加字节"
        );

        drop(guard);
        let after = daemon.lock().await.security.audit.read_all();
        assert_eq!(after.len(), 2, "锁释放后不得补写出重复行: {after:?}");
        assert_eq!(
            daemon
                .lock()
                .await
                .security
                .audit
                .query("", "daemon.ping", "allow", Some(true))
                .len(),
            1,
            "执行结果记录必须可按维度查到"
        );
    }

    /// 退出不等待审计锁：记录在判定返回时已写入本进程分段，`shutdown` 有界
    /// 返回，且不迁移、不改写、不删除任何审计文件（C-107 / C-154）。
    #[tokio::test]
    async fn shutdown_is_bounded_and_keeps_written_audit_records() {
        let (daemon, sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let audit_path = sandbox.audit_path();
        let daemon = Arc::new(Mutex::new(daemon));

        let guard = ExclusiveFlock::acquire(&audit_path);
        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("read ping response");
        drop(client);
        serving.await.expect("serve task");

        let files_before = agent_shell_core::audit::audit_files(&audit_path);
        let bytes_before: Vec<Vec<u8>> = files_before
            .iter()
            .map(|file| std::fs::read(file).expect("read audit file"))
            .collect();

        // 旧锁仍被占用：退出不得等它，也不得写出旁路文件或改写主日志。
        let started = Instant::now();
        shutdown(&daemon).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "退出不得等待外部审计锁，实际 {elapsed:?}"
        );
        let files_after = agent_shell_core::audit::audit_files(&audit_path);
        assert_eq!(files_before, files_after, "退出不得迁移或删除审计文件");
        let bytes_after: Vec<Vec<u8>> = files_after
            .iter()
            .map(|file| std::fs::read(file).expect("read audit file"))
            .collect();
        assert_eq!(bytes_before, bytes_after, "退出不得改写已落盘记录");

        let entries = daemon.lock().await.security.audit.read_all();
        assert_eq!(entries.len(), 2, "退出后记录必须可查: {entries:?}");
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.op == "daemon.ping" && entry.decision == "allow")
                .count(),
            2
        );
        drop(guard);
    }

    /// 合成器夹具：`close_window` 进入后永不返回，模拟挂死的后端。
    struct HungCloseCompositor {
        entered: Arc<tokio::sync::Notify>,
    }

    fn hung_window() -> agent_shell_core::types::WindowInfo {
        use agent_shell_core::types::{
            DesktopEnvironment, Rect, WindowId, WindowInfo, WindowState, WindowType,
        };
        WindowInfo {
            id: WindowId {
                native_id: "w-1".into(),
                de_type: DesktopEnvironment::GNOME,
            },
            title: "Hung".into(),
            app_id: "hung".into(),
            pid: Some(42),
            geometry: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            frame_geometry: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            states: vec![WindowState::Normal],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }
    }

    #[async_trait::async_trait]
    impl agent_shell_core::component::DesktopComponent for HungCloseCompositor {
        fn name(&self) -> &'static str {
            "hung-close"
        }

        fn component_type(&self) -> agent_shell_core::component::ComponentType {
            agent_shell_core::component::ComponentType::Compositor
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn health(&self) -> agent_shell_core::component::ComponentHealth {
            agent_shell_core::component::ComponentHealth::Healthy
        }
    }

    #[async_trait::async_trait]
    impl agent_shell_core::component::CompositorComponent for HungCloseCompositor {
        fn capabilities(&self) -> agent_shell_core::component::BackendCapabilities {
            agent_shell_core::component::BackendCapabilities::default()
        }

        async fn list_windows(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WindowInfo>> {
            Ok(vec![hung_window()])
        }

        async fn get_active_window(
            &self,
        ) -> agent_shell_core::error::Result<Option<agent_shell_core::types::WindowInfo>> {
            Ok(None)
        }

        async fn focus_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn move_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
            _x: i32,
            _y: i32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn resize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
            _w: i32,
            _h: i32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn minimize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn unminimize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn maximize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn close_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.entered.notify_one();
            std::future::pending().await
        }

        async fn set_window_geometry(
            &self,
            _id: &agent_shell_core::types::WindowId,
            _geo: agent_shell_core::types::Rect,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn get_window_info(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<agent_shell_core::types::WindowInfo> {
            Ok(hung_window())
        }

        async fn list_workspaces(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WorkspaceInfo>> {
            Ok(Vec::new())
        }

        async fn activate_workspace(
            &self,
            _id: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn move_window_to_workspace(
            &self,
            _wid: &agent_shell_core::types::WindowId,
            _ws: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn list_monitors(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::MonitorInfo>> {
            Ok(Vec::new())
        }

        async fn subscribe(
            &self,
        ) -> agent_shell_core::error::Result<Box<dyn agent_shell_core::event::EventStream>>
        {
            Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "fixture has no event stream".into(),
            ))
        }
    }

    /// 挂死的窗口操作不得扣住 daemon 的请求串行化槽位：并发的后续请求必须在
    /// 同一实例上拿到响应，而不是一起挂死。
    #[tokio::test]
    async fn hung_window_op_does_not_block_later_requests() {
        let (mut daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon.window_op_budget = Duration::from_millis(50);
        let entered = Arc::new(tokio::sync::Notify::new());
        daemon.install_acceptance_compositor(
            Arc::new(HungCloseCompositor {
                entered: Arc::clone(&entered),
            }),
            agent_shell_core::types::DesktopEnvironment::GNOME,
            event::EventSource::MutterExtension,
        );
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        // 连接 A：close 进入后端后挂住，直到预算耗尽才返回错误。
        let (a_server, a_client) = tokio::io::duplex(4096);
        let (a_reader, a_writer) = tokio::io::split(a_server);
        let a_daemon = Arc::clone(&daemon);
        let a_gate = gate.clone();
        let a_task = tokio::spawn(async move {
            serve_stream(
                &a_daemon,
                &a_gate,
                a_reader,
                Arc::new(Mutex::new(a_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut a_client = BufReader::new(a_client);
        let close_req = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"windows.op\",\
                         \"params\":{\"op\":\"close\",\"target\":\"w-1\"}}\n";
        a_client
            .get_mut()
            .write_all(close_req.as_bytes())
            .await
            .expect("write close request");
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("close must reach the backend");

        // 连接 B：A 仍占用串行化槽位时发起，必须在预算耗尽后拿到响应。
        let (b_server, b_client) = tokio::io::duplex(4096);
        let (b_reader, b_writer) = tokio::io::split(b_server);
        let b_daemon = Arc::clone(&daemon);
        let b_gate = gate.clone();
        let b_task = tokio::spawn(async move {
            serve_stream(
                &b_daemon,
                &b_gate,
                b_reader,
                Arc::new(Mutex::new(b_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut b_client = BufReader::new(b_client);
        b_client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"windows.list\"}\n")
            .await
            .expect("write list request");
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), b_client.read_line(&mut line))
            .await
            .expect("a later request must not be blocked by the hung window op")
            .expect("read list response");
        let list_resp: serde_json::Value =
            serde_json::from_str(line.trim()).expect("list response json");
        assert!(
            list_resp.get("error").is_none(),
            "later request must succeed: {list_resp}"
        );
        assert_eq!(
            list_resp["result"]["windows"][0]["native_id"].as_str(),
            Some("w-1")
        );

        // A 的 close 在预算耗尽后以错误响应返回，而不是继续挂住。
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), a_client.read_line(&mut line))
            .await
            .expect("close must return within the budget")
            .expect("read close response");
        let close_resp: serde_json::Value =
            serde_json::from_str(line.trim()).expect("close response json");
        assert_eq!(close_resp["error"]["code"].as_i64(), Some(1005));
        assert!(
            close_resp["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("did not complete"),
            "timeout message must be user-facing: {close_resp}"
        );

        a_task.abort();
        b_task.abort();
    }

    /// 刷新收敛探针夹具：列表与写操作正常，探针阶段单窗详情挂起。
    struct HungProbeCompositor {
        windows: StdMutex<Vec<agent_shell_core::types::WindowInfo>>,
        stale_windows: StdMutex<Option<Vec<agent_shell_core::types::WindowInfo>>>,
        hang_info: AtomicBool,
        blocking_presence: AtomicBool,
        entered: Arc<tokio::sync::Notify>,
    }

    impl HungProbeCompositor {
        fn new() -> Self {
            Self {
                windows: StdMutex::new(vec![hung_window()]),
                stale_windows: StdMutex::new(None),
                hang_info: AtomicBool::new(false),
                blocking_presence: AtomicBool::new(false),
                entered: Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl agent_shell_core::component::DesktopComponent for HungProbeCompositor {
        fn name(&self) -> &'static str {
            "hung-probe"
        }

        fn component_type(&self) -> agent_shell_core::component::ComponentType {
            agent_shell_core::component::ComponentType::Compositor
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn health(&self) -> agent_shell_core::component::ComponentHealth {
            agent_shell_core::component::ComponentHealth::Healthy
        }
    }

    #[async_trait::async_trait]
    impl agent_shell_core::component::CompositorComponent for HungProbeCompositor {
        fn capabilities(&self) -> agent_shell_core::component::BackendCapabilities {
            agent_shell_core::component::BackendCapabilities::default()
        }

        async fn list_windows(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WindowInfo>> {
            if let Some(stale) = self.stale_windows.lock().unwrap().clone() {
                return Ok(stale);
            }
            Ok(self.windows.lock().unwrap().clone())
        }

        async fn get_active_window(
            &self,
        ) -> agent_shell_core::error::Result<Option<agent_shell_core::types::WindowInfo>> {
            Ok(None)
        }

        async fn focus_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn move_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            x: i32,
            y: i32,
        ) -> agent_shell_core::error::Result<()> {
            let mut windows = self.windows.lock().unwrap();
            if let Some(window) = windows.iter_mut().find(|w| w.id.native_id == id.native_id) {
                window.geometry.x = x;
                window.geometry.y = y;
                window.frame_geometry.x = x;
                window.frame_geometry.y = y;
            }
            Ok(())
        }

        async fn resize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
            _w: i32,
            _h: i32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn minimize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn unminimize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn maximize_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn close_window(
            &self,
            _id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn set_window_geometry(
            &self,
            _id: &agent_shell_core::types::WindowId,
            _geo: agent_shell_core::types::Rect,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn get_window_info(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<agent_shell_core::types::WindowInfo> {
            if self.hang_info.load(Ordering::SeqCst) {
                self.entered.notify_one();
                return std::future::pending::<
                    agent_shell_core::error::Result<agent_shell_core::types::WindowInfo>,
                >()
                .await;
            }
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.id.native_id == id.native_id)
                .cloned()
                .ok_or_else(|| {
                    agent_shell_core::error::AgentShellError::WindowNotFound(id.native_id.clone())
                })
        }

        async fn window_presence(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<Option<bool>> {
            if self.blocking_presence.load(Ordering::SeqCst) {
                self.entered.notify_one();
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(700)))
                    .await
                    .expect("blocking presence probe");
            }
            Ok(Some(
                self.windows
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|w| w.id.native_id == id.native_id),
            ))
        }

        async fn list_workspaces(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::WorkspaceInfo>> {
            Ok(Vec::new())
        }

        async fn activate_workspace(
            &self,
            _id: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn move_window_to_workspace(
            &self,
            _wid: &agent_shell_core::types::WindowId,
            _ws: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }

        async fn list_monitors(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::MonitorInfo>> {
            Ok(Vec::new())
        }

        async fn subscribe(
            &self,
        ) -> agent_shell_core::error::Result<Box<dyn agent_shell_core::event::EventStream>>
        {
            Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "fixture has no event stream".into(),
            ))
        }
    }

    /// 刷新探针挂住不得占住 daemon 串行化槽位：A 的 windows.list 在总预算内
    /// 返回已完成的快照，B 的后续连接随即命中同一份热缓存并立即应答。
    #[tokio::test]
    async fn hung_refresh_probe_does_not_block_later_requests() {
        let (mut daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon.window_refresh_probe_budget = Duration::from_millis(80);
        let comp = Arc::new(HungProbeCompositor::new());
        daemon.install_acceptance_compositor(
            comp.clone(),
            agent_shell_core::types::DesktopEnvironment::GNOME,
            event::EventSource::MutterExtension,
        );
        // 冷缓存完成一次真实写：写后覆盖层存在，首次列表刷新会触发单窗探针。
        daemon
            .window_op("w-1", agent_shell_rpc::WindowOpKind::Move, 10, 20, 0, 0)
            .await
            .expect("move");
        // 列表投影仍是写前几何：刷新需要单窗探针来收敛写后覆盖层。
        *comp.stale_windows.lock().unwrap() = Some(vec![hung_window()]);
        comp.hang_info.store(true, Ordering::SeqCst);
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        // 连接 A：列表成功但探针挂住，直到总预算耗尽才返回快照。
        let (a_server, a_client) = tokio::io::duplex(4096);
        let (a_reader, a_writer) = tokio::io::split(a_server);
        let a_daemon = Arc::clone(&daemon);
        let a_gate = gate.clone();
        let a_task = tokio::spawn(async move {
            serve_stream(
                &a_daemon,
                &a_gate,
                a_reader,
                Arc::new(Mutex::new(a_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut a_client = BufReader::new(a_client);
        a_client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"windows.list\"}\n")
            .await
            .expect("write list A");
        tokio::time::timeout(Duration::from_secs(2), comp.entered.notified())
            .await
            .expect("refresh probe must reach the hung backend");

        // 连接 B：A 仍占着状态锁时发起，等 A 在预算内释放后必须立即应答。
        let (b_server, b_client) = tokio::io::duplex(4096);
        let (b_reader, b_writer) = tokio::io::split(b_server);
        let b_daemon = Arc::clone(&daemon);
        let b_gate = gate.clone();
        let b_task = tokio::spawn(async move {
            serve_stream(
                &b_daemon,
                &b_gate,
                b_reader,
                Arc::new(Mutex::new(b_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut b_client = BufReader::new(b_client);
        b_client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"windows.list\"}\n")
            .await
            .expect("write list B");
        let b_started = Instant::now();
        let mut b_line = String::new();
        tokio::time::timeout(Duration::from_secs(2), b_client.read_line(&mut b_line))
            .await
            .expect("later connection must not be blocked by the hung probe")
            .expect("read list B");
        let b_resp: serde_json::Value =
            serde_json::from_str(b_line.trim()).expect("list B response");
        assert!(
            b_resp.get("error").is_none(),
            "later connection must succeed: {b_resp}"
        );
        assert_eq!(
            b_resp["result"]["windows"][0]["native_id"].as_str(),
            Some("w-1")
        );
        assert_eq!(
            b_resp["result"]["windows"][0]["x"].as_i64(),
            Some(0),
            "an unconfirmed refresh follows the observed list, not the write overlay: {b_resp}"
        );
        assert_eq!(
            b_resp["result"]["from_cache"].as_bool(),
            Some(true),
            "B must reuse the completed snapshot as a warm cache: {b_resp}"
        );
        assert!(
            b_started.elapsed() < Duration::from_secs(1),
            "B was blocked by the probe budget or a second probe: {:?}",
            b_started.elapsed()
        );

        // A 也必须返回可完成的快照，而不是超时错误。
        let mut a_line = String::new();
        tokio::time::timeout(Duration::from_secs(2), a_client.read_line(&mut a_line))
            .await
            .expect("A must return within its probe budget")
            .expect("read list A");
        let a_resp: serde_json::Value =
            serde_json::from_str(a_line.trim()).expect("list A response");
        assert!(
            a_resp.get("error").is_none(),
            "refresh must retain the completed snapshot: {a_resp}"
        );
        assert_eq!(
            a_resp["result"]["windows"][0]["native_id"].as_str(),
            Some("w-1")
        );
        assert_eq!(
            a_resp["result"]["windows"][0]["x"].as_i64(),
            Some(0),
            "an unconfirmed refresh follows the observed list, not the write overlay: {a_resp}"
        );
        assert_eq!(
            a_resp["result"]["from_cache"].as_bool(),
            Some(false),
            "A must be the real backend refresh: {a_resp}"
        );

        a_task.abort();
        b_task.abort();
    }

    /// 不回话的 a11y 组件：`a11y.query` 的遍历进入后挂住，直到预算耗尽。
    struct HungQueryA11y {
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl agent_shell_a11y::A11yOps for HungQueryA11y {
        async fn locate(
            &self,
            _target: &agent_shell_core::types::SemanticTarget,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_a11y::ElementNode>> {
            self.entered.notify_one();
            std::future::pending::<()>().await;
            Ok(Vec::new())
        }

        async fn locate_by_path(
            &self,
            _bus: Option<&str>,
            _path: &str,
        ) -> agent_shell_core::error::Result<agent_shell_a11y::ElementNode> {
            Err(agent_shell_core::error::AgentShellError::NotImplemented(
                "hung a11y".into(),
            ))
        }

        async fn click(
            &self,
            _element: &agent_shell_a11y::ElementNode,
            _pointer: &dyn agent_shell_a11y::PointerInput,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
    }

    /// 挂死的 a11y.query 不得扣住 daemon 的请求串行化槽位：查询在自身预算内
    /// 以错误回包，并发的后续请求必须在同一实例上拿到响应，而不是一起挂死。
    #[tokio::test]
    async fn hung_a11y_query_does_not_block_later_requests() {
        let (mut daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        daemon.a11y_query_budget = Duration::from_millis(50);
        let entered = Arc::new(tokio::sync::Notify::new());
        daemon.a11y = Some(Arc::new(HungQueryA11y {
            entered: Arc::clone(&entered),
        }) as Arc<dyn agent_shell_a11y::A11yOps>);
        daemon.install_acceptance_compositor(
            Arc::new(HungCloseCompositor {
                entered: Arc::new(tokio::sync::Notify::new()),
            }),
            agent_shell_core::types::DesktopEnvironment::GNOME,
            event::EventSource::MutterExtension,
        );
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        // 连接 A：a11y.query 进入遍历后挂住，直到预算耗尽才返回错误。
        let (a_server, a_client) = tokio::io::duplex(4096);
        let (a_reader, a_writer) = tokio::io::split(a_server);
        let a_daemon = Arc::clone(&daemon);
        let a_gate = gate.clone();
        let a_task = tokio::spawn(async move {
            serve_stream(
                &a_daemon,
                &a_gate,
                a_reader,
                Arc::new(Mutex::new(a_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut a_client = BufReader::new(a_client);
        a_client
            .get_mut()
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"a11y.query\",\
                  \"params\":{\"role\":\"pushButton\"}}\n",
            )
            .await
            .expect("write a11y.query request");
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("query must reach the AT-SPI traversal");

        // 连接 B：A 仍占用串行化槽位时发起，必须在预算耗尽后拿到响应。
        let (b_server, b_client) = tokio::io::duplex(4096);
        let (b_reader, b_writer) = tokio::io::split(b_server);
        let b_daemon = Arc::clone(&daemon);
        let b_gate = gate.clone();
        let b_task = tokio::spawn(async move {
            serve_stream(
                &b_daemon,
                &b_gate,
                b_reader,
                Arc::new(Mutex::new(b_writer)),
                None,
                None,
                false,
            )
            .await;
        });
        let mut b_client = BufReader::new(b_client);
        b_client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"windows.list\"}\n")
            .await
            .expect("write list request");
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), b_client.read_line(&mut line))
            .await
            .expect("a later request must not be blocked by the hung a11y.query")
            .expect("read list response");
        let list_resp: serde_json::Value =
            serde_json::from_str(line.trim()).expect("list response json");
        assert!(
            list_resp.get("error").is_none(),
            "later request must succeed: {list_resp}"
        );

        // A 的 a11y.query 在预算耗尽后以错误响应返回，而不是继续挂住。
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), a_client.read_line(&mut line))
            .await
            .expect("a11y.query must return within the budget")
            .expect("read query response");
        let query_resp: serde_json::Value =
            serde_json::from_str(line.trim()).expect("query response json");
        assert_eq!(
            query_resp["error"]["code"].as_i64(),
            Some(RpcErrorCode::BackendError as i64)
        );
        assert!(
            query_resp["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("did not complete"),
            "timeout message must be user-facing: {query_resp}"
        );

        a_task.abort();
        b_task.abort();
    }

    #[tokio::test]
    async fn bind_creates_owner_only_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        let _bound = bind_socket(&path).expect("bind on free path");
        let mode = std::fs::metadata(&path)
            .expect("socket metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "socket must be owner-only: {mode:o}");
    }

    #[tokio::test]
    async fn bind_refuses_live_endpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        let _live = bind_socket(&path).expect("first bind");
        let err = bind_socket(&path).expect_err("second daemon must not steal a live endpoint");
        assert!(
            err.contains("already listening") && err.contains(&path.display().to_string()),
            "error must name the live endpoint: {err}"
        );
    }

    #[tokio::test]
    async fn bind_reclaims_stale_socket_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        // 裸 listener（不经过守卫）：等价于被信号终止的 daemon——不跑析构，文件残留。
        drop(std::os::unix::net::UnixListener::bind(&path).expect("stale listener"));
        assert!(path.exists(), "stale socket file must remain after drop");
        // 并行测试可能在 close 后立刻 fork/exec 子进程，子进程短暂继承监听 fd，
        // 让 socket 仍可连接；重试到子进程 exec 关闭继承 fd 后再回收。
        let mut last = String::new();
        let mut bound = None;
        for _ in 0..100 {
            match bind_socket(&path) {
                Ok(value) => {
                    bound = Some(value);
                    break;
                }
                Err(err) if err.contains("already listening") => {
                    last = err;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!("stale socket reclaim failed: {err}"),
            }
        }
        assert!(
            bound.is_some(),
            "stale socket file must be reclaimed: {last}"
        );
    }

    /// 正常退出（守卫 Drop）回收绑定路径：同路径立刻可重新绑定，不依赖陈旧接管。
    #[tokio::test]
    async fn drop_unlinks_bound_socket_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        let bound = bind_socket(&path).expect("bind on free path");
        assert!(path.exists(), "endpoint must exist while bound");
        drop(bound);
        assert!(!path.exists(), "clean exit must unlink the bound path");
    }

    /// 路径已被新 daemon 重建时，旧守卫不得按路径盲删——身份（dev/ino）不符即放手。
    #[tokio::test]
    async fn drop_spares_socket_bound_by_another_daemon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        let old = bind_socket(&path).expect("bind old endpoint");
        std::fs::remove_file(&path).expect("remove old path");
        let _replacement = std::os::unix::net::UnixListener::bind(&path).expect("bind replacement");
        drop(old);
        assert!(
            path.exists(),
            "guard must not unlink a replacement endpoint"
        );
        std::os::unix::net::UnixStream::connect(&path).expect("replacement must stay reachable");
    }

    /// 路径已先被外部摘除时静默通过：析构期 panic 会把收尾变成 abort。
    #[tokio::test]
    async fn drop_tolerates_path_already_unlinked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell.sock");
        let bound = bind_socket(&path).expect("bind on free path");
        std::fs::remove_file(&path).expect("unlink path externally");
        drop(bound);
    }

    #[tokio::test]
    async fn bind_creates_missing_parent_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/agent-shell.sock");
        let _bound = bind_socket(&path).expect("bind with missing parent");
        assert!(path.exists());
    }

    #[tokio::test]
    async fn bind_refuses_regular_file_without_deleting_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("precious.txt");
        std::fs::write(&path, "user data").expect("write file");
        let err = bind_socket(&path).expect_err("must not delete a non-socket path");
        assert!(
            err.contains("regular file") && err.contains(&path.display().to_string()),
            "error must name the file and its type: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("file must survive"),
            "user data"
        );
    }

    #[tokio::test]
    async fn bind_refuses_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sock-dir");
        std::fs::create_dir(&path).expect("create dir");
        let err = bind_socket(&path).expect_err("must not bind over a directory");
        assert!(err.contains("directory"), "error must name the type: {err}");
        assert!(path.is_dir(), "directory must survive");
    }

    /// 空闲退出：无请求达超时且**没有客户端连着**才退；连接存续期间不退
    /// （`events subscribe` 这类长连接在两次事件之间不发请求）。
    #[test]
    fn idle_exit_requires_no_active_connection() {
        let timeout = Duration::from_secs(30);
        assert!(!should_exit(Duration::from_secs(29), timeout, 0));
        assert!(should_exit(timeout, timeout, 0));
        assert!(should_exit(Duration::from_secs(60), timeout, 0));
        assert!(
            !should_exit(Duration::from_secs(60), timeout, 1),
            "a connected client keeps the endpoint alive"
        );
    }

    #[test]
    fn connection_guard_counts_and_releases() {
        let counter = Arc::new(AtomicUsize::new(0));
        let first = ConnectionGuard::acquire(&counter);
        let second = ConnectionGuard::acquire(&counter);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        drop(second);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        drop(first);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    /// 活动时钟：touch 后空闲时长回零，未 touch 时单调增长。
    #[test]
    fn activity_clock_tracks_touches() {
        let clock = ActivityClock::new();
        std::thread::sleep(Duration::from_millis(20));
        assert!(clock.idle_for() >= Duration::from_millis(20));
        clock.touch();
        assert!(clock.idle_for() < Duration::from_millis(20));
    }

    /// 非 ping 方法走完整 dispatch 分支：响应携带业务结果，连接继续服务。
    #[tokio::test]
    async fn serve_stream_dispatches_business_requests_after_ping() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let resp = respond_once(
            daemon,
            gate,
            "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"daemon.status\"}\n",
        )
        .await;
        assert_eq!(resp.id, 9);
        let result = resp.result.expect("daemon.status result");
        assert_eq!(result["running"], true);
    }

    /// 同步探针卡在阻塞线程上时，刷新总截止到点必须释放状态锁：另一条连接
    /// 的请求不能跟着等满探针耗时，而要在自身预算内得到应答。
    #[tokio::test]
    async fn stalled_sync_probe_releases_state_lock_for_next_connection() {
        let (mut daemon, _sandbox) = TestDaemon::start(Duration::from_secs(10))
            .await
            .into_parts();
        daemon.window_refresh_probe_budget = Duration::from_millis(80);
        let comp = Arc::new(HungProbeCompositor::new());
        daemon.install_acceptance_compositor(
            comp.clone(),
            agent_shell_core::types::DesktopEnvironment::GNOME,
            event::EventSource::MutterExtension,
        );
        daemon
            .window_op("w-1", agent_shell_rpc::WindowOpKind::Move, 10, 20, 0, 0)
            .await
            .expect("move");
        *comp.stale_windows.lock().unwrap() = Some(vec![hung_window()]);
        comp.blocking_presence.store(true, Ordering::SeqCst);
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let (server_a, mut client_a) = tokio::io::duplex(8192);
        let (reader_a, writer_a) = tokio::io::split(server_a);
        let out_a = Arc::new(Mutex::new(writer_a));
        let serving_a = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader_a, out_a, None, None, false).await }
        });
        client_a
            .write_all(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"{}\"}}\n",
                    method::WINDOWS_LIST
                )
                .as_bytes(),
            )
            .await
            .expect("write refresh");
        tokio::time::timeout(Duration::from_millis(500), comp.entered.notified())
            .await
            .expect("refresh must enter the blocking presence probe");

        let (server_b, mut client_b) = tokio::io::duplex(8192);
        let (reader_b, writer_b) = tokio::io::split(server_b);
        let out_b = Arc::new(Mutex::new(writer_b));
        let serving_b = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader_b, out_b, None, None, false).await }
        });
        let started_b = Instant::now();
        client_b
            .write_all(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"{}\"}}\n",
                    method::WINDOWS_LIST
                )
                .as_bytes(),
            )
            .await
            .expect("write list B");
        let mut line_b = String::new();
        tokio::time::timeout(
            Duration::from_millis(450),
            BufReader::new(&mut client_b).read_line(&mut line_b),
        )
        .await
        .expect("second connection must be served while the sync probe is stalled")
        .expect("read list response");
        let resp_b = Response::from_line(&line_b).expect("list response");
        assert_eq!(resp_b.id, 4);
        assert!(resp_b.result.is_some());
        assert!(
            started_b.elapsed() < Duration::from_millis(450),
            "second connection waited for the stalled probe: {:?}",
            started_b.elapsed()
        );

        let mut line_a = String::new();
        tokio::time::timeout(
            Duration::from_millis(500),
            BufReader::new(&mut client_a).read_line(&mut line_a),
        )
        .await
        .expect("refresh must finish within its probe budget")
        .expect("read refresh response");
        let resp_a = Response::from_line(&line_a).expect("refresh response");
        assert_eq!(resp_a.id, 3);
        assert!(resp_a.result.is_some());

        drop(client_a);
        drop(client_b);
        serving_a.await.expect("connection a");
        serving_b.await.expect("connection b");
    }

    /// 解析失败回 id=0 的 ParseError，且连接继续处理后续合法请求。
    #[tokio::test]
    async fn serve_stream_returns_parse_error_and_keeps_connection() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, mut client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });

        client
            .write_all(b"not json\n")
            .await
            .expect("write bad line");
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("read parse error");
        let resp = Response::from_line(&line).expect("parse error response");
        assert_eq!(resp.id, 0, "unknown id must fall back to 0");
        assert_eq!(
            resp.error.expect("parse error").code,
            RpcErrorCode::ParseError as i32
        );

        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        line.clear();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("read ping after parse error");
        let resp = Response::from_line(&line).expect("ping response");
        assert_eq!(resp.id, 10);
        assert!(resp.result.is_some());

        drop(client);
        serving.await.expect("serve task");
    }

    /// 订阅转发：hub 事件序列化为 `events.notify` 通知，与响应共用 writer 行流。
    #[tokio::test]
    async fn serve_stream_forwards_subscription_events_as_notifications() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, mut client) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });

        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"events.subscribe\"}\n")
            .await
            .expect("write subscribe");
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("read subscribe response");
        let resp = Response::from_line(&line).expect("subscribe response");
        assert!(resp.result.expect("subscribe result")["subscriber_id"].is_string());

        // 给转发任务一个调度窗口后再发布事件。
        tokio::time::sleep(Duration::from_millis(20)).await;
        daemon
            .lock()
            .await
            .hub
            .publish(event::DesktopEvent::WindowClosed {
                id: agent_shell_core::types::WindowId {
                    native_id: "w-9".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                },
                source: event::EventSource::KWinWayland,
                occurred_at: Instant::now(),
            })
            .await;

        line.clear();
        tokio::time::timeout(
            Duration::from_secs(1),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("notification within budget")
        .expect("read notification");
        let notification: agent_shell_rpc::Notification =
            serde_json::from_str(&line).expect("notification json");
        assert_eq!(notification.method, agent_shell_rpc::method::EVENTS_NOTIFY);
        assert!(
            notification.params.get("WindowClosed").is_some(),
            "event payload must carry the variant: {}",
            notification.params
        );

        drop(client);
        serving.await.expect("serve task");
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "connection end must reclaim its subscription"
        );
    }

    /// stdio 形态的空闲退出：连接上无请求达 idle_timeout 即结束，不依赖 EOF。
    #[tokio::test]
    async fn serve_stream_exits_on_idle_timeout() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (server, _client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        tokio::time::timeout(
            Duration::from_secs(1),
            serve_stream(
                &daemon,
                &gate,
                reader,
                out,
                Some(Duration::from_millis(20)),
                None,
                false,
            ),
        )
        .await
        .expect("idle timeout must end the connection");
    }

    /// 常驻端点：接受一条真实 Unix socket 连接并应答，空闲后退出并回收路径。
    #[tokio::test]
    async fn serve_socket_serves_connection_then_unlinks_on_idle_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-test.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let serving = tokio::spawn(serve_socket(
            bound,
            daemon,
            Duration::from_millis(50),
            std::future::pending(),
        ));

        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect endpoint");
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(1),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("ping response within budget")
        .expect("read ping response");
        let resp = Response::from_line(&line).expect("ping response");
        assert_eq!(resp.id, 12);
        assert!(resp.result.is_some());

        drop(client);
        tokio::time::timeout(Duration::from_secs(3), serving)
            .await
            .expect("idle exit")
            .expect("serve task");
        assert!(
            !path.exists(),
            "BoundSocket drop must unlink the endpoint on idle exit"
        );
    }

    /// 停服请求与空闲退出共用同一收尾：请求就绪即退出并回收端点，不等空闲窗口、
    /// 也不等在连客户端自然断开（`systemctl --user stop` 不会给连接留时间）。
    #[tokio::test]
    async fn serve_socket_stop_request_unlinks_endpoint_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-stop.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(600))
            .await
            .into_parts();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(serve_socket(
            bound,
            daemon,
            Duration::from_secs(600),
            async move {
                let _ = stop_rx.await;
            },
        ));

        // 客户端连着、且请求已走过一轮分派（连接确实被 accept）也不得拖住停服。
        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect endpoint");
        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"daemon.ping\"}\n")
            .await
            .expect("write ping");
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(1),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("ping response within budget")
        .expect("read ping response");
        assert!(
            line.contains("\"result\""),
            "accepted connection must answer: {line}"
        );
        assert!(path.exists(), "endpoint must exist while serving");

        stop_tx.send(()).expect("request stop");
        tokio::time::timeout(Duration::from_secs(3), serving)
            .await
            .expect("stop must end serving without waiting for the idle window")
            .expect("serve task");
        assert!(
            !path.exists(),
            "BoundSocket drop must unlink the endpoint on a stop request"
        );
        drop(client);
    }

    /// 端点已绑定、装配未完成：停服放弃装配并按 dev/ino 回收端点，不等同步探测。
    ///
    /// 装配本身不响应信号（KDE Wayland 的 registry 往返没有超时）；先等装配完成再收
    /// 信号会撞上 systemd 的停服窗口，强杀后端点文件残留。
    #[tokio::test]
    async fn assembly_stop_request_reclaims_endpoint_without_waiting_for_connect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-assembling.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let assembling = tokio::spawn(assemble_serving(
            bound,
            std::future::pending::<Daemon>(),
            async move {
                let _ = stop_rx.await;
            },
        ));

        assert!(
            path.exists(),
            "endpoint must exist while assembly is unfinished"
        );
        stop_tx.send(()).expect("request stop");
        let outcome = tokio::time::timeout(Duration::from_secs(2), assembling)
            .await
            .expect("stop must abandon assembly without waiting for the probes")
            .expect("assembly task");
        assert!(outcome.is_none(), "stop must abandon assembly");
        assert!(
            !path.exists(),
            "endpoint must be reclaimed while assembly was unfinished"
        );
    }

    /// 停服不等执行中的请求归还状态锁：端点立即回收，收尾在预算内结束。
    ///
    /// 请求经真实 socket 连接进入分派并卡在后端（占着状态锁）——systemd 停服时最坏
    /// 的在途状态。无预算的收尾会一直等这把锁，进程与单实例锁滞留到强杀。
    #[tokio::test]
    async fn stop_request_is_not_blocked_by_an_in_flight_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-in-flight.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let (mut daemon, _sandbox) = TestDaemon::start(Duration::from_secs(600))
            .await
            .into_parts();
        // 在途请求远超停服收尾预算：模拟挂死的后端一直占着状态锁。
        daemon.window_op_budget = Duration::from_secs(600);
        let entered = Arc::new(tokio::sync::Notify::new());
        daemon.install_acceptance_compositor(
            Arc::new(HungCloseCompositor {
                entered: Arc::clone(&entered),
            }),
            agent_shell_core::types::DesktopEnvironment::GNOME,
            event::EventSource::MutterExtension,
        );
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(serve_socket(
            bound,
            daemon,
            Duration::from_secs(600),
            async move {
                let _ = stop_rx.await;
            },
        ));

        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect endpoint");
        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"windows.op\",\
                  \"params\":{\"op\":\"close\",\"target\":\"w-1\"}}\n",
            )
            .await
            .expect("write request");
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("request must reach the backend and hold the state lock");

        let started = Instant::now();
        stop_tx.send(()).expect("request stop");
        tokio::time::timeout(STOP_TEARDOWN_BUDGET + Duration::from_secs(2), serving)
            .await
            .expect("stop must not wait for the in-flight request")
            .expect("serve task");
        assert!(
            started.elapsed() < STOP_TEARDOWN_BUDGET + Duration::from_secs(2),
            "stop must finish within its teardown budget"
        );
        assert!(
            !path.exists(),
            "endpoint must be reclaimed while the request is still in flight"
        );
        drop(client);
    }

    /// 端点身份回收只在路径仍指向同一 inode 时动手：缺失的路径与后来者替换掉的
    /// 路径都不得回收（否则会摘掉新 daemon 的端点）。
    #[tokio::test]
    async fn endpoint_identity_reclaims_only_the_bound_inode() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 路径已不在：回收返回未执行，析构也不得因缺失路径报错。
        let missing = dir.path().join("agent-shell-missing.sock");
        let bound = bind_socket(&missing).expect("bind socket");
        let identity = bound.identity();
        std::fs::remove_file(&missing).expect("remove bound path");
        assert!(
            !identity.reclaim(),
            "reclaim must report a missing path as not reclaimed"
        );
        drop(bound);

        // 同名替换的 inode：身份不符，新文件必须保留。
        let replaced = dir.path().join("agent-shell-replaced.sock");
        let bound = bind_socket(&replaced).expect("bind socket");
        let identity = bound.identity();
        std::fs::remove_file(&replaced).expect("remove bound path");
        std::fs::write(&replaced, b"replacement").expect("write replacement");
        assert!(
            !identity.reclaim(),
            "reclaim must ignore a path re-created by another writer"
        );
        assert!(replaced.exists(), "the replacement file must survive");
    }

    /// 停服信号处置是进程级状态：会安装/恢复它的用例必须串行，避免互相把对方的
    /// 处理器换成默认处置。
    static SIGNAL_HANDLERS: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    /// 看门狗线程起不来时必须报错：没有线程消费停服管道就没有停服收尾，调用方据此
    /// 按启动错误退出，不占用端点继续服务。
    #[tokio::test]
    async fn watchdog_spawn_failure_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-no-watchdog.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let guard = SIGNAL_HANDLERS.lock().await;
        let signals = watch_stop_signals().expect("install stop signals");

        let outcome = signals.start_with(bound.identity(), |name, _body| {
            assert_eq!(name, "stop-watchdog");
            Err(std::io::Error::other("no thread slots"))
        });
        let err = match outcome {
            Err(e) => e,
            Ok(_) => panic!("spawn failure must be reported"),
        };
        assert!(
            err.contains("cannot start stop watchdog"),
            "error must name the watchdog: {err}"
        );

        // SAFETY: 只恢复本进程的信号处置、清掉自己保存的 fd。
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
        STOP_PIPE_WRITE.store(-1, Ordering::SeqCst);
        drop(guard);
        drop(bound);
    }

    /// 停服信号走自管道与看门狗线程：信号经处理器写进管道，看门狗把它变成异步侧
    /// 可等待的停服请求，收尾完成后不再兜底。
    #[tokio::test]
    async fn stop_signals_deliver_a_termination_request() {
        let _serial = SIGNAL_HANDLERS.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent-shell-signal.sock");
        let bound = bind_socket(&path).expect("bind socket");
        let signals = watch_stop_signals().expect("install stop signals");
        let mut stop = signals.start(bound.identity()).expect("start watchdog");
        // 断言失败时也让看门狗停止倒计时，否则它的超时兜底会结束整个测试进程。
        let _guard = FinishOnDrop(Arc::clone(&stop.done));

        // SAFETY: 处理器由本进程刚安装，只向自管道写一个字节。
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0, "raise SIGTERM");
        tokio::time::timeout(Duration::from_secs(5), stop.requested())
            .await
            .expect("stop request must reach the async side");
        stop.finish();

        // 恢复默认处置并取下写端，避免影响同进程的其它测试。
        // SAFETY: 只恢复本进程的信号处置、清掉自己保存的 fd。
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
        STOP_PIPE_WRITE.store(-1, Ordering::SeqCst);

        drop(bound);
        assert!(!path.exists(), "teardown must reclaim the endpoint");
    }

    /// [`stop_signals_deliver_a_termination_request`] 的收尾标记守卫。
    struct FinishOnDrop(Arc<AtomicBool>);

    impl Drop for FinishOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// AC-116：截图在等门户确认时不得占着 daemon 状态锁——另一条连接（另一个 CLI
    /// 命令）的 `daemon.status` 必须在自身预算内拿到应答（TSI-5272）。
    ///
    /// 断言走真实入口 `serve_stream` 与真实状态锁：截图等待若改回锁内 `dispatch`，
    /// 第二条连接会一直等到截图释放，本用例即失败。挂起点是单测夹具（按 `-f`
    /// 路径命中），生产构建没有这条接缝。
    #[tokio::test]
    async fn pending_screenshot_does_not_hold_the_state_lock() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let held_path = "/tmp/tsi-5282-pending-shot.png";
        let (mut entered, release, _guard) =
            crate::test_support::screenshot_hold::install(held_path);

        // 连接 A：发起截图，挂在门户确认等待上。
        let (client_a, server_a) = tokio::io::duplex(64 * 1024);
        let (read_a, write_a) = tokio::io::split(server_a);
        let out_a = Arc::new(Mutex::new(write_a));
        let serving_a = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, read_a, out_a, None, None, false).await }
        });
        let (mut read_a, mut write_a) = tokio::io::split(client_a);
        let shot = Request::new(
            1,
            agent_shell_rpc::method::SCREENSHOT_CAPTURE,
            json!({ "output_path": held_path, "wait_ms": agent_shell_rpc::MIN_CAPTURE_WAIT_MS }),
        );
        write_a
            .write_all(shot.to_line().as_bytes())
            .await
            .expect("write screenshot request");
        tokio::time::timeout(Duration::from_secs(2), entered.recv())
            .await
            .expect("screenshot handler must reach the pending state")
            .expect("hold point reported");

        // 连接 B：另一个 CLI 命令，必须在自身预算内拿到应答。
        let (client_b, server_b) = tokio::io::duplex(64 * 1024);
        let (read_b, write_b) = tokio::io::split(server_b);
        let out_b = Arc::new(Mutex::new(write_b));
        let serving_b = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, read_b, out_b, None, None, false).await }
        });
        let (read_b, mut write_b) = tokio::io::split(client_b);
        let mut lines_b = BufReader::new(read_b);
        write_b
            .write_all(
                Request::new(2, agent_shell_rpc::method::DAEMON_STATUS, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write status request");
        let mut line = String::new();
        tokio::time::timeout(Duration::from_millis(500), lines_b.read_line(&mut line))
            .await
            .expect("a pending screenshot must not hold the state lock")
            .expect("read status response");
        let resp = Response::from_line(&line).expect("status response");
        assert_eq!(resp.id, 2);
        assert_eq!(
            resp.result.and_then(|r| r.get("running").cloned()),
            Some(json!(true))
        );

        release.add_permits(1);
        line.clear();
        let mut lines_a = BufReader::new(&mut read_a);
        tokio::time::timeout(Duration::from_secs(2), lines_a.read_line(&mut line))
            .await
            .expect("released screenshot must answer")
            .expect("read screenshot response");
        let resp = Response::from_line(&line).expect("screenshot response");
        // 应答内容取决于宿主机是否有捕获后端（CI 有 Xvfb 时真能截屏，本地没有则
        // 报后端不可用）；本用例只断言它最终回到发起它的那条连接。
        assert_eq!(resp.id, 1);

        drop(write_a);
        drop(read_a);
        drop(write_b);
        drop(lines_b);
        tokio::time::timeout(Duration::from_secs(2), serving_a)
            .await
            .expect("serve_stream must drain long requests then return")
            .expect("serve task");
        tokio::time::timeout(Duration::from_secs(2), serving_b)
            .await
            .expect("probe connection must end")
            .expect("probe serve task");
    }

    /// C-162 第 6 条：读到 EOF 时服务立即停止分派、注销本连接全部订阅并关闭读写
    /// 两侧——同连接的截图还挂在门户确认等待上也一样，收尾不得等它完成。
    ///
    /// 请求与应答走两条独立管道：客户端只丢发送方向仍能读；服务端若把关闭写侧排
    /// 在截图之后，这里的 `read_line` 就看不到 EOF（旧实现卡在 2s 预算上）。
    #[tokio::test]
    async fn eof_closes_both_sides_without_waiting_for_a_screenshot() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let held_path = "/tmp/tsi-5282-eof-shot.png";
        let (mut entered, release, _guard) =
            crate::test_support::screenshot_hold::install(held_path);

        let (mut write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, responses) = tokio::io::duplex(64 * 1024);
        let out = Arc::new(Mutex::new(server_write));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, server_read, out, None, None, false).await }
        });
        let mut lines = BufReader::new(responses);

        write
            .write_all(
                Request::new(1, agent_shell_rpc::method::EVENTS_SUBSCRIBE, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write subscribe");
        let mut line = String::new();
        lines
            .read_line(&mut line)
            .await
            .expect("read subscribe response");
        assert!(
            Response::from_line(&line)
                .expect("subscribe response")
                .result
                .is_some(),
            "subscribe must be accepted"
        );
        assert_eq!(daemon.lock().await.hub.subscriber_count(), 1);

        let shot = Request::new(
            2,
            agent_shell_rpc::method::SCREENSHOT_CAPTURE,
            json!({
                "output_path": held_path,
                "wait_ms": agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
            }),
        );
        write
            .write_all(shot.to_line().as_bytes())
            .await
            .expect("write screenshot");
        tokio::time::timeout(Duration::from_secs(2), entered.recv())
            .await
            .expect("screenshot handler must reach the pending state")
            .expect("hold point reported");

        // 只关发送方向：读循环收到 EOF，截图仍挂在确认等待上、从未放行。
        drop(write);

        // 有界返回：旧实现要等截图写完应答（此处永远等不到）才释放连接。
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("EOF must end the connection while the screenshot is still held")
            .expect("serve task");

        // 服务端关闭写侧：客户端读侧立即读到 EOF，而不是一条迟到的截图应答。
        let mut tail = String::new();
        let read = tokio::time::timeout(Duration::from_secs(2), lines.read_line(&mut tail))
            .await
            .expect("server must close its write side promptly")
            .expect("read eof");
        assert_eq!(
            read, 0,
            "connection write side must be closed; tail: {tail:?}"
        );
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "EOF must unregister the connection's subscriptions before the screenshot is released"
        );

        // 截图从未放行：收尾确实没有等它。这里放行只为释放夹具里的等待许可。
        release.add_permits(1);
    }

    /// 分段写入的请求跨过一次空闲计时：前缀不得被丢弃，应答仍以原 id 返回。
    ///
    /// 空闲期限会先取消一次读，半条帧已经进流；没有连接级缓冲就会把后半段当作
    /// 一条新请求（id 0 的 ParseError），原请求永远拿不到应答。
    #[tokio::test]
    async fn idle_timeout_keeps_a_partial_request_frame() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let held_path = "/tmp/tsi-5282-split-shot.png";
        let (mut entered, release, _guard) =
            crate::test_support::screenshot_hold::install(held_path);

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(server_write));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move {
                serve_stream(
                    &daemon,
                    &gate,
                    server_read,
                    out,
                    Some(Duration::from_millis(50)),
                    None,
                    false,
                )
                .await
            }
        });
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read);

        write
            .write_all(
                Request::new(
                    1,
                    agent_shell_rpc::method::SCREENSHOT_CAPTURE,
                    json!({
                        "output_path": held_path,
                        "wait_ms": agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                    }),
                )
                .to_line()
                .as_bytes(),
            )
            .await
            .expect("write screenshot");
        tokio::time::timeout(Duration::from_secs(2), entered.recv())
            .await
            .expect("screenshot handler must reach the pending state")
            .expect("hold point reported");

        // 一条状态请求分两次写，中间跨过空闲期限。
        let request = Request::new(2, agent_shell_rpc::method::DAEMON_STATUS, json!({})).to_line();
        let bytes = request.as_bytes();
        let split = bytes.len() / 2;
        write
            .write_all(&bytes[..split])
            .await
            .expect("write request prefix");
        tokio::time::sleep(Duration::from_millis(150)).await;
        write
            .write_all(&bytes[split..])
            .await
            .expect("write request remainder");

        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), lines.read_line(&mut line))
            .await
            .expect("a split request must still be answered")
            .expect("read status response");
        let resp = Response::from_line(&line).expect("status response");
        assert_eq!(
            resp.id, 2,
            "the prefix must not be split off as its own frame"
        );
        assert_eq!(
            resp.result.and_then(|r| r.get("running").cloned()),
            Some(json!(true))
        );

        release.add_permits(1);
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), lines.read_line(&mut line))
            .await
            .expect("released screenshot must answer")
            .expect("read screenshot response");
        assert_eq!(
            Response::from_line(&line).expect("screenshot response").id,
            1
        );
        drop(write);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("serve_stream must return")
            .expect("serve task");
    }

    /// 只有半条帧、没有在途请求：对端停发后空闲期限照样结束连接（半帧不再延长寿命）。
    #[tokio::test]
    async fn partial_frame_without_inflight_work_exits_on_idle() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move {
                serve_stream(
                    &daemon,
                    &gate,
                    reader,
                    out,
                    Some(Duration::from_millis(30)),
                    None,
                    false,
                )
                .await
            }
        });
        let (read, mut write) = tokio::io::split(client);
        write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1")
            .await
            .expect("write half a frame");

        tokio::time::timeout(Duration::from_secs(1), serving)
            .await
            .expect("a stalled partial frame must not keep the connection alive")
            .expect("serve task");
        drop(write);
        drop(read);
    }

    /// 非法 UTF-8 不得被替换成 U+FFFD 后送进分派：按解析失败回 ParseError。
    ///
    /// 除一个 0xff 字节外其余都是合法 JSON——lossy 替换后它会是一个能分派成功
    /// 的 `daemon.status` 请求，正是要避免的那条路径。
    #[tokio::test]
    async fn invalid_utf8_request_is_answered_with_a_parse_error() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let out = Arc::new(Mutex::new(writer));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, reader, out, None, None, false).await }
        });
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read);

        write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"daemon.status\",\"params\":{\"x\":\"\xff\"}}\n",
            )
            .await
            .expect("write invalid utf-8");
        let mut line = String::new();
        lines
            .read_line(&mut line)
            .await
            .expect("read response for the invalid frame");
        let resp = Response::from_line(&line).expect("parse error response");
        assert_eq!(resp.id, 0, "an unparsable frame answers with id 0");
        assert_eq!(
            resp.error.expect("parse error").code,
            RpcErrorCode::ParseError as i32
        );

        // 连接仍可用：随后一条合法请求按自己的 id 应答。
        write
            .write_all(
                Request::new(2, agent_shell_rpc::method::DAEMON_STATUS, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write status request");
        line.clear();
        lines
            .read_line(&mut line)
            .await
            .expect("read status response");
        assert_eq!(Response::from_line(&line).expect("status response").id, 2);

        drop(write);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("serve_stream must end")
            .expect("serve task");
    }

    /// 写半：第一条应答正常写出（并 flush），之后写入一律 BrokenPipe——模拟
    /// 「对端只关接收方向，读方向仍开着」。
    struct WriteFailsAfterFirstResponse<W> {
        inner: W,
        flushed: bool,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for WriteFailsAfterFirstResponse<W> {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            if this.flushed {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "peer closed its read side",
                )));
            }
            std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let result = std::pin::Pin::new(&mut this.inner).poll_flush(cx);
            if matches!(result, std::task::Poll::Ready(Ok(()))) {
                this.flushed = true;
            }
            result
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }
    }

    /// C-162 第 6 条：**截图应答**写失败是连接级收尾，不是单条请求的局部失败。
    /// 这里一条截图已挂在门户确认等待上（从未放行），另一条截图的应答写失败
    /// （writer 第一次 flush 之后一律 BrokenPipe）必须让整条连接立即结束：注销
    /// 全部订阅、关闭读写两侧，且不得等挂起的那条截图。
    ///
    /// 旧实现 `await` 全部在途截图任务，本用例在 2s 预算上超时。
    #[tokio::test]
    async fn screenshot_write_failure_closes_connection_without_waiting_for_pending_screenshot() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        let held_path = "/tmp/tsi-5282-writefail-shot.png";
        let (mut entered, release, _guard) =
            crate::test_support::screenshot_hold::install(held_path);

        // 请求与应答走两条独立管道：客户端能保持发送方向开启、同时观察读侧 EOF。
        let (mut write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, responses) = tokio::io::duplex(64 * 1024);
        let out = Arc::new(Mutex::new(WriteFailsAfterFirstResponse {
            inner: server_write,
            flushed: false,
        }));
        let serving = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, server_read, out, None, None, false).await }
        });
        let mut lines = BufReader::new(responses);

        // 订阅应答是第一次写出（正常 flush），此后 writer 一律写失败。
        write
            .write_all(
                Request::new(1, agent_shell_rpc::method::EVENTS_SUBSCRIBE, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write subscribe");
        let mut line = String::new();
        lines
            .read_line(&mut line)
            .await
            .expect("read subscribe response");
        assert!(
            Response::from_line(&line)
                .expect("subscribe response")
                .result
                .is_some(),
            "subscribe must be accepted"
        );
        assert_eq!(daemon.lock().await.hub.subscriber_count(), 1);

        // 第一条截图：挂在门户确认等待上，始终不放行。
        write
            .write_all(
                Request::new(
                    2,
                    agent_shell_rpc::method::SCREENSHOT_CAPTURE,
                    json!({
                        "output_path": held_path,
                        "wait_ms": agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                    }),
                )
                .to_line()
                .as_bytes(),
            )
            .await
            .expect("write pending screenshot");
        tokio::time::timeout(Duration::from_secs(2), entered.recv())
            .await
            .expect("screenshot handler must reach the pending state")
            .expect("hold point reported");

        // 第二条截图不挂起：它很快进入应答写出，而 writer 已进入失败态。
        write
            .write_all(
                Request::new(
                    3,
                    agent_shell_rpc::method::SCREENSHOT_CAPTURE,
                    json!({
                        "output_path": "/tmp/tsi-5282-writefail-plain.png",
                        "wait_ms": agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                    }),
                )
                .to_line()
                .as_bytes(),
            )
            .await
            .expect("write failing screenshot");

        // 有界返回：旧实现会等挂起的截图任务，永远等不到。
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("a failed screenshot response write must close the connection without waiting")
            .expect("serve task");

        // 服务端关闭写侧：客户端读侧立即读到 EOF。
        let mut tail = String::new();
        let read = tokio::time::timeout(Duration::from_secs(2), lines.read_line(&mut tail))
            .await
            .expect("server must close its write side promptly")
            .expect("read eof");
        assert_eq!(
            read, 0,
            "connection write side must be closed; tail: {tail:?}"
        );
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "a failed screenshot response write must unregister this connection's subscriptions"
        );

        // 发送方向仍开着（本用例从未关它）：写失败后送来的请求不能再登记订阅。
        let _ = write
            .write_all(
                Request::new(4, agent_shell_rpc::method::EVENTS_SUBSCRIBE, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "requests sent after the write failure must not register subscriptions"
        );
        drop(write);

        // 挂起的截图从未放行：收尾确实没有等它。放行只为消费夹具里的等待许可。
        release.add_permits(1);
    }

    /// C-162 第 6 条：事件转发的写失败同样是连接级收尾——整条连接结束、全部订阅
    /// 注销；客户端发送方向保持开启（读循环本在等下一行），必须被写失败唤醒。
    /// 另一条健康连接不受影响：仍能登记订阅、保持表项并收到后续事件。
    ///
    /// 旧实现只摘掉转发任务自己的订阅，读循环与 `serve_stream` 都不结束，本用例
    /// 在 2s 预算上超时；且旧实现没有关闭写侧。
    #[tokio::test]
    async fn event_write_failure_closes_the_connection_and_spares_other_connections() {
        let (daemon, _sandbox) = TestDaemon::start(Duration::from_secs(1)).await.into_parts();
        let gate = Gate::new(&daemon.security, &daemon.caller_id);
        let daemon = Arc::new(Mutex::new(daemon));

        // 连接 A：订阅应答正常写出，之后 writer 一律失败——事件转发写出即失败。
        let (mut write_a, read_a_server) = tokio::io::duplex(64 * 1024);
        let (write_a_server, responses_a) = tokio::io::duplex(64 * 1024);
        let out_a = Arc::new(Mutex::new(WriteFailsAfterFirstResponse {
            inner: write_a_server,
            flushed: false,
        }));
        let serving_a = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, read_a_server, out_a, None, None, false).await }
        });
        let mut lines_a = BufReader::new(responses_a);

        write_a
            .write_all(
                Request::new(1, agent_shell_rpc::method::EVENTS_SUBSCRIBE, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write subscribe on A");
        let mut line = String::new();
        lines_a
            .read_line(&mut line)
            .await
            .expect("read subscribe response on A");
        assert!(
            Response::from_line(&line)
                .expect("subscribe response")
                .result
                .is_some(),
            "subscribe on A must be accepted"
        );
        assert_eq!(daemon.lock().await.hub.subscriber_count(), 1);

        // A 的发送方向保持开启（`write_a` 不 drop）：读循环看不到 EOF，只能由
        // 事件转发的写失败按连接级收尾唤醒。
        tokio::time::sleep(Duration::from_millis(20)).await;
        daemon
            .lock()
            .await
            .hub
            .publish(event::DesktopEvent::WindowClosed {
                id: agent_shell_core::types::WindowId {
                    native_id: "w-evict".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                },
                source: event::EventSource::KWinWayland,
                occurred_at: Instant::now(),
            })
            .await;

        // 整条连接结束：旧实现读循环仍卡在等下一行，`serving_a` 不返回。
        tokio::time::timeout(Duration::from_secs(2), serving_a)
            .await
            .expect("an event write failure must end the whole connection")
            .expect("serve task A");

        // 写侧关闭：客户端读侧立即 EOF。
        let mut tail = String::new();
        let read = tokio::time::timeout(Duration::from_secs(2), lines_a.read_line(&mut tail))
            .await
            .expect("server must close A's write side promptly")
            .expect("read eof on A");
        assert_eq!(read, 0, "A's write side must be closed; tail: {tail:?}");
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "an event write failure must unregister every subscription of that connection"
        );

        // 连接 B（健康）：仍可登记并保持订阅，且能收到后续事件。
        let (mut write_b, read_b_server) = tokio::io::duplex(64 * 1024);
        let (write_b_server, responses_b) = tokio::io::duplex(64 * 1024);
        let out_b = Arc::new(Mutex::new(write_b_server));
        let serving_b = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let gate = gate.clone();
            async move { serve_stream(&daemon, &gate, read_b_server, out_b, None, None, false).await }
        });
        let mut lines_b = BufReader::new(responses_b);

        write_b
            .write_all(
                Request::new(1, agent_shell_rpc::method::EVENTS_SUBSCRIBE, json!({}))
                    .to_line()
                    .as_bytes(),
            )
            .await
            .expect("write subscribe on B");
        line.clear();
        lines_b
            .read_line(&mut line)
            .await
            .expect("read subscribe response on B");
        assert!(
            Response::from_line(&line)
                .expect("subscribe response")
                .result
                .is_some(),
            "subscribe on the healthy connection must still be accepted"
        );
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            1,
            "the healthy connection's subscription must be registered"
        );

        tokio::time::sleep(Duration::from_millis(20)).await;
        daemon
            .lock()
            .await
            .hub
            .publish(event::DesktopEvent::WindowClosed {
                id: agent_shell_core::types::WindowId {
                    native_id: "w-healthy".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                },
                source: event::EventSource::KWinWayland,
                occurred_at: Instant::now(),
            })
            .await;
        line.clear();
        tokio::time::timeout(
            Duration::from_secs(1),
            BufReader::new(&mut lines_b).read_line(&mut line),
        )
        .await
        .expect("the healthy connection must receive events within budget")
        .expect("read notification on B");
        let notification: agent_shell_rpc::Notification =
            serde_json::from_str(&line).expect("notification json on B");
        assert_eq!(
            notification.method,
            agent_shell_rpc::method::EVENTS_NOTIFY,
            "the event must arrive on the healthy connection"
        );
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            1,
            "the healthy connection must keep its subscription"
        );

        drop(write_b);
        drop(lines_b);
        drop(write_a);
        tokio::time::timeout(Duration::from_secs(2), serving_b)
            .await
            .expect("healthy connection must end on EOF")
            .expect("serve task B");
        assert_eq!(
            daemon.lock().await.hub.subscriber_count(),
            0,
            "ending the healthy connection reclaims its subscription"
        );
    }
}
