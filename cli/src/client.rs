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
    pub async fn input(
        &mut self,
        kind: agent_shell_rpc::InputKind,
        payload: Value,
    ) -> Result<String, String> {
        let v = self
            .call(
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
    use crate::test_support::{FakeDaemon, Reply};
    use agent_shell_rpc::RpcErrorCode;

    // 生产侧 CallError 只需要 Display；测试用 `expect` 展开失败时补一个 Debug。
    impl std::fmt::Debug for CallError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{self}")
        }
    }

    async fn socket_client(daemon: &FakeDaemon) -> DaemonClient {
        DaemonClient::connect_with_retries(0, Some(daemon.path()))
            .await
            .expect("connect fake unix-socket daemon")
    }

    fn request_for(daemon: &FakeDaemon, method_name: &str) -> Value {
        daemon
            .requests()
            .into_iter()
            .find(|request| request["method"] == method_name)
            .unwrap_or_else(|| panic!("no request for {method_name}"))
    }

    /// 单次往返必须写出完整 JSON-RPC 行（jsonrpc/id/method/params）并解析 result。
    #[tokio::test]
    async fn call_rpc_roundtrips_over_unix_socket_with_request_framing() {
        let daemon = FakeDaemon::start(|_method, _request| Reply::result(json!({"windows": []})));
        let mut client = socket_client(&daemon).await;

        let value = client
            .call_rpc(method::WINDOWS_LIST, json!({"filter": "kate"}))
            .await
            .expect("successful roundtrip");
        assert_eq!(value, json!({"windows": []}));

        let request = daemon.last_request();
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["id"], 1);
        assert_eq!(request["method"], "windows.list");
        assert_eq!(request["params"], json!({"filter": "kate"}));
    }

    /// 无参调用不得写出 `params` 键（Null 参数在客户端即归一为无参请求）。
    #[tokio::test]
    async fn call0_omits_params_field_over_socket() {
        let daemon = FakeDaemon::start(|_method, _request| Reply::result(json!("pong")));
        let mut client = socket_client(&daemon).await;

        assert_eq!(
            client.call0(method::DAEMON_PING).await.expect("ping"),
            json!("pong")
        );
        let request = daemon.last_request();
        assert_eq!(request["method"], "daemon.ping");
        assert!(
            request.get("params").is_none(),
            "params-free request must omit the key: {request}"
        );
    }

    /// 事件通知（无 id）不归属本请求，必须跳过直到匹配 id 的响应。
    #[tokio::test]
    async fn call_rpc_skips_notifications_until_matching_id() {
        let daemon = FakeDaemon::start(|_method, request| {
            let id = request["id"].clone();
            Reply::lines(vec![
                json!({
                    "jsonrpc": "2.0",
                    "method": "events.notify",
                    "params": {"category": "window", "event": "WindowOpened"}
                })
                .to_string(),
                json!({"jsonrpc": "2.0", "id": id, "result": {"value": 7}}).to_string(),
            ])
        });
        let mut client = socket_client(&daemon).await;

        let value = client
            .call_rpc(method::EVENTS_REPLAY, json!({}))
            .await
            .expect("response after notification");
        assert_eq!(value, json!({"value": 7}));
    }

    /// daemon 的错误响应必须映射为结构化 `CallError::Rpc`，保留 code 与原文。
    #[tokio::test]
    async fn call_rpc_maps_error_response_to_structured_error() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::error(RpcErrorCode::NotFound as i32, "window gone")
        });
        let mut client = socket_client(&daemon).await;

        let err = client
            .call_rpc(method::WINDOW_INFO, json!({"target": "0x1"}))
            .await
            .expect_err("error response must fail the call");
        match &err {
            CallError::Rpc { code, message } => {
                assert_eq!(*code, RpcErrorCode::NotFound as i32);
                assert_eq!(message, "window gone");
            }
            other => panic!("expected structured rpc error, got {other}"),
        }
        assert_eq!(err.to_string(), "rpc error 1003: window gone");
    }

    /// 响应 id 与本请求不符是协议错误（不可重试）。
    #[tokio::test]
    async fn call_rpc_rejects_response_id_mismatch() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::lines(vec![
                json!({"jsonrpc": "2.0", "id": 99, "result": {}}).to_string()
            ])
        });
        let mut client = socket_client(&daemon).await;

        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("mismatched id must fail");
        assert!(
            err.to_string()
                .contains("response id mismatch: got 99 want 1"),
            "{err}"
        );
        assert!(!is_transport_error(&err.to_string()));
    }

    /// 非 JSON 行与「既无 result 又无 error」的响应都必须给出协议级错误。
    #[tokio::test]
    async fn call_rpc_reports_malformed_and_unparsable_lines() {
        let garbled = FakeDaemon::start(|_method, _request| Reply::lines(vec!["not json".into()]));
        let mut client = socket_client(&garbled).await;
        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("garbled line must fail");
        assert!(err.to_string().contains("bad message"), "{err}");

        let empty = FakeDaemon::start(|_method, request| {
            let id = request["id"].clone();
            Reply::lines(vec![json!({"jsonrpc": "2.0", "id": id}).to_string()])
        });
        let mut client = socket_client(&empty).await;
        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("result-less response must fail");
        assert!(
            err.to_string()
                .contains("malformed response: neither result nor error"),
            "{err}"
        );
    }

    /// 对端在行未闭合时退出：归入传输层错误，`--retry` 可重建连接。
    #[tokio::test]
    async fn call_rpc_reports_truncated_line_at_eof() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::raw("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":")
        });
        let mut client = socket_client(&daemon).await;

        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("truncated response must fail");
        let message = err.to_string();
        assert!(message.contains("truncated response"), "{message}");
        assert!(is_transport_error(&message));
    }

    /// 端点形态的提前退出错误须指认该端点（daemon 由用户启动，CLI 无 stderr）。
    #[tokio::test]
    async fn closed_connection_names_the_socket_endpoint() {
        let daemon = FakeDaemon::start(|_method, _request| Reply::Close);
        let mut client = socket_client(&daemon).await;

        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("closed connection must fail");
        let message = err.to_string();
        assert!(message.contains(CLOSED_EARLY), "{message}");
        assert!(
            message.contains(&format!(
                "hint: daemon on {} exited",
                daemon.path().display()
            )),
            "closed-early hint must name the endpoint: {message}"
        );
    }

    /// 单次调用预算按 `set_call_timeout` 生效，错误信息带方法名与实际秒数。
    #[tokio::test]
    async fn call_rpc_timeout_respects_the_configured_budget() {
        let daemon = FakeDaemon::start(|_method, _request| Reply::Silent);
        let mut client = socket_client(&daemon).await;
        client.set_call_timeout(Duration::from_millis(1_100));

        let started = std::time::Instant::now();
        let err = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect_err("silent daemon must time out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "configured budget must bound the call: {:?}",
            started.elapsed()
        );
        let message = err.to_string();
        assert!(
            message.contains("doctor") && message.contains("timed out after 1s"),
            "{message}"
        );
    }

    /// 传输层提前关闭按重试次数重建连接；第二次连接拿到正常响应。
    #[tokio::test]
    async fn call_rpc_retries_across_a_reconnected_socket() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&attempts);
        let daemon = FakeDaemon::start(move |_method, _request| {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Reply::Close
            } else {
                Reply::result(json!({"ok": true}))
            }
        });
        let mut client = DaemonClient::connect_with_retries(1, Some(daemon.path()))
            .await
            .expect("connect fake daemon");

        let value = client
            .call_rpc(method::DOCTOR, Value::Null)
            .await
            .expect("second attempt after reconnect");
        assert_eq!(value, json!({"ok": true}));
        assert_eq!(daemon.requests().len(), 2, "first attempt plus retry");
    }

    /// 高层封装：请求参数形状与响应解析逐项验证。
    #[tokio::test]
    async fn high_level_operations_send_and_parse_expected_payloads() {
        let daemon = FakeDaemon::start(|method_name, _request| match method_name {
            method::DOCTOR => Reply::result(json!({"lines": ["✓ ok"], "healthy": true})),
            method::INFO => Reply::result(json!({
                "detection": "KDE (wayland)",
                "backend": "kwin-compositor",
                "capabilities": [["window_management", "enabled"], ["native_capture", "lazy"]]
            })),
            method::EXTENSION_STATUS => Reply::result(json!({
                "id": "agent-shell-bridge@tsic.top",
                "installed": true,
                "enabled": true,
                "dir": "/home/u/.local/share/gnome-shell/extensions/agent-shell-bridge@tsic.top",
                "note": null
            })),
            method::WINDOWS_LIST => Reply::result(json!({
                "windows": [{
                    "native_id": "0x1",
                    "title": "Editor",
                    "app_id": "kate",
                    "pid": 42,
                    "x": 0, "y": 0, "width": 800, "height": 600,
                    "workspace": "1", "stacking_order": 1,
                    "states": ["Maximized"], "window_type": "Normal", "keep_above": false
                }],
                "from_cache": true
            })),
            method::WINDOW_INFO => Reply::result(json!({"native_id": "0x1", "title": "Editor"})),
            method::WINDOW_OP => Reply::result(json!({})),
            method::WORKSPACES_LIST => Reply::result(json!({
                "workspaces": [{"id": "1", "name": "Main", "number": 1, "is_active": true}]
            })),
            method::WORKSPACE_SWITCH => Reply::result(json!({})),
            method::INPUT_SEND => Reply::result(json!({"backend": "libei"})),
            method::SCREENSHOT_CAPTURE => Reply::result(json!({
                "width": 800, "height": 600, "path": "/tmp/s.ppm"
            })),
            method::A11Y_STATUS => Reply::result(json!({
                "available": true, "detail": "Registry ready"
            })),
            method::A11Y_QUERY => Reply::result(json!({"count": 0, "elements": []})),
            method::A11Y_ACTION => Reply::result(json!({})),
            other => panic!("unexpected method {other}"),
        });
        let mut c = socket_client(&daemon).await;

        let doctor = c.doctor().await.expect("doctor");
        assert_eq!(doctor.lines, vec!["✓ ok".to_string()]);
        assert!(doctor.healthy);

        let info = c.info().await.expect("info");
        assert_eq!(info.detection, "KDE (wayland)");
        assert_eq!(info.backend.as_deref(), Some("kwin-compositor"));
        assert_eq!(
            info.capabilities[1].1,
            agent_shell_rpc::CapabilityStatus::Lazy
        );

        let extension = c.extension_status().await.expect("extension status");
        assert!(extension.installed && extension.enabled);
        assert_eq!(extension.note, None);

        let (windows, from_cache) = c
            .windows_list(Some("kate".into()), Some("exact"))
            .await
            .expect("windows list");
        assert!(from_cache);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].native_id, "0x1");
        assert_eq!(windows[0].states, vec!["Maximized".to_string()]);
        let list_request = request_for(&daemon, method::WINDOWS_LIST);
        assert_eq!(list_request["params"]["filter"], "kate");
        assert_eq!(list_request["params"]["match"], "exact");

        let details = c.window_info("0x1").await.expect("window info");
        assert_eq!(details["title"], "Editor");
        assert_eq!(
            request_for(&daemon, method::WINDOW_INFO)["params"]["target"],
            "0x1"
        );

        c.window_op(
            agent_shell_rpc::WindowOpKind::Resize,
            "0x1",
            [0, 0, 1024, 768],
        )
        .await
        .expect("window op");
        let op_request = request_for(&daemon, method::WINDOW_OP);
        assert_eq!(op_request["params"]["op"], "resize");
        assert_eq!(op_request["params"]["target"], "0x1");
        assert_eq!(op_request["params"]["width"], 1024);
        assert_eq!(op_request["params"]["height"], 768);

        let workspaces = c.workspaces_list().await.expect("workspaces list");
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].name, "Main");
        assert!(workspaces[0].is_active);

        c.workspace_switch("2").await.expect("workspace switch");
        assert_eq!(
            request_for(&daemon, method::WORKSPACE_SWITCH)["params"]["id"],
            "2"
        );

        let backend = c
            .input(agent_shell_rpc::InputKind::TypeText, json!({"text": "hi"}))
            .await
            .expect("input");
        assert_eq!(backend, "libei");
        let input_request = request_for(&daemon, method::INPUT_SEND);
        assert_eq!(input_request["params"]["kind"], "type_text");
        assert_eq!(input_request["params"]["payload"], json!({"text": "hi"}));

        let capture = c
            .screenshot(Some("0x1".into()), Some([0, 0, 10, 10]), "/tmp/x.ppm", 500)
            .await
            .expect("screenshot");
        assert_eq!(capture.path, "/tmp/s.ppm");
        assert_eq!((capture.width, capture.height), (800, 600));
        let capture_request = request_for(&daemon, method::SCREENSHOT_CAPTURE);
        assert_eq!(capture_request["params"]["window"], "0x1");
        assert_eq!(capture_request["params"]["area"], json!([0, 0, 10, 10]));
        assert_eq!(capture_request["params"]["wait_ms"], 500);

        let status = c.a11y_status().await.expect("a11y status");
        assert!(status.available);
        assert_eq!(status.detail, "Registry ready");

        let query = c
            .a11y_query(Some("button".into()), None, true)
            .await
            .expect("a11y query");
        assert_eq!(query.count, 0);
        let query_request = request_for(&daemon, method::A11Y_QUERY);
        assert_eq!(query_request["params"]["role"], "button");
        assert_eq!(query_request["params"]["all"], true);
        assert!(
            query_request["params"].get("name").is_none(),
            "None name must be omitted: {query_request}"
        );

        c.a11y_action(Some("org.kde.kate"), "/org/a11y/atspi/accessible/1")
            .await
            .expect("a11y action");
        let action_request = request_for(&daemon, method::A11Y_ACTION);
        assert_eq!(action_request["params"]["bus"], "org.kde.kate");
        assert_eq!(
            action_request["params"]["path"],
            "/org/a11y/atspi/accessible/1"
        );
    }

    /// 旧 daemon 不带 backend 字段：输入封装回退 "unknown" 而不报错。
    #[tokio::test]
    async fn input_reports_unknown_backend_when_daemon_omits_it() {
        let daemon = FakeDaemon::start(|_method, _request| Reply::result(json!({})));
        let mut c = socket_client(&daemon).await;

        let backend = c
            .input(agent_shell_rpc::InputKind::Key, json!({"combo": "ctrl+c"}))
            .await
            .expect("input");
        assert_eq!(backend, "unknown");
    }

    /// 订阅：过滤器进入请求参数；响应后的 EOF 是正常流结束。
    #[tokio::test]
    async fn subscribe_sends_filter_and_treats_post_response_eof_as_clean() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::ResultThenClose(json!({"subscriber_id": "s1"}))
        });
        let mut c = socket_client(&daemon).await;

        c.subscribe(Some("window".into()))
            .await
            .expect("clean stream end must be Ok");
        let request = daemon.last_request();
        assert_eq!(request["method"], "events.subscribe");
        assert_eq!(request["params"]["filter"], "window");
    }

    /// 无过滤器时订阅请求不携带 params 键。
    #[tokio::test]
    async fn subscribe_without_filter_omits_params() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::ResultThenClose(json!({"subscriber_id": "s2"}))
        });
        let mut c = socket_client(&daemon).await;

        c.subscribe(None).await.expect("clean stream end");
        let request = daemon.last_request();
        assert!(
            request.get("params").is_none(),
            "filterless subscribe must omit params: {request}"
        );
    }

    /// 订阅响应中的 RPC 错误必须上抛（非零退出），而不是当成流结束。
    #[tokio::test]
    async fn subscribe_propagates_rpc_error() {
        let daemon = FakeDaemon::start(|_method, _request| {
            Reply::error(RpcErrorCode::Denied as i32, "denied")
        });
        let mut c = socket_client(&daemon).await;

        let err = c
            .subscribe(Some("window".into()))
            .await
            .expect_err("rpc error must fail the subscription");
        assert_eq!(err, "rpc error 1004: denied");
    }

    /// `CallError` 的展示形态与字符串转换保持稳定。
    #[test]
    fn call_error_display_and_from_string_are_stable() {
        assert_eq!(
            CallError::Rpc {
                code: 1002,
                message: "backend unavailable".into()
            }
            .to_string(),
            "rpc error 1002: backend unavailable"
        );
        let other = CallError::from("transport broke".to_string());
        assert!(matches!(other, CallError::Other(_)));
        assert_eq!(other.to_string(), "transport broke");
    }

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
}
