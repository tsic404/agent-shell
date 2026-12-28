//! CLI → daemon JSON-RPC 客户端（§22.2 D1）。
//!
//! CLI 是瞬态无状态进程，不直连任何系统服务（D-Bus/Wayland/X11/portal/
//! AT-SPI）。本模块负责：
//! 1. daemon 连接获取——显式端点（`--socket`/`AGENT_SHELL_SOCKET`，直连已运行
//!    daemon 的 unix socket）优先，否则 fork/exec `agent-shell-daemon` 子进程并
//!    经 stdio 通信（自动激活语义，§22.2 激活策略）；
//! 2. 请求/响应往返（行分隔 JSON-RPC 2.0）；
//! 3. 错误码 → CLI 退出码映射。

use agent_shell_rpc::{method, Request, Response};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

/// 结构化调用错误：RPC 错误携带 code，便于调用方按退出码分派
/// （如 mount 的 polkit 拒绝 → exit 2，其余 → exit 1）。
#[derive(Debug)]
pub enum CallError {
    /// JSON-RPC 错误响应（code + message）。
    Rpc { code: i32, message: String },
    /// 传输/协议错误（无 RPC code）。
    Other(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Rpc { code, message } => write!(f, "rpc error {code}: {message}"),
            CallError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl From<String> for CallError {
    fn from(msg: String) -> Self {
        CallError::Other(msg)
    }
}

/// 连接提前关闭错误前缀——`read_line` 收到 EOF（daemon 在写出响应前退出）
/// 时返回。CLI 侧 `--retry` 重建连接重试，`subscribe` 据此判定流结束。
const CLOSED_EARLY: &str = "daemon closed connection before responding";

/// 连接重建后的短退避（毫秒）。portal/DBus 会话就绪竞态通常在百毫秒级
/// 恢复（§19 短退避）。
const RETRY_BACKOFF_MS: u64 = 150;

/// 默认入口探测随包常驻端点的连接上限。端点不可达/无监听时在这段时间内
/// 回退瞬态，不把常驻端点故障拖成命令超时。
const RESIDENT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// 连上之后的应答判定上限：一次 `daemon.ping` 往返。只连上不算可用——
/// 监听方不读不应答时，业务请求会被拖到整条命令预算耗尽。
const RESIDENT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// C-154：单条命令默认超时 5 秒。等待类命令另有 15s 预算，由命令实现
/// 自行轮询；超出该预算的 rootd 长操作显式覆盖。
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// 接入端点的结果：不可达可回退瞬态；对端凭据不可接受必须报错。
enum SocketConnectError {
    Unreachable(String),
    Rejected(String),
}

impl SocketConnectError {
    fn into_message(self) -> String {
        match self {
            Self::Unreachable(message) | Self::Rejected(message) => message,
        }
    }
}

/// daemon stderr 尾部保留上限（字节）。排空任务只保留最近输出、超出丢弃
/// 最旧字节，防止长时间会话（`events subscribe` / RUST_LOG=debug）缓冲
/// 无限增长；64KB 足以容纳锁竞争/启动失败的末行诊断。
const STDERR_TAIL_CAP: usize = 64 * 1024;

/// daemon stderr 尾部缓冲：后台任务持续排空管道，避免 64KB 管道缓冲写满
/// 后 daemon 同步写阻塞停摆；连接提前关闭时取尾部透传根因。
struct StderrTail {
    buf: Mutex<VecDeque<u8>>,
    done: Notify,
}

/// 把 daemon stderr 交给后台排空任务：逐块读入、仅保留最近
/// [`STDERR_TAIL_CAP`] 字节，stderr EOF（daemon 退出）时发 `done` 通知。
/// 任务随 daemon 退出自然结束，无需显式取消。
fn spawn_stderr_drain(mut stderr: tokio::process::ChildStderr) -> Arc<StderrTail> {
    let tail = Arc::new(StderrTail {
        buf: Mutex::new(VecDeque::with_capacity(STDERR_TAIL_CAP)),
        done: Notify::new(),
    });
    let shared = Arc::clone(&tail);
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break, // EOF/读错误 → daemon 已退出
                Ok(n) => {
                    let mut buf = shared.buf.lock();
                    buf.extend(&chunk[..n]);
                    if buf.len() > STDERR_TAIL_CAP {
                        let excess = buf.len() - STDERR_TAIL_CAP;
                        buf.drain(..excess);
                    }
                }
            }
        }
        // `notify_one`（非 `notify_waiters`）——无 waiter 时存一个 permit，
        // 保证 drain_stderr 在任务先完成时仍能立即拿到通知，不会挂死。
        shared.done.notify_one();
    });
    tail
}

/// 一个 daemon 连接上的客户端会话。
pub struct DaemonClient {
    /// spawn 形态的子进程句柄；显式端点形态为 None（daemon 不由本进程拉起）。
    child: Option<tokio::process::Child>,
    stdin: Box<dyn AsyncWrite + Unpin + Send>,
    reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    /// daemon stderr 尾部缓冲（后台任务持续排空，见 [`spawn_stderr_drain`]）；
    /// 连接提前关闭时取尾部透传诊断。显式端点形态无 stderr 管道 → None。
    stderr_tail: Option<Arc<StderrTail>>,
    next_id: u64,
    /// 「连接提前关闭」时的重建重试次数（`--retry N` 注入）。
    retries: u32,
    /// 显式端点（`--socket`/`AGENT_SHELL_SOCKET`）；None = spawn 瞬态 daemon。
    socket: Option<PathBuf>,
    /// 单次 RPC 预算（C-154）；命令可在建连后按类别覆盖。
    call_timeout: Duration,
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            // CLI 瞬态退出即断开；daemon（若为拉起的调试实例）随 stdin EOF 退出，
            // 常驻形态由 systemd 管理，此处 kill 兜底防孤儿。
            let _ = c.start_kill();
        }
    }
}

impl DaemonClient {
    /// 建立到 daemon 的连接并配置「连接提前关闭」时的重建重试次数。
    ///
    /// `socket` 为显式端点（`--socket`/`AGENT_SHELL_SOCKET`）：直连已运行的
    /// daemon，不 spawn、不碰单实例锁；None 走 spawn 瞬态 daemon 的默认路径。
    pub async fn connect_with_retries(retries: u32, socket: Option<&Path>) -> Result<Self, String> {
        match socket {
            Some(path) => Self::connect_socket(path, retries).await,
            None => Self::connect_default(retries).await,
        }
    }

    /// 默认入口：随包常驻端点可应答时复用它；不可达/不应答时派生瞬态服务
    /// （C-101 / ADR-017）。对端凭据不可接受是硬错误，不回退——回退会把命令
    /// 负载交给冒充端点的人。
    ///
    /// 「可应答」是一次短超时的 `daemon.ping` 往返，不是「连得上」：同 uid
    /// 的监听方可能接受连接却从不读写。ping 在 daemon 侧不取状态锁，长命令
    /// 占锁期间仍立即应答，因此正常繁忙不会被误判为不可用。
    async fn connect_default(retries: u32) -> Result<Self, String> {
        if let Some(path) = agent_shell_rpc::endpoint::resident_socket_path() {
            match tokio::time::timeout(
                RESIDENT_CONNECT_TIMEOUT,
                Self::connect_socket_checked(&path, retries),
            )
            .await
            {
                Ok(Ok(mut client)) => {
                    if client.probe(RESIDENT_PROBE_TIMEOUT).await.is_ok() {
                        return Ok(client);
                    }
                }
                Ok(Err(SocketConnectError::Rejected(message))) => return Err(message),
                Ok(Err(SocketConnectError::Unreachable(_))) | Err(_) => {}
            }
        }
        Self::connect_spawned(retries).await
    }

    /// 常驻端点的可应答判定：一次短超时、无副作用的 `daemon.ping` 往返。
    ///
    /// 只核对响应 id，不解读内容——任何匹配 id 的响应（包括旧版 daemon 对
    /// 未知方法回的 MethodNotFound）都证明对端在读在写。
    async fn probe(&mut self, timeout: Duration) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::without_params(id, method::DAEMON_PING);
        self.stdin
            .write_all(request.to_line().as_bytes())
            .await
            .map_err(|e| format!("daemon probe write: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("daemon probe flush: {e}"))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout_at(deadline, self.reader.read_line(&mut line))
                .await
                .map_err(|_| "daemon probe: no response within the readiness budget".to_string())?
                .map_err(|e| format!("daemon probe read: {e}"))?;
            if n == 0 {
                return Err("daemon probe: connection closed before responding".into());
            }
            if line.trim().is_empty() {
                continue;
            }
            let response = Response::from_line(&line).map_err(|e| format!("daemon probe: {e}"))?;
            if response.id == id {
                return Ok(());
            }
        }
    }

    /// 直连显式端点（unix socket）。连接失败不回退 spawn：用户点了具体端点，
    /// 回退会把「端点没起来」伪装成「命令成功」。
    ///
    /// 连上后校验对端 uid：路径落在共享目录（`/tmp` 等）时可被同机他人抢占，
    /// 不校验就把整条命令的负载（含 `secret set` 的值）发给对方进程。
    async fn connect_socket(path: &Path, retries: u32) -> Result<Self, String> {
        Self::connect_socket_checked(path, retries)
            .await
            .map_err(SocketConnectError::into_message)
    }

    async fn connect_socket_checked(path: &Path, retries: u32) -> Result<Self, SocketConnectError> {
        let stream = tokio::net::UnixStream::connect(path).await.map_err(|e| {
            SocketConnectError::Unreachable(format!(
                "cannot connect to daemon socket {}: {e} (start the daemon with \
                 `agent-shell-daemon --socket {} --lock-path $XDG_RUNTIME_DIR/agent-shell-qa.lock` \
                 — or `--no-lock` — since the default session lock may be held by a resident \
                 daemon; keep both paths under a user-private directory (not /tmp); drop \
                 --socket/AGENT_SHELL_SOCKET to auto-spawn a transient daemon)",
                path.display(),
                path.display()
            ))
        })?;
        let peer = stream.peer_cred().map_err(|e| {
            SocketConnectError::Rejected(format!(
                "cannot read peer credentials of {}: {e}",
                path.display()
            ))
        })?;
        agent_shell_rpc::endpoint::verify_peer_uid(
            path,
            peer.uid(),
            agent_shell_rpc::endpoint::current_uid(),
        )
        .map_err(SocketConnectError::Rejected)?;
        let (read, write) = stream.into_split();
        Ok(Self {
            child: None,
            stdin: Box::new(write),
            reader: BufReader::new(Box::new(read)),
            stderr_tail: None,
            next_id: 1,
            retries,
            socket: Some(path.to_path_buf()),
            call_timeout: DEFAULT_COMMAND_TIMEOUT,
        })
    }

    /// 自动激活：spawn 瞬态 daemon 子进程（stdio 管道承载 JSON-RPC）。
    /// D-Bus/systemd activation 形态由 unit 层提供同名二进制；CLI 统一
    /// 走 spawn 路径保证行为一致（首次查询 ~100ms 启动延迟可接受）。
    async fn connect_spawned(retries: u32) -> Result<Self, String> {
        let exe = find_daemon_binary()?;
        let mut child = tokio::process::Command::new(&exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn {exe}: {e}"))?;
        let stdin = child.stdin.take().ok_or("daemon child has no stdin")?;
        let stdout = child.stdout.take().ok_or("daemon child has no stdout")?;
        let stderr_tail = child.stderr.take().map(spawn_stderr_drain);
        Ok(Self {
            child: Some(child),
            stdin: Box::new(stdin),
            reader: BufReader::new(Box::new(stdout)),
            stderr_tail,
            next_id: 1,
            retries,
            socket: None,
            call_timeout: DEFAULT_COMMAND_TIMEOUT,
        })
    }

    /// 读取一行原始消息（响应与通知共享同一 stdio 行流）。
    async fn read_line(&mut self) -> Result<String, String> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("daemon read: {e}"))?;
        if n == 0 {
            // 透传 daemon stderr 诊断：`.stderr(piped())` 下锁竞争
            // `daemon already running`、portal 会话失败等早期退出根因原样可见，
            // 而非只报通用「connection closed before responding」。
            let diag = self.drain_stderr().await;
            let mut msg = format!("{CLOSED_EARLY} ({})", self.closed_early_hint());
            if !diag.is_empty() {
                msg.push_str(&format!(" [daemon: {diag}]"));
            }
            return Err(msg);
        }
        // 半截响应：完整 JSON-RPC 行必以 `\n` 结尾（`to_line` 追加），读到 EOF
        // 仍无换行说明 daemon 在写完一行前退出——归入传输层错误供 `--retry`
        // 重建连接重试。
        if !line.ends_with('\n') {
            return Err("daemon read: truncated response (EOF before newline)".into());
        }
        Ok(line)
    }

    /// 连接提前关闭的排障提示：spawn 形态指向锁竞争/会话权限，端点形态指向
    /// 端点自身已退出（daemon 由用户启动，CLI 侧无 stderr 管道可诊断）。
    fn closed_early_hint(&self) -> String {
        match self.socket.as_deref() {
            Some(path) => format!(
                "hint: daemon on {} exited — check it is still running (idle timeout?)",
                path.display()
            ),
            None => "hint: daemon exited early — possible portal/DBus session-permission \
                     failure or concurrent daemon startup; use --retry N or ensure an active \
                     graphical login session"
                .to_string(),
        }
    }

    /// 取 daemon 退出前的 stderr 尾部诊断（去首尾空白）。等待后台排空任务
    /// 读到 EOF 后读取，保证 stdout EOF 观察到时最后字节已落入缓冲；
    /// `notify_one` 无 waiter 时存 permit，任务先完成也不丢通知。`take()`
    /// 保证幂等。
    async fn drain_stderr(&mut self) -> String {
        let Some(tail) = self.stderr_tail.take() else {
            return String::new();
        };
        tail.done.notified().await;
        let mut buf = tail.buf.lock();
        let s = String::from_utf8_lossy(buf.make_contiguous())
            .trim()
            .to_string();
        buf.clear();
        s
    }

    /// 单次请求往返，带「连接提前关闭」重建重试（§19 短退避）。
    ///
    /// daemon 可能在写出响应前退出（单实例锁竞争、portal GetSession 失败
    /// 提前退出等）——此时按 `--retry N` 重建连接重试，避免偶发误报为
    /// 「产品无响应」。仅传输层「提前关闭」触发重试；RPC 错误（有 code）
    /// 与参数错误不重试。
    pub async fn call_rpc(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let timeout = self.call_timeout;
        let mut attempt: u32 = 0;
        loop {
            match tokio::time::timeout(timeout, self.call_rpc_once(method, params.clone())).await {
                // 超时后不再重试：请求可能仍在 daemon 内执行，重发会放大副作用。
                Err(_) => {
                    return Err(CallError::Other(format!(
                        "daemon call `{method}` timed out after {}s (no response; \
                         command budget exhausted)",
                        timeout.as_secs()
                    )))
                }
                Ok(Ok(v)) => return Ok(v),
                Ok(Err(CallError::Other(msg)))
                    if is_transport_error(&msg) && attempt < self.retries =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(RETRY_BACKOFF_MS)).await;
                    let retries = self.retries;
                    let socket = self.socket.clone();
                    *self = Self::connect_with_retries(retries, socket.as_deref()).await?;
                    self.call_timeout = timeout;
                }
                Ok(Err(e)) => return Err(e),
            }
        }
    }

    /// 覆盖本命令的单次 RPC 预算。仅命令分派层按 C-154 的类别设置。
    pub fn set_call_timeout(&mut self, timeout: Duration) {
        self.call_timeout = timeout;
    }

    /// 单次请求往返（不重试）。响应与 `events.notify` 通知共享行流，通知无
    /// `id`——读到通知即跳过，直到拿到匹配本请求 id 的响应。
    async fn call_rpc_once(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = if params.is_null() {
            Request::without_params(id, method)
        } else {
            Request::new(id, method, params)
        };
        self.stdin
            .write_all(req.to_line().as_bytes())
            .await
            .map_err(|e| format!("daemon write: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("daemon flush: {e}"))?;

        loop {
            let line = self.read_line().await?;
            let msg: Value =
                serde_json::from_str(&line).map_err(|e| format!("bad message: {e}"))?;
            if msg.get("id").is_none() {
                // 通知（events.notify）不归属本请求。
                continue;
            }
            let resp = Response::from_line(&line)?;
            if resp.id != id {
                return Err(CallError::Other(format!(
                    "response id mismatch: got {} want {}",
                    resp.id, id
                )));
            }
            match (resp.result, resp.error) {
                (Some(v), None) => return Ok(v),
                (None, Some(err)) => {
                    return Err(CallError::Rpc {
                        code: err.code,
                        message: err.message,
                    })
                }
                _ => {
                    return Err(CallError::Other(
                        "malformed response: neither result nor error".into(),
                    ))
                }
            }
        }
    }

    /// 单次请求往返（字符串错误，兼容既有调用方）。
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call_rpc(method, params)
            .await
            .map_err(|e| e.to_string())
    }

    /// 无参调用。
    pub async fn call0(&mut self, method_name: &str) -> Result<Value, String> {
        self.call(method_name, Value::Null).await
    }

    /// 订阅事件流：发送 `events.subscribe` 后持续读取，直到连接关闭。
    ///
    /// `subscriber_id` 响应打印一次；此后每条 `events.notify` 通知以
    /// pretty JSON 打印到 stdout，与普通查询命令的单行输出互不干扰。
    ///
    /// 订阅响应收到后的 EOF 是正常流结束（daemon 退出或空闲超时）→ exit 0；
    /// 响应收到前的 EOF 是 daemon 启动失败（锁竞争等），错误含 `[daemon: …]`
    /// 诊断，返回 Err 非零退出。真实 I/O 错误亦返回 Err。
    pub async fn subscribe(&mut self, filter: Option<String>) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let params = filter
            .map(|f| json!({ "filter": f }))
            .unwrap_or(Value::Null);
        let req = if params.is_null() {
            Request::without_params(id, method::EVENTS_SUBSCRIBE)
        } else {
            Request::new(id, method::EVENTS_SUBSCRIBE, params)
        };
        self.stdin
            .write_all(req.to_line().as_bytes())
            .await
            .map_err(|e| format!("daemon write: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("daemon flush: {e}"))?;
        let mut subscribed = false;
        loop {
            let line = match self.read_line().await {
                Ok(l) => l,
                // 订阅响应已收到后的 EOF 是正常流结束；未收到即 daemon 启动
                // 失败，错误含 `[daemon: …]` 诊断，须上抛非零退出（审查 #2）。
                Err(e) if is_closed_early(&e) && subscribed => {
                    eprintln!("event stream ended");
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            match msg.get("id") {
                Some(vid) => {
                    if vid.as_u64() == Some(id) {
                        subscribed = true;
                        let resp = Response::from_line(&line)?;
                        match (resp.result, resp.error) {
                            (Some(r), None) => {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&r).unwrap_or_default()
                                );
                            }
                            (None, Some(err)) => {
                                return Err(format!("rpc error {}: {}", err.code, err.message))
                            }
                            _ => return Err("malformed response: neither result nor error".into()),
                        }
                    }
                }
                None => {
                    // 事件通知：打印后继续等待下一条。
                    println!("{}", serde_json::to_string_pretty(&msg).unwrap_or_default());
                }
            }
        }
    }
}

/// 传输层「连接提前关闭（EOF）」判定——`read_line` 收到 EOF（daemon 干净退出）。
/// `subscribe` 据此判定事件流正常结束（exit 0）；其余传输错误（broken pipe /
/// 读 I/O 错误）走 [`is_transport_error`] 归入 `--retry` 重试判定。
fn is_closed_early(msg: &str) -> bool {
    msg.contains(CLOSED_EARLY)
}

/// 传输层错误判定——daemon 连接在请求往返期间断开，均可重建连接重试：
/// - 写侧/读侧 pipe 错误（`daemon write:` / `daemon flush:` / `daemon read:`）；
/// - 读侧 EOF（`is_closed_early`）。
///
/// 与 RPC 错误（有 code）及协议错误（解析失败 / 响应 id 不符 / malformed）
/// 区分——后者不重建连接重试。
fn is_transport_error(msg: &str) -> bool {
    msg.starts_with("daemon write:")
        || msg.starts_with("daemon flush:")
        || msg.starts_with("daemon read:")
        || is_closed_early(msg)
}

/// 定位 daemon 二进制（委托 agent-shell-rpc::daemon_bin）。
///
/// workspace target 目录用 `CARGO_MANIFEST_DIR` 拼绝对路径，不依赖 CWD。
fn find_daemon_binary() -> Result<String, String> {
    // cli/ 上一级是 workspace 根，target/ 在根下。
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("CARGO_MANIFEST_DIR has no parent");
    let target_debug = workspace_root.join("target/debug");
    let target_release = workspace_root.join("target/release");
    agent_shell_rpc::daemon_bin::find_daemon_binary(&[
        &target_debug.to_string_lossy(),
        &target_release.to_string_lossy(),
    ])
}
// ───────────────────────── 高层操作封装 ─────────────────────────

impl DaemonClient {
    pub async fn doctor(&mut self) -> Result<agent_shell_rpc::DoctorResult, String> {
        let v = self.call0(method::DOCTOR).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn info(&mut self) -> Result<agent_shell_rpc::InfoResult, String> {
        let v = self.call0(method::INFO).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn extension_status(&mut self) -> Result<agent_shell_rpc::ExtensionStatus, String> {
        let v = self.call0(method::EXTENSION_STATUS).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn extension_install(&mut self) -> Result<agent_shell_rpc::ExtensionStatus, String> {
        let v = self.call0(method::EXTENSION_INSTALL).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn extension_enable(&mut self) -> Result<agent_shell_rpc::ExtensionStatus, String> {
        let v = self.call0(method::EXTENSION_ENABLE).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn extension_uninstall(
        &mut self,
    ) -> Result<agent_shell_rpc::ExtensionStatus, String> {
        let v = self.call0(method::EXTENSION_UNINSTALL).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn windows_list(
        &mut self,
        filter: Option<String>,
        match_mode: Option<&str>,
    ) -> Result<(Vec<agent_shell_rpc::WindowEntry>, bool), String> {
        let mut params = serde_json::Map::new();
        if let Some(f) = filter {
            params.insert("filter".into(), json!(f));
        }
        if let Some(m) = match_mode {
            params.insert("match".into(), json!(m));
        }
        let params = if params.is_empty() {
            Value::Null
        } else {
            Value::Object(params)
        };
        let v = self.call(method::WINDOWS_LIST, params).await?;
        #[derive(serde::Deserialize)]
        struct W {
            windows: Vec<agent_shell_rpc::WindowEntry>,
            from_cache: bool,
        }
        let w: W = serde_json::from_value(v).map_err(|e| e.to_string())?;
        Ok((w.windows, w.from_cache))
    }

    pub async fn window_info(&mut self, target: &str) -> Result<Value, String> {
        self.call(method::WINDOW_INFO, json!({ "target": target }))
            .await
    }

    /// 窗口目标解析在 CLI 完成（纯文本逻辑），native_id 经 RPC 提交。
    ///
    /// 返回解析出的 native_id 列表供 resolve_target 匹配后选择。
    pub async fn window_op(
        &mut self,
        op: agent_shell_rpc::WindowOpKind,
        native_id: &str,
        geo: [i32; 4],
    ) -> Result<(), String> {
        self.call(
            method::WINDOW_OP,
            json!({
                "op": op,
                "target": native_id,
                "x": geo[0], "y": geo[1], "width": geo[2], "height": geo[3],
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn workspaces_list(
        &mut self,
    ) -> Result<Vec<agent_shell_rpc::WorkspaceEntry>, String> {
        let v = self.call0(method::WORKSPACES_LIST).await?;
        #[derive(serde::Deserialize)]
        struct W {
            workspaces: Vec<agent_shell_rpc::WorkspaceEntry>,
        }
        let w: W = serde_json::from_value(v).map_err(|e| e.to_string())?;
        Ok(w.workspaces)
    }

    pub async fn workspace_switch(&mut self, id: &str) -> Result<(), String> {
        self.call(method::WORKSPACE_SWITCH, json!({ "id": id }))
            .await
            .map(|_| ())
    }

    /// 注入输入，返回实际生效的后端名（daemon 回传）。
    ///
    /// 保留 RPC code 供命令层把「授权待确认/被拒」（1004）映射为退出码 2
    /// （C-003：输入无候选成功注入而授权仍待确认）。
    pub async fn input(
        &mut self,
        kind: agent_shell_rpc::InputKind,
        payload: Value,
    ) -> Result<String, CallError> {
        let v = self
            .call_rpc(
                method::INPUT_SEND,
                json!({ "kind": kind, "payload": payload }),
            )
            .await?;
        // 老 daemon（无 backend 字段）不应让新 CLI 报错：缺字段回退 "unknown"。
        Ok(v.get("backend")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    pub async fn screenshot(
        &mut self,
        window: Option<String>,
        area: Option<[i32; 4]>,
        output_path: &str,
        wait_ms: u64,
    ) -> Result<agent_shell_rpc::CaptureResult, String> {
        let v = self
            .call(
                method::SCREENSHOT_CAPTURE,
                json!({
                    "window": window,
                    "area": area,
                    "output_path": output_path,
                    "wait_ms": wait_ms,
                }),
            )
            .await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn a11y_status(&mut self) -> Result<agent_shell_rpc::A11yStatusResult, String> {
        let v = self.call0(method::A11Y_STATUS).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn a11y_query(
        &mut self,
        role: Option<String>,
        name: Option<String>,
        all: bool,
    ) -> Result<agent_shell_rpc::A11yQueryResult, String> {
        let v = self
            .call(
                method::A11Y_QUERY,
                a11y_query_params(role.as_deref(), name.as_deref(), all),
            )
            .await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    pub async fn a11y_action(&mut self, bus: Option<&str>, path: &str) -> Result<(), String> {
        let mut params = serde_json::Map::new();
        params.insert("path".into(), json!(path));
        if let Some(b) = bus {
            params.insert("bus".into(), json!(b));
        }
        self.call(method::A11Y_ACTION, Value::Object(params))
            .await
            .map(|_| ())
    }
}

/// `a11y.query` 参数构造：`None` 条件省略该键，而非序列化为 JSON `null`；
/// `all=true` 显式插入 `"all": true`，`all=false` 保持省略键约定。
///
/// daemon 侧把缺省键与 `null` 值均视为「未提供」，但 CLI 省略键更忠实于
/// 「单条件查询」语义，且不依赖双方对 null 解释的一致性。
fn a11y_query_params(role: Option<&str>, name: Option<&str>, all: bool) -> Value {
    let mut params = serde_json::Map::new();
    if let Some(r) = role {
        params.insert("role".into(), json!(r));
    }
    if let Some(n) = name {
        params.insert("name".into(), json!(n));
    }
    if all {
        params.insert("all".into(), json!(true));
    }
    Value::Object(params)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 端点不可达时给的补救命令必须可执行：带 `--lock-path`（默认会话锁可能被
    /// 常驻 daemon 持有，照旧提示 `--socket` 会立刻撞 `daemon already running`）。
    #[tokio::test]
    async fn connect_socket_hint_mentions_lock_override() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.sock");
        let err = match DaemonClient::connect_with_retries(0, Some(&missing)).await {
            Ok(_) => panic!("missing endpoint must fail"),
            Err(e) => e,
        };
        assert!(
            err.contains("--lock-path") && err.contains("--no-lock"),
            "hint must carry a runnable daemon command: {err}"
        );
        assert!(
            err.contains("XDG_RUNTIME_DIR") && err.contains("user-private"),
            "hint must steer to a user-private directory (shared /tmp can be hijacked): {err}"
        );
    }

    /// 测试用客户端：把子进程的 stdio 管道包成 spawn 形态会话。
    fn client_from_child(mut child: tokio::process::Child) -> DaemonClient {
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take();
        DaemonClient {
            child: Some(child),
            stdin: Box::new(stdin),
            reader: BufReader::new(Box::new(stdout)),
            stderr_tail: stderr.map(spawn_stderr_drain),
            next_id: 1,
            retries: 0,
            socket: None,
            call_timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    /// 测试用 daemon 替身：`sh -c <script>`，stdio 走管道。
    fn spawn_script(script: &str) -> DaemonClient {
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        client_from_child(child)
    }

    /// CLI 注入的 target 目录用 CARGO_MANIFEST_DIR 拼绝对路径——CWD 无关。
    /// 验证候选目录列表中包含基于 CARGO_MANIFEST_DIR 的 target/debug 与
    /// target/release 绝对路径。
    #[test]
    fn target_dirs_are_absolute_via_cargo_manifest_dir() {
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("CARGO_MANIFEST_DIR has no parent");
        let dbg = workspace_root.join("target/debug");
        let rel = workspace_root.join("target/release");
        let dirs = agent_shell_rpc::daemon_bin::candidate_dirs(&[
            &dbg.to_string_lossy(),
            &rel.to_string_lossy(),
        ]);
        assert!(!dirs.is_empty(), "candidate_dirs must not be empty");
        assert!(
            dirs.iter().any(|d| d == &*dbg.to_string_lossy()),
            "target/debug (absolute) must be a candidate: {dirs:?}"
        );
        assert!(
            dirs.iter().any(|d| d == &*rel.to_string_lossy()),
            "target/release (absolute) must be a candidate: {dirs:?}"
        );
    }

    /// `a11y.query` 单条件调用：未提供的条件必须省略键，
    /// 而非序列化为 JSON `null`。
    #[test]
    fn a11y_query_params_omits_none_keys() {
        let v = a11y_query_params(Some("pushButton"), None, false);
        let obj = v.as_object().expect("params must be object");
        assert_eq!(obj.get("role").and_then(|v| v.as_str()), Some("pushButton"));
        assert!(!obj.contains_key("name"), "None name must be omitted");

        let v = a11y_query_params(None, Some("foo"), false);
        let obj = v.as_object().expect("params must be object");
        assert_eq!(obj.get("name").and_then(|v| v.as_str()), Some("foo"));
        assert!(!obj.contains_key("role"), "None role must be omitted");
    }

    /// `all=true` 显式插入 `"all": true`；`all=false` 保持省略键约定。
    #[test]
    fn a11y_query_params_all_includes_flag() {
        let v = a11y_query_params(None, None, true);
        let obj = v.as_object().expect("params must be object");
        assert_eq!(obj.get("all").and_then(|v| v.as_bool()), Some(true));

        let v = a11y_query_params(None, None, false);
        let obj = v.as_object().expect("params must be object");
        assert!(!obj.contains_key("all"), "all=false must be omitted");
    }

    /// `is_closed_early` 只命中读侧 EOF（daemon 干净退出）；`subscribe` 据此
    /// 判流结束，不把 broken pipe 误判为流结束。
    #[test]
    fn is_closed_early_matches_only_eof() {
        assert!(is_closed_early(
            "daemon closed connection before responding (hint: ...)"
        ));
        assert!(!is_closed_early("daemon write: broken pipe"));
        assert!(!is_closed_early("rpc error 1002: backend unavailable"));
        assert!(!is_closed_early(""));
    }

    /// `is_transport_error` 必须命中写侧/读侧 pipe 传输错误与 EOF——daemon 在
    /// 请求期间退出时三者同属可重建连接重试的失败模式，
    /// 不得命中协议错误（响应 id 不符 / 解析失败）。
    #[test]
    fn is_transport_error_matches_pipe_failures_not_protocol() {
        assert!(is_transport_error(
            "daemon write: broken pipe (os error 32)"
        ));
        assert!(is_transport_error("daemon flush: broken pipe"));
        assert!(is_transport_error("daemon read: broken pipe"));
        // 半截响应：daemon 写出半行后退出（EOF 无换行）→ read_line 归一为
        // 传输层错误，`--retry` 必须命中。
        assert!(is_transport_error(
            "daemon read: truncated response (EOF before newline)"
        ));
        assert!(is_transport_error(
            "daemon closed connection before responding (hint: ...)"
        ));
        assert!(!is_transport_error("response id mismatch: got 1 want 2"));
        assert!(!is_transport_error("bad message: expected value"));
        assert!(!is_transport_error("rpc error 1002: backend unavailable"));
    }

    /// daemon 在写出响应前退出（锁竞争 `daemon already running` 等）时，
    /// `read_line` 必须把排空的 daemon stderr 拼进错误信息——根因对用户可见，
    /// 而非只剩通用 `connection closed before responding`。
    #[tokio::test]
    async fn read_line_surfaces_daemon_stderr_on_early_exit() {
        let mut client = spawn_script("echo 'error: daemon already running' >&2");
        let err = client.read_line().await.unwrap_err();
        assert!(err.contains(CLOSED_EARLY), "must be closed-early: {err}");
        assert!(
            err.contains("error: daemon already running"),
            "must surface daemon stderr: {err}"
        );
    }

    /// `subscribe` 在收到订阅响应前 daemon 即退出（锁竞争启动失败）时，
    /// 必须把含 `[daemon: …]` 诊断的错误上抛为 Err（非零退出），而非吞掉
    /// 伪装成「event stream ended」成功。
    #[tokio::test]
    async fn subscribe_surfaces_daemon_stderr_when_exits_before_response() {
        let mut client = spawn_script("read _line; echo 'error: daemon already running' >&2");
        let err = client.subscribe(None).await.unwrap_err();
        assert!(
            err.contains("error: daemon already running"),
            "must surface daemon stderr in subscribe: {err}"
        );
    }

    /// `subscribe` 在收到订阅响应后的 EOF 是正常流结束（daemon 空闲退出），
    /// 仍返回 Ok（exit 0），不因 stderr 透传改动而误判为失败。
    #[tokio::test]
    async fn subscribe_treats_post_response_eof_as_clean_end() {
        let mut client = spawn_script(
            "read _line; printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"subscriber_id\":\"s1\"}}'",
        );
        client
            .subscribe(None)
            .await
            .expect("clean stream end must be Ok");
    }

    /// C-154：daemon 不回应时，CLI 必须在 5s 预算内返回可读错误，而不是
    /// 等待外部 `timeout` 杀死进程。
    #[tokio::test]
    async fn call_rpc_times_out_with_readable_error() {
        let mut client = spawn_script("sleep 60");
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(
            DEFAULT_COMMAND_TIMEOUT + Duration::from_secs(1),
            client.call_rpc(method::DOCTOR, Value::Null),
        )
        .await
        .expect("call_rpc must enforce the 5s default budget")
        .expect_err("an unresponsive daemon must fail");
        assert!(
            started.elapsed() < DEFAULT_COMMAND_TIMEOUT + Duration::from_secs(1),
            "call_rpc exceeded the configured budget: {:?}",
            started.elapsed()
        );
        let message = err.to_string();
        assert!(
            message.contains("doctor") && message.contains("timed out after 5s"),
            "timeout must be readable and name the command: {message}"
        );
    }

    // ───────── 进程内假 daemon：往返/协议/订阅/重试 ─────────
    use agent_shell_rpc::RpcErrorCode;

    use super::fake_daemon::{FakeDaemon, FakeReply};

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_skips_notifications_and_returns_matching_result() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Raw(
                "{\"jsonrpc\":\"2.0\",\"method\":\"events.notify\",\"params\":{\"x\":1}}\n\
                 {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n"
                    .into(),
            )
        });
        let mut c = d.client().await;
        let v = match c.call_rpc(method::DOCTOR, Value::Null).await {
            Ok(v) => v,
            Err(_) => panic!("call_rpc must succeed"),
        };
        assert_eq!(v, json!({ "ok": true }));
        assert_eq!(d.methods(), vec![method::DOCTOR]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_maps_error_payload_to_rpc_error_with_code() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Err(RpcErrorCode::BackendError as i32, "rootd: boom")
        });
        let mut c = d.client().await;
        let err = match c
            .call_rpc(method::HOSTNAME_SET, json!({ "hostname": "h" }))
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("daemon error must surface"),
        };
        match &err {
            CallError::Rpc { code, message } => {
                assert_eq!(*code, RpcErrorCode::BackendError as i32);
                assert_eq!(message, "rootd: boom");
            }
            CallError::Other(m) => panic!("expected Rpc error, got {m}"),
        }
        assert_eq!(err.to_string(), "rpc error 1005: rootd: boom");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_rejects_mismatched_response_id() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Raw("{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}\n".into())
        });
        let mut c = d.client().await;
        let e = c.call0(method::DOCTOR).await.unwrap_err();
        assert!(e.contains("response id mismatch: got 99 want 1"), "{e}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_rejects_malformed_response_and_non_json_line() {
        let d = FakeDaemon::new(|_, _| FakeReply::Raw("{\"jsonrpc\":\"2.0\",\"id\":1}\n".into()));
        let mut c = d.client().await;
        assert_eq!(
            c.call0(method::DOCTOR).await.unwrap_err(),
            "malformed response: neither result nor error"
        );

        let d = FakeDaemon::new(|_, _| FakeReply::Raw("not json\n".into()));
        let mut c = d.client().await;
        let e = c.call0(method::DOCTOR).await.unwrap_err();
        assert!(e.starts_with("bad message:"), "{e}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_reports_truncated_response() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::RawThenClose("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}".into())
        });
        let mut c = d.client().await;
        let e = c.call0(method::DOCTOR).await.unwrap_err();
        assert_eq!(e, "daemon read: truncated response (EOF before newline)");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_reconnects_and_retries_after_early_close() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&attempts);
        let d = FakeDaemon::new(move |_, _| {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                FakeReply::Close
            } else {
                FakeReply::Ok(json!({ "recovered": true }))
            }
        });
        let mut c = DaemonClient::connect_with_retries(1, Some(d.path()))
            .await
            .expect("connect");

        let v = match c.call_rpc(method::DOCTOR, Value::Null).await {
            Ok(v) => v,
            Err(_) => panic!("retry must recover"),
        };
        assert_eq!(v, json!({ "recovered": true }));
        assert_eq!(d.requests().len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_rpc_without_retries_reports_closed_socket_endpoint() {
        let d = FakeDaemon::new(|_, _| FakeReply::Close);
        let mut c = d.client().await;
        let e = c.call0(method::DOCTOR).await.unwrap_err();
        assert!(e.contains(CLOSED_EARLY), "{e}");
        assert!(
            e.contains("hint: daemon on") && e.contains(&d.path().display().to_string()),
            "socket form must name the endpoint: {e}"
        );
        assert_eq!(d.requests().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subscribe_sends_filter_and_stops_on_post_response_eof() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::RawThenClose(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"subscriber_id\":\"s1\"}}\n\
                 {\"jsonrpc\":\"2.0\",\"method\":\"events.notify\",\"params\":{\"event\":\"WindowOpened\"}}\n"
                    .into(),
            )
        });
        let mut c = d.client().await;
        c.subscribe(Some("window".into())).await.expect("clean end");
        assert_eq!(
            d.requests(),
            vec![(
                method::EVENTS_SUBSCRIBE.to_string(),
                json!({ "filter": "window" })
            )]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subscribe_surfaces_rpc_error_response() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Err(RpcErrorCode::BackendUnavailable as i32, "no compositor")
        });
        let mut c = d.client().await;
        let e = c.subscribe(None).await.unwrap_err();
        assert_eq!(e, "rpc error 1002: no compositor");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subscribe_rejects_malformed_subscription_response() {
        let d = FakeDaemon::new(|_, _| FakeReply::Raw("{\"jsonrpc\":\"2.0\",\"id\":1}\n".into()));
        let mut c = d.client().await;
        let e = c.subscribe(None).await.unwrap_err();
        assert_eq!(e, "malformed response: neither result nor error");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subscribe_ignores_non_json_lines_until_eof() {
        let d = FakeDaemon::new(|_, _| FakeReply::RawThenClose("not json\n".into()));
        let mut c = d.client().await;
        let e = c.subscribe(None).await.unwrap_err();
        assert!(e.contains(CLOSED_EARLY), "{e}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_skips_blank_and_unrelated_ids() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Raw(
                "\n{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\
                 {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n"
                    .into(),
            )
        });
        let mut c = d.client().await;
        assert_eq!(c.probe(Duration::from_secs(1)).await, Ok(()));
        assert_eq!(d.methods(), vec![method::DAEMON_PING]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_times_out_without_response() {
        let d = FakeDaemon::new(|_, _| FakeReply::Raw(String::new()));
        let mut c = d.client().await;
        let e = c.probe(Duration::from_millis(50)).await.unwrap_err();
        assert!(e.contains("no response within the readiness budget"), "{e}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_reports_connection_closed_before_response() {
        let d = FakeDaemon::new(|_, _| FakeReply::Close);
        let mut c = d.client().await;
        let e = c.probe(Duration::from_secs(1)).await.unwrap_err();
        assert!(e.contains("connection closed before responding"), "{e}");
    }

    // ───────── 高层操作封装的参数形状与反序列化 ─────────

    #[tokio::test(flavor = "current_thread")]
    async fn doctor_and_info_parse_daemon_payloads() {
        let d = FakeDaemon::new(|m, _| match m {
            method::DOCTOR => FakeReply::Ok(json!({ "lines": ["ok"], "healthy": true })),
            method::INFO => FakeReply::Ok(json!({
                "detection": "KDE (wayland)",
                "backend": "mutter",
                "capabilities": [["window_management", "enabled"]],
            })),
            _ => FakeReply::Err(RpcErrorCode::MethodNotFound as i32, "unexpected"),
        });
        let mut c = d.client().await;
        let r = c.doctor().await.expect("doctor");
        assert!(r.healthy);
        assert_eq!(r.lines, vec!["ok"]);
        let i = c.info().await.expect("info");
        assert_eq!(i.backend.as_deref(), Some("mutter"));
        assert_eq!(
            i.capabilities,
            vec![(
                "window_management".into(),
                agent_shell_rpc::CapabilityStatus::Enabled
            )]
        );
        assert_eq!(d.methods(), vec![method::DOCTOR, method::INFO]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn extension_wrappers_parse_status_payloads() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Ok(json!({
                "id": "agent-shell-bridge@tsic.top",
                "installed": true,
                "enabled": true,
                "dir": null,
                "note": null,
            }))
        });
        let mut c = d.client().await;
        for r in [
            c.extension_status().await,
            c.extension_install().await,
            c.extension_enable().await,
            c.extension_uninstall().await,
        ] {
            let s = r.expect("extension status");
            assert!(s.installed && s.enabled);
        }
        assert_eq!(
            d.methods(),
            vec![
                method::EXTENSION_STATUS,
                method::EXTENSION_INSTALL,
                method::EXTENSION_ENABLE,
                method::EXTENSION_UNINSTALL,
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windows_list_omits_absent_filters_and_parses_entries() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Ok(json!({
                "windows": [{
                    "native_id": "w1",
                    "title": "Editor",
                    "app_id": "org.kde.kate",
                    "pid": 7,
                }],
                "from_cache": true,
            }))
        });
        let mut c = d.client().await;
        let (wins, cache) = c.windows_list(None, None).await.expect("list");
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].native_id, "w1");
        assert_eq!(wins[0].window_type, None);
        assert!(cache);
        c.windows_list(Some("Edit".into()), Some("exact"))
            .await
            .expect("filtered list");
        let reqs = d.requests();
        assert_eq!(reqs[0].1, Value::Null);
        assert_eq!(reqs[1].1, json!({ "filter": "Edit", "match": "exact" }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn window_info_and_op_send_target_and_geometry() {
        let d = FakeDaemon::new(|m, _| match m {
            method::WINDOW_INFO => FakeReply::Ok(json!({ "native_id": "w1" })),
            method::WINDOW_OP => FakeReply::Ok(json!({})),
            _ => FakeReply::Err(RpcErrorCode::MethodNotFound as i32, "unexpected"),
        });
        let mut c = d.client().await;
        assert_eq!(
            c.window_info("w1").await.expect("info"),
            json!({ "native_id": "w1" })
        );
        c.window_op(agent_shell_rpc::WindowOpKind::Move, "w1", [1, 2, 3, 4])
            .await
            .expect("op");
        let reqs = d.requests();
        assert_eq!(
            reqs[0],
            (method::WINDOW_INFO.to_string(), json!({ "target": "w1" }))
        );
        assert_eq!(
            reqs[1],
            (
                method::WINDOW_OP.to_string(),
                json!({ "op": "move", "target": "w1", "x": 1, "y": 2, "width": 3, "height": 4 })
            )
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workspaces_list_and_switch_round_trip() {
        let d = FakeDaemon::new(|m, _| match m {
            method::WORKSPACES_LIST => FakeReply::Ok(json!({
                "workspaces": [{"id": "wid", "name": "Desk", "number": 1, "is_active": true}],
            })),
            method::WORKSPACE_SWITCH => FakeReply::Ok(json!({})),
            _ => FakeReply::Err(RpcErrorCode::MethodNotFound as i32, "unexpected"),
        });
        let mut c = d.client().await;
        let ws = c.workspaces_list().await.expect("list");
        assert_eq!(ws[0].id, "wid");
        c.workspace_switch("2").await.expect("switch");
        assert_eq!(
            d.requests()[1],
            (method::WORKSPACE_SWITCH.to_string(), json!({ "id": "2" }))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn input_reports_backend_and_defaults_unknown() {
        let d = FakeDaemon::new(|_, _| FakeReply::Ok(json!({ "backend": "libei" })));
        let mut c = d.client().await;
        assert_eq!(
            c.input(
                agent_shell_rpc::InputKind::Key,
                json!({ "combo": "ctrl+c" })
            )
            .await
            .expect("input"),
            "libei"
        );
        assert_eq!(
            d.requests()[0].1,
            json!({ "kind": "key", "payload": { "combo": "ctrl+c" } })
        );

        let d = FakeDaemon::new(|_, _| FakeReply::Ok(json!({})));
        let mut c = d.client().await;
        assert_eq!(
            c.input(
                agent_shell_rpc::InputKind::TypeText,
                json!({ "text": "hi" })
            )
            .await
            .expect("input"),
            "unknown"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn screenshot_sends_window_area_wait_and_parses_result() {
        let d = FakeDaemon::new(|_, _| {
            FakeReply::Ok(json!({ "width": 640, "height": 480, "path": "/tmp/s.png" }))
        });
        let mut c = d.client().await;
        let r = c
            .screenshot(Some("w1".into()), Some([1, 2, 3, 4]), "/tmp/s.png", 3000)
            .await
            .expect("capture");
        assert_eq!(
            (r.width, r.height, r.path.as_str()),
            (640, 480, "/tmp/s.png")
        );
        assert_eq!(
            d.requests()[0].1,
            json!({ "window": "w1", "area": [1, 2, 3, 4], "output_path": "/tmp/s.png", "wait_ms": 3000 })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a11y_wrappers_send_query_and_action_shapes() {
        let d = FakeDaemon::new(|m, _| match m {
            method::A11Y_STATUS => FakeReply::Ok(json!({ "available": true, "detail": "ready" })),
            method::A11Y_QUERY => FakeReply::Ok(json!({
                "count": 1,
                "elements": [{
                    "bus_name": "b", "path": "/p", "name": "n",
                    "role": "pushButton", "role_code": 1, "states": 0,
                }],
            })),
            method::A11Y_ACTION => FakeReply::Ok(json!({})),
            _ => FakeReply::Err(RpcErrorCode::MethodNotFound as i32, "unexpected"),
        });
        let mut c = d.client().await;
        assert!(c.a11y_status().await.expect("status").available);
        let q = c
            .a11y_query(Some("pushButton".into()), None, false)
            .await
            .expect("query");
        assert_eq!(q.count, 1);
        c.a11y_action(Some("bus"), "/p").await.expect("action");
        c.a11y_action(None, "/q").await.expect("action");
        let reqs = d.requests();
        assert_eq!(reqs[1].1, json!({ "role": "pushButton" }));
        assert_eq!(reqs[2].1, json!({ "path": "/p", "bus": "bus" }));
        assert_eq!(reqs[3].1, json!({ "path": "/q" }));
    }

    /// 内存连接：stdin 为 sink，reader 预置响应行后立即 EOF。用于在没有子进程
    /// 的情况下覆盖往返、通知跳过与 EOF 判定的真实分支。
    async fn memory_client(lines: &str) -> DaemonClient {
        memory_client_with(lines, None, Duration::from_secs(1)).await
    }

    async fn memory_client_with(
        lines: &str,
        socket: Option<PathBuf>,
        timeout: Duration,
    ) -> DaemonClient {
        let (mut tx, rx) = tokio::io::duplex(8192);
        tx.write_all(lines.as_bytes())
            .await
            .expect("preload response lines");
        drop(tx);
        DaemonClient {
            child: None,
            stdin: Box::new(tokio::io::sink()),
            reader: BufReader::new(Box::new(rx)),
            stderr_tail: None,
            next_id: 1,
            retries: 0,
            socket,
            call_timeout: timeout,
        }
    }

    /// 读端保持打开、无数据：验证超时分支而不是 EOF 分支。
    fn silent_client(timeout: Duration) -> (DaemonClient, tokio::io::DuplexStream) {
        let (tx, rx) = tokio::io::duplex(64);
        let client = DaemonClient {
            child: None,
            stdin: Box::new(tokio::io::sink()),
            reader: BufReader::new(Box::new(rx)),
            stderr_tail: None,
            next_id: 1,
            retries: 0,
            socket: None,
            call_timeout: timeout,
        };
        (client, tx)
    }

    #[tokio::test]
    async fn call_skips_notifications_and_returns_matching_result() {
        let mut c = memory_client(
            "{\"jsonrpc\":\"2.0\",\"method\":\"events.notify\",\"params\":{}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":1}}\n",
        )
        .await;
        assert_eq!(
            c.call("daemon.ping", Value::Null).await.unwrap(),
            json!({"ok": 1})
        );
        assert_eq!(c.next_id, 2, "一次往返只推进一个请求 id");
    }

    #[tokio::test]
    async fn call_rejects_response_with_mismatched_id() {
        let mut c = memory_client("{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}\n").await;
        let err = c.call("daemon.ping", Value::Null).await.unwrap_err();
        assert!(err.contains("response id mismatch: got 99 want 1"), "{err}");
    }

    #[tokio::test]
    async fn call_rejects_unparseable_line() {
        let mut c = memory_client("not json\n").await;
        let err = c.call("daemon.ping", Value::Null).await.unwrap_err();
        assert!(err.starts_with("bad message:"), "{err}");
    }

    #[tokio::test]
    async fn call_rejects_response_without_result_or_error() {
        let mut c = memory_client("{\"jsonrpc\":\"2.0\",\"id\":1}\n").await;
        let err = c.call("daemon.status", Value::Null).await.unwrap_err();
        assert_eq!(err, "malformed response: neither result nor error");
    }

    #[tokio::test]
    async fn call_projects_remote_error_with_code() {
        let mut c = memory_client(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":1003,\"message\":\"gone\"}}\n",
        )
        .await;
        let err = c.call("windows.info", Value::Null).await.unwrap_err();
        assert_eq!(err, "rpc error 1003: gone");
    }

    #[tokio::test]
    async fn read_line_reports_truncated_line_at_eof() {
        // 完整 JSON-RPC 行必以 `\n` 结尾；读到 EOF 仍无换行即半截响应。
        let mut c = memory_client("{\"jsonrpc\":\"2.0\",\"id\":1}").await;
        let err = c.read_line().await.unwrap_err();
        assert!(err.contains("truncated response"), "{err}");
    }

    #[tokio::test]
    async fn read_line_eof_hint_names_spawn_path_without_socket() {
        let mut c = memory_client("").await;
        let err = c.read_line().await.unwrap_err();
        assert!(
            err.contains("daemon closed connection before responding"),
            "{err}"
        );
        assert!(err.contains("daemon exited early"), "{err}");
        assert!(!err.contains("hint: daemon on"), "{err}");
    }

    #[tokio::test]
    async fn read_line_eof_hint_names_explicit_endpoint() {
        let mut c = memory_client_with(
            "",
            Some(PathBuf::from("/run/user/1000/agent-shell.sock")),
            Duration::from_secs(1),
        )
        .await;
        let err = c.read_line().await.unwrap_err();
        assert!(
            err.contains("hint: daemon on /run/user/1000/agent-shell.sock exited"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn drain_stderr_returns_trimmed_tail_once() {
        let tail = Arc::new(StderrTail {
            buf: Mutex::new(VecDeque::from(b"  lock held  \n".to_vec())),
            done: Notify::new(),
        });
        // 任务先完成时通知以 permit 形式保留，drain 不应挂起。
        tail.done.notify_one();
        let (mut c, _keep) = silent_client(Duration::from_secs(1));
        c.stderr_tail = Some(Arc::clone(&tail));
        assert_eq!(c.drain_stderr().await, "lock held");
        assert!(c.drain_stderr().await.is_empty(), "second drain is a no-op");
    }

    #[tokio::test]
    async fn call_times_out_with_budget_message() {
        let (mut c, _keep_open) = silent_client(Duration::from_millis(20));
        let err = c.call("daemon.ping", Value::Null).await.unwrap_err();
        assert!(err.contains("timed out after"), "{err}");
        assert!(err.contains("command budget exhausted"), "{err}");
    }

    #[test]
    fn transport_error_classification_covers_pipes_and_eof_only() {
        assert!(is_transport_error("daemon write: broken pipe"));
        assert!(is_transport_error("daemon flush: broken pipe"));
        assert!(is_transport_error("daemon read: eof"));
        assert!(is_transport_error(CLOSED_EARLY));
        assert!(!is_transport_error("rpc error 1003: gone"));
        assert!(!is_transport_error("response id mismatch: got 2 want 1"));
        assert!(is_closed_early(CLOSED_EARLY));
        assert!(!is_closed_early("daemon read: eof"));
    }

    #[tokio::test]
    async fn set_call_timeout_overrides_the_command_budget() {
        let (mut c, _keep) = silent_client(Duration::from_secs(5));
        c.set_call_timeout(Duration::from_millis(25));
        assert_eq!(c.call_timeout, Duration::from_millis(25));
    }

    #[tokio::test]
    async fn subscribe_prints_events_and_ends_cleanly_on_eof() {
        let mut c = memory_client(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"subscriber_id\":\"s1\"}}\n\
             {\"jsonrpc\":\"2.0\",\"method\":\"events.notify\",\"params\":{\"kind\":\"X\"}}\n\
             garbage line before EOF\n",
        )
        .await;
        c.subscribe(None).await.expect("stream ends after response");
    }

    #[tokio::test]
    async fn subscribe_errors_when_stream_closes_before_response() {
        let mut c = memory_client("").await;
        let err = c.subscribe(Some("WindowOpened".into())).await.unwrap_err();
        assert!(err.contains(CLOSED_EARLY), "{err}");
    }

    #[tokio::test]
    async fn subscribe_projects_rpc_error() {
        let mut c = memory_client(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":1005,\"message\":\"boom\"}}\n",
        )
        .await;
        let err = c.subscribe(None).await.unwrap_err();
        assert_eq!(err, "rpc error 1005: boom");
    }

    #[tokio::test]
    async fn subscribe_rejects_response_without_result_or_error() {
        let mut c = memory_client("{\"jsonrpc\":\"2.0\",\"id\":1}\n").await;
        let err = c.subscribe(None).await.unwrap_err();
        assert_eq!(err, "malformed response: neither result nor error");
    }
}

/// 进程内假 daemon：在临时目录的 unix socket 上接受连接，按 responder 返回
/// 预设响应并记录收到的 `(method, params)`。测试专用，不拉起真实 daemon。
#[cfg(test)]
pub(crate) mod fake_daemon {
    use super::{DaemonClient, Response};
    use serde_json::Value;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    /// responder 的应答形态：普通结果/错误、原样字节、以及「写完即关流」变体
    /// （模拟订阅结束后 daemon 正常退出或半截响应）。
    pub(crate) enum FakeReply {
        Ok(Value),
        Err(i32, &'static str),
        Raw(String),
        Close,
        OkThenClose(Value),
        RawThenClose(String),
    }

    pub(crate) struct FakeDaemon {
        path: PathBuf,
        requests: Arc<Mutex<Vec<(String, Value)>>>,
        _dir: tempfile::TempDir,
    }

    impl FakeDaemon {
        pub(crate) fn new<F>(responder: F) -> Self
        where
            F: Fn(&str, &Value) -> FakeReply + Send + Sync + 'static,
        {
            let dir = tempfile::tempdir().expect("fake daemon tempdir");
            let path = dir.path().join("daemon.sock");
            let listener = UnixListener::bind(&path).expect("bind fake daemon socket");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let shared = Arc::clone(&requests);
            let responder = Arc::new(responder);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    let shared = Arc::clone(&shared);
                    let responder = Arc::clone(&responder);
                    tokio::spawn(async move {
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let Ok(req) = serde_json::from_str::<Value>(&line) else {
                                break;
                            };
                            let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                            let method = req
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let params = req.get("params").cloned().unwrap_or(Value::Null);
                            shared
                                .lock()
                                .expect("fake daemon requests")
                                .push((method.clone(), params.clone()));
                            match responder(&method, &params) {
                                FakeReply::Ok(v) => {
                                    let _ = write
                                        .write_all(Response::ok(id, v).to_line().as_bytes())
                                        .await;
                                    let _ = write.flush().await;
                                }
                                FakeReply::Err(code, message) => {
                                    let line = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": code, "message": message },
                                    });
                                    let _ = write.write_all(format!("{line}\n").as_bytes()).await;
                                    let _ = write.flush().await;
                                }
                                FakeReply::Raw(s) => {
                                    let _ = write.write_all(s.as_bytes()).await;
                                    let _ = write.flush().await;
                                }
                                FakeReply::Close => break,
                                FakeReply::OkThenClose(v) => {
                                    let _ = write
                                        .write_all(Response::ok(id, v).to_line().as_bytes())
                                        .await;
                                    let _ = write.flush().await;
                                    break;
                                }
                                FakeReply::RawThenClose(s) => {
                                    let _ = write.write_all(s.as_bytes()).await;
                                    let _ = write.flush().await;
                                    break;
                                }
                            }
                        }
                    });
                }
            });
            Self {
                path,
                requests,
                _dir: dir,
            }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        pub(crate) fn requests(&self) -> Vec<(String, Value)> {
            self.requests.lock().expect("fake daemon requests").clone()
        }

        pub(crate) fn methods(&self) -> Vec<String> {
            self.requests().into_iter().map(|(m, _)| m).collect()
        }

        pub(crate) async fn client(&self) -> DaemonClient {
            DaemonClient::connect_with_retries(0, Some(&self.path))
                .await
                .expect("connect to fake daemon")
        }
    }
}
