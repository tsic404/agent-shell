//! MCP server 实现——18 tools registered via rmcp ServerHandler。
//!
//! 工具调用经 stdio JSON-RPC 转发到 agent-shell daemon。连接选择与命令面同一条
//! 规则（§22.2 激活策略）：`AGENT_SHELL_SOCKET` 给出显式端点时直连该实例；
//! 未指定时优先接入随包常驻端点，不可应答再派生瞬态 daemon（ADR-017）；每个
//! MCP 进程同时只保持一条连接，复用于每次工具调用。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_shell_rpc::{method, RpcErrorCode};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientRequest, ContentBlock,
    JsonRpcMessage, ListToolsResult, PaginatedRequestParams, RequestId, ServerCapabilities,
    ServerInfo, Tool,
};
use rmcp::service::{serve_server, RequestContext, RoleServer, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{stdio, IntoTransport, Transport};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::time::Instant;
use tracing::{error, info};

/// 单次请求的上限：MCP 状态调用与其它工具的每条服务请求共用同一上限（C-154）。
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// `screenshot` 调用对 daemon 的 RPC 余量：确认等待本身由工具的 `wait` 入参
/// 决定，这 2 秒是整个调用的传输与处理余量（C-162 第 1 条）。门户授权界面
/// 需要用户点按，缺省 3s 只够静默路径。
const SCREENSHOT_RPC_MARGIN: Duration = Duration::from_secs(2);

/// 默认入口探测随包常驻端点的连接上限：不可达/无监听即回退瞬态，不把端点
/// 故障拖成一次工具调用的整条预算。
const RESIDENT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// 连上之后的应答判定上限：一次 `daemon.ping` 往返。监听方可能接受连接
/// 却从不读写，只连上不能算可用。
const RESIDENT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// 派生形态保留的 daemon stderr 上限（字节）。进程在应答前退出时，尾部输出
/// 就是根因（如单实例锁竞争的 `daemon already running`），不得丢弃。
const STDERR_TAIL_CAP: usize = 64 * 1024;

/// 连接收尾期拒绝新调用时的说明前缀（C-162 第 3 条末段）。
const CLOSING_PREFIX: &str = "连接收尾中";

/// MCP 入口的收包台账：传输层在 `receive()` 交出工具请求的那一刻记账，`call_tool`
/// 按 MCP 请求标识取用。预算必须从真正收包起算——rmcp 从取包到 handler 首次
/// 被调度的延迟属于调用已用掉的时间（C-162 第 1 条）。
///
/// 条目只由消费它的 `call_tool` 移除，传输结束时整表清空：按时间清理会在
/// handler 尚未被调度时丢掉时间戳，让旧调用改用新预算（C-162 第 1 条）。
/// 只记 `tools/call`：其余请求没有工具预算，不会留下永不消费的条目。
type Receipts = Arc<StdMutex<HashMap<RequestId, Instant>>>;

/// 记录收包时刻的传输层包装：rmcp 只把消息交给服务循环，不暴露收包时间，
/// 因此在 `Transport::receive` 返回处记账（C-162 第 1 条）。
struct ReceiptTransport<T> {
    inner: T,
    receipts: Receipts,
}

impl<T> Transport<RoleServer> for ReceiptTransport<T>
where
    T: Transport<RoleServer>,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleServer>>> + Send {
        let inner = &mut self.inner;
        let receipts = Arc::clone(&self.receipts);
        async move {
            let message: Option<RxJsonRpcMessage<RoleServer>> = inner.receive().await;
            match message.as_ref() {
                Some(message) => {
                    if let Some(id) = tools_call_id(message) {
                        record_receipt(&receipts, id, Instant::now());
                    }
                }
                // 会话结束：不再有 handler 会消费台账，整表清空，不留给下一会话。
                None => receipts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear(),
            }
            message
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

#[cfg(test)]
/// 一条入站消息若是请求，返回它的 MCP 请求标识（应答与通知不参与预算）。
fn request_id_of(message: &RxJsonRpcMessage<RoleServer>) -> Option<RequestId> {
    match message {
        JsonRpcMessage::Request(request) => Some(request.id.clone()),
        _ => None,
    }
}

/// 一条入站消息若是 `tools/call` 请求，返回它的 MCP 请求标识；只有工具调用
/// 有工具预算，其余请求不记账。
fn tools_call_id(message: &RxJsonRpcMessage<RoleServer>) -> Option<RequestId> {
    match message {
        JsonRpcMessage::Request(request)
            if matches!(request.request, ClientRequest::CallToolRequest(_)) =>
        {
            Some(request.id.clone())
        }
        _ => None,
    }
}

fn record_receipt(receipts: &Receipts, id: RequestId, received: Instant) {
    receipts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id, received);
}

/// 工具调用的失败来源，决定错误码归属。
///
/// 远程方法错误保留 daemon 给出的错误码（C-013 投影不变量）；已建连接的失败
/// 没有远程码，按项目段取值——服务不可用 1001、后端失败 1005。本地失败（入参
/// 校验、目标解析）在 MCP 入口即终止，取 `-32602`（C-162 第 1 条末段）。
#[derive(Clone, Debug)]
enum CallError {
    /// daemon 返回的 JSON-RPC 错误（项目码或规范码）。
    Rpc { code: i32, message: String },
    /// 传输不可用（派生/连接失败、进程提前退出、无响应）。
    Transport { code: i32, message: String },
    /// 未经远程方法的本地失败（未知工具、入参适配、目标解析）。
    Local(String),
}

impl CallError {
    fn transport(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self::Transport {
            code: code as i32,
            message: message.into(),
        }
    }

    fn local(message: impl Into<String>) -> Self {
        Self::Local(message.into())
    }

    #[cfg(test)]
    fn is_transport(&self) -> bool {
        matches!(self, Self::Transport { .. })
    }

    /// MCP 错误内容行：`RPC error <code>: <message>`（C-162 第 1 条末段）。
    fn render(&self) -> String {
        match self {
            Self::Rpc { code, message } | Self::Transport { code, message } => {
                format!("RPC error {code}: {message}")
            }
            Self::Local(message) => {
                format!(
                    "RPC error {}: {message}",
                    RpcErrorCode::InvalidParams as i32
                )
            }
        }
    }
}

/// 一次调用的预算：自 MCP 入口收到完整请求起算，覆盖排队、建连、等待写入
/// 资格、写入与收取应答；阶段切换不重置死线（C-162 第 1 条）。
#[derive(Clone, Copy, Debug)]
struct Budget {
    deadline: Instant,
    total: Duration,
}

impl Budget {
    fn starting_now(total: Duration) -> Self {
        Self {
            deadline: Instant::now() + total,
            total,
        }
    }

    fn from_receipt(received: Instant, total: Duration) -> Self {
        Self {
            deadline: received + total,
            total,
        }
    }

    /// 收窄到一个子阶段的独立上限：首次接入的探测不借用整条调用预算。
    fn capped(self, limit: Duration) -> Self {
        Self {
            deadline: (Instant::now() + limit).min(self.deadline),
            ..self
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn seconds(&self) -> f32 {
        self.total.as_secs_f32()
    }
}

/// 按死线推进一个阶段：死线先于阶段结果裁决——即使被等待的操作已经就绪，
/// 过期调用也不得再写入、建连或结清（C-162 第 1、2 条）。
async fn before_deadline<F: Future>(deadline: Instant, future: F) -> Option<F::Output> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut future = std::pin::pin!(future);
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => None,
        output = &mut future => Some(output),
    }
}

/// 连接级终止原因：决定在途调用与后续调用各自的错误码与文案（C-162 第 3、4 条）。
#[derive(Debug)]
enum RetireReason {
    /// 对端结束连接：EOF 或派生进程退出（1001）。
    Closed(String),
    /// 已建连接的读写故障（1001）。
    Io(String),
    /// 应答违反 JSON-RPC 2.0 或应答归属（1005）。
    Protocol(String),
    /// 写半帧后耗尽预算，流上的帧已失步（1005）。
    FrameDesync(String),
}

impl RetireReason {
    /// 在途调用得到的结论。
    fn in_flight(&self) -> CallError {
        match self {
            Self::Closed(detail) | Self::Io(detail) => {
                CallError::transport(RpcErrorCode::DaemonUnavailable, detail.clone())
            }
            Self::Protocol(detail) | Self::FrameDesync(detail) => {
                CallError::transport(RpcErrorCode::BackendError, detail.clone())
            }
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Closed(detail)
            | Self::Io(detail)
            | Self::Protocol(detail)
            | Self::FrameDesync(detail) => detail,
        }
    }
}

/// 一条在途调用：终态判定需要死线、是否已完整发送和截止后的说明。
struct Pending {
    tx: oneshot::Sender<Result<Value, CallError>>,
    /// 本调用的截止时刻：应答按**收包时刻**与它比较（第 2、3 条）。
    deadline: Instant,
    /// 整帧已完整写入：只有这种标识才能被应答结清（第 2、4 条）。
    sent: bool,
    /// 截止后的说明：迟到应答与自身超时给出同一条错误。
    timeout: CallError,
}

/// 单条连接的调用账本：在途调用与已放弃标识互斥，共用一把锁保证终态判定原子
/// （C-162 第 2 条）。
#[derive(Default)]
struct Calls {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    abandoned: HashSet<u64>,
}

/// 一条到服务的连接：写入串行、应答按服务侧 `id` 乱序归属（C-162 第 2–4 条）。
struct Connection {
    /// 诊断用的端点描述：错误信息必须指认本连接连到哪。
    endpoint: String,
    /// 派生形态为 true：错误文案带上单实例锁提示。
    spawned: bool,
    /// 派生形态的子进程；退役时终止并等待退出（瞬态替换的前置条件）。
    child: Mutex<Option<Child>>,
    /// 派生形态的 stderr 尾部；显式端点形态无 stderr 管道。
    stderr_tail: Option<Arc<Mutex<VecDeque<u8>>>>,
    /// 写半：同一时刻只有一条调用在写，写入资格即这把锁的排队。
    writer: Mutex<Option<Box<dyn AsyncWrite + Unpin + Send>>>,
    calls: StdMutex<Calls>,
    /// 连接级终止（一次性）：Some 后禁止新写入、唤醒所有等待者。
    closed: watch::Sender<Option<Arc<RetireReason>>>,
    /// 读写两侧与派生子进程都结束后置 true：替代连接的前置条件（第 5 条）。
    sides: watch::Sender<bool>,
    read_closed: AtomicBool,
    write_closed: AtomicBool,
    child_gone: AtomicBool,
}

impl Connection {
    /// 由已建立的两侧启动：读任务按 id 归属应答，写侧共享给每次调用。
    fn spawn(
        endpoint: String,
        spawned: bool,
        child: Option<Child>,
        stderr_tail: Option<Arc<Mutex<VecDeque<u8>>>>,
        read: Box<dyn AsyncRead + Unpin + Send>,
        write: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Arc<Self> {
        let child_gone = child.is_none();
        let (closed, _) = watch::channel(None);
        let (sides, _) = watch::channel(false);
        let conn = Arc::new(Self {
            endpoint,
            spawned,
            child: Mutex::new(child),
            stderr_tail,
            writer: Mutex::new(Some(write)),
            calls: StdMutex::new(Calls {
                next_id: 1,
                ..Calls::default()
            }),
            closed,
            sides,
            read_closed: AtomicBool::new(false),
            write_closed: AtomicBool::new(false),
            child_gone: AtomicBool::new(child_gone),
        });
        spawn_reader(Arc::clone(&conn), read);
        conn
    }

    fn lock_calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn close_reason(&self) -> Option<Arc<RetireReason>> {
        self.closed.borrow().clone()
    }

    fn is_retired(&self) -> bool {
        self.closed.borrow().is_some()
    }

    /// 读写两侧与派生子进程都已结束：替代连接可以建立（第 5 条）。
    fn sides_closed(&self) -> bool {
        self.read_closed.load(Ordering::SeqCst)
            && self.write_closed.load(Ordering::SeqCst)
            && self.child_gone.load(Ordering::SeqCst)
    }

    /// 收尾期内的新调用：不排队、不写旧连接、不发起替代建连（第 5 条）。
    fn closing_reject(&self) -> CallError {
        let detail = self
            .close_reason()
            .map(|reason| reason.detail().to_string())
            .unwrap_or_else(|| "the service connection is closing".to_string());
        CallError::transport(
            RpcErrorCode::DaemonUnavailable,
            format!("{CLOSING_PREFIX}: {detail}"),
        )
    }

    fn mark_write_closed(&self) {
        self.write_closed.store(true, Ordering::SeqCst);
        self.notify_sides();
    }

    fn notify_sides(&self) {
        if self.sides_closed() {
            let _ = self.sides.send(true);
        }
    }

    async fn wait_closed(&self) {
        if self.sides_closed() {
            return;
        }
        let mut sides = self.sides.subscribe();
        let _ = sides.wait_for(|closed| *closed).await;
    }

    /// 终止连接：first-wins；立即结束所有在途调用，并关闭写侧与派生子进程。
    async fn retire(&self, reason: Arc<RetireReason>) {
        let mut first = false;
        self.closed.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(Arc::clone(&reason));
            first = true;
            true
        });
        if !first {
            return;
        }
        // 立即用该错误结束本连接全部尚未结束的调用，包括写入中与排队者。
        let pending = {
            let mut calls = self.lock_calls();
            calls.abandoned.clear();
            std::mem::take(&mut calls.pending)
        };
        let error = reason.in_flight();
        for (_id, entry) in pending {
            let _ = entry.tx.send(Err(error.clone()));
        }
        // 关闭写半：正在写的调用在关闭广播上中止并归还写入资格。
        let taken = {
            let mut guard = self.writer.lock().await;
            guard.take()
        };
        drop(taken);
        self.mark_write_closed();
        // 派生形态：旧子进程必须退出，替代连接才能派生新的瞬态服务。
        let child = self.child.lock().await.take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = child.wait().await;
            self.child_gone.store(true, Ordering::SeqCst);
            self.notify_sides();
        }
    }

    /// 已确定连接级错误时在途调用（写入中、排队者）得到的结论：与广播给
    /// 等待者的错误相同；`连接收尾中` 只留给收尾期到达的新调用（第 3–5 条）。
    fn closed_in_flight(&self) -> CallError {
        self.close_reason()
            .map(|reason| reason.in_flight())
            .unwrap_or_else(|| self.closing_reject())
    }

    /// 发一条请求并等它自己的应答（C-162 第 2、3 条）。
    async fn request(
        &self,
        method: &str,
        params: Value,
        budget: Budget,
    ) -> Result<Value, CallError> {
        let mut closed = self.closed.subscribe();
        if closed.borrow().is_some() {
            return Err(self.closing_reject());
        }
        let (id, mut rx) = self.send_frame(method, params, budget, &mut closed).await?;
        // 应答先于计时器检查：deliver 已按收包时刻裁决过迟到，送达的就是终态。
        let outcome = tokio::select! {
            biased;
            outcome = &mut rx => Some(outcome),
            _ = tokio::time::sleep_until(budget.deadline) => None,
        };
        match outcome {
            Some(Ok(outcome)) => outcome,
            Some(Err(_)) => Err(self.closed_in_flight()),
            None => self.expire(id, &mut rx, method, budget),
        }
    }

    /// 截止时刻已到：标识仍在账本上才进入放弃状态并报本调用超时；已被读任务
    /// 结清时用它的结论——迟到应答不会因等待者晚调度而成为成功。
    fn expire(
        &self,
        id: u64,
        rx: &mut oneshot::Receiver<Result<Value, CallError>>,
        method: &str,
        budget: Budget,
    ) -> Result<Value, CallError> {
        {
            let mut calls = self.lock_calls();
            if calls.pending.remove(&id).is_some() {
                calls.abandoned.insert(id);
                return Err(no_response_error(
                    &self.endpoint,
                    self.spawned,
                    method,
                    budget.total,
                ));
            }
        }
        match rx.try_recv() {
            Ok(outcome) => outcome,
            Err(_) => Err(no_response_error(
                &self.endpoint,
                self.spawned,
                method,
                budget.total,
            )),
        }
    }

    /// 等待写入资格、登记服务侧标识并写出一整帧；排队、写入与 flush 都计入
    /// 本调用预算。登记发生在写入之前（应答不会先于写出到达），标识只有整帧
    /// 写完后才能结清（write_once）。
    async fn send_frame(
        &self,
        method: &str,
        params: Value,
        budget: Budget,
        closed: &mut watch::Receiver<Option<Arc<RetireReason>>>,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, CallError>>), CallError> {
        let slot = tokio::select! {
            biased;
            _ = closed.changed() => None,
            acquired = before_deadline(budget.deadline, self.writer.lock()) => Some(acquired),
        };
        let guard = match slot {
            // 收尾中的连接：排队者取已确定的连接级错误（第 3 条）。
            None => return Err(self.closed_in_flight()),
            // 排队耗尽预算：立即报调用超时，且没有写出任何字节（第 1 条）。
            Some(None) => return Err(queued_timeout(&self.endpoint, method, budget)),
            Some(Some(guard)) => guard,
        };
        let (tx, rx) = oneshot::channel();
        let timeout = no_response_error(&self.endpoint, self.spawned, method, budget.total);
        let id = {
            let mut calls = self.lock_calls();
            if self.is_retired() {
                drop(calls);
                drop(guard);
                return Err(self.closing_reject());
            }
            let id = calls.next_id;
            calls.next_id += 1;
            calls.pending.insert(
                id,
                Pending {
                    tx,
                    deadline: budget.deadline,
                    sent: false,
                    timeout,
                },
            );
            id
        };
        let line = agent_shell_rpc::Request::new(id, method, params).to_line();
        match self
            .write_locked(guard, &line, budget, method, id, closed)
            .await
        {
            Ok(()) => Ok((id, rx)),
            Err(error) => {
                self.lock_calls().pending.remove(&id);
                Err(error)
            }
        }
    }

    /// 写一次 `poll_write`，并在同一把账本锁内把整帧写完的标识标记为已发送：
    /// 对端只可能在此之后应答（第 2、4 条）。
    fn write_once<'a>(
        &'a self,
        writer: &'a mut (dyn AsyncWrite + Unpin + Send),
        bytes: &'a [u8],
        written_so_far: usize,
        total: usize,
        id: u64,
    ) -> impl Future<Output = std::io::Result<usize>> + 'a {
        std::future::poll_fn(move |cx| {
            let mut calls = self.lock_calls();
            let n = match Pin::new(&mut *writer).poll_write(cx, bytes) {
                std::task::Poll::Ready(result) => result?,
                std::task::Poll::Pending => return std::task::Poll::Pending,
            };
            if written_so_far + n == total {
                if let Some(entry) = calls.pending.get_mut(&id) {
                    entry.sent = true;
                }
            }
            std::task::Poll::Ready(Ok(n))
        })
    }

    async fn write_locked(
        &self,
        mut guard: tokio::sync::MutexGuard<'_, Option<Box<dyn AsyncWrite + Unpin + Send>>>,
        line: &str,
        budget: Budget,
        method: &str,
        id: u64,
        closed: &mut watch::Receiver<Option<Arc<RetireReason>>>,
    ) -> Result<(), CallError> {
        if let Some(reason) = self.close_reason() {
            drop(guard);
            return Err(reason.in_flight());
        }
        let Some(mut writer) = guard.take() else {
            drop(guard);
            return Err(self.closing_reject());
        };
        let bytes = line.as_bytes();
        let mut written = 0usize;
        while written < bytes.len() {
            let step = tokio::select! {
                biased;
                _ = closed.changed() => None,
                step = before_deadline(
                    budget.deadline,
                    self.write_once(&mut *writer, &bytes[written..], written, bytes.len(), id),
                ) => Some(step),
            };
            let Some(step) = step else {
                // 连接已退役：不再写旧连接，写入中的调用取已确定的原因（第 3 条）。
                drop(writer);
                self.mark_write_closed();
                drop(guard);
                return Err(self.closed_in_flight());
            };
            match step {
                // 死线到：零字节保连接，半帧失步退役（第 3 条）。
                None => {
                    if written == 0 {
                        // 已取得健康连接但未写出任何字节：仅本调用超时，连接继续可用。
                        *guard = Some(writer);
                        drop(guard);
                        return Err(CallError::transport(
                            RpcErrorCode::BackendError,
                            format!(
                                "no response from {} for {method}: the {}s budget expired before any byte was written",
                                self.endpoint,
                                budget.seconds()
                            ),
                        ));
                    }
                    // 半帧已进入流：以帧失步（1005）终止连接，防止与下一请求拼接。
                    let reason = Arc::new(RetireReason::FrameDesync(format!(
                        "write frame desync on {} for {method}: {written} of {} bytes written before the {}s budget expired",
                        self.endpoint,
                        bytes.len(),
                        budget.seconds()
                    )));
                    drop(writer);
                    self.mark_write_closed();
                    drop(guard);
                    self.retire(reason.clone()).await;
                    return Err(reason.in_flight());
                }
                Some(Ok(0)) => {
                    let reason = Arc::new(RetireReason::Io(format!(
                        "write to {}: the peer closed the write side",
                        self.endpoint
                    )));
                    drop(writer);
                    self.mark_write_closed();
                    drop(guard);
                    self.retire(reason.clone()).await;
                    return Err(reason.in_flight());
                }
                Some(Ok(n)) => written += n,
                Some(Err(e)) => {
                    let reason =
                        Arc::new(RetireReason::Io(format!("write to {}: {e}", self.endpoint)));
                    drop(writer);
                    self.mark_write_closed();
                    drop(guard);
                    self.retire(reason.clone()).await;
                    return Err(reason.in_flight());
                }
            }
        }
        let flushed = tokio::select! {
            biased;
            _ = closed.changed() => None,
            flushed = before_deadline(budget.deadline, writer.flush()) => Some(flushed),
        };
        match flushed {
            None => {
                drop(writer);
                self.mark_write_closed();
                drop(guard);
                Err(self.closed_in_flight())
            }
            Some(Some(Ok(()))) => {
                *guard = Some(writer);
                drop(guard);
                Ok(())
            }
            Some(Some(Err(e))) => {
                let reason = Arc::new(RetireReason::Io(format!("flush to {}: {e}", self.endpoint)));
                drop(writer);
                self.mark_write_closed();
                drop(guard);
                self.retire(reason.clone()).await;
                Err(reason.in_flight())
            }
            Some(None) => {
                let reason = Arc::new(RetireReason::FrameDesync(format!(
                    "write frame desync on {} for {method}: the full frame was written but not flushed before the {}s budget expired",
                    self.endpoint,
                    budget.seconds()
                )));
                drop(writer);
                self.mark_write_closed();
                drop(guard);
                self.retire(reason.clone()).await;
                Err(reason.in_flight())
            }
        }
    }

    /// 按流顺序校验一条完整帧，再交付结果或处理放弃标识（C-162 第 4 条）。
    /// `received_at` 是读完这一帧的时刻：应答是否赶在截止前以它为准。
    fn deliver(&self, line: &str, received_at: Instant) -> Result<(), String> {
        let text = line.trim_end_matches(['\r', '\n']);
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("malformed response line: {e}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "response line is not a JSON object".to_string())?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err("response line is not JSON-RPC 2.0".to_string());
        }
        let Some(raw_id) = object.get("id") else {
            return validate_notification(object);
        };
        let id = raw_id
            .as_u64()
            .filter(|id| *id >= 1)
            .ok_or_else(|| format!("response id {raw_id} is not a positive integer"))?;
        let outcome = validate_response(object)?;
        let mut calls = self.lock_calls();
        let Some(entry) = calls.pending.remove(&id) else {
            if calls.abandoned.remove(&id) {
                // 放弃标识上的首条有效迟到应答：丢弃并结清。
                return Ok(());
            }
            return Err(format!(
                "response id {id} was never sent or is already settled"
            ));
        };
        let Pending {
            tx,
            deadline,
            sent,
            timeout,
        } = entry;
        if !sent {
            // 未完整发送的标识不可能是该请求的应答：按第 4 条判错。
            return Err(format!(
                "response id {id} arrived before its request was fully sent"
            ));
        }
        if received_at >= deadline {
            // 截止后才收到的应答：本调用已经超时，这条按首条迟到应答丢弃结清。
            let _ = tx.send(Err(timeout));
            return Ok(());
        }
        let _ = tx.send(outcome);
        Ok(())
    }
}

fn validate_notification(object: &serde_json::Map<String, Value>) -> Result<(), String> {
    match object.get("method").and_then(Value::as_str) {
        Some(method) if !method.is_empty() => {}
        _ => return Err("frame carries neither an id nor a non-empty method".to_string()),
    }
    if object.contains_key("result") || object.contains_key("error") {
        return Err("notification carries result or error".to_string());
    }
    match object.get("params") {
        None | Some(Value::Object(_)) | Some(Value::Array(_)) => Ok(()),
        Some(_) => Err("notification params is neither an object nor an array".to_string()),
    }
}

fn validate_response(
    object: &serde_json::Map<String, Value>,
) -> Result<Result<Value, CallError>, String> {
    match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(Ok(result.clone())),
        (None, Some(error)) => {
            let error = error
                .as_object()
                .ok_or_else(|| "response error is not an object".to_string())?;
            let code = error
                .get("code")
                .and_then(Value::as_i64)
                .ok_or_else(|| "response error has no integer code".to_string())?;
            let code = i32::try_from(code)
                .map_err(|_| "response error code is out of range".to_string())?;
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| "response error has no string message".to_string())?;
            Ok(Err(CallError::Rpc {
                code,
                message: message.to_string(),
            }))
        }
        _ => Err("response carries neither or both of result and error".to_string()),
    }
}

/// 读任务：按流顺序校验完整帧，把应答交给等待者；协议错误终止整条连接
/// （错误行之后的合法行不得再交付）。
fn spawn_reader(conn: Arc<Connection>, read: Box<dyn AsyncRead + Unpin + Send>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(read);
        let mut closed = conn.closed.subscribe();
        let reason = loop {
            if conn.is_retired() {
                break None;
            }
            let mut buf = Vec::new();
            let read = tokio::select! {
                biased;
                _ = closed.changed() => break None,
                read = lines.read_until(b'\n', &mut buf) => read,
            };
            let n = match read {
                Ok(n) => n,
                Err(e) => {
                    break Some(Arc::new(RetireReason::Io(format!(
                        "read from {}: {e}",
                        conn.endpoint
                    ))))
                }
            };
            let received_at = Instant::now();
            if n == 0 {
                break Some(Arc::new(RetireReason::Closed(conn.eof_detail().await)));
            }
            // 完整帧以换行终止：EOF 截断的未完成行不是应答，不得交付（第 4 条）。
            if !buf.ends_with(b"\n") {
                break Some(Arc::new(RetireReason::Protocol(format!(
                    "response frame from {} ended before its newline terminator",
                    conn.endpoint
                ))));
            }
            let Ok(line) = std::str::from_utf8(&buf) else {
                break Some(Arc::new(RetireReason::Protocol(format!(
                    "response line from {} is not valid UTF-8",
                    conn.endpoint
                ))));
            };
            if let Err(detail) = conn.deliver(line, received_at) {
                break Some(Arc::new(RetireReason::Protocol(format!(
                    "protocol error from {}: {detail}",
                    conn.endpoint
                ))));
            }
        };
        if let Some(reason) = reason {
            conn.retire(reason).await;
        }
        // 先真实释放旧读半再置位：两侧都关闭才允许建替代连接（第 5 条）。
        drop(lines);
        conn.read_closed.store(true, Ordering::SeqCst);
        conn.notify_sides();
    });
}

impl Connection {
    /// 读侧结束时的根因：派生进程退出状态与 stderr 尾部都写进错误行。
    async fn eof_detail(&self) -> String {
        let status = {
            let mut child = self.child.lock().await;
            match child.as_mut() {
                Some(child) => child.try_wait().ok().flatten(),
                None => None,
            }
        };
        let detail = stderr_tail_text(&self.stderr_tail).await;
        let base = match status {
            Some(status) => format!(
                "daemon ({}) exited before responding ({status})",
                self.endpoint
            ),
            None => format!(
                "daemon ({}) closed the connection before responding",
                self.endpoint
            ),
        };
        with_stderr(base, &detail)
    }
}

/// 测试入口：一次默认预算的调用，与可应答判定的等价形态。
#[cfg(test)]
impl Connection {
    async fn call(&self, method: &str, params: Value) -> Result<Value, CallError> {
        self.request(method, params, Budget::starting_now(RESPONSE_TIMEOUT))
            .await
    }

    async fn probe(&self, timeout: Duration) -> bool {
        matches!(
            self.request(
                method::DAEMON_PING,
                Value::Null,
                Budget::starting_now(timeout)
            )
            .await,
            Ok(_) | Err(CallError::Rpc { .. })
        )
    }
}

fn queued_timeout(endpoint: &str, method: &str, budget: Budget) -> CallError {
    CallError::transport(
        RpcErrorCode::BackendError,
        format!(
            "no response from {endpoint} within {}s for {method}: the call budget expired while queued for write eligibility",
            budget.seconds()
        ),
    )
}

/// 服务连接形态：首次成功接入时固定（C-162 第 5 条）。
#[derive(Clone, Debug)]
enum ServiceForm {
    /// 常驻套接字：端点与接入的服务实例固定，换连接只接原端点与原实例。
    Resident {
        path: PathBuf,
        instance: PeerIdentity,
    },
    /// 瞬态 stdio：按原启动条件派生（旧子进程退出后）。
    Transient { bin: String },
}

/// 操作系统为连接对端提供的进程身份：PID + 进程启动标识。
#[derive(Clone, Debug, PartialEq, Eq)]
struct PeerIdentity {
    pid: u32,
    start_id: u64,
}

/// 实例比对：两项都一致且原实例仍存活才允许发送请求（C-162 第 5 条）。
///
/// 技术验证可直接给出两组身份值和存活状态，不经过真实连接。
fn instance_matches(first: &PeerIdentity, current: &PeerIdentity, alive: bool) -> bool {
    alive && first.pid == current.pid && first.start_id == current.start_id
}

/// `/proc/<pid>/stat` 的 starttime 字段：区分同一 PID 的两次启动。
fn process_start_id(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm 字段可能含空格与括号：从最后一个 ')' 之后数，starttime 是自 state
    // 起的第 20 个字段（整体第 22 个）。
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(19)?.parse().ok()
}

struct SessionState {
    /// 当前连接：可能正在收尾；None 表示尚未接入或旧连接已完全关闭。
    conn: Option<Arc<Connection>>,
    form: Option<ServiceForm>,
}

/// MCP 会话的服务入口：固定形态的首次接入、单条连接的并发复用与替代建连
/// （C-162 第 1、2、5 条）。
struct Session {
    /// 连接与形态：只在同步临界区内读写，收尾中的判断不排队。
    state: StdMutex<SessionState>,
    /// 首次接入与替代建连的串行化：并发调用共用同一条替代连接（第 5 条）。
    attaching: Mutex<()>,
}

impl Session {
    fn new() -> Self {
        Self::with_state(None, None)
    }

    fn with_state(conn: Option<Arc<Connection>>, form: Option<ServiceForm>) -> Self {
        Self {
            state: StdMutex::new(SessionState { conn, form }),
            attaching: Mutex::new(()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn current_connection(&self) -> Option<Arc<Connection>> {
        self.lock_state().conn.clone()
    }

    async fn call(&self, method: &str, params: Value, budget: Budget) -> Result<Value, CallError> {
        let conn = self.connection(budget).await?;
        conn.request(method, params, budget).await
    }

    /// 当前连接的就绪结论：健康即用；收尾未完成立即 1001；已完全关闭返回
    /// None，表示可以建替代连接（第 5 条）。
    fn ready_connection(&self) -> Option<Result<Arc<Connection>, CallError>> {
        let mut state = self.lock_state();
        let conn = state.conn.clone()?;
        if !conn.is_retired() {
            return Some(Ok(conn));
        }
        if !conn.sides_closed() {
            // 收尾中：不排队、不写旧连接，也不发起替代建连。
            return Some(Err(conn.closing_reject()));
        }
        state.conn = None;
        None
    }

    async fn connection(&self, budget: Budget) -> Result<Arc<Connection>, CallError> {
        if let Some(outcome) = self.ready_connection() {
            return outcome;
        }
        // 串行化建连：并发调用共用同一条替代连接（第 5 条）。
        let Some(_attaching) = before_deadline(budget.deadline, self.attaching.lock()).await else {
            return Err(CallError::transport(
                RpcErrorCode::BackendError,
                format!(
                    "no response within {}s: the service connection stayed busy",
                    budget.seconds()
                ),
            ));
        };
        if let Some(outcome) = self.ready_connection() {
            return outcome;
        }
        let form = self.lock_state().form.clone();
        let (conn, form) = match form {
            None => {
                let resident = agent_shell_rpc::endpoint::resident_socket_path();
                let (conn, form) = attach_first(resident.as_deref(), budget).await?;
                (conn, Some(form))
            }
            Some(ServiceForm::Resident { path, instance }) => {
                (reattach_resident(&path, &instance, budget).await?, None)
            }
            Some(ServiceForm::Transient { bin }) => (spawn_transient(&bin).await?, None),
        };
        let mut state = self.lock_state();
        if let Some(form) = form {
            state.form = Some(form);
        }
        state.conn = Some(Arc::clone(&conn));
        Ok(conn)
    }
}

/// 常驻形态换连接：只接原端点、只认同一个实例；失败候选等到两侧真实关闭后
/// 才允许下一次重试，不与下一次建连重叠（C-162 第 5 条）。
async fn reattach_resident(
    path: &Path,
    instance: &PeerIdentity,
    budget: Budget,
) -> Result<Arc<Connection>, CallError> {
    let (conn, current) = open_socket(path, budget).await?;
    let alive = process_start_id(instance.pid) == Some(instance.start_id);
    if instance_matches(instance, &current, alive) {
        return Ok(conn);
    }
    let detail = format!(
        "cannot reach the daemon instance attached to {}: recorded pid {} start {}; current pid {} start {}, original alive {alive}; open a new MCP session to select a service",
        path.display(),
        instance.pid,
        instance.start_id,
        current.pid,
        current.start_id
    );
    conn.retire(Arc::new(RetireReason::Io(detail.clone())))
        .await;
    // 失败候选同样计入连接上限：等它真实关闭，下一次重试才不与它重叠。
    conn.wait_closed().await;
    Err(CallError::transport(
        RpcErrorCode::DaemonUnavailable,
        detail,
    ))
}

/// 首次接入：选端点与形态并记录，之后同一会话不得重选（C-101、C-123、C-162 第 5 条）。
async fn attach_first(
    resident: Option<&Path>,
    budget: Budget,
) -> Result<(Arc<Connection>, ServiceForm), CallError> {
    if let Some(path) = socket_endpoint() {
        let (conn, instance) = open_socket(&path, budget).await?;
        return Ok((conn, ServiceForm::Resident { path, instance }));
    }
    if let Some(path) = resident {
        match open_socket(path, budget.capped(RESIDENT_CONNECT_TIMEOUT)).await {
            Ok((conn, instance)) => {
                // 可应答判定：短超时、无副作用的 `daemon.ping` 往返；旧 daemon 的
                // MethodNotFound 同样是应答。
                let probe = conn
                    .request(
                        method::DAEMON_PING,
                        Value::Null,
                        budget.capped(RESIDENT_PROBE_TIMEOUT),
                    )
                    .await;
                if matches!(probe, Ok(_) | Err(CallError::Rpc { .. })) {
                    return Ok((
                        conn,
                        ServiceForm::Resident {
                            path: path.to_path_buf(),
                            instance,
                        },
                    ));
                }
                let reason = Arc::new(RetireReason::Io(format!(
                    "resident endpoint {} did not answer daemon.ping",
                    path.display()
                )));
                conn.retire(reason).await;
                conn.wait_closed().await;
            }
            Err(error)
                if error
                    .render()
                    .contains(agent_shell_rpc::endpoint::PEER_REJECT_PREFIX) =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
    }
    let bin = find_daemon_binary()
        .map_err(|detail| CallError::transport(RpcErrorCode::DaemonUnavailable, detail))?;
    let conn = spawn_transient(&bin).await?;
    Ok((conn, ServiceForm::Transient { bin }))
}

/// 接入固定端点：连接、C-100 对端用户校验、记录对端进程身份。
async fn open_socket(
    path: &Path,
    budget: Budget,
) -> Result<(Arc<Connection>, PeerIdentity), CallError> {
    let unavailable =
        |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
    let connect_budget = budget.remaining();
    // tokio 的 connect 是「非阻塞 connect + 等可写」：backlog 满或端点进程被
    // SIGSTOP 时永不就绪。死线先于就绪裁决，超时按 1001 显式失败。
    let stream = match before_deadline(budget.deadline, UnixStream::connect(path)).await {
        None => {
            return Err(unavailable(format!(
                "cannot connect to daemon socket {} within {}s (AGENT_SHELL_SOCKET names the \
                 resident endpoint; drop it to auto-spawn a transient daemon)",
                path.display(),
                connect_budget.as_secs_f32()
            )))
        }
        Some(Err(e)) => {
            return Err(unavailable(format!(
                "cannot connect to daemon socket {}: {e} (AGENT_SHELL_SOCKET names the \
                 resident endpoint; drop it to auto-spawn a transient daemon)",
                path.display()
            )))
        }
        Some(Ok(stream)) => stream,
    };
    let peer = stream.peer_cred().map_err(|e| {
        unavailable(format!(
            "{} {}: cannot read peer credentials: {e}",
            agent_shell_rpc::endpoint::PEER_REJECT_PREFIX,
            path.display()
        ))
    })?;
    agent_shell_rpc::endpoint::verify_peer_uid(
        path,
        peer.uid(),
        agent_shell_rpc::endpoint::current_uid(),
    )
    .map_err(|detail| CallError::transport(RpcErrorCode::DaemonUnavailable, detail))?;
    let instance = peer_identity(
        &stream,
        peer.pid().and_then(|pid| u32::try_from(pid).ok()),
        path,
    )?;
    let (read, write) = stream.into_split();
    Ok((
        Connection::spawn(
            format!("socket {}", path.display()),
            false,
            None,
            None,
            Box::new(read),
            Box::new(write),
        ),
        instance,
    ))
}

// 测试开关：强制走 `pidfd_open` 回退，模拟没有 `SO_PEERPIDFD` 的发行版内核。
// 按线程而不是进程：用例并行运行时，其它用例的对端绑定校验不能被这里的
// 「内核没有 SO_PEERPIDFD」模拟影响（`#[tokio::test]` 默认单线程执行）。
#[cfg(test)]
thread_local! {
    static FORCE_PIDFD_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 内核绑定到进程对象的 pidfd。
///
/// 仅凭数字 PID 去查 `/proc/<pid>/stat` 不能证明启动标识属于该连接的对端：
/// 原进程可在读 `/proc` 前退出并被复用。pidfd 把采样锚定在同一个进程对象上——
/// 读启动标识前后它都存活，PID 因此没有被复用。
///
/// 首选 `SO_PEERPIDFD`（Linux 6.5+，内核在连接建立时记录对端进程）；该接口在
/// 既有发行版内核（如 Debian bullseye 的 5.10）不可用，此时退回 `pidfd_open`
/// 同一 PID 的进程对象（Linux 5.3+），仍与 `SO_PEERCRED` 的 PID 交叉核对。
struct PeerPidFd(libc::c_int);

impl PeerPidFd {
    /// 取当前连接对端的 pidfd：内核记录的对端 pidfd 不可用再按 PID 打开。
    fn for_peer(stream: &UnixStream, pid: u32) -> std::io::Result<Self> {
        #[cfg(test)]
        if FORCE_PIDFD_OPEN.with(std::cell::Cell::get) {
            return Self::open(pid);
        }
        match Self::from_stream(stream) {
            Ok(pidfd) => Ok(pidfd),
            Err(_) => Self::open(pid),
        }
    }

    /// `pidfd_open`：按 PID 打开进程对象；进程已退出时失败。
    fn open(pid: u32) -> std::io::Result<Self> {
        // SAFETY: pidfd_open takes (pid, flags) and returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(fd as libc::c_int))
    }

    /// `SO_PEERPIDFD`：内核在连接建立时记录的、指向该连接对端的 pidfd。
    fn from_stream(stream: &UnixStream) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        let mut pidfd: libc::c_int = -1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: getsockopt writes one c_int into `pidfd` with the declared length.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                &mut pidfd as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pidfd < 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        }
        Ok(Self(pidfd))
    }

    /// pidfd 所指进程的 PID（`/proc/self/fdinfo/<pidfd>` 的 `Pid` 行）。
    fn pid(&self) -> Option<u32> {
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", self.0)).ok()?;
        info.lines()
            .find_map(|line| line.strip_prefix("Pid:")?.trim().parse().ok())
    }

    /// 该进程仍存活：退出后 pidfd 变为可读（poll 报 POLLIN）。
    fn owner_alive(&self) -> bool {
        let mut fd = libc::pollfd {
            fd: self.0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads/writes the single pollfd it is given.
        let rc = unsafe { libc::poll(&mut fd, 1, 0) };
        rc >= 0 && fd.revents == 0
    }
}

impl Drop for PeerPidFd {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from getsockopt and is closed exactly once.
        unsafe { libc::close(self.0) };
    }
}

/// 对端身份必须由操作系统提供，且与当前连接的对端绑定：PID 来自 `SO_PEERCRED`，
/// pidfd 来自 `SO_PEERPIDFD`，启动标识来自 `/proc/<pid>/stat`；pidfd 指向的
/// 进程必须存活并在采样期间保持存活。缺失或无法绑定即校验失败（C-162 第 5 条）。
fn peer_identity(
    stream: &UnixStream,
    pid: Option<u32>,
    path: &Path,
) -> Result<PeerIdentity, CallError> {
    let unavailable =
        |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
    let pid = pid.ok_or_else(|| {
        unavailable(format!(
            "cannot bind daemon socket {} to a peer process: the OS reported no PID",
            path.display()
        ))
    })?;
    let pidfd = PeerPidFd::for_peer(stream, pid).map_err(|e| {
        unavailable(format!(
            "cannot bind daemon socket {} to its peer process: {e}",
            path.display()
        ))
    })?;
    bind_identity(pidfd, pid, path)
}

/// 用 pidfd 与启动标识证明两项信号属于同一实例：pidfd 的 `Pid` 必须等于
/// `SO_PEERCRED` 的 PID，采样前后进程都存活（存活期间 PID 不会被复用）。
fn bind_identity(pidfd: PeerPidFd, pid: u32, path: &Path) -> Result<PeerIdentity, CallError> {
    let unavailable =
        |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
    if pidfd.pid() != Some(pid) {
        return Err(unavailable(format!(
            "cannot bind daemon socket {} to peer pid {pid}: the connection's peer descriptor names another process",
            path.display()
        )));
    }
    let start_id = process_start_id(pid).ok_or_else(|| {
        unavailable(format!(
            "cannot read the process start identifier of pid {pid} serving {}",
            path.display()
        ))
    })?;
    if !pidfd.owner_alive() {
        return Err(unavailable(format!(
            "the process serving {} (pid {pid}) exited while its instance identity was sampled",
            path.display()
        )));
    }
    Ok(PeerIdentity { pid, start_id })
}

/// 派生瞬态 daemon（stdio 承载 JSON-RPC），stderr 收尾部供诊断。
async fn spawn_transient(bin: &str) -> Result<Arc<Connection>, CallError> {
    let unavailable =
        |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
    let mut child = Command::new(bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| unavailable(format!("spawn {bin}: {e}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| unavailable(format!("{bin} has no stdin")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| unavailable(format!("{bin} has no stdout")))?;
    let stderr_tail = child.stderr.take().map(spawn_stderr_drain);
    Ok(Connection::spawn(
        format!("spawned {bin}"),
        true,
        Some(child),
        stderr_tail,
        Box::new(stdout),
        Box::new(stdin),
    ))
}

/// 连接在应答前结束（EOF）：daemon 退出或端点对端关闭。
///
/// 派生形态 stdout 随子进程退出而关闭，`try_wait` 通常已能给出退出状态；未收割到
/// 时只少一行状态，不改变「显式失败 + stderr 根因」的语义。
#[cfg(test)]
async fn closed_error(
    endpoint: &str,
    tail: &Option<Arc<Mutex<VecDeque<u8>>>>,
    status: Option<std::process::ExitStatus>,
) -> CallError {
    let detail = stderr_tail_text(tail).await;
    let base = match status {
        Some(status) => format!("daemon ({endpoint}) exited before responding ({status})"),
        None => format!("daemon ({endpoint}) closed the connection before responding"),
    };
    CallError::transport(RpcErrorCode::DaemonUnavailable, with_stderr(base, &detail))
}

/// 追加 stderr 尾部：空输出不加分隔符，错误行保持单行。
fn with_stderr(mut message: String, detail: &str) -> String {
    if !detail.is_empty() {
        message.push_str("; daemon stderr: ");
        message.push_str(detail);
    }
    message
}

/// 派生 daemon 的 stderr 尾部缓冲：后台任务持续排空管道（管道写满会让 daemon
/// 阻塞），只保留最近 [`STDERR_TAIL_CAP`] 字节供退出诊断。
fn spawn_stderr_drain(mut stderr: tokio::process::ChildStderr) -> Arc<Mutex<VecDeque<u8>>> {
    let tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_CAP)));
    let shared = Arc::clone(&tail);
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut buf = shared.lock().await;
                    buf.extend(&chunk[..n]);
                    if buf.len() > STDERR_TAIL_CAP {
                        let excess = buf.len() - STDERR_TAIL_CAP;
                        buf.drain(..excess);
                    }
                }
            }
        }
    });
    tail
}

/// 错误行里引用的 stderr 末段上限与行数上限。
///
/// 缓冲本身按 [`STDERR_TAIL_CAP`] 保留（诊断需要），但错误信息面向用户：一次工具
/// 失败不得变成上千行日志，只引用最后几行。
const STDERR_ERROR_BYTES: usize = 2 * 1024;
const STDERR_ERROR_LINES: usize = 4;

/// 尾部缓冲的可读文本（无缓冲或空输出时为空串）。
///
/// 只取最后 [`STDERR_ERROR_BYTES`] 字节与最后 [`STDERR_ERROR_LINES`] 行，换行折叠为
/// ` | `，错误行保持单行可读。
async fn stderr_tail_text(tail: &Option<Arc<Mutex<VecDeque<u8>>>>) -> String {
    let Some(tail) = tail else {
        return String::new();
    };
    let buf = tail.lock().await;
    let start = buf.len().saturating_sub(STDERR_ERROR_BYTES);
    let bytes: Vec<u8> = buf.iter().skip(start).copied().collect();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let kept = &lines[lines.len().saturating_sub(STDERR_ERROR_LINES)..];
    kept.join(" | ")
}

/// 首个应答行超时：派生形态下把单实例锁等待这一常见根因写进错误，操作方据此
/// 改为接入常驻实例，而不是把上限当修复。
fn no_response_error(endpoint: &str, spawned: bool, method: &str, timeout: Duration) -> CallError {
    let hint = if spawned {
        "; a spawned daemon waits up to 30s on the session single-instance lock when a \
         resident daemon holds it — point AGENT_SHELL_SOCKET at the resident endpoint to reuse it"
    } else {
        ""
    };
    CallError::transport(
        RpcErrorCode::BackendError,
        format!(
            "no response from {endpoint} within {}s for {method}{hint}",
            timeout.as_secs_f32()
        ),
    )
}

/// 显式端点：`AGENT_SHELL_SOCKET`（空白视为未设置；判据在
/// `agent_shell_rpc::endpoint`，与命令面 `--socket` 同源）。
fn socket_endpoint() -> Option<PathBuf> {
    std::env::var_os("AGENT_SHELL_SOCKET")
        .map(PathBuf::from)
        .filter(|path| !agent_shell_rpc::endpoint::is_blank(path))
}

/// MCP server——桥接 MCP 工具调用到 agent-shell daemon。
pub struct AgentShellMcpServer {
    session: Session,
    /// 传输层的收包台账：`call_tool` 按请求标识取本调用的起算时刻。
    receipts: Receipts,
}

impl AgentShellMcpServer {
    /// 构造 MCP server。连接按需建立：daemon 不可达是工具调用的错误（1001），
    /// 不是进程启动失败——客户端拿到的必须是可读的项目错误码。
    pub fn new() -> Self {
        Self::with_receipts(Arc::new(StdMutex::new(HashMap::new())))
    }

    /// 注入收包台账：`run_stdio` 的传输层包装与本次会话共用同一张表。
    fn with_receipts(receipts: Receipts) -> Self {
        Self {
            session: Session::new(),
            receipts,
        }
    }

    /// 测试注入：直接给出一段已建立的连接，不经过端点选择。
    #[cfg(test)]
    fn with_connection(conn: Arc<Connection>) -> Self {
        // 固定形态指向不存在的二进制：任何意外的替代建连都会立即失败，而不会
        // 探到宿主上的常驻端点。
        Self::with_state(
            Some(ServiceForm::Transient {
                bin: "/nonexistent/agent-shell-daemon".into(),
            }),
            Some(conn),
        )
    }

    /// 测试注入：给定固定形态与当前连接（替代建连用例）。
    #[cfg(test)]
    fn with_state(form: Option<ServiceForm>, conn: Option<Arc<Connection>>) -> Self {
        Self {
            session: Session::with_state(conn, form),
            receipts: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// 测试注入：固定形态、当前连接与收包台账同时给定（预算起点用例）。
    #[cfg(test)]
    fn with_state_and_receipts(
        form: Option<ServiceForm>,
        conn: Option<Arc<Connection>>,
        receipts: Receipts,
    ) -> Self {
        Self {
            session: Session::with_state(conn, form),
            receipts,
        }
    }

    /// 本请求在传输层的收包时刻；台账缺失（直接调用 handler 的测试）退化为
    /// 当前时刻，调用侧仍从同一处起算。
    fn take_receipt(&self, id: &RequestId) -> Instant {
        self.receipts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id)
            .unwrap_or_else(Instant::now)
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value, CallError> {
        self.rpc_until(method, params, Budget::starting_now(RESPONSE_TIMEOUT))
            .await
    }

    /// 带自定义死线的远程调用：死线随方法分发，长等待不放大其它工具预算。
    async fn rpc_until(
        &self,
        method: &str,
        params: Value,
        budget: Budget,
    ) -> Result<Value, CallError> {
        self.session.call(method, params, budget).await
    }

    /// 构建 18 个注册工具。
    fn build_tools() -> Vec<Tool> {
        vec![
            // Core 7 tools (§17.3)
            make_tool(
                "list_windows",
                "列出窗口，含 app_id/title/pid/geometry/workspace/stacking_order/states/window_type/keep_above；可按 app_id 或工作区原生标识过滤",
                json!({
                    "type": "object",
                    "properties": {
                        "app_id": {"type": "string", "description": "应用标识过滤（子串匹配，与命令面 windows list 一致）"},
                        "workspace": {"type": "string", "description": "工作区原生标识（windows list 的 workspace 列，与 workspaces list 的 id 同源），精确匹配"}
                    }
                }),
            ),
            make_tool(
                "focus_window",
                "聚焦窗口：按 window_id（原生标识，精确）或 app_id/title/pid 定位；多命中报歧义",
                json!({
                    "type": "object",
                    "properties": { "app_id": {"type":"string"}, "title": {"type":"string"}, "pid": {"type":"integer"}, "window_id": {"type":"string"}},
                    "anyOf": [{"required":["window_id"]},{"required":["app_id"]},{"required":["title"]},{"required":["pid"]}]
                }),
            ),
            make_tool(
                "click_element",
                "语义化点击元素：按无障碍角色+名称定位并触发动作接口；定位不到或无障碍不可用时按 fallback_coordinate 坐标点击",
                json!({
                    "type": "object",
                    "properties": {
                        "role": {"type":"string","enum":["button","menu_item","checkbox"],"description": "无障碍角色（AT-SPI 角色名归一匹配）"},
                        "name": {"type":"string","description": "无障碍名称（精确匹配）"},
                        "fallback_coordinate": {"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2,"description": "坐标兜底 [x, y]：元素未命中或无障碍不可达时使用"}
                    },
                    "anyOf": [{"required":["role"]},{"required":["name"]}]
                }),
            ),
            make_tool(
                "screenshot",
                "截图：全屏/窗口/区域，返回文件路径；门户确认等待由 wait/wait_ms 控制",
                json!({
                    "type": "object",
                    "properties": {
                        "target": {"type":"string","enum":["screen","window","area"]},
                        "window": {"type":"string"},
                        "area": {"type":"array","items":{"type":"integer"},"minItems":4,"maxItems":4},
                        "wait": {
                            "type": "string",
                            "description": "门户确认等待（人类可读时长，如 `30s`、`500ms`），与 `wait_ms` 二选一；缺省 3s，范围 500ms~120s"
                        },
                        "wait_ms": {
                            "type": "integer",
                            "minimum": agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                            "maximum": agent_shell_rpc::MAX_CAPTURE_WAIT_MS,
                            "description": "门户确认等待毫秒，与 `wait` 二选一"
                        }
                    }
                }),
            ),
            make_tool(
                "wait_for_window",
                "等待窗口出现，带超时",
                json!({
                    "type": "object",
                    "properties": {
                        "app_id": {"type":"string"},
                        "timeout": {"type":"string", "description": "人类可读超时时长（如 `10s`、`500ms`、`2m`、`1h`），与 CLI `--timeout` 对齐；与 `timeout_ms` 二选一"},
                        "timeout_ms": {"type":"integer","minimum":0,"default":15000, "description": "超时毫秒（默认 15000）；已被 `timeout` 取代，保留兼容"}
                    },
                    "required": ["app_id"]
                }),
            ),
            make_tool(
                "query_a11y_elements",
                "查询无障碍元素：按角色、按名称或全树（all=true）三种方式，角色与名称可组合；结果含 count 与 elements（bus_name/path/name/role/role_code/states）",
                json!({
                    "type": "object",
                    "properties": {
                        "role": {"type":"string", "description": "角色过滤（AT-SPI 角色名归一匹配，如 button/menu item/checkbox）"},
                        "name": {"type":"string", "description": "名称过滤（精确匹配）"},
                        "all": {"type":"boolean","default":false, "description": "全树查询开关：无 role/name 时必须为 true；提供过滤条件时仍按条件过滤"}
                    }
                }),
            ),
            make_tool(
                "subscribe_events",
                "订阅桌面事件（filter 取值见事件词表：类别名如 window/workspace，或事件名如 WindowOpened）。MCP 无流式通知通道，仅返回订阅句柄（subscriber_id），事件不投递到本连接",
                json!({
                    "type": "object",
                    "properties": {
                        "events": {"type":"array","items":{"type":"string"}, "description": "事件过滤词表（逗号连接后作为订阅过滤器）；缺省订阅全部"}
                    }
                }),
            ),
            // Extension 11 tools (§21.35) — total 18
            make_tool(
                "security_check",
                "检查某操作是否被授权：返回安全策略真值；可选 operation 附带该操作名的判定（allow/confirm/deny，与门禁同源）",
                json!({"type":"object","properties":{"operation":{"type":"string","description":"操作名（如 screenshot.capture / windows.focus / mount.mount）；省略则只返回策略真值"}}}),
            ),
            make_tool(
                "daemon_status",
                "daemon 状态和 portal session",
                json!({"type":"object"}),
            ),
            make_tool(
                "ime_set_engine",
                "切换输入法引擎",
                json!({"type":"object","properties":{"engine":{"type":"string"}},"required":["engine"]}),
            ),
            make_tool(
                "ime_type",
                "通过输入法输入文本（支持非 ASCII）",
                json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            ),
            make_tool(
                "set_brightness",
                "设置屏幕亮度 0-100",
                json!({"type":"object","properties":{"value":{"type":"integer","minimum":0,"maximum":100}},"required":["value"]}),
            ),
            make_tool(
                "file_picker",
                "打开文件选择器并返回路径",
                json!({"type":"object"}),
            ),
            make_tool(
                "file_trash",
                "移动文件到回收站",
                json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            ),
            make_tool(
                "default_app_get",
                "查询默认应用",
                json!({"type":"object","properties":{"mime":{"type":"string"}},"required":["mime"]}),
            ),
            make_tool(
                "default_app_set",
                "设置默认应用",
                json!({"type":"object","properties":{"mime":{"type":"string"},"app":{"type":"string"}},"required":["mime","app"]}),
            ),
            make_tool("bluetooth_scan", "扫描蓝牙设备", json!({"type":"object"})),
            make_tool(
                "list_timers",
                "列出 systemd timer",
                json!({"type":"object"}),
            ),
        ]
    }

    /// 将工具名映射到 daemon RPC 方法 + 参数适配。
    ///
    /// MCP 工具 schema（§17.3）与 daemon RPC 参数契约不同——此函数完成从
    /// MCP 参数到 RPC 参数的转换。需要多步 RPC 的工具（定位后再操作、参数
    /// 组合校验）返回 `Ok(None)`，由 [`Self::execute_tool`] 分派；参数本身
    /// 不合法返回 `Err`（不静默丢弃声明过的入参）。
    fn map_tool(tool_name: &str, args: &Value) -> Result<Option<(&'static str, Value)>, String> {
        let mapped = match tool_name {
            "list_windows" => {
                // app_id → 命令面同名的 filter；workspace → 服务侧工作区谓词。
                // 原值转发：类型校验由服务端统一执行（不在投射层静默丢弃）。
                let filter = args.get("app_id").cloned().unwrap_or(Value::Null);
                let workspace = args.get("workspace").cloned().unwrap_or(Value::Null);
                (
                    "windows.list",
                    json!({ "filter": filter, "workspace": workspace }),
                )
            }
            "focus_window" | "wait_for_window" | "click_element" | "screenshot" => {
                // 多步解析或入参组合校验：由 execute_tool 处理。
                return Ok(None);
            }
            "query_a11y_elements" => {
                // 三个入参原样转发：daemon 侧负责类型校验与「必须有 role/name 或 all」。
                let p = json!({
                    "role": args.get("role"),
                    "name": args.get("name"),
                    "all": args.get("all"),
                });
                ("a11y.query", p)
            }
            "subscribe_events" => {
                let filter = event_filter(args)?;
                ("events.subscribe", json!({ "filter": filter }))
            }
            "security_check" => {
                let operation = args.get("operation").cloned().unwrap_or(Value::Null);
                ("security.status", json!({ "operation": operation }))
            }
            "daemon_status" => ("daemon.status", json!({})),
            "ime_set_engine" => ("ime.engine.set", args.clone()),
            "ime_type" => ("ime.type", args.clone()),
            "set_brightness" => ("brightness.set", args.clone()),
            "file_picker" => ("file.pick", args.clone()),
            "file_trash" => ("file.trash", args.clone()),
            "default_app_get" => ("mime.get", args.clone()),
            "default_app_set" => ("mime.set", args.clone()),
            "bluetooth_scan" => ("bluetooth.scan", json!({})),
            "list_timers" => ("timer.list", json!({})),
            _ => return Err(format!("unknown tool: {tool_name}")),
        };
        Ok(Some(mapped))
    }

    /// 执行工具调用——处理需要多步 RPC 的工具（如 focus_window 先解析再操作）。
    #[cfg(test)]
    async fn execute_tool(&self, tool_name: &str, args: &Value) -> Result<Value, CallError> {
        self.execute_tool_at(tool_name, args, Instant::now()).await
    }

    /// 工具入口的带时间戳形态：`received` 是 MCP 收到完整请求的时刻，各工具
    /// 的原死线都从它起算（C-162 第 1 条）。
    async fn execute_tool_at(
        &self,
        tool_name: &str,
        args: &Value,
        received: Instant,
    ) -> Result<Value, CallError> {
        match tool_name {
            "focus_window" => self.execute_focus_window(args).await,
            "wait_for_window" => self.execute_wait_for_window(args).await,
            "click_element" => self.execute_click_element(args).await,
            "screenshot" => self.execute_screenshot(args, received).await,
            _ => {
                let (method, params) =
                    match Self::map_tool(tool_name, args).map_err(CallError::local)? {
                        Some(m) => m,
                        None => return Err(CallError::local(format!("unknown tool: {tool_name}"))),
                    };
                if method == method::DAEMON_STATUS {
                    return self
                        .rpc_until(
                            method,
                            params,
                            Budget::from_receipt(received, RESPONSE_TIMEOUT),
                        )
                        .await;
                }
                self.rpc(method, params).await
            }
        }
    }

    /// click_element：`a11y.query` 按 role/name 定位 → `a11y.action` 触发动作接口。
    ///
    /// 与命令面同语义：零命中或无障碍不可达时用 `fallback_coordinate` 坐标
    /// 点击兜底（无兜底则如实报错）；多命中不猜——报歧义并要求收窄条件
    /// （契约：目标解析多命中必须报错）。
    async fn execute_click_element(&self, args: &Value) -> Result<Value, CallError> {
        let role = args.get("role").and_then(Value::as_str);
        let name = args.get("name").and_then(Value::as_str);
        if role.is_none() && name.is_none() {
            return Err(CallError::local(
                "click_element requires `role` and/or `name`",
            ));
        }
        let fallback = parse_fallback_coordinate(args).map_err(CallError::local)?;

        let located = self
            .rpc(
                "a11y.query",
                json!({ "role": role, "name": name, "all": false }),
            )
            .await;
        let elements = match located {
            Ok(value) => value
                .get("elements")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            Err(e) => {
                // 无障碍不可达：有坐标兜底就走兜底，否则原样上抛（错误码不降级）。
                return match fallback {
                    Some((x, y)) => self.click_at(x, y).await,
                    None => Err(e),
                };
            }
        };
        if elements.is_empty() {
            return match fallback {
                Some((x, y)) => self.click_at(x, y).await,
                None => Err(CallError::local(format!(
                    "a11y element not found (role={role:?}, name={name:?}); \
                     pass `fallback_coordinate` for a coordinate click"
                ))),
            };
        }
        if elements.len() > 1 {
            let candidates: Vec<String> = elements
                .iter()
                .take(5)
                .map(|el| {
                    format!(
                        "{:?} ({}) at {}",
                        el.get("name").and_then(Value::as_str).unwrap_or("?"),
                        el.get("role").and_then(Value::as_str).unwrap_or("?"),
                        el.get("path").and_then(Value::as_str).unwrap_or("?"),
                    )
                })
                .collect();
            return Err(CallError::local(format!(
                "a11y element ambiguous: {} matches for role={role:?}, name={name:?}; \
                 narrow `role`/`name`; candidates: {}",
                elements.len(),
                candidates.join(", ")
            )));
        }
        let element = &elements[0];
        let path = element
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| CallError::local("malformed a11y.query element: missing path"))?;
        let bus = element.get("bus_name").and_then(Value::as_str);
        let action = self
            .rpc("a11y.action", json!({ "path": path, "bus": bus }))
            .await;
        match action {
            Ok(value) => Ok(value),
            Err(e) => match fallback {
                Some((x, y)) => self.click_at(x, y).await,
                None => Err(e),
            },
        }
    }

    /// 坐标兜底点击（`input.send` click，左键 + 绝对坐标）；结果原样返回。
    async fn click_at(&self, x: i64, y: i64) -> Result<Value, CallError> {
        self.rpc(
            "input.send",
            json!({ "kind": "click", "payload": { "button": "left", "at": [x, y] } }),
        )
        .await
    }

    /// screenshot：`target` 选择器决定实际捕获范围（全屏 / 窗口 / 区域）。
    ///
    /// 选择器与其它入参冲突时报错，不静默丢弃——否则 `target` 形同虚设。
    /// 死线是「确认等待值 + 2 秒」，自 MCP 收到完整请求起算，排队不缩短传给
    /// 服务的等待值（C-162 第 1 条）；等待预算的上界由 `screenshot_params`
    /// 按 rpc 常量本地拒绝。
    async fn execute_screenshot(
        &self,
        args: &Value,
        received: Instant,
    ) -> Result<Value, CallError> {
        let params = screenshot_params(args).map_err(CallError::local)?;
        let wait_ms = params
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(agent_shell_rpc::DEFAULT_CAPTURE_WAIT_MS);
        self.rpc_until(
            method::SCREENSHOT_CAPTURE,
            params,
            Budget::from_receipt(received, screenshot_rpc_timeout(wait_ms)),
        )
        .await
    }

    /// focus_window: 先 windows.list 取列表，按 window_id/app_id/title/pid
    /// 解析 native_id，再 windows.op focus。
    ///
    /// 选择条件至少给一个：缺省即参数非法，本地失败、不触达服务（与
    /// `click_element` 的 `anyOf` + 本地 guard 同一做法）。
    async fn execute_focus_window(&self, args: &Value) -> Result<Value, CallError> {
        ensure_focus_selector(args)?;

        // 1. 取窗口列表
        let list_result = self
            .rpc("windows.list", json!({ "filter": Value::Null }))
            .await?;
        let windows: Vec<agent_shell_rpc::WindowEntry> =
            serde_json::from_value(list_result.get("windows").cloned().unwrap_or(Value::Null))
                .map_err(|e| {
                    CallError::transport(
                        RpcErrorCode::BackendError,
                        format!("malformed windows.list response: {e}"),
                    )
                })?;

        // 2. 按 window_id/app_id/title/pid 解析目标（多命中报歧义，见 resolve_target）
        let native_id = resolve_target(args, &windows)?;

        // 3. 发 windows.op focus
        let op_params = json!({ "op": "focus", "target": native_id });
        self.rpc("windows.op", op_params).await
    }

    /// wait_for_window: 轮询 windows.list + filter，直到匹配或超时。
    async fn execute_wait_for_window(&self, args: &Value) -> Result<Value, CallError> {
        let app_id = args
            .get("app_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CallError::local("missing required param: app_id"))?;
        let timeout_ms = Self::resolve_timeout_ms(args).map_err(CallError::local)?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);

        loop {
            let list_result = self
                .rpc("windows.list", json!({ "filter": app_id }))
                .await?;

            let windows = list_result.get("windows").and_then(|v| v.as_array());
            if let Some(wins) = windows {
                if !wins.is_empty() {
                    return Ok(json!({"found": true, "app_id": app_id, "window": wins[0]}));
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(json!({"found": false, "app_id": app_id, "timeout_ms": timeout_ms}));
            }
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(200))).await;
        }
    }

    /// wait_for_window 的 `timeout`（人类可读时长）与 `timeout_ms`（毫秒）
    /// 二选一解析，缺省 15000ms。二者同时给出报错；`timeout` 复用 CLI
    /// `--timeout` 的 `agent_shell_rpc::duration::parse_duration` 语义。
    fn resolve_timeout_ms(args: &Value) -> Result<u64, String> {
        let timeout = args.get("timeout");
        let timeout_ms = args.get("timeout_ms");
        if timeout.is_some() && timeout_ms.is_some() {
            return Err("timeout 与 timeout_ms 二选一，不能同时提供".to_string());
        }
        if let Some(v) = timeout {
            let spec = v
                .as_str()
                .ok_or("timeout 必须为字符串（如 `10s`、`500ms`、`2m`、`1h`）")?;
            return agent_shell_rpc::duration::parse_duration(spec);
        }
        // timeout_ms 为负整数时显式报错（schema 亦声明 minimum:0）；非整数
        // （浮点/字符串）仍按缺省 15000 处理，与原 as_u64().unwrap_or(15000)
        // 行为一致（不回退）。
        if let Some(n) = timeout_ms.and_then(|v| v.as_i64()) {
            if n < 0 {
                return Err("timeout_ms 必须为非负整数".to_string());
            }
        }
        Ok(timeout_ms.and_then(|v| v.as_u64()).unwrap_or(15_000))
    }
}

impl Default for AgentShellMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerHandler for AgentShellMcpServer {
    fn get_info(&self) -> ServerInfo {
        server_info()
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(Self::build_tools())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        // 预算从传输层收到完整帧起算（C-162 第 1 条）：rmcp 从取包到 handler
        // 首次被调度的延迟属于调用已用掉的时间，排队、建连、写入都不重置死线。
        let received = self.take_receipt(&context.id);
        let tool_name = request.name.to_string();
        let args: Value = request
            .arguments
            .as_ref()
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);

        async move {
            let result = self.execute_tool_at(&tool_name, &args, received).await;
            match result {
                Ok(value) => {
                    let text =
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                    result.structured_content = Some(value);
                    Ok(result.into())
                }
                // 本地失败也是工具错误，内容为 `RPC error <code>: <message>`。
                Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e.render())]).into()),
            }
        }
    }
}

/// 构建 Tool 实例。
fn make_tool(name: &'static str, desc: &'static str, schema: Value) -> Tool {
    let mut tool = Tool::default();
    tool.name = Cow::Borrowed(name);
    tool.description = Some(Cow::Borrowed(desc));
    tool.input_schema = Arc::new(schema.as_object().cloned().unwrap_or_default());
    tool
}

/// 握手信息：指令字段 + 工具能力声明。
///
/// 工具能力必须显式声明——调用方据此判定 `tools/list` 与 `tools/call` 可用；
/// 空 capabilities 会被读成「本服务不提供工具」。
fn server_info() -> ServerInfo {
    let mut info = ServerInfo::default();
    info.instructions = Some("agent-shell MCP server for Linux desktop automation".into());
    info.capabilities = ServerCapabilities::builder().enable_tools().build();
    info
}

/// `subscribe_events.events` → daemon `events.subscribe` 的 `filter` 串。
///
/// 词表值由 daemon 校验（非法值返回 InvalidParams 并列出全部合法取值）；
/// 空数组与缺省同义：订阅全部事件。
fn event_filter(args: &Value) -> Result<Option<String>, String> {
    let Some(value) = args.get("events").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or("subscribe_events events must be an array of strings")?;
    let mut tokens = Vec::with_capacity(items.len());
    for item in items {
        tokens.push(
            item.as_str()
                .ok_or("subscribe_events events must be an array of strings")?,
        );
    }
    Ok((!tokens.is_empty()).then(|| tokens.join(",")))
}

/// `screenshot.area` → `[x, y, width, height]`。
///
/// 非 4 元、非整数或超出 32 位像素域一律报错——坏载荷不得被静默忽略后
/// 变成另一种捕获范围。
fn parse_area(args: &Value) -> Result<Option<[i32; 4]>, String> {
    let Some(value) = args.get("area").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or("screenshot area must be [x, y, width, height]")?;
    if items.len() != 4 {
        return Err("screenshot area must be [x, y, width, height]".to_string());
    }
    let mut out = [0i32; 4];
    for (slot, item) in out.iter_mut().zip(items) {
        let value = item
            .as_i64()
            .ok_or("screenshot area components must be integers")?;
        *slot = i32::try_from(value)
            .map_err(|_| "screenshot area component out of 32-bit pixel range".to_string())?;
    }
    Ok(Some(out))
}

/// screenshot 的传输死线：确认等待 + 固定余量（与 CLI `SCREENSHOT_RPC_MARGIN`
/// 同口径）。调用方据此保证 daemon 的确认结论先于传输上限到达。
fn screenshot_rpc_timeout(wait_ms: u64) -> Duration {
    Duration::from_millis(wait_ms) + SCREENSHOT_RPC_MARGIN
}

/// `screenshot.target` 选择器语义 → `screenshot.capture` 参数。
///
/// `target` 显式给出时与 window/area 的组合必须自洽，冲突即报错；缺省时按
/// 已给入参推断（区域 → 区域捕获，窗口 → 窗口捕获，否则全屏）。
fn screenshot_params(args: &Value) -> Result<Value, String> {
    let window = args.get("window").and_then(Value::as_str);
    let area = parse_area(args)?;
    let target = match args.get("target") {
        None | Some(Value::Null) => match (area, window) {
            (Some(_), _) => "area",
            (None, Some(_)) => "window",
            (None, None) => "screen",
        },
        Some(Value::String(s)) => match s.as_str() {
            "screen" | "window" | "area" => s.as_str(),
            other => {
                return Err(format!(
                    "unknown screenshot target: {other} (expect screen|window|area)"
                ))
            }
        },
        Some(_) => return Err("screenshot target must be a string".to_string()),
    };
    let (window, area) = match target {
        "screen" => {
            if window.is_some() || area.is_some() {
                return Err(
                    "screenshot target=screen takes neither `window` nor `area`".to_string()
                );
            }
            (None, None)
        }
        "window" => {
            let window = window.ok_or("screenshot target=window requires `window`")?;
            if area.is_some() {
                return Err("screenshot target=window takes `window` but not `area`".to_string());
            }
            (Some(window), None)
        }
        _ => {
            let area = area.ok_or("screenshot target=area requires `area`")?;
            if window.is_some() {
                return Err("screenshot target=area takes `area` but not `window`".to_string());
            }
            (None, Some(area))
        }
    };
    // 门户确认等待随本次调用进 RPC：缺省值由 rpc 常量给出，越界值在本地拒绝
    // （与 daemon 侧同一口径），不要把无效预算送到远端再等它回参数错误。
    let wait_ms = screenshot_wait_ms(args)?;
    let output_path = format!("/tmp/agent-shell-mcp-{}.ppm", std::process::id());
    Ok(json!({
        "window": window,
        "area": area,
        "output_path": output_path,
        "wait_ms": wait_ms,
    }))
}

/// `screenshot.wait`（人类可读时长）或 `screenshot.wait_ms` → 毫秒，缺省取 rpc 默认。
///
/// 参数名、类型、取值与校验是 C-013 的唯一入参例外（C-162 第 1 条）：两个等待
/// 参数只能给一个，`null` 是类型错误而不是「未提供」，非法输入不得送到服务。
fn screenshot_wait_ms(args: &Value) -> Result<u64, String> {
    let wait = args.get("wait");
    let wait_ms = args.get("wait_ms");
    if wait.is_some() && wait_ms.is_some() {
        return Err("wait 与 wait_ms 二选一，不能同时提供".to_string());
    }
    let ms = match (wait, wait_ms) {
        (Some(v), None) => {
            let spec = v.as_str().ok_or("wait 必须为字符串（如 `30s`、`500ms`）")?;
            agent_shell_rpc::duration::parse_duration(spec).map_err(|e| format!("wait: {e}"))?
        }
        (None, Some(v)) => v.as_u64().ok_or("wait_ms 必须为非负整数")?,
        (None, None) => agent_shell_rpc::DEFAULT_CAPTURE_WAIT_MS,
        (Some(_), Some(_)) => unreachable!("both wait forms rejected above"),
    };
    if !(agent_shell_rpc::MIN_CAPTURE_WAIT_MS..=agent_shell_rpc::MAX_CAPTURE_WAIT_MS).contains(&ms)
    {
        return Err(format!(
            "screenshot wait must be between {}ms and {}ms",
            agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
            agent_shell_rpc::MAX_CAPTURE_WAIT_MS
        ));
    }
    Ok(ms)
}

/// `click_element.fallback_coordinate` → `[x, y]`。
fn parse_fallback_coordinate(args: &Value) -> Result<Option<(i64, i64)>, String> {
    let Some(value) = args.get("fallback_coordinate").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or("fallback_coordinate must be [x, y] integers")?;
    if items.len() != 2 {
        return Err("fallback_coordinate must be [x, y] integers".to_string());
    }
    let (Some(x), Some(y)) = (items[0].as_i64(), items[1].as_i64()) else {
        return Err("fallback_coordinate must be [x, y] integers".to_string());
    };
    Ok(Some((x, y)))
}

/// `focus_window` 的选择条件：至少给一个（schema `anyOf` 的本地对应判据）。
///
/// 全部缺省时 `resolve_target` 只能拼出空 label 的「未命中」文案，把参数问题伪装成
/// 目标不存在；这里先按参数非法显式失败，且先于 `windows.list`，无效 RPC。
fn ensure_focus_selector(args: &Value) -> Result<(), CallError> {
    const KEYS: [&str; 4] = ["window_id", "app_id", "title", "pid"];
    let present = KEYS
        .iter()
        .any(|key| args.get(*key).is_some_and(|value| !value.is_null()));
    if present {
        return Ok(());
    }
    Err(CallError::local(
        "focus_window requires one of window_id/app_id/title/pid",
    ))
}

/// 从 `windows.list` 结果中按 window_id/app_id/title/pid 解析目标窗口。
///
/// 选择条件优先级：window_id（原生标识精确，含花括号等价）→ app_id（精确）→
/// title（子串包含）→ pid（精确）。判定在
/// [`agent_shell_rpc::window_target`]，与命令面同源：
/// - 命中的那一档多命中即报歧义（匹配数 + 候选），不得静默取首个；
/// - 显式 `window_id` 失配即报未命中，绝不落回其余模糊条件——显式标识被静默忽略会
///   把写操作施加到另一扇窗口上。
fn resolve_target(
    args: &Value,
    windows: &[agent_shell_rpc::WindowEntry],
) -> Result<String, CallError> {
    use agent_shell_rpc::window_target;

    fn pick<'a>(
        windows: &'a [agent_shell_rpc::WindowEntry],
        label: String,
        matches: Vec<&'a agent_shell_rpc::WindowEntry>,
    ) -> Result<String, CallError> {
        window_target::expect_single(&label, matches, windows)
            .map(|window| window.native_id.clone())
            .map_err(CallError::local)
    }

    // 显式标识：精确匹配是终局判定，失配不进入下面的模糊档。
    if let Some(window_id) = args.get("window_id").and_then(Value::as_str) {
        let matches: Vec<&agent_shell_rpc::WindowEntry> = windows
            .iter()
            .filter(|window| window_target::native_id_matches(window_id, &window.native_id))
            .collect();
        return pick(windows, format!("window_id={window_id:?}"), matches);
    }

    if let Some(app_id) = args.get("app_id").and_then(Value::as_str) {
        let matches: Vec<&agent_shell_rpc::WindowEntry> = windows
            .iter()
            .filter(|window| window.app_id == app_id)
            .collect();
        if !matches.is_empty() {
            return pick(windows, format!("app_id={app_id:?}"), matches);
        }
    }

    if let Some(title) = args.get("title").and_then(Value::as_str) {
        let matches: Vec<&agent_shell_rpc::WindowEntry> = windows
            .iter()
            .filter(|window| window.title.contains(title))
            .collect();
        if !matches.is_empty() {
            return pick(windows, format!("title={title:?}"), matches);
        }
    }

    if let Some(pid) = args.get("pid").and_then(Value::as_u64) {
        let matches: Vec<&agent_shell_rpc::WindowEntry> = windows
            .iter()
            .filter(|window| window.pid.map(u64::from) == Some(pid))
            .collect();
        if !matches.is_empty() {
            return pick(windows, format!("pid={pid}"), matches);
        }
    }

    // 全部条件零命中：与命令面同一文案，列出可见窗口供定位。
    let selectors: Vec<String> = ["window_id", "app_id", "title", "pid"]
        .into_iter()
        .filter_map(|key| {
            args.get(key)
                .filter(|value| !value.is_null())
                .map(|value| format!("{key}={value}"))
        })
        .collect();
    Err(CallError::local(format!(
        "window not found: {}; visible titles: {}",
        selectors.join(", "),
        agent_shell_rpc::window_target::candidates(windows)
    )))
}

/// 定位 daemon 二进制（委托 agent-shell-rpc::daemon_bin）。
///
/// workspace target 目录用 `CARGO_MANIFEST_DIR` 拼绝对路径，不依赖 CWD。
/// MCP server 在 mcp/ 子 crate，向上一级是 workspace 根，target/ 在根下。
fn find_daemon_binary() -> Result<String, String> {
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

/// 启动 MCP server（stdio 传输）。
pub async fn run_stdio() -> Result<(), String> {
    let (stdin, stdout) = stdio();
    let receipts: Receipts = Arc::new(StdMutex::new(HashMap::new()));
    let server = AgentShellMcpServer::with_receipts(Arc::clone(&receipts));
    info!("MCP server starting (stdio), 18 tools registered");

    let transport = ReceiptTransport {
        inner: (stdin, stdout).into_transport(),
        receipts,
    };
    let serve_result = serve_server(server, transport).await;
    match serve_result {
        Ok(running) => {
            let _ = running.waiting().await;
            info!("MCP server completed");
            Ok(())
        }
        Err(e) => {
            error!(error = %e, "MCP server error");
            Err(format!("{e}"))
        }
    }
}

/// 串行化会改进程环境变量的用例（两个测试模块共用）。
#[cfg(test)]
static ENV_LOCK: StdMutex<()> = StdMutex::new(());

#[cfg(test)]
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 用例结束时清除某个环境变量。
#[cfg(test)]
struct EnvGuard(&'static str);

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_registry_build_reports_every_registered_tool() {
        let tools = AgentShellMcpServer::build_tools();
        assert_eq!(tools.len(), 18, "expected 18 MCP tools registered");
    }

    #[test]
    fn tool_registry_build_includes_every_documented_tool_name() {
        let tools = AgentShellMcpServer::build_tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        names.sort_unstable();
        let mut expected = vec![
            "list_windows",
            "focus_window",
            "click_element",
            "screenshot",
            "wait_for_window",
            "query_a11y_elements",
            "subscribe_events",
            "security_check",
            "daemon_status",
            "ime_set_engine",
            "ime_type",
            "set_brightness",
            "file_picker",
            "file_trash",
            "default_app_get",
            "default_app_set",
            "bluetooth_scan",
            "list_timers",
        ];
        expected.sort_unstable();
        assert_eq!(
            names, expected,
            "declared tool names must cover every documented tool, without duplicates"
        );
    }

    #[test]
    fn initialize_declares_tools_capability() {
        // 握手必须声明工具能力：空 capabilities 会被读成「不提供工具」。
        let info = server_info();
        assert!(
            info.capabilities.tools.is_some(),
            "initialize must declare `capabilities.tools`"
        );
        let wire = serde_json::to_value(&info).expect("ServerInfo serializable");
        assert!(
            wire.get("capabilities")
                .and_then(|c| c.get("tools"))
                .is_some(),
            "wire capabilities must carry `tools`: {wire}"
        );
    }

    #[test]
    fn wait_for_window_schema_declares_non_negative_timeout_minimum() {
        // 契约声明：timeout_ms 下限为 0，负整数在 MCP schema 层即被拒绝。
        let tools = AgentShellMcpServer::build_tools();
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == "wait_for_window")
            .expect("wait_for_window tool registered");
        let timeout_ms = tool
            .input_schema
            .get("properties")
            .and_then(|p| p.get("timeout_ms"))
            .expect("wait_for_window schema has timeout_ms");
        assert_eq!(timeout_ms.get("minimum").and_then(|v| v.as_i64()), Some(0));
    }

    #[test]
    fn map_tool_list_windows_forwards_app_id_and_workspace() {
        let (m, p) = AgentShellMcpServer::map_tool(
            "list_windows",
            &json!({"app_id": "firefox", "workspace": "3"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(m, "windows.list");
        assert_eq!(p["filter"], "firefox");
        assert_eq!(p["workspace"], "3", "workspace must reach the service");
    }

    #[test]
    fn map_tool_query_a11y_elements_forwards_role_name_and_all() {
        let (m, p) = AgentShellMcpServer::map_tool(
            "query_a11y_elements",
            &json!({"role": "button", "name": "OK", "all": true}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(m, "a11y.query");
        assert_eq!(p["role"], "button");
        assert_eq!(p["name"], "OK");
        assert_eq!(p["all"], true);
    }

    #[test]
    fn map_tool_subscribe_events_joins_filters_and_omits_empty_filter() {
        let (m, p) = AgentShellMcpServer::map_tool(
            "subscribe_events",
            &json!({"events": ["WindowOpened", "workspace"]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(m, "events.subscribe");
        assert_eq!(p["filter"], "WindowOpened,workspace");

        // 缺省/空数组 = 订阅全部：filter 为空，daemon 视为 EventFilter::all。
        let (_, p) = AgentShellMcpServer::map_tool("subscribe_events", &json!({"events": []}))
            .unwrap()
            .unwrap();
        assert_eq!(p["filter"], Value::Null);
    }

    #[test]
    fn map_tool_subscribe_events_rejects_non_string_entries() {
        let args = json!({"events": [1]});
        assert!(AgentShellMcpServer::map_tool("subscribe_events", &args).is_err());
    }

    #[test]
    fn map_tool_security_check_forwards_operation() {
        let (m, p) = AgentShellMcpServer::map_tool(
            "security_check",
            &json!({"operation": "screenshot.capture"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(m, "security.status");
        assert_eq!(p["operation"], "screenshot.capture");
    }

    #[test]
    fn screenshot_params_target_selects_the_capture_scope() {
        // target=screen：不含 window/area。
        let p = screenshot_params(&json!({"target": "screen"})).unwrap();
        assert!(p["window"].is_null());
        assert!(p["area"].is_null());
        assert!(p["output_path"].as_str().is_some(), "must have output_path");

        // target=window：window 生效，area 不出现。
        let p = screenshot_params(&json!({"target": "window", "window": "1234"})).unwrap();
        assert_eq!(p["window"], "1234");
        assert!(p["area"].is_null());

        // target=area：area 生效，window 不出现。
        let p = screenshot_params(&json!({"target": "area", "area": [0, 0, 800, 600]})).unwrap();
        assert_eq!(p["area"], json!([0, 0, 800, 600]));
        assert!(p["window"].is_null());

        // 缺省 target：按入参推断。
        let p = screenshot_params(&json!({"area": [1, 2, 3, 4]})).unwrap();
        assert_eq!(p["area"], json!([1, 2, 3, 4]));
        let p = screenshot_params(&json!({"window": "42"})).unwrap();
        assert_eq!(p["window"], "42");
    }

    #[test]
    fn screenshot_params_rejects_conflicting_selectors() {
        // target 与选择器组合矛盾时必须报错，不得静默忽略。
        assert!(screenshot_params(&json!({"target": "screen", "window": "1"})).is_err());
        assert!(screenshot_params(&json!({"target": "screen", "area": [0, 0, 1, 1]})).is_err());
        assert!(screenshot_params(&json!({"target": "window"})).is_err());
        assert!(screenshot_params(
            &json!({"target": "window", "window": "1", "area": [0, 0, 1, 1]})
        )
        .is_err());
        assert!(screenshot_params(&json!({"target": "area"})).is_err());
        assert!(
            screenshot_params(&json!({"target": "area", "area": [0, 0, 1, 1], "window": "1"}))
                .is_err()
        );
        assert!(screenshot_params(&json!({"target": "fullscreen"})).is_err());
        // 区域形状不合法不得被静默丢弃（旧实现 filter_map 会丢分量）。
        assert!(screenshot_params(&json!({"target": "area", "area": [0, 0, 1]})).is_err());
        assert!(screenshot_params(&json!({"target": "area", "area": [0, 0, 1, "x"]})).is_err());
    }

    #[test]
    fn fallback_coordinate_parsing_accepts_pairs_and_rejects_other_shapes() {
        assert_eq!(
            parse_fallback_coordinate(&json!({"fallback_coordinate": [10, 20]})).unwrap(),
            Some((10, 20))
        );
        assert_eq!(parse_fallback_coordinate(&json!({})).unwrap(), None);
        assert!(parse_fallback_coordinate(&json!({"fallback_coordinate": [1]})).is_err());
        assert!(parse_fallback_coordinate(&json!({"fallback_coordinate": [1, 2, 3]})).is_err());
    }

    #[test]
    fn map_tool_multi_step_tools_are_not_mapped_as_single_step() {
        for tool in [
            "focus_window",
            "wait_for_window",
            "click_element",
            "screenshot",
        ] {
            assert!(
                AgentShellMcpServer::map_tool(tool, &json!({"app_id": "x"}))
                    .unwrap()
                    .is_none(),
                "{tool} must be dispatched by execute_tool"
            );
        }
    }

    #[test]
    fn map_tool_unknown_tool_is_rejected() {
        assert!(AgentShellMcpServer::map_tool("unknown", &Value::Null).is_err());
    }

    #[test]
    fn resolve_timeout_ms_defaults_to_15000() {
        assert_eq!(
            AgentShellMcpServer::resolve_timeout_ms(&json!({})).unwrap(),
            15_000
        );
    }

    #[test]
    fn resolve_timeout_ms_parses_human_readable_timeout() {
        assert_eq!(
            AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout": "10s"})).unwrap(),
            10_000
        );
    }

    #[test]
    fn resolve_timeout_ms_keeps_timeout_ms_compat() {
        assert_eq!(
            AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout_ms": 500})).unwrap(),
            500
        );
    }

    #[test]
    fn resolve_timeout_ms_falls_back_on_non_integer_timeout_ms() {
        // 兼容契约：timeout_ms 非整数（浮点/字符串）按缺省 15000 处理，
        // 与原 `as_u64().unwrap_or(15000)` 行为一致（不回退）。
        assert_eq!(
            AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout_ms": 500.5})).unwrap(),
            15_000
        );
        assert_eq!(
            AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout_ms": "500"})).unwrap(),
            15_000
        );
    }

    #[test]
    fn resolve_timeout_ms_rejects_negative_timeout_ms() {
        // 负整数不再静默回落 15000：schema 声明 minimum:0，此处显式报错。
        assert!(AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout_ms": -5})).is_err());
        assert!(AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout_ms": -1})).is_err());
    }

    #[test]
    fn resolve_timeout_ms_rejects_both() {
        assert!(AgentShellMcpServer::resolve_timeout_ms(&json!({
            "timeout": "10s",
            "timeout_ms": 500
        }))
        .is_err());
    }

    #[test]
    fn resolve_timeout_ms_rejects_invalid_timeout() {
        assert!(AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout": "abc"})).is_err());
        assert!(AgentShellMcpServer::resolve_timeout_ms(&json!({"timeout": 1000})).is_err());
    }

    #[test]
    fn resolve_target_by_app_id_returns_the_single_match() {
        let windows = vec![
            window_entry("0x1", "Firefox", "firefox", 100),
            window_entry("0x2", "VS Code", "code", 200),
        ];
        let id = resolve_target(&json!({"app_id": "firefox"}), &windows).expect("app_id match");
        assert_eq!(id, "0x1");
    }

    #[test]
    fn resolve_target_by_title_substring_returns_the_single_match() {
        let windows = vec![window_entry("0x1", "Firefox - Main", "firefox", 100)];
        let id = resolve_target(&json!({"title": "Main"}), &windows).expect("title substring");
        assert_eq!(id, "0x1");
    }

    #[test]
    fn resolve_target_by_pid_returns_the_single_match() {
        let windows = vec![
            window_entry("0x1", "Firefox", "firefox", 100),
            window_entry("0x2", "Code", "code", 200),
        ];
        let id = resolve_target(&json!({"pid": 200}), &windows).expect("pid match");
        assert_eq!(id, "0x2");
    }

    #[test]
    fn resolve_target_by_window_id_returns_the_single_match() {
        let windows = vec![window_entry("0x1", "Firefox", "firefox", 100)];
        let id = resolve_target(&json!({"window_id": "0x1"}), &windows).expect("native_id match");
        assert_eq!(id, "0x1");
    }

    #[test]
    fn resolve_target_without_match_errors_and_lists_visible_titles() {
        let windows = vec![window_entry("0x1", "Firefox", "firefox", 100)];
        let err = resolve_target(&json!({"app_id": "nonexistent"}), &windows)
            .expect_err("no window carries that app_id")
            .render();
        assert!(
            err.contains("window not found: app_id=\"nonexistent\""),
            "{err}"
        );
        assert!(
            err.contains("[0x1] Firefox"),
            "not-found must list visible titles: {err}"
        );
    }

    /// MCP 注入的 target 目录用 CARGO_MANIFEST_DIR 拼绝对路径——CWD 无关。
    /// 验证候选目录列表中包含基于 CARGO_MANIFEST_DIR 的 target/debug 与
    /// target/release 绝对路径。
    #[test]
    fn daemon_binary_candidate_dirs_are_absolute_under_cargo_manifest_dir() {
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

    fn window_entry(
        native_id: &str,
        title: &str,
        app_id: &str,
        pid: u32,
    ) -> agent_shell_rpc::WindowEntry {
        agent_shell_rpc::WindowEntry {
            native_id: native_id.into(),
            title: title.into(),
            app_id: app_id.into(),
            pid: Some(pid),
            x: None,
            y: None,
            width: None,
            height: None,
            workspace: None,
            stacking_order: Some(0),
            states: vec![],
            window_type: Some("Normal".into()),
            keep_above: Some(false),
        }
    }

    /// 多命中必须报歧义：匹配数 + 候选都在错误里，不得静默取首个。
    #[test]
    fn resolve_target_rejects_multiple_matches() {
        let windows = vec![
            window_entry("w1", "Terminal", "kitty", 10),
            window_entry("w2", "Terminal", "kitty", 11),
            window_entry("w3", "Files", "nautilus", 12),
        ];
        let err = resolve_target(&json!({"app_id": "kitty"}), &windows)
            .expect_err("two windows with the same app_id must be ambiguous")
            .render();
        assert!(err.contains("2 windows match app_id=\"kitty\""), "{err}");
        assert!(err.contains("disambiguate with id:"), "{err}");
        assert!(
            err.contains("[w1] Terminal") && err.contains("[w2] Terminal"),
            "{err}"
        );
    }

    /// 显式 window_id 失配即未命中：不得落回同一次调用里的 app_id/title/pid。
    #[test]
    fn resolve_target_does_not_fall_back_after_window_id_mismatch() {
        let windows = vec![window_entry("w1", "Terminal", "kitty", 10)];
        let err = resolve_target(
            &json!({"window_id": "w-missing", "app_id": "kitty", "pid": 10}),
            &windows,
        )
        .expect_err("explicit window_id must not fall back to fuzzy selectors")
        .render();
        assert!(
            err.contains("window not found: window_id=\"w-missing\""),
            "{err}"
        );
        assert!(
            err.contains("[w1] Terminal"),
            "not-found must list visible titles: {err}"
        );
    }

    /// 显式标识与 KWin 的 `{uuid}` 原文等价；零命中错误带可见窗口。
    #[test]
    fn resolve_target_accepts_braced_window_id_and_reports_misses() {
        let windows = vec![
            window_entry("{e6f8-4a2c}", "Editor", "kate", 10),
            window_entry("w2", "Terminal", "konsole", 11),
        ];
        assert_eq!(
            resolve_target(&json!({"window_id": "e6f8-4a2c"}), &windows).expect("bare uuid"),
            "{e6f8-4a2c}"
        );
        let err = resolve_target(&json!({"app_id": "nope"}), &windows)
            .expect_err("missing app_id must not match")
            .render();
        assert!(err.contains("window not found: app_id=\"nope\""), "{err}");
        assert!(err.contains("[w2] Terminal"), "{err}");
    }

    /// 唯一命中按优先级返回：app_id 精确优先于标题子串。
    #[test]
    fn resolve_target_returns_unique_match() {
        let windows = vec![
            window_entry("w1", "Terminal — zsh", "kitty", 10),
            window_entry("w2", "Terminal — ssh", "konsole", 11),
        ];
        assert_eq!(
            resolve_target(&json!({"app_id": "konsole"}), &windows).expect("unique app_id"),
            "w2"
        );
        // 标题子串同命中两扇窗口 → 歧义，而不是取首个。
        assert!(resolve_target(&json!({"title": "Terminal"}), &windows).is_err());
    }

    /// 错误行只引用 stderr 末段：多行日志折叠为单行，且只保留最后几行。
    #[tokio::test]
    async fn stderr_text_keeps_only_the_tail() {
        let mut buf = std::collections::VecDeque::new();
        for i in 0..500 {
            buf.extend(format!("line {i}: noise\n").bytes());
        }
        let text = stderr_tail_text(&Some(Arc::new(Mutex::new(buf)))).await;
        assert!(
            !text.contains('\n'),
            "error line must stay single-line: {text}"
        );
        assert!(
            text.contains("line 499: noise"),
            "tail must keep the last line: {text}"
        );
        assert!(
            !text.contains("line 0: noise"),
            "old lines must be dropped: {text}"
        );
        assert_eq!(
            text.matches(" | ").count(),
            STDERR_ERROR_LINES - 1,
            "only {STDERR_ERROR_LINES} lines may survive: {text}"
        );
        assert!(
            text.len() <= STDERR_ERROR_BYTES,
            "tail must be bounded: {}",
            text.len()
        );
        assert!(stderr_tail_text(&None).await.is_empty());
    }

    /// schema 与本地 guard 同源：四个选择条件至少要给一个。
    #[test]
    fn focus_window_schema_requires_a_selector() {
        let tools = AgentShellMcpServer::build_tools();
        let tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == "focus_window")
            .expect("focus_window tool registered");
        let any_of = tool
            .input_schema
            .get("anyOf")
            .and_then(|value| value.as_array())
            .expect("focus_window schema carries anyOf");
        assert_eq!(any_of.len(), 4, "one branch per selector: {any_of:?}");
        for key in ["window_id", "app_id", "title", "pid"] {
            assert!(
                any_of.iter().any(|branch| branch["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|v| v.as_str() == Some(key)))),
                "anyOf must require {key}: {any_of:?}"
            );
        }
    }

    /// 空选择条件是参数非法：给出可读文案，而不是空 label 的「未命中」。
    #[test]
    fn focus_window_rejects_empty_selectors() {
        let err = ensure_focus_selector(&json!({}))
            .expect_err("no selector must be rejected")
            .render();
        assert!(
            err.contains("focus_window requires one of window_id/app_id/title/pid"),
            "{err}"
        );
        assert!(ensure_focus_selector(&json!({"window_id": null, "app_id": null})).is_err());
        for args in [
            json!({"window_id": "w1"}),
            json!({"app_id": "kitty"}),
            json!({"title": "Terminal"}),
            json!({"pid": 42}),
        ] {
            assert!(
                ensure_focus_selector(&args).is_ok(),
                "{args} carries a selector"
            );
        }
    }

    fn probe_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create probe temp dir");
        dir
    }

    /// 同 uid、接受连接但从不读写的端点：可应答判定必须在有界时间内失败。
    #[tokio::test]
    async fn probe_fails_for_silent_listener() {
        let dir = probe_dir("silent");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let silent = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                drop(stream);
            }
        });

        let (conn, _instance) = open_socket(&socket, Budget::starting_now(Duration::from_secs(1)))
            .await
            .expect("connect to silent listener");
        let started = std::time::Instant::now();
        assert!(
            !conn.probe(Duration::from_millis(200)).await,
            "silent listener must not pass the readiness probe"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "readiness probe must be bounded: {:?}",
            started.elapsed()
        );
        release_tx.send(()).ok();
        silent.join().expect("silent listener thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 对端只要有匹配 id 的应答就判为可应答（含错误应答）。
    #[tokio::test]
    async fn probe_accepts_wellformed_response() {
        use std::io::{BufRead, Write};

        let dir = probe_dir("responsive");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let responder = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read ping request");
                let request: Value = serde_json::from_str(line.trim()).expect("ping request json");
                let id = request["id"].as_u64().expect("ping request id");
                let mut stream = stream;
                writeln!(
                    stream,
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"
                )
                .expect("write ping response");
            }
        });

        let (conn, _instance) = open_socket(&socket, Budget::starting_now(Duration::from_secs(1)))
            .await
            .expect("connect to responsive listener");
        assert!(
            conn.probe(Duration::from_secs(1)).await,
            "a matching response must pass the readiness probe"
        );
        responder.join().expect("responder thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认入口对静默端点的完整判定：探测失败后绝不把它当成 daemon。
    ///
    /// 环境变量锁跨 await 持有是有意的：同一时刻只允许一个用例改
    /// `AGENT_SHELL_SOCKET`，否则首接选择会读到别的用例的端点。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn default_entry_does_not_adopt_silent_listener() {
        // 首接选择只读 AGENT_SHELL_SOCKET：与其它改环境变量的用例互斥。
        let _lock = env_lock();
        let _guard = EnvGuard("AGENT_SHELL_SOCKET");
        std::env::remove_var("AGENT_SHELL_SOCKET");
        let dir = probe_dir("default");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let silent = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                accepted_tx.send(()).ok();
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                drop(stream);
            }
        });

        let started = std::time::Instant::now();
        let outcome = attach_first(Some(&socket), Budget::starting_now(RESPONSE_TIMEOUT)).await;
        let elapsed = started.elapsed();
        accepted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("default entry must probe the silent endpoint");
        release_tx.send(()).ok();
        silent.join().expect("silent listener thread");
        let _ = std::fs::remove_dir_all(&dir);

        match outcome {
            Ok((conn, _form)) => assert!(
                conn.endpoint.starts_with("spawned "),
                "silent listener must not be adopted as the daemon: {}",
                conn.endpoint
            ),
            // 无可用 daemon 二进制时派生阶段失败，同样不能说成「采用了端点」。
            Err(error) => assert!(
                !error.render().contains("agent-shell.sock"),
                "unexpected failure unrelated to the fallback: {}",
                error.render()
            ),
        }
        assert!(
            elapsed < Duration::from_secs(3),
            "probe plus fallback must be bounded: {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod inprocess_tests {
    use super::*;

    use std::io::{BufRead, Write};
    use std::sync::Mutex as StdMutex;

    /// One scripted reply the fake daemon emits for a request line.
    enum Reply {
        Result(Value),
        Error {
            code: i32,
            message: String,
        },
        Notification(Value),
        Raw(String),
        Close,
        /// 读完请求后等 `delay` 再应答（死线/预算用例；配 `start_paused` 走虚拟时间）。
        After(Duration, Value),
        /// 读完请求后等 `delay` 再回服务错误（保留服务原码用）。
        ErrorAfter(Duration, i32, String),
    }

    /// In-process daemon over a duplex pipe, speaking the same newline-delimited
    /// JSON-RPC framing as the real one. Exercises multiplexing without a
    /// process, a desktop session, or a socket on disk.
    struct Fake {
        conn: Arc<Connection>,
        log: Arc<StdMutex<Vec<Value>>>,
    }

    impl Fake {
        fn new(replies: Vec<Reply>) -> Self {
            Self::with_stderr(replies, None)
        }

        fn with_stderr(replies: Vec<Reply>, stderr: Option<&str>) -> Self {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let log = Arc::new(StdMutex::new(Vec::new()));
            tokio::spawn(serve_fake(server, replies, Arc::clone(&log)));
            let (read, write) = tokio::io::split(client);
            let stderr_tail = stderr.map(|text| {
                let mut buf = VecDeque::new();
                buf.extend(text.bytes());
                Arc::new(Mutex::new(buf))
            });
            Self {
                conn: Connection::spawn(
                    "socket test".into(),
                    false,
                    None,
                    stderr_tail,
                    Box::new(read),
                    Box::new(write),
                ),
                log,
            }
        }

        async fn call(&self, method: &str, params: Value) -> Result<Value, CallError> {
            self.conn.call(method, params).await
        }

        fn requests(&self) -> Vec<Value> {
            self.log.lock().expect("request log").clone()
        }

        fn into_server(self) -> (AgentShellMcpServer, Arc<StdMutex<Vec<Value>>>) {
            let log = Arc::clone(&self.log);
            (AgentShellMcpServer::with_connection(self.conn), log)
        }
    }

    async fn serve_fake(
        server: tokio::io::DuplexStream,
        replies: Vec<Reply>,
        log: Arc<StdMutex<Vec<Value>>>,
    ) {
        let (read, mut write) = tokio::io::split(server);
        let mut reader = BufReader::new(read);
        for reply in replies {
            // Notifications are unsolicited lines on the shared stream: they do
            // not consume a request and may arrive before the matching reply.
            if let Reply::Notification(value) = &reply {
                write_line(&mut write, &value.to_string()).await;
                continue;
            }
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            log.lock().expect("request log").push(request.clone());
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let message = match reply {
                Reply::Result(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Reply::Error { code, message } => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                }
                Reply::Raw(raw) => {
                    write_line(&mut write, &raw).await;
                    continue;
                }
                Reply::Close => return,
                Reply::After(delay, result) => {
                    tokio::time::sleep(delay).await;
                    json!({"jsonrpc": "2.0", "id": id, "result": result})
                }
                Reply::ErrorAfter(delay, code, message) => {
                    tokio::time::sleep(delay).await;
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                }
                Reply::Notification(_) => unreachable!("handled above"),
            };
            write_line(&mut write, &message.to_string()).await;
        }
    }

    async fn write_line(writer: &mut (impl AsyncWrite + Unpin), text: &str) {
        let mut line = text.to_string();
        line.push('\n');
        let _ = writer.write_all(line.as_bytes()).await;
        let _ = writer.flush().await;
    }

    struct WriteFails;

    impl AsyncWrite for WriteFails {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "boom",
            )))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct FlushFails;

    impl AsyncWrite for FlushFails {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("flush boom")))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 读侧永不就绪：写侧用例不需要任何应答，也不会被 EOF 提前收尾。
    struct Silent;

    impl AsyncRead for Silent {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    /// 写入背压：先接受 `accept` 字节，之后永不就绪（零字节 / 半帧用例）。
    struct StalledWrite {
        accept: usize,
    }

    impl AsyncWrite for StalledWrite {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.accept == 0 {
                return std::task::Poll::Pending;
            }
            let n = self.accept.min(buf.len());
            self.accept -= n;
            std::task::Poll::Ready(Ok(n))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn failing_connection(writer: Box<dyn AsyncWrite + Unpin + Send>) -> Arc<Connection> {
        Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(Silent),
            writer,
        )
    }

    fn expect_transport(error: CallError, code: RpcErrorCode) -> String {
        match error {
            CallError::Transport {
                code: actual,
                message,
            } => {
                assert_eq!(actual, code as i32, "transport code: {message}");
                message
            }
            other => panic!("expected transport error, got {other:?}"),
        }
    }

    fn expect_local(error: CallError) -> String {
        match error {
            CallError::Local(message) => message,
            other => panic!("expected local error, got {other:?}"),
        }
    }

    fn expect_rpc(error: CallError) -> (i32, String) {
        match error {
            CallError::Rpc { code, message } => (code, message),
            other => panic!("expected remote RPC error, got {other:?}"),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-mcp-inproc-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn window_json(native_id: &str, title: &str, app_id: &str, pid: u32) -> Value {
        json!({
            "native_id": native_id,
            "title": title,
            "app_id": app_id,
            "pid": pid,
        })
    }

    // ── DaemonConnection::call ────────────────────────────────────────────

    #[tokio::test]
    async fn call_forwards_request_and_returns_matching_result() {
        let fake = Fake::new(vec![Reply::Result(json!({"pong": true}))]);
        let result = fake
            .call("daemon.ping", json!({"x": 1}))
            .await
            .expect("scripted result");
        assert_eq!(result, json!({"pong": true}));

        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["jsonrpc"], "2.0");
        assert_eq!(requests[0]["id"], 1);
        assert_eq!(requests[0]["method"], "daemon.ping");
        assert_eq!(requests[0]["params"], json!({"x": 1}));
    }

    #[tokio::test]
    async fn call_advances_request_ids_between_calls() {
        let fake = Fake::new(vec![
            Reply::Result(json!({"first": 1})),
            Reply::Result(json!({"second": 2})),
        ]);
        assert_eq!(
            fake.call("daemon.ping", Value::Null).await.unwrap(),
            json!({"first": 1})
        );
        assert_eq!(
            fake.call("daemon.status", json!({})).await.unwrap(),
            json!({"second": 2})
        );
        let ids: Vec<Value> = fake
            .requests()
            .into_iter()
            .map(|request| request["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(1), json!(2)]);
    }

    #[tokio::test]
    async fn call_skips_notification_lines_until_matching_response() {
        let fake = Fake::new(vec![
            Reply::Notification(json!({
                "jsonrpc": "2.0",
                "method": "events.notify",
                "params": {"kind": "WindowOpened"}
            })),
            Reply::Notification(json!({
                "jsonrpc": "2.0",
                "method": "events.notify",
                "params": {"kind": "WindowClosed"}
            })),
            Reply::Result(json!({"ok": 1})),
        ]);
        assert_eq!(
            fake.call("windows.list", json!({})).await.unwrap(),
            json!({"ok": 1})
        );
        assert_eq!(fake.requests().len(), 1, "notifications must not resend");
    }

    #[tokio::test]
    async fn call_rejects_response_with_mismatched_id() {
        let fake = Fake::new(vec![Reply::Raw(
            r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.to_string(),
        )]);
        let error = fake.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("protocol error from socket test")
                && message.contains("response id 99 was never sent or is already settled"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn call_rejects_unparseable_line() {
        let fake = Fake::new(vec![Reply::Raw("this is not json".to_string())]);
        let error = fake.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("protocol error from socket test")
                && message.contains("malformed response line"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn call_rejects_response_without_jsonrpc_version() {
        let fake = Fake::new(vec![Reply::Raw(r#"{"id":1,"result":{}}"#.to_string())]);
        let error = fake.call("daemon.status", json!({})).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("protocol error from socket test"),
            "{message}"
        );
        assert!(
            message.contains("response line is not JSON-RPC 2.0"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn call_rejects_response_without_result_or_error() {
        let fake = Fake::new(vec![Reply::Raw(r#"{"jsonrpc":"2.0","id":1}"#.to_string())]);
        let error = fake.call("daemon.status", json!({})).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert_eq!(
            message,
            "protocol error from socket test: response carries neither or both of result and error"
        );
    }

    #[tokio::test]
    async fn call_projects_remote_error_and_preserves_code() {
        let fake = Fake::new(vec![Reply::Error {
            code: RpcErrorCode::NotFound as i32,
            message: "window w1 is gone".into(),
        }]);
        let error = fake.call("windows.op", json!({})).await.unwrap_err();
        assert!(
            !error.is_transport(),
            "remote errors are not transport errors"
        );
        assert_eq!(error.render(), "RPC error 1003: window w1 is gone");
        let (code, message) = expect_rpc(error);
        assert_eq!(code, RpcErrorCode::NotFound as i32);
        assert_eq!(message, "window w1 is gone");
    }

    #[tokio::test]
    async fn call_reports_eof_with_endpoint_and_stderr_tail() {
        let fake = Fake::with_stderr(
            vec![Reply::Close],
            Some("panic: session lock held\nsecond diagnostic line\n\n"),
        );
        let error = fake.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains("daemon (socket test) closed the connection before responding"),
            "{message}"
        );
        assert!(
            message.contains("; daemon stderr: panic: session lock held | second diagnostic line"),
            "{message}"
        );
        assert!(
            !message.contains('\n'),
            "error line stays single-line: {message}"
        );
    }

    #[tokio::test]
    async fn call_reports_eof_without_stderr_tail() {
        let fake = Fake::new(vec![Reply::Close]);
        let error = fake.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains("closed the connection before responding"),
            "{message}"
        );
        assert!(!message.contains("daemon stderr"), "{message}");
    }

    #[tokio::test]
    async fn call_reports_write_failure_with_endpoint() {
        let conn = failing_connection(Box::new(WriteFails));
        let error = conn.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert_eq!(message, "write to socket test: boom");
    }

    #[tokio::test]
    async fn call_reports_flush_failure_with_endpoint() {
        let conn = failing_connection(Box::new(FlushFails));
        let error = conn.call("daemon.ping", Value::Null).await.unwrap_err();
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert_eq!(message, "flush to socket test: flush boom");
    }

    // ── probe / closed_error helpers ──────────────────────────────────────

    #[tokio::test]
    async fn probe_accepts_error_response_as_readiness() {
        let fake = Fake::new(vec![Reply::Error {
            code: RpcErrorCode::MethodNotFound as i32,
            message: "unknown method: daemon.ping".into(),
        }]);
        assert!(
            fake.conn.probe(Duration::from_secs(1)).await,
            "a method-not-found reply still proves the endpoint answers"
        );
        assert_eq!(fake.requests()[0]["method"], "daemon.ping");
    }

    #[tokio::test]
    async fn probe_rejects_closed_connection() {
        let fake = Fake::new(vec![Reply::Close]);
        assert!(
            !fake.conn.probe(Duration::from_secs(1)).await,
            "EOF before a matching reply is not readiness"
        );
    }

    #[test]
    fn no_response_error_names_spawned_daemon_hint() {
        let message = expect_transport(
            no_response_error("spawned /bin/daemon", true, "daemon.ping", RESPONSE_TIMEOUT),
            RpcErrorCode::BackendError,
        );
        assert!(
            message.starts_with("no response from spawned /bin/daemon within 10s for daemon.ping"),
            "{message}"
        );
        assert!(message.contains("single-instance lock"), "{message}");

        let message = expect_transport(
            no_response_error(
                "socket /run/agent-shell.sock",
                false,
                "windows.list",
                RESPONSE_TIMEOUT,
            ),
            RpcErrorCode::BackendError,
        );
        assert_eq!(
            message,
            "no response from socket /run/agent-shell.sock within 10s for windows.list"
        );
        assert!(!message.contains("single-instance lock"), "{message}");
    }

    /// 截图确认等待要跨过 MCP 的默认 10s 上限：传输死线跟随 `wait` 伸缩，并留出
    /// daemon 端到端预算之上的返回余量（AC-40 的 MCP 腿）。
    #[test]
    fn screenshot_rpc_budget_outlives_the_daemon_end_to_end_budget() {
        for wait_ms in [
            agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
            agent_shell_rpc::DEFAULT_CAPTURE_WAIT_MS,
            30_000,
            agent_shell_rpc::MAX_CAPTURE_WAIT_MS,
        ] {
            let daemon =
                agent_shell_capture::end_to_end_budget(true, Duration::from_millis(wait_ms));
            let client = screenshot_rpc_timeout(wait_ms);
            assert!(
                client > daemon,
                "wait {wait_ms}ms: MCP budget {client:?} must exceed daemon {daemon:?}"
            );
            assert!(
                client >= daemon + agent_shell_capture::CAPTURE_RETURN_MARGIN,
                "wait {wait_ms}ms: MCP budget {client:?} must keep the daemon return margin over \
                 {daemon:?}"
            );
        }
    }

    #[tokio::test]
    async fn stderr_tail_text_empty_buffer_is_empty() {
        let empty: Arc<Mutex<VecDeque<u8>>> = Arc::new(Mutex::new(VecDeque::new()));
        assert!(stderr_tail_text(&Some(empty)).await.is_empty());
    }

    #[test]
    fn with_stderr_appends_only_non_empty_tail() {
        assert_eq!(with_stderr("base".into(), ""), "base");
        assert_eq!(
            with_stderr("base".into(), "panic: x"),
            "base; daemon stderr: panic: x"
        );
    }

    // ── socket endpoint resolution and connect failures ──────────────────

    #[tokio::test]
    async fn connect_socket_reports_missing_endpoint() {
        let dir = temp_dir("missing");
        let path = dir.join("no-such.sock");
        let error = match open_socket(&path, Budget::starting_now(RESPONSE_TIMEOUT)).await {
            Ok(_) => panic!("missing socket must not connect"),
            Err(error) => error,
        };
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains(&format!(
                "cannot connect to daemon socket {}",
                path.display()
            )),
            "{message}"
        );
        assert!(
            message.contains("AGENT_SHELL_SOCKET names the resident endpoint"),
            "{message}"
        );

        let error = match open_socket(&path, Budget::starting_now(Duration::from_millis(20))).await
        {
            Ok(_) => panic!("missing socket must fail quickly"),
            Err(error) => error,
        };
        assert!(
            error.render().contains("cannot connect to daemon socket"),
            "{}",
            error.render()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_endpoint_reads_env_and_ignores_blank_value() {
        let _lock = env_lock();
        let _guard = EnvGuard("AGENT_SHELL_SOCKET");
        let dir = temp_dir("endpoint");
        let path = dir.join("agent-shell.sock");

        std::env::set_var("AGENT_SHELL_SOCKET", &path);
        assert_eq!(socket_endpoint(), Some(path.clone()));

        std::env::set_var("AGENT_SHELL_SOCKET", "   ");
        assert_eq!(socket_endpoint(), None, "blank env value means unset");

        std::env::remove_var("AGENT_SHELL_SOCKET");
        assert_eq!(socket_endpoint(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── rpc: lazy connect and slot lifecycle ─────────────────────────────

    // 环境变量锁跨 await 持有是有意的：同一时刻只允许一个用例改端点。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn rpc_connects_lazily_to_explicit_endpoint_from_env() {
        let _lock = env_lock();
        let _guard = EnvGuard("AGENT_SHELL_SOCKET");
        let dir = temp_dir("lazy");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let served = std::sync::Arc::new(StdMutex::new(Vec::new()));
        let served_by_thread = Arc::clone(&served);
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let request: Value = serde_json::from_str(line.trim()).expect("request json");
                    served_by_thread
                        .lock()
                        .expect("served log")
                        .push(request.clone());
                    let id = request["id"].clone();
                    writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc":"2.0","id":id,"result":{"status":"running"}})
                    )
                    .expect("write reply");
                }
            }
        });

        std::env::set_var("AGENT_SHELL_SOCKET", &socket);
        let server = AgentShellMcpServer::new();
        let result = server.execute_tool("daemon_status", &Value::Null).await;
        std::env::remove_var("AGENT_SHELL_SOCKET");
        handle.join().expect("fake endpoint thread");
        let _ = std::fs::remove_dir_all(&dir);

        let result = result.expect("lazy connect through AGENT_SHELL_SOCKET");
        assert_eq!(result, json!({"status": "running"}));
        let log = served.lock().expect("served log");
        assert_eq!(log[0]["method"], "daemon.status");
        assert_eq!(
            server
                .session
                .current_connection()
                .map(|conn| conn.endpoint.clone()),
            Some(format!("socket {}", socket.display()))
        );
    }

    #[tokio::test]
    async fn rpc_retires_the_connection_after_a_transport_failure() {
        let (server, _log) = Fake::new(vec![Reply::Close]).into_server();
        let error = server
            .execute_tool("daemon_status", &Value::Null)
            .await
            .unwrap_err();
        assert!(error.is_transport(), "{}", error.render());
        assert!(
            server
                .session
                .current_connection()
                .is_some_and(|conn| conn.is_retired()),
            "a transport failure must retire the connection; the next call replaces it"
        );
        let next = server
            .execute_tool("daemon_status", &Value::Null)
            .await
            .unwrap_err();
        assert!(
            next.render().contains("连接收尾中")
                || next.render().contains("/nonexistent/agent-shell-daemon"),
            "a retired connection must not be reused: {}",
            next.render()
        );
    }

    #[tokio::test]
    async fn rpc_keeps_connection_after_remote_error() {
        let (server, _log) = Fake::new(vec![Reply::Error {
            code: RpcErrorCode::NotFound as i32,
            message: "no session".into(),
        }])
        .into_server();
        let error = server
            .execute_tool("daemon_status", &Value::Null)
            .await
            .unwrap_err();
        assert!(!error.is_transport(), "{}", error.render());
        assert_eq!(error.render(), "RPC error 1003: no session");
    }

    // ── map_tool: every single-step tool and rejection paths ─────────────

    #[test]
    fn map_tool_table_maps_every_single_step_tool() {
        let cases: Vec<(&str, Value, &str, Value)> = vec![
            (
                "list_windows",
                json!({}),
                "windows.list",
                json!({"filter": null, "workspace": null}),
            ),
            (
                "list_windows",
                json!({"app_id": "firefox", "workspace": "1"}),
                "windows.list",
                json!({"filter": "firefox", "workspace": "1"}),
            ),
            (
                "query_a11y_elements",
                json!({}),
                "a11y.query",
                json!({"role": null, "name": null, "all": null}),
            ),
            (
                "query_a11y_elements",
                json!({"role": "button", "name": "OK", "all": true}),
                "a11y.query",
                json!({"role": "button", "name": "OK", "all": true}),
            ),
            (
                "subscribe_events",
                json!({}),
                "events.subscribe",
                json!({"filter": null}),
            ),
            (
                "subscribe_events",
                json!({"events": ["WindowOpened", "workspace"]}),
                "events.subscribe",
                json!({"filter": "WindowOpened,workspace"}),
            ),
            (
                "security_check",
                json!({}),
                "security.status",
                json!({"operation": null}),
            ),
            (
                "security_check",
                json!({"operation": "screenshot.capture"}),
                "security.status",
                json!({"operation": "screenshot.capture"}),
            ),
            ("daemon_status", json!({}), "daemon.status", json!({})),
            (
                "ime_set_engine",
                json!({"engine": "pinyin"}),
                "ime.engine.set",
                json!({"engine": "pinyin"}),
            ),
            (
                "ime_type",
                json!({"text": "héllo"}),
                "ime.type",
                json!({"text": "héllo"}),
            ),
            (
                "set_brightness",
                json!({"value": 42}),
                "brightness.set",
                json!({"value": 42}),
            ),
            ("file_picker", json!({}), "file.pick", json!({})),
            (
                "file_trash",
                json!({"path": "/tmp/x"}),
                "file.trash",
                json!({"path": "/tmp/x"}),
            ),
            (
                "default_app_get",
                json!({"mime": "text/plain"}),
                "mime.get",
                json!({"mime": "text/plain"}),
            ),
            (
                "default_app_set",
                json!({"mime": "text/plain", "app": "editor"}),
                "mime.set",
                json!({"mime": "text/plain", "app": "editor"}),
            ),
            ("bluetooth_scan", json!({}), "bluetooth.scan", json!({})),
            ("list_timers", json!({}), "timer.list", json!({})),
        ];

        for (tool, args, expected_method, expected_params) in cases {
            let (method, params) = AgentShellMcpServer::map_tool(tool, &args)
                .unwrap_or_else(|error| panic!("{tool}: {error}"))
                .unwrap_or_else(|| panic!("{tool} must map as a single step"));
            assert_eq!(method, expected_method, "{tool}");
            assert_eq!(params, expected_params, "{tool}");
        }
    }

    #[test]
    fn map_tool_rejects_unknown_tool_name() {
        let error = AgentShellMcpServer::map_tool("nope", &json!({})).unwrap_err();
        assert_eq!(error, "unknown tool: nope");
    }

    #[test]
    fn event_filter_accepts_absent_or_null_and_rejects_non_array() {
        assert_eq!(event_filter(&json!({})).unwrap(), None);
        assert_eq!(event_filter(&json!({"events": null})).unwrap(), None);
        assert_eq!(event_filter(&json!({"events": []})).unwrap(), None);
        assert_eq!(
            event_filter(&json!({"events": ["window"]})).unwrap(),
            Some("window".to_string())
        );
        assert!(event_filter(&json!({"events": "window"})).is_err());
        assert!(event_filter(&json!({"events": ["window", 3]})).is_err());
    }

    #[test]
    fn parse_area_rejects_malformed_shapes() {
        assert_eq!(parse_area(&json!({})).unwrap(), None);
        assert_eq!(parse_area(&json!({"area": null})).unwrap(), None);
        assert_eq!(
            parse_area(&json!({"area": [1, 2, 3, 4]})).unwrap(),
            Some([1, 2, 3, 4])
        );
        for bad in [
            json!({"area": "1,2,3,4"}),
            json!({"area": [1, 2, 3]}),
            json!({"area": [1, 2, 3, 4, 5]}),
            json!({"area": [1, 2, 3, 4.5]}),
            json!({"area": [0, 0, (i64::from(i32::MAX) + 1), 1]}),
        ] {
            assert!(parse_area(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn screenshot_params_rejects_non_string_target() {
        let error = screenshot_params(&json!({"target": 5})).unwrap_err();
        assert_eq!(error, "screenshot target must be a string");
    }

    // ── execute_tool dispatch ────────────────────────────────────────────

    #[tokio::test]
    async fn execute_tool_rejects_unknown_tool_locally() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server.execute_tool("nope", &json!({})).await.unwrap_err();
        assert_eq!(expect_local(error), "unknown tool: nope");
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    #[tokio::test]
    async fn execute_tool_forwards_single_step_tool_to_daemon() {
        let (server, log) = Fake::new(vec![Reply::Result(json!({"running": true}))]).into_server();
        let result = server
            .execute_tool("daemon_status", &json!({}))
            .await
            .expect("daemon.status succeeds");
        assert_eq!(result, json!({"running": true}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["method"], "daemon.status");
        assert_eq!(requests[0]["params"], json!({}));
    }

    // ── screenshot execution ─────────────────────────────────────────────

    #[tokio::test]
    async fn screenshot_sends_capture_params_for_area() {
        let (server, log) =
            Fake::new(vec![Reply::Result(json!({"path": "/tmp/shot.ppm"}))]).into_server();
        let result = server
            .execute_tool(
                "screenshot",
                &json!({"target": "area", "area": [1, 2, 3, 4]}),
            )
            .await
            .expect("screenshot capture");
        assert_eq!(result, json!({"path": "/tmp/shot.ppm"}));

        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests[0]["method"], "screenshot.capture");
        assert_eq!(requests[0]["params"]["area"], json!([1, 2, 3, 4]));
        assert_eq!(requests[0]["params"]["window"], Value::Null);
        assert!(
            requests[0]["params"]["output_path"]
                .as_str()
                .expect("output_path")
                .starts_with("/tmp/agent-shell-mcp-"),
            "{}",
            requests[0]["params"]["output_path"]
        );
    }

    /// 门户确认等待从工具入口进 RPC：`wait`（时长串）与 `wait_ms`（毫秒）都落成
    /// `screenshot.capture` 的 `wait_ms`；缺省值是 rpc 的 3s。
    #[tokio::test]
    async fn execute_screenshot_forwards_wait_budget_from_the_tool_entry() {
        let cases = [
            (json!({"target": "screen", "wait": "30s"}), 30_000u64),
            (json!({"target": "screen", "wait_ms": 45_000}), 45_000),
            (
                json!({"target": "screen"}),
                agent_shell_rpc::DEFAULT_CAPTURE_WAIT_MS,
            ),
        ];
        for (args, expected) in cases {
            let (server, log) =
                Fake::new(vec![Reply::Result(json!({"saved": "/tmp/x.png"}))]).into_server();
            server
                .execute_tool("screenshot", &args)
                .await
                .expect("screenshot tool result");
            let requests = log.lock().expect("daemon log").clone();
            assert_eq!(requests.len(), 1, "args {args}");
            assert_eq!(requests[0]["method"], "screenshot.capture");
            assert_eq!(
                requests[0]["params"]["wait_ms"],
                json!(expected),
                "args {args}"
            );
        }
    }

    /// 两种等待入参不能同时给；越界/类型错在本地拒绝，不触达 daemon。
    #[tokio::test]
    async fn execute_screenshot_rejects_invalid_wait_from_the_tool_entry() {
        let bad = [
            json!({"target": "screen", "wait": "30s", "wait_ms": 30_000}),
            json!({"target": "screen", "wait": "100ms"}),
            json!({"target": "screen", "wait_ms": 200_000}),
            json!({"target": "screen", "wait": 30}),
            json!({"target": "screen", "wait_ms": "30000"}),
        ];
        for args in bad {
            let (server, log) = Fake::new(vec![]).into_server();
            let error = server
                .execute_tool("screenshot", &args)
                .await
                .err()
                .unwrap_or_else(|| panic!("args {args} must be rejected locally"));
            assert!(!error.is_transport(), "{}", error.render());
            assert!(log.lock().expect("daemon log").is_empty(), "args {args}");
        }
    }

    /// 确认等待跨过旧 10s 默认上限：应答 12s 后才到，工具按 `wait` 伸缩后的
    /// 22s 死线接收它（`start_paused` 下按虚拟时间瞬时完成）。
    #[tokio::test(start_paused = true)]
    async fn screenshot_wait_outlasts_the_default_response_timeout() {
        let (server, log) = Fake::new(vec![Reply::After(
            Duration::from_secs(12),
            json!({"saved": "/tmp/x.png"}),
        )])
        .into_server();
        let result = server
            .execute_tool("screenshot", &json!({"target": "screen", "wait": "20s"}))
            .await
            .expect("a 12s confirmation fits the wait-scaled deadline");
        assert_eq!(result, json!({"saved": "/tmp/x.png"}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests[0]["params"]["wait_ms"], json!(20_000));
    }

    #[tokio::test]
    async fn screenshot_rejects_conflicting_target_before_rpc() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool("screenshot", &json!({"target": "screen", "window": "0x1"}))
            .await
            .unwrap_err();
        let message = expect_local(error);
        assert_eq!(
            message,
            "screenshot target=screen takes neither `window` nor `area`"
        );
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    // ── click_element ────────────────────────────────────────────────────

    #[tokio::test]
    async fn click_element_rejects_missing_role_and_name() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool("click_element", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            expect_local(error),
            "click_element requires `role` and/or `name`"
        );
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    #[tokio::test]
    async fn click_element_rejects_malformed_fallback_coordinate() {
        let (server, _log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool(
                "click_element",
                &json!({"role": "button", "fallback_coordinate": [1]}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            expect_local(error),
            "fallback_coordinate must be [x, y] integers"
        );
    }

    #[tokio::test]
    async fn click_element_propagates_query_error_without_fallback() {
        let (server, _log) = Fake::new(vec![Reply::Error {
            code: RpcErrorCode::BackendUnavailable as i32,
            message: "a11y bus unavailable".into(),
        }])
        .into_server();
        let error = server
            .execute_tool("click_element", &json!({"role": "button"}))
            .await
            .unwrap_err();
        let (code, message) = expect_rpc(error);
        assert_eq!(code, RpcErrorCode::BackendUnavailable as i32);
        assert_eq!(message, "a11y bus unavailable");
    }

    #[tokio::test]
    async fn click_element_falls_back_to_coordinates_when_query_fails() {
        let (server, log) = Fake::new(vec![
            Reply::Error {
                code: RpcErrorCode::BackendUnavailable as i32,
                message: "a11y bus unavailable".into(),
            },
            Reply::Result(json!({"sent": true})),
        ])
        .into_server();
        let result = server
            .execute_tool(
                "click_element",
                &json!({"name": "OK", "fallback_coordinate": [10, 20]}),
            )
            .await
            .expect("coordinate fallback");
        assert_eq!(result, json!({"sent": true}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["method"], "input.send");
        assert_eq!(
            requests[1]["params"],
            json!({"kind": "click", "payload": {"button": "left", "at": [10, 20]}})
        );
    }

    #[tokio::test]
    async fn click_element_reports_missing_element_without_fallback() {
        let (server, _log) = Fake::new(vec![Reply::Result(json!({"elements": []}))]).into_server();
        let error = server
            .execute_tool("click_element", &json!({"role": "button"}))
            .await
            .unwrap_err();
        let message = expect_local(error);
        assert!(
            message.contains("a11y element not found (role=Some(\"button\"), name=None)"),
            "{message}"
        );
        assert!(message.contains("pass `fallback_coordinate`"), "{message}");
    }

    #[tokio::test]
    async fn click_element_falls_back_when_no_element_matches() {
        let (server, log) = Fake::new(vec![
            Reply::Result(json!({"elements": []})),
            Reply::Result(json!({"sent": true})),
        ])
        .into_server();
        let result = server
            .execute_tool(
                "click_element",
                &json!({"role": "checkbox", "fallback_coordinate": [3, 4]}),
            )
            .await
            .expect("fallback click");
        assert_eq!(result, json!({"sent": true}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests[1]["method"], "input.send");
        assert_eq!(requests[1]["params"]["payload"]["at"], json!([3, 4]));
    }

    #[tokio::test]
    async fn click_element_rejects_ambiguous_matches_with_candidates() {
        let (server, _log) = Fake::new(vec![Reply::Result(json!({
            "elements": [
                {"path": "/p1", "name": "OK", "role": "button"},
                {"path": "/p2", "name": "OK", "role": "button"}
            ]
        }))])
        .into_server();
        let error = server
            .execute_tool("click_element", &json!({"name": "OK"}))
            .await
            .unwrap_err();
        let message = expect_local(error);
        assert!(
            message.contains("a11y element ambiguous: 2 matches for role=None, name=Some(\"OK\")"),
            "{message}"
        );
        assert!(message.contains("\"OK\" (button) at /p1"), "{message}");
        assert!(message.contains("\"OK\" (button) at /p2"), "{message}");
    }

    #[tokio::test]
    async fn click_element_rejects_element_without_path() {
        let (server, _log) = Fake::new(vec![Reply::Result(
            json!({"elements": [{"name": "OK", "role": "button"}]}),
        )])
        .into_server();
        let error = server
            .execute_tool("click_element", &json!({"name": "OK"}))
            .await
            .unwrap_err();
        assert_eq!(
            expect_local(error),
            "malformed a11y.query element: missing path"
        );
    }

    #[tokio::test]
    async fn click_element_triggers_action_on_single_match() {
        let (server, log) = Fake::new(vec![
            Reply::Result(json!({
                "elements": [{"path": "/p1", "bus_name": ":1.42", "name": "OK", "role": "button"}]
            })),
            Reply::Result(json!({"clicked": true})),
        ])
        .into_server();
        let result = server
            .execute_tool("click_element", &json!({"name": "OK"}))
            .await
            .expect("action succeeds");
        assert_eq!(result, json!({"clicked": true}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests[1]["method"], "a11y.action");
        assert_eq!(
            requests[1]["params"],
            json!({"path": "/p1", "bus": ":1.42"})
        );
    }

    #[tokio::test]
    async fn click_element_propagates_action_error_without_fallback() {
        let (server, _log) = Fake::new(vec![
            Reply::Result(json!({
                "elements": [{"path": "/p1", "name": "OK", "role": "button"}]
            })),
            Reply::Error {
                code: RpcErrorCode::BackendError as i32,
                message: "no action interface".into(),
            },
        ])
        .into_server();
        let error = server
            .execute_tool("click_element", &json!({"name": "OK"}))
            .await
            .unwrap_err();
        let (code, message) = expect_rpc(error);
        assert_eq!(code, RpcErrorCode::BackendError as i32);
        assert_eq!(message, "no action interface");
    }

    #[tokio::test]
    async fn click_element_falls_back_when_action_fails() {
        let (server, log) = Fake::new(vec![
            Reply::Result(json!({
                "elements": [{"path": "/p1", "name": "OK", "role": "button"}]
            })),
            Reply::Error {
                code: RpcErrorCode::BackendError as i32,
                message: "no action interface".into(),
            },
            Reply::Result(json!({"sent": true})),
        ])
        .into_server();
        let result = server
            .execute_tool(
                "click_element",
                &json!({"name": "OK", "fallback_coordinate": [7, 8]}),
            )
            .await
            .expect("fallback click after action failure");
        assert_eq!(result, json!({"sent": true}));
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2]["method"], "input.send");
        assert_eq!(requests[2]["params"]["payload"]["at"], json!([7, 8]));
    }

    // ── focus_window ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn focus_window_requires_selector_before_any_rpc() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool("focus_window", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            expect_local(error),
            "focus_window requires one of window_id/app_id/title/pid"
        );
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    #[tokio::test]
    async fn focus_window_resolves_target_then_sends_focus_op() {
        let (server, log) = Fake::new(vec![
            Reply::Result(json!({"windows": [
                window_json("0x1", "Firefox", "firefox", 100),
                window_json("0x2", "Terminal", "kitty", 200)
            ]})),
            Reply::Result(json!({"focused": "0x2"})),
        ])
        .into_server();
        let result = server
            .execute_tool("focus_window", &json!({"app_id": "kitty"}))
            .await
            .expect("focus succeeds");
        assert_eq!(result, json!({"focused": "0x2"}));

        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["method"], "windows.list");
        assert_eq!(requests[0]["params"], json!({"filter": null}));
        assert_eq!(requests[1]["method"], "windows.op");
        assert_eq!(
            requests[1]["params"],
            json!({"op": "focus", "target": "0x2"})
        );
    }

    #[tokio::test]
    async fn focus_window_reports_malformed_window_list() {
        let (server, _log) = Fake::new(vec![Reply::Result(json!({"windows": 5}))]).into_server();
        let error = server
            .execute_tool("focus_window", &json!({"app_id": "kitty"}))
            .await
            .unwrap_err();
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("malformed windows.list response"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn focus_window_propagates_ambiguous_target() {
        let (server, log) = Fake::new(vec![Reply::Result(json!({"windows": [
            window_json("w1", "Terminal", "kitty", 10),
            window_json("w2", "Terminal", "kitty", 11)
        ]}))])
        .into_server();
        let error = server
            .execute_tool("focus_window", &json!({"app_id": "kitty"}))
            .await
            .unwrap_err();
        let message = expect_local(error);
        assert!(
            message.contains("2 windows match app_id=\"kitty\""),
            "{message}"
        );
        assert_eq!(
            log.lock().expect("daemon log").len(),
            1,
            "ambiguity must not send a write op"
        );
    }

    // ── wait_for_window ──────────────────────────────────────────────────

    #[tokio::test]
    async fn wait_for_window_requires_app_id() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool("wait_for_window", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(expect_local(error), "missing required param: app_id");
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    #[tokio::test]
    async fn wait_for_window_rejects_conflicting_timeouts() {
        let (server, log) = Fake::new(Vec::new()).into_server();
        let error = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kitty", "timeout": "1s", "timeout_ms": 10}),
            )
            .await
            .unwrap_err();
        assert!(
            expect_local(error).contains("timeout 与 timeout_ms 二选一"),
            "conflicting timeout params must be rejected locally"
        );
        assert_eq!(log.lock().expect("daemon log").len(), 0);
    }

    #[tokio::test]
    async fn wait_for_window_returns_first_match() {
        let (server, log) = Fake::new(vec![Reply::Result(json!({"windows": [
            window_json("0x9", "Terminal", "kitty", 10)
        ]}))])
        .into_server();
        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kitty", "timeout_ms": 0}),
            )
            .await
            .expect("window found");
        assert_eq!(result["found"], true);
        assert_eq!(result["app_id"], "kitty");
        assert_eq!(result["window"]["native_id"], "0x9");
        let requests = log.lock().expect("daemon log").clone();
        assert_eq!(requests[0]["method"], "windows.list");
        assert_eq!(requests[0]["params"], json!({"filter": "kitty"}));
    }

    #[tokio::test]
    async fn wait_for_window_reports_timeout_without_match() {
        let (server, _log) = Fake::new(vec![Reply::Result(json!({"windows": []}))]).into_server();
        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kitty", "timeout_ms": 0}),
            )
            .await
            .expect("empty poll is not an error");
        assert_eq!(
            result,
            json!({"found": false, "app_id": "kitty", "timeout_ms": 0})
        );
    }

    #[tokio::test]
    async fn wait_for_window_treats_missing_window_array_as_empty() {
        let (server, _log) = Fake::new(vec![Reply::Result(json!({"windows": {}}))]).into_server();
        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kitty", "timeout_ms": 0}),
            )
            .await
            .expect("non-array windows is an empty poll");
        assert_eq!(result["found"], false);
    }

    // ── MCP handshake / tools/list / tools/call over in-process transport ─

    async fn send_line(writer: &mut tokio::io::DuplexStream, value: &Value) {
        let mut line = serde_json::to_string(value).expect("serialize request");
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .expect("write request line");
    }

    async fn read_line_json(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("response within deadline")
            .expect("read response line");
        serde_json::from_str(line.trim()).expect("response is JSON")
    }

    #[tokio::test]
    async fn stdio_round_trip_serves_tool_listing_and_projects_results() {
        let (server, daemon_log) =
            Fake::new(vec![Reply::Result(json!({"running": true}))]).into_server();
        let (mut client_out, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_in) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(async move {
            if let Ok(running) = serve_server(server, (server_in, server_out)).await {
                let _ = running.waiting().await;
            }
        });
        let mut client_in = BufReader::new(client_in);

        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "coverage", "version": "0.1.0"}
                }
            }),
        )
        .await;
        let init = read_line_json(&mut client_in).await;
        assert_eq!(init["id"], 1);
        assert!(
            init["result"]["capabilities"]["tools"].is_object(),
            "initialize must declare tool capability: {init}"
        );
        assert_eq!(
            init["result"]["instructions"].as_str(),
            Some("agent-shell MCP server for Linux desktop automation")
        );

        send_line(
            &mut client_out,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        send_line(
            &mut client_out,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
        let listed = read_line_json(&mut client_in).await;
        let tools = listed["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 18);
        assert!(tools.iter().any(|tool| tool["name"] == "daemon_status"));

        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "daemon_status"}
            }),
        )
        .await;
        let called = read_line_json(&mut client_in).await;
        assert_eq!(called["id"], 3);
        assert_eq!(
            called["result"]["structuredContent"],
            json!({"running": true})
        );
        assert_eq!(called["result"]["isError"], false);
        assert!(
            called["result"]["content"][0]["text"]
                .as_str()
                .expect("text content")
                .contains("\"running\": true"),
            "{called}"
        );

        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "nope", "arguments": {}}
            }),
        )
        .await;
        let failed = read_line_json(&mut client_in).await;
        assert_eq!(failed["id"], 4);
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(
            failed["result"]["content"][0]["text"],
            "RPC error -32602: unknown tool: nope"
        );
        assert_eq!(daemon_log.lock().expect("daemon log").len(), 1);

        drop(client_out);
        drop(client_in);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("server task stops when the client closes")
            .expect("server task joins");
    }

    #[tokio::test]
    async fn wait_for_window_polls_again_after_sleep_before_deadline() {
        let (server, log) = Fake::new(vec![
            Reply::Result(json!({"windows": []})),
            Reply::Result(json!({"windows": [
                window_json("0x5", "Late", "kitty", 10)
            ]})),
        ])
        .into_server();
        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kitty", "timeout_ms": 50}),
            )
            .await
            .expect("second poll finds the window");
        assert_eq!(result["found"], true);
        assert_eq!(result["window"]["native_id"], "0x5");
        assert_eq!(
            log.lock().expect("daemon log").len(),
            2,
            "an empty first poll must be retried before the deadline"
        );
    }

    #[tokio::test]
    async fn closed_error_reports_child_exit_status() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 7")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn helper");
        let status = child.wait().await.expect("wait helper");
        let error = closed_error("spawned /bin/agent-shell-daemon", &None, Some(status)).await;
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert_eq!(
            message,
            "daemon (spawned /bin/agent-shell-daemon) exited before responding (exit status: 7)"
        );
    }

    /// 收尾必须终止派生子进程，并等读写两侧都关闭后才算完成（第 5 条）。
    #[tokio::test]
    async fn retire_kills_the_spawned_child_and_closes_both_sides() {
        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn helper");
        let pid = child.id().expect("child pid");
        let conn = Connection::spawn(
            "spawned test".into(),
            true,
            Some(child),
            None,
            Box::new(Silent),
            Box::new(StalledWrite { accept: usize::MAX }),
        );
        conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
            .await;
        tokio::time::timeout(Duration::from_secs(5), conn.wait_closed())
            .await
            .expect("a retiring connection must close both sides");
        assert!(conn.sides_closed(), "retirement must close both sides");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "child {pid} survived retirement"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn spawn_stderr_drain_keeps_only_the_tail_cap() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("yes x | head -c 70000 >&2")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn stderr producer");
        let stderr = child.stderr.take().expect("piped stderr");
        let tail = spawn_stderr_drain(stderr);
        child.wait().await.expect("wait producer");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let len = tail.lock().await.len();
            if len == STDERR_TAIL_CAP {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "stderr drain did not reach the cap, saw {len} bytes"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let buf = tail.lock().await;
        assert_eq!(buf.len(), STDERR_TAIL_CAP, "tail keeps exactly the cap");
        assert!(
            buf.iter().all(|byte| *byte == b'x' || *byte == b'\n'),
            "tail keeps the last bytes, not the first"
        );
    }

    // ── 会话内并发契约（C-162 第 1–5 条，AC-124–AC-129）──────────────────

    /// 可编排的对端：请求转发给用例，应答由用例按任意顺序、任意时刻写回。
    enum PeerCommand {
        Line(String),
    }

    struct Peer {
        requests: tokio::sync::mpsc::UnboundedReceiver<Value>,
        commands: tokio::sync::mpsc::UnboundedSender<PeerCommand>,
        log: Arc<StdMutex<Vec<Value>>>,
    }

    fn spawn_peer() -> (Arc<Connection>, Peer) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (requests_tx, requests) = tokio::sync::mpsc::unbounded_channel();
        let (commands, mut command_rx) = tokio::sync::mpsc::unbounded_channel();
        let log = Arc::new(StdMutex::new(Vec::new()));
        tokio::spawn({
            let log = Arc::clone(&log);
            async move {
                let (read, mut write) = tokio::io::split(server);
                let mut reader = BufReader::new(read);
                loop {
                    let mut line = String::new();
                    tokio::select! {
                        command = command_rx.recv() => match command {
                            Some(PeerCommand::Line(text)) => {
                                let mut framed = text;
                                framed.push('\n');
                                let _ = write.write_all(framed.as_bytes()).await;
                                let _ = write.flush().await;
                            }
                            None => break,
                        },
                        read = reader.read_line(&mut line) => match read {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                                    log.lock().expect("request log").push(value.clone());
                                    let _ = requests_tx.send(value);
                                }
                            }
                        },
                    }
                }
                // 退出时两半一起丢弃，客户端才观测到 EOF。
                drop(write);
                drop(reader);
            }
        });
        let (read, write) = tokio::io::split(client);
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read),
            Box::new(write),
        );
        (
            conn,
            Peer {
                requests,
                commands,
                log,
            },
        )
    }

    impl Peer {
        async fn next_request(&mut self) -> Value {
            tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
                .await
                .expect("the peer must receive a request within 5s")
                .expect("peer request channel")
        }

        fn reply(&self, id: u64, result: Value) {
            let _ = self.commands.send(PeerCommand::Line(
                json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
            ));
        }

        fn raw(&self, text: &str) {
            let _ = self.commands.send(PeerCommand::Line(text.to_string()));
        }

        /// 同一次写入里送出多行：坏行之后的合法行也不得交付（第 4 条）。
        fn raw_batch(&self, lines: &[String]) {
            let _ = self.commands.send(PeerCommand::Line(lines.join("\n")));
        }

        fn requests(&self) -> Vec<Value> {
            self.log.lock().expect("request log").clone()
        }
    }

    fn request_id(value: &Value) -> u64 {
        value["id"].as_u64().expect("service-side request id")
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "condition did not hold within 5s"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// AC-124：同一 MCP 会话里，截图待确认时状态查询仍在自身预算内返回，
    /// 两条调用共用一条服务连接，并且应答按 id 乱序归属。
    #[tokio::test]
    async fn concurrent_tool_calls_share_one_connection_and_answer_out_of_order() {
        let (conn, mut peer) = spawn_peer();
        let server = AgentShellMcpServer::with_connection(conn);
        let (mut client_out, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_in) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(async move {
            if let Ok(running) = serve_server(server, (server_in, server_out)).await {
                let _ = running.waiting().await;
            }
        });
        let mut client_in = BufReader::new(client_in);

        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "tsi-5288", "version": "0.1.0"}
                }
            }),
        )
        .await;
        let _ = read_line_json(&mut client_in).await;
        send_line(
            &mut client_out,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;

        // 截图以 60 秒等待发起，对端保持挂起。
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "screenshot",
                    "arguments": {"target": "screen", "wait": "60s"}
                }
            }),
        )
        .await;
        let shot = peer.next_request().await;
        assert_eq!(shot["method"], "screenshot.capture");
        assert_eq!(shot["params"]["wait_ms"], json!(60_000));
        assert!(
            shot["params"]["output_path"].as_str().is_some(),
            "capture needs an output path: {shot}"
        );

        // 同一会话的第二条调用：状态查询。
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "daemon_status", "arguments": {}}
            }),
        )
        .await;
        let status = peer.next_request().await;
        assert_eq!(status["method"], "daemon.status");

        // 先回状态：截图仍在待确认。
        peer.reply(request_id(&status), json!({"running": true}));
        let response = read_line_json(&mut client_in).await;
        assert_eq!(response["id"], 3);
        assert_eq!(
            response["result"]["structuredContent"],
            json!({"running": true})
        );

        // 再回截图：两条调用各自拿到自己的结果。
        peer.reply(request_id(&shot), json!({"path": "/tmp/shot.ppm"}));
        let response = read_line_json(&mut client_in).await;
        assert_eq!(response["id"], 2);
        assert_eq!(
            response["result"]["structuredContent"],
            json!({"path": "/tmp/shot.ppm"})
        );

        // 连接判据：两条调用只走过这一条服务连接。
        assert_eq!(peer.requests().len(), 2);

        drop(client_out);
        drop(client_in);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    /// AC-125：单次超时只结束本调用；首条合法迟到应答丢弃并结清，连接继续可用。
    #[tokio::test]
    async fn timed_out_call_is_abandoned_and_the_first_late_answer_is_discarded() {
        let (conn, mut peer) = spawn_peer();
        let x = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "slow.x",
                    Value::Null,
                    Budget::starting_now(Duration::from_millis(100)),
                )
                .await
            })
        };
        let x_id = request_id(&peer.next_request().await);
        let y = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "slow.y",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let y_id = request_id(&peer.next_request().await);

        // X 到截止只收一次超时（1005），此时 Y 仍在途。
        let x_error = x.await.expect("X task").expect_err("X must time out");
        let message = expect_transport(x_error, RpcErrorCode::BackendError);
        assert!(message.contains("no response"), "{message}");

        // 超时后同一连接再发 Z。
        let z = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "z",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let z_id = request_id(&peer.next_request().await);

        // 对端依次回 Z、X 的首条合法迟到应答、Y。
        peer.reply(z_id, json!("z"));
        peer.raw(&json!({"jsonrpc": "2.0", "id": x_id, "result": "late"}).to_string());
        peer.reply(y_id, json!("y"));

        assert_eq!(z.await.expect("Z task").expect("Z result"), json!("z"));
        assert_eq!(y.await.expect("Y task").expect("Y result"), json!("y"));
        assert!(
            !conn.is_retired(),
            "a single call timeout and one late answer must not retire the connection"
        );
        assert_eq!(
            peer.requests().len(),
            3,
            "X must not be resent after it timed out"
        );
    }

    /// AC-126：零字节写入耗尽预算只报本调用 1005，连接继续可用。
    #[tokio::test]
    async fn zero_byte_write_budget_exhaustion_keeps_the_connection() {
        let conn = failing_connection(Box::new(StalledWrite { accept: 0 }));
        let error = conn
            .request(
                "daemon.ping",
                Value::Null,
                Budget::starting_now(Duration::from_millis(50)),
            )
            .await
            .expect_err("a stalled write must fail the call");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("before any byte was written"), "{message}");
        assert!(
            !conn.is_retired(),
            "a zero-byte write timeout must keep the connection usable"
        );
    }

    /// AC-126：半帧写入耗尽预算按帧失步 1005 退役连接，防止与下一请求拼接。
    #[tokio::test]
    async fn half_frame_write_budget_exhaustion_retires_the_connection() {
        let conn = failing_connection(Box::new(StalledWrite { accept: 12 }));
        let error = conn
            .request(
                "daemon.ping",
                Value::Null,
                Budget::starting_now(Duration::from_millis(50)),
            )
            .await
            .expect_err("a half-frame write must fail the call");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("write frame desync"), "{message}");
        assert!(
            conn.is_retired(),
            "a half-frame write must retire the connection"
        );
    }

    /// AC-126：写入背压 + 另一调用排队时触发 EOF，两个旧调用都在各自预算内报 1001。
    #[tokio::test]
    async fn backpressure_and_eof_fail_writing_and_queued_calls_with_unavailable() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (read, _write) = tokio::io::split(client);
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read),
            Box::new(StalledWrite { accept: 0 }),
        );
        let writing = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "a",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(5)),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let queued = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "b",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(5)),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 对端结束连接：读循环见到 EOF，两个旧调用都要立即得到结论。
        drop(server);
        let writing = tokio::time::timeout(Duration::from_secs(1), writing)
            .await
            .expect("the writing call must end within its budget")
            .expect("writing task");
        let queued = tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .expect("the queued call must end within its budget")
            .expect("queued task");
        let writing = expect_transport(
            writing.expect_err("write must fail"),
            RpcErrorCode::DaemonUnavailable,
        );
        assert!(
            writing.contains("closed the connection") || writing.contains("连接收尾中"),
            "{writing}"
        );
        let queued = expect_transport(
            queued.expect_err("queued call must fail"),
            RpcErrorCode::DaemonUnavailable,
        );
        assert!(
            queued.contains("连接收尾中") || queued.contains("closed the connection"),
            "{queued}"
        );
    }

    /// AC-126：收尾期内的新调用立即 1001，消息以 `连接收尾中` 开头，且不写旧连接。
    #[tokio::test]
    async fn retiring_connection_rejects_new_calls_without_writing() {
        let (conn, peer) = spawn_peer();
        conn.retire(Arc::new(RetireReason::Protocol("test teardown".into())))
            .await;
        let error = conn
            .request(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(1)),
            )
            .await
            .expect_err("a retiring connection must reject new calls");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(message.starts_with("连接收尾中"), "{message}");
        assert!(
            peer.requests().is_empty(),
            "a retiring connection must not start a new write"
        );
    }

    /// AC-126：只有旧读写两侧都关闭后，替代连接才建立，首个服务标识为 1。
    #[tokio::test]
    async fn replacement_connection_starts_service_ids_at_one() {
        let dir = temp_dir("replacement");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Value>();
        let serving = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request");
                let request: Value = serde_json::from_str(line.trim()).expect("request json");
                let _ = seen_tx.send(request.clone());
                writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": request["id"], "result": {"ok": true}})
                )
                .expect("write reply");
                // 连接一结束就关掉：下一条调用必须建替代连接。
            }
        });

        let identity = PeerIdentity {
            pid: std::process::id(),
            start_id: process_start_id(std::process::id()).expect("own process start id"),
        };
        let session = Session::with_state(
            None,
            Some(ServiceForm::Resident {
                path: socket.clone(),
                instance: identity,
            }),
        );

        let first = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("first call");
        assert_eq!(first, json!({"ok": true}));

        // 等旧连接两侧都关闭：会话才允许建立替代连接。
        let conn = session.current_connection().expect("connection installed");
        tokio::time::timeout(Duration::from_secs(2), conn.wait_closed())
            .await
            .expect("the old connection must close");

        let second = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("replacement call");
        assert_eq!(second, json!({"ok": true}));

        let first_request = seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first request");
        let second_request = seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("replacement request");
        assert_eq!(first_request["id"], json!(1));
        assert_eq!(
            second_request["id"],
            json!(1),
            "a replacement connection starts its service ids at 1"
        );
        serving.join().expect("serving thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-126：实例比对以 PID 与进程启动标识为输入；同 PID 不同启动标识必须拒绝。
    #[test]
    fn instance_comparison_rejects_a_restarted_pid() {
        let recorded = PeerIdentity {
            pid: 4242,
            start_id: 1_000,
        };
        let same = PeerIdentity {
            pid: 4242,
            start_id: 1_000,
        };
        let restarted = PeerIdentity {
            pid: 4242,
            start_id: 2_000,
        };
        let other = PeerIdentity {
            pid: 5353,
            start_id: 1_000,
        };
        assert!(
            instance_matches(&recorded, &same, true),
            "same instance + alive"
        );
        assert!(
            !instance_matches(&recorded, &restarted, true),
            "same pid with a different start identifier is a restarted process"
        );
        assert!(
            !instance_matches(&recorded, &other, true),
            "another pid took the endpoint"
        );
        assert!(
            !instance_matches(&recorded, &same, false),
            "the original instance must still be alive"
        );
    }

    /// AC-127：合法通知不结束调用、也不重置预算（死线仍是收到请求后的 150 毫秒）。
    ///
    /// 用虚拟时间量出死线本身：通知若在中段重置了计时器，超时时刻会晚于 150 毫秒。
    #[tokio::test(start_paused = true)]
    async fn notifications_do_not_extend_the_call_deadline() {
        let (conn, mut peer) = spawn_peer();
        let started = Instant::now();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "daemon.status",
                    json!({}),
                    Budget::starting_now(Duration::from_millis(150)),
                )
                .await
            })
        };
        let _id = request_id(&peer.next_request().await);
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            peer.raw(
                &json!({
                    "jsonrpc": "2.0",
                    "method": "events.notify",
                    "params": {"kind": "WindowOpened"}
                })
                .to_string(),
            );
        }
        let error = call
            .await
            .expect("call task")
            .expect_err("the deadline must hold");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("no response"), "{message}");
        assert!(
            !conn.is_retired(),
            "a single call timeout after notifications must keep the connection"
        );
        let elapsed = Instant::now().duration_since(started);
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(180),
            "notifications must not reset the original deadline: {elapsed:?}"
        );
    }

    /// AC-127：逐类坏行按第 4 条退役连接，在途调用各收一次 1005。
    #[tokio::test]
    async fn protocol_violations_retire_the_connection_with_one_backend_error() {
        type Script = fn(u64) -> String;
        let cases: Vec<(&str, Script)> = vec![
            ("string id", |_| {
                r#"{"jsonrpc":"2.0","id":"1","result":{}}"#.to_string()
            }),
            ("unknown id", |_| {
                r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.to_string()
            }),
            ("neither result nor error", |id| {
                format!(r#"{{"jsonrpc":"2.0","id":{id}}}"#)
            }),
            ("no id and no method", |_| {
                r#"{"jsonrpc":"2.0","params":{}}"#.to_string()
            }),
            ("missing jsonrpc version", |id| {
                format!(r#"{{"id":{id},"result":{{}}}}"#)
            }),
            ("invalid notification params", |_| {
                r#"{"jsonrpc":"2.0","method":"events.notify","params":"x"}"#.to_string()
            }),
            ("error without integer code", |id| {
                format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":"1005","message":"x"}}}}"#)
            }),
        ];
        for (name, script) in cases {
            let (conn, mut peer) = spawn_peer();
            let call = {
                let conn = Arc::clone(&conn);
                tokio::spawn(async move {
                    conn.request(
                        "daemon.status",
                        json!({}),
                        Budget::starting_now(Duration::from_secs(2)),
                    )
                    .await
                })
            };
            let id = request_id(&peer.next_request().await);
            peer.raw(&script(id));
            let error = call.await.expect("call task").expect_err(name);
            let message = expect_transport(error, RpcErrorCode::BackendError);
            assert!(
                message.contains("protocol error from socket test"),
                "{name}: {message}"
            );
            assert!(conn.is_retired(), "{name}: must retire the connection");
        }
    }

    /// AC-127：无在途调用时只退役连接；下一调用使用替代连接，首个标识为 1。
    #[tokio::test]
    async fn protocol_error_without_calls_retires_without_answering_anyone() {
        let (conn, peer) = spawn_peer();
        peer.raw(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        wait_until(|| conn.is_retired()).await;
        let error = conn
            .request(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(1)),
            )
            .await
            .expect_err("a retired connection must reject new calls");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(message.starts_with("连接收尾中"), "{message}");
    }

    /// AC-127：同一次写入里的坏行先到，后续合法应答也不得交付，两条在途调用均 1005。
    #[tokio::test]
    async fn bad_line_then_valid_line_in_one_write_delivers_neither() {
        let (conn, mut peer) = spawn_peer();
        let first = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "a",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let _first_id = request_id(&peer.next_request().await);
        let second = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "b",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let second_id = request_id(&peer.next_request().await);
        peer.raw_batch(&[
            r#"{"jsonrpc":"2.0","id":"x","result":{}}"#.to_string(),
            json!({"jsonrpc": "2.0", "id": second_id, "result": {"leaked": true}}).to_string(),
        ]);

        let first = first
            .await
            .expect("first task")
            .expect_err("bad line must fail a");
        let second = second
            .await
            .expect("second task")
            .expect_err("bad line must fail b");
        assert_eq!(
            expect_transport(first, RpcErrorCode::BackendError),
            "protocol error from socket test: response id \"x\" is not a positive integer"
        );
        assert!(
            expect_transport(second, RpcErrorCode::BackendError).contains("protocol error"),
            "the legal line after the bad one must not be delivered"
        );
        assert!(conn.is_retired());
    }

    /// AC-127：已结清标识上的重复应答按协议错误退役连接。
    #[tokio::test]
    async fn duplicate_response_on_a_settled_id_retires_the_connection() {
        let (conn, mut peer) = spawn_peer();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "a",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let id = request_id(&peer.next_request().await);
        peer.reply(id, json!(1));
        assert_eq!(
            call.await.expect("call task").expect("first answer"),
            json!(1)
        );
        peer.reply(id, json!(2));
        wait_until(|| conn.is_retired()).await;
    }

    /// AC-126：瞬态形态在旧子进程退出且两侧关闭后，按原启动条件派生新子进程。
    #[tokio::test]
    async fn transient_form_respawns_after_the_old_child_exits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("transient");
        let script = dir.join("fake-daemon.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  [ -n \"$id\" ] && printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"pid\":%s,\"service_id\":%s}}\\n' \"$id\" \"$$\" \"$id\"\ndone\n",
        )
        .expect("write fake daemon script");
        let mut perms = std::fs::metadata(&script)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("mark script executable");

        let session = Session::with_state(
            None,
            Some(ServiceForm::Transient {
                bin: script.display().to_string(),
            }),
        );
        let first = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(5)),
            )
            .await
            .expect("first transient call");
        assert_eq!(first["service_id"], json!(1));
        let first_pid = first["pid"].as_u64().expect("child pid");

        let conn = session.current_connection().expect("connection installed");
        conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
            .await;
        tokio::time::timeout(Duration::from_secs(5), conn.wait_closed())
            .await
            .expect("the old transient child must exit and close both sides");

        let second = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(5)),
            )
            .await
            .expect("replacement transient call");
        assert_ne!(
            second["pid"].as_u64().expect("new child pid"),
            first_pid,
            "a new transient child must be spawned after the old one exits"
        );
        assert_eq!(
            second["service_id"],
            json!(1),
            "the replacement connection starts its service ids at 1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-126：固定的常驻端点不可达时，在原预算内报 1001 而不是回退或另选端点。
    #[tokio::test]
    async fn resident_replacement_rejects_a_missing_endpoint_with_unavailable() {
        let dir = temp_dir("gone");
        let socket = dir.join("gone.sock");
        let session = Session::with_state(
            None,
            Some(ServiceForm::Resident {
                path: socket.clone(),
                instance: PeerIdentity {
                    pid: std::process::id(),
                    start_id: 1,
                },
            }),
        );
        let error = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(1)),
            )
            .await
            .expect_err("a missing fixed endpoint must fail");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains("cannot connect to daemon socket"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-129：截图等待参数在 MCP 入口折算与校验，非法入参一律 -32602 且不触达服务。
    #[tokio::test]
    async fn screenshot_wait_params_are_validated_at_the_entry() {
        let valid = [
            (json!({"target": "screen"}), 3_000u64),
            (json!({"target": "screen", "wait": "60s"}), 60_000),
            (json!({"target": "screen", "wait_ms": 60_000}), 60_000),
            (json!({"target": "screen", "wait": " 0.5009 S "}), 500),
            (json!({"target": "screen", "wait": "2m"}), 120_000),
            (json!({"target": "screen", "wait": "500"}), 500),
        ];
        for (args, expected) in valid {
            let (server, log) =
                Fake::new(vec![Reply::Result(json!({"saved": true}))]).into_server();
            server
                .execute_tool("screenshot", &args)
                .await
                .unwrap_or_else(|error| panic!("{args} must be valid: {}", error.render()));
            let requests = log.lock().expect("daemon log").clone();
            assert_eq!(requests[0]["params"]["wait_ms"], json!(expected), "{args}");
        }

        let invalid = [
            json!({"target": "screen", "wait_ms": 499}),
            json!({"target": "screen", "wait_ms": 120_001}),
            json!({"target": "screen", "wait": null}),
            json!({"target": "screen", "wait_ms": null}),
            json!({"target": "screen", "wait_ms": "30000"}),
            json!({"target": "screen", "wait": 30}),
            json!({"target": "screen", "wait": "30s", "wait_ms": 30_000}),
            json!({"target": "screen", "wait": "10x"}),
            json!({"target": "screen", "wait": "-5s"}),
            json!({"target": "screen", "wait": ".5s"}),
            json!({"target": "screen", "wait": "1.s"}),
        ];
        for args in invalid {
            let (server, log) = Fake::new(Vec::new()).into_server();
            let error = server.execute_tool("screenshot", &args).await.unwrap_err();
            assert!(
                error.render().starts_with("RPC error -32602:"),
                "{args} must be an invalid-params error: {}",
                error.render()
            );
            assert!(
                log.lock().expect("daemon log").is_empty(),
                "{args} must not reach the service"
            );
        }
    }

    /// AC-129：截图死线是「等待 + 2 秒」，服务在死线前的合法方法错误保留原码与说明。
    #[tokio::test(start_paused = true)]
    async fn screenshot_service_error_before_the_deadline_is_preserved() {
        let (server, _log) = Fake::new(vec![Reply::ErrorAfter(
            Duration::from_secs(59),
            RpcErrorCode::BackendError as i32,
            "portal rejected the request".into(),
        )])
        .into_server();
        let error = server
            .execute_tool("screenshot", &json!({"target": "screen", "wait": "60s"}))
            .await
            .expect_err("the service error is still a tool error");
        let (code, message) = expect_rpc(error);
        assert_eq!(code, RpcErrorCode::BackendError as i32);
        assert_eq!(message, "portal rejected the request");
    }

    /// AC-129：排队时间计入原死线——排队 3 秒、应答晚于第 62 秒仍在原死线报超时。
    #[tokio::test(start_paused = true)]
    async fn screenshot_deadline_is_not_extended_by_queueing() {
        let (conn, mut peer) = spawn_peer();
        // 先占住写入资格，截图请求在队列中等待 3 秒。
        let (ready_tx, ready_rx) = oneshot::channel();
        let holder = Arc::clone(&conn);
        tokio::spawn(async move {
            let guard = holder.writer.lock().await;
            let _ = ready_tx.send(());
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(guard);
        });
        ready_rx.await.expect("the write slot must be taken first");

        let received = Instant::now();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "screenshot.capture",
                    json!({"output_path": "/tmp/shot.ppm", "wait_ms": 60_000u64}),
                    Budget::from_receipt(received, screenshot_rpc_timeout(60_000)),
                )
                .await
            })
        };
        let request = peer.next_request().await;
        let id = request_id(&request);
        // 应答晚于第 62 秒（排队 3 秒 + 服务 59.5 秒）。
        let commands = peer.commands.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(59_500)).await;
            let _ = commands.send(PeerCommand::Line(
                json!({"jsonrpc": "2.0", "id": id, "result": {"late": true}}).to_string(),
            ));
        });

        let error = call
            .await
            .expect("call task")
            .expect_err("original deadline must hold");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("no response") && message.contains("screenshot.capture"),
            "{message}"
        );
        let elapsed = Instant::now().duration_since(received);
        assert!(
            elapsed >= Duration::from_secs(62) && elapsed < Duration::from_secs(63),
            "the deadline must stay at 62s from receipt, not restart after queueing: {elapsed:?}"
        );
    }

    // ── 真实 MCP 入口的预算起点（C-162 第 1 条）────────────────────────────

    /// 逐行 JSON-RPC 的 rmcp 传输层：测试用它驱动真实的 `serve_server`。
    struct RawTransport<R, W> {
        reader: BufReader<R>,
        writer: Arc<Mutex<W>>,
    }

    impl<R, W> Transport<RoleServer> for RawTransport<R, W>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        type Error = std::io::Error;

        fn send(
            &mut self,
            item: TxJsonRpcMessage<RoleServer>,
        ) -> impl Future<Output = Result<(), std::io::Error>> + Send + 'static {
            let writer = Arc::clone(&self.writer);
            async move {
                let line = serde_json::to_vec(&item)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                let mut writer = writer.lock().await;
                writer.write_all(&line).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await
            }
        }

        async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
            let mut line = String::new();
            match self.reader.read_line(&mut line).await {
                Ok(0) | Err(_) => None,
                Ok(_) => serde_json::from_str(line.trim()).ok(),
            }
        }

        fn close(&mut self) -> impl Future<Output = Result<(), std::io::Error>> + Send {
            std::future::ready(Ok(()))
        }
    }

    /// 收包记账之后再延迟交给 handler：模拟 rmcp 取包到 handler 首次调度的延迟；
    /// 这段延迟必须计入调用已用时间（C-162 第 1 条）。
    ///
    /// 待交付的消息存在 `pending` 里、不放进 future 的栈上：rmcp 的取包分支可能被
    /// 同一次 select 的其它分支取消，取消后消息不能丢。
    struct DispatchDelay<T> {
        inner: T,
        delay: Duration,
        pending: Option<(Instant, RxJsonRpcMessage<RoleServer>)>,
    }

    impl<T> DispatchDelay<T>
    where
        T: Transport<RoleServer>,
    {
        fn new(inner: T, delay: Duration) -> Self {
            Self {
                inner,
                delay,
                pending: None,
            }
        }
    }

    impl<T> Transport<RoleServer> for DispatchDelay<T>
    where
        T: Transport<RoleServer>,
    {
        type Error = T::Error;

        fn send(
            &mut self,
            item: TxJsonRpcMessage<RoleServer>,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            self.inner.send(item)
        }

        async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
            loop {
                if let Some((ready_at, _)) = &self.pending {
                    let ready_at = *ready_at;
                    if Instant::now() < ready_at {
                        tokio::time::sleep_until(ready_at).await;
                    }
                    if let Some((_, message)) = self.pending.take() {
                        return Some(message);
                    }
                    continue;
                }
                let message = self.inner.receive().await;
                match message {
                    Some(message) if request_id_of(&message).is_some() => {
                        self.pending = Some((Instant::now() + self.delay, message));
                    }
                    other => return other,
                }
            }
        }

        fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
            self.inner.close()
        }
    }

    async fn read_json_unbounded(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .expect("read response line");
        serde_json::from_str(line.trim()).expect("response is JSON")
    }

    #[tokio::test(start_paused = true)]
    async fn tool_budgets_start_at_the_transport_receipt_through_the_real_entry() {
        let (conn, _peer) = spawn_peer();
        let receipts: Receipts = Arc::new(StdMutex::new(HashMap::new()));
        let server = AgentShellMcpServer::with_state_and_receipts(
            Some(ServiceForm::Transient {
                bin: "/nonexistent/agent-shell-daemon".into(),
            }),
            Some(conn),
            Arc::clone(&receipts),
        );
        let (mut client_out, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_in) = tokio::io::duplex(64 * 1024);
        let transport = DispatchDelay::new(
            ReceiptTransport {
                inner: RawTransport {
                    reader: BufReader::new(server_in),
                    writer: Arc::new(Mutex::new(server_out)),
                },
                receipts,
            },
            Duration::from_secs(3),
        );
        let task = tokio::spawn(async move {
            if let Ok(running) = serve_server(server, transport).await {
                let _ = running.waiting().await;
            }
        });
        let mut client_in = BufReader::new(client_in);

        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "budget", "version": "0.1.0"}
                }
            }),
        )
        .await;
        let init = read_json_unbounded(&mut client_in).await;
        assert_eq!(init["id"], 1);
        send_line(
            &mut client_out,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;

        // 状态工具：10 秒死线从传输层收包起算，3 秒调度延迟不能免计。
        let sent = Instant::now();
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "daemon_status", "arguments": {}}
            }),
        )
        .await;
        let status = read_json_unbounded(&mut client_in).await;
        let elapsed = Instant::now().duration_since(sent);
        assert_eq!(status["result"]["isError"], json!(true), "{status}");
        assert!(
            elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(11),
            "the status budget must start at the transport receipt: {elapsed:?}"
        );

        // 截图工具：62 秒原始死线同样从收包起算，不因调度延迟变成 65 秒。
        let sent = Instant::now();
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "screenshot",
                    "arguments": {"target": "screen", "wait": "60s"}
                }
            }),
        )
        .await;
        let shot = read_json_unbounded(&mut client_in).await;
        let elapsed = Instant::now().duration_since(sent);
        assert_eq!(shot["result"]["isError"], json!(true), "{shot}");
        assert!(
            elapsed >= Duration::from_secs(62) && elapsed < Duration::from_secs(63),
            "the screenshot budget must keep 62s from the transport receipt: {elapsed:?}"
        );
        task.abort();
    }

    /// AC-125：应答在截止后才被读到——即便等待者还没被调度，也必须是该调用的
    /// 超时，不能因为等待者晚跑而变成成功；同一标识的第二次应答按第 4 条判错。
    #[tokio::test(start_paused = true)]
    async fn late_answer_is_a_timeout_even_before_the_waiter_runs() {
        let (conn, mut peer) = spawn_peer();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "late",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(10)),
                )
                .await
            })
        };
        let id = request_id(&peer.next_request().await);
        conn.deliver(
            &json!({"jsonrpc": "2.0", "id": id, "result": "late"}).to_string(),
            Instant::now() + Duration::from_secs(11),
        )
        .expect("a late but well-formed answer is the first late answer, not a protocol error");
        let error = call
            .await
            .expect("call task")
            .expect_err("the call must time out");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("no response"), "{message}");
        assert!(
            !conn.is_retired(),
            "a late answer must keep the connection usable"
        );
        peer.reply(id, json!(1));
        wait_until(|| conn.is_retired()).await;
    }

    /// AC-125 反向：截止前被校验的应答，即便等待者晚调度也仍是本调用的结果。
    #[tokio::test(start_paused = true)]
    async fn answer_validated_before_the_deadline_survives_a_late_waiter() {
        let (conn, mut peer) = spawn_peer();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "x",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(10)),
                )
                .await
            })
        };
        let id = request_id(&peer.next_request().await);
        conn.deliver(
            &json!({"jsonrpc": "2.0", "id": id, "result": "on time"}).to_string(),
            Instant::now(),
        )
        .expect("an on-time answer is delivered");
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(
            call.await.expect("call task").expect("on-time answer"),
            json!("on time")
        );
    }

    /// 写侧闸门：`open` 前 `poll_write` 保持 Pending（零字节阻塞用例）。
    struct GatedWrite {
        inner: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        open: Arc<AtomicBool>,
        waker: Arc<StdMutex<Option<std::task::Waker>>>,
    }

    impl AsyncWrite for GatedWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            if !this.open.load(Ordering::SeqCst) {
                *this.waker.lock().expect("gate waker") = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
            std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }
    }

    /// 记录写入字节的 writer：判定「过期调用零写入」。
    struct RecordingWrite {
        written: Arc<StdMutex<Vec<u8>>>,
    }

    impl AsyncWrite for RecordingWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.written
                .lock()
                .expect("written log")
                .extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 未发送标识上的应答不得结清该调用（第 2、4 条）。
    #[tokio::test]
    async fn response_before_the_request_is_fully_sent_is_a_protocol_error() {
        let (mut reader_peer, reader_side) = tokio::io::duplex(64 * 1024);
        let (_write_peer, write_side) = tokio::io::duplex(64 * 1024);
        let (read_half, _) = tokio::io::split(reader_side);
        let (_, write_half) = tokio::io::split(write_side);
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read_half),
            Box::new(GatedWrite {
                inner: write_half,
                open: Arc::new(AtomicBool::new(false)),
                waker: Arc::new(StdMutex::new(None)),
            }),
        );
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "first",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(5)),
                )
                .await
            })
        };
        wait_until(|| conn.lock_calls().pending.len() == 1).await;
        reader_peer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n")
            .await
            .expect("write answer for an unsent id");
        let error = call
            .await
            .expect("call task")
            .expect_err("an answer must not settle an unsent id");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("before its request was fully sent"),
            "{message}"
        );
        assert!(conn.is_retired());
    }

    /// EOF 截断的未完成应答行不是完整帧，不得作为成功结果交付（第 4 条）。
    #[tokio::test]
    async fn unterminated_response_line_is_never_delivered() {
        let (peer, client) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(client);
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read),
            Box::new(write),
        );
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "x",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let (peer_read, mut peer_write) = tokio::io::split(peer);
        let mut lines = BufReader::new(peer_read);
        let mut line = String::new();
        lines.read_line(&mut line).await.expect("request line");
        let id = request_id(&serde_json::from_str(line.trim()).expect("request json"));
        peer_write
            .write_all(format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":\"x\"}}").as_bytes())
            .await
            .expect("write a frame without its terminator");
        drop(peer_write);
        drop(lines);
        let error = call
            .await
            .expect("call task")
            .expect_err("an unterminated frame must not be delivered");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("newline terminator"), "{message}");
        assert!(conn.is_retired());
    }

    /// 第 3 条：协议错时写入中与排队中的旧调用都取已确定的原因（1005），
    /// 不是收尾期新调用专用的 `连接收尾中`（1001）。
    #[tokio::test]
    async fn protocol_error_fails_writing_and_queued_calls_with_backend_error() {
        let (mut peer, client) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(client);
        drop(write);
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read),
            Box::new(StalledWrite { accept: 0 }),
        );
        let writing = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "a",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(5)),
                )
                .await
            })
        };
        wait_until(|| conn.lock_calls().pending.len() == 1).await;
        let queued = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "b",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(5)),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"x\",\"result\":{}}\n")
            .await
            .expect("write a bad line");
        for call in [writing, queued] {
            let error = call
                .await
                .expect("call task")
                .expect_err("the connection-level error must end the call");
            let message = expect_transport(error, RpcErrorCode::BackendError);
            assert!(
                message.contains("protocol error from socket test"),
                "{message}"
            );
            assert!(!message.contains(CLOSING_PREFIX), "{message}");
        }
    }

    /// AC-126：零字节写入超时不写任何字节，同一连接的下一次调用仍然可用。
    #[tokio::test]
    async fn zero_byte_timeout_keeps_the_connection_for_the_next_write() {
        let (peer, client) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(client);
        let open = Arc::new(AtomicBool::new(false));
        let waker: Arc<StdMutex<Option<std::task::Waker>>> = Arc::new(StdMutex::new(None));
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(read),
            Box::new(GatedWrite {
                inner: write,
                open: Arc::clone(&open),
                waker: Arc::clone(&waker),
            }),
        );
        let first = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "first",
                    Value::Null,
                    Budget::starting_now(Duration::from_millis(50)),
                )
                .await
            })
        };
        wait_until(|| conn.lock_calls().pending.len() == 1).await;
        let error = first
            .await
            .expect("call task")
            .expect_err("a stalled first byte must time out");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("before any byte was written"), "{message}");
        assert!(!conn.is_retired());
        let mut peer = BufReader::new(peer);
        let mut line = String::new();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.read_line(&mut line))
                .await
                .is_err(),
            "a zero-byte timeout must not forward any byte"
        );
        open.store(true, Ordering::SeqCst);
        if let Some(waker) = waker.lock().expect("gate waker").take() {
            waker.wake();
        }
        let second = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "second",
                    Value::Null,
                    Budget::starting_now(Duration::from_secs(2)),
                )
                .await
            })
        };
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), peer.read_line(&mut line))
            .await
            .expect("the same connection must accept the next frame")
            .expect("read the request line");
        let id = request_id(&serde_json::from_str(line.trim()).expect("request json"));
        peer.write_all(
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":\"ok\"}}\n").as_bytes(),
        )
        .await
        .expect("reply");
        assert_eq!(
            second.await.expect("call task").expect("second"),
            json!("ok")
        );
    }

    /// 第 1 条：死线与写入资格同时就绪时死线先裁决——过期调用零写入。
    #[tokio::test(start_paused = true)]
    async fn expired_deadline_wins_over_a_ready_write_slot() {
        let written = Arc::new(StdMutex::new(Vec::new()));
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(Silent),
            Box::new(RecordingWrite {
                written: Arc::clone(&written),
            }),
        );
        let (ready_tx, ready_rx) = oneshot::channel();
        let holder = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                let guard = conn.writer.lock().await;
                let _ = ready_tx.send(());
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(guard);
            })
        };
        ready_rx.await.expect("the write slot is held first");
        let error = conn
            .request(
                "late",
                Value::Null,
                Budget::starting_now(Duration::from_secs(5)),
            )
            .await
            .expect_err("the deadline must decide, not the ready write slot");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(
            message.contains("queued for write eligibility"),
            "{message}"
        );
        holder.await.expect("holder task");
        assert!(
            written.lock().expect("written log").is_empty(),
            "an expired call must not write a single byte"
        );
    }

    /// AC-126：只有旧读写两侧都真实关闭后才建替代连接；收尾期内的新调用立即
    /// 1001 且不 accept、不写；闭合后并发调用共用一条替代连接，首个标识为 1。
    #[tokio::test]
    async fn replacement_accepts_once_after_both_sides_close() {
        let dir = temp_dir("barrier");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (requests_tx, requests_rx) = std::sync::mpsc::channel::<Value>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let serving = std::thread::spawn({
            let accepts = Arc::clone(&accepts);
            move || loop {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let index = accepts.fetch_add(1, Ordering::SeqCst) + 1;
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                if index == 1 {
                    // 应答第一个请求后保持连接开启，直到测试放行。
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let request: Value = serde_json::from_str(line.trim()).expect("request json");
                    let _ = requests_tx.send(request.clone());
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": {}})
                    );
                    if release_rx.recv().is_err() {
                        return;
                    }
                    continue;
                }
                // 第二条连接：读并应答两条请求后退出。
                for _ in 0..2 {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let request: Value = serde_json::from_str(line.trim()).expect("request json");
                    let _ = requests_tx.send(request.clone());
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": {}})
                    );
                }
                return;
            }
        });

        let identity = PeerIdentity {
            pid: std::process::id(),
            start_id: process_start_id(std::process::id()).expect("own process start id"),
        };
        let session = Session::with_state(
            None,
            Some(ServiceForm::Resident {
                path: socket.clone(),
                instance: identity,
            }),
        );
        session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("first call");
        let conn = session.current_connection().expect("connection installed");

        conn.retire(Arc::new(RetireReason::Protocol("test teardown".into())))
            .await;
        assert!(
            !conn.sides_closed(),
            "the peer still holds the read side open in this fixture"
        );
        // 收尾中：立即 1001、不 accept、不写。
        let error = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect_err("a closing connection must reject new calls");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(message.starts_with(CLOSING_PREFIX), "{message}");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "no replacement may be opened while the old read side is still open"
        );
        assert_eq!(requests_rx.try_iter().count(), 1);

        release_tx.send(()).expect("release the first connection");
        tokio::time::timeout(Duration::from_secs(2), conn.wait_closed())
            .await
            .expect("the old connection must close both sides");

        let (first, second) = tokio::join!(
            session.call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2))
            ),
            session.call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2))
            ),
        );
        first.expect("first replacement call");
        second.expect("second replacement call");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "concurrent calls must share exactly one replacement connection"
        );
        let seen: Vec<Value> = requests_rx.try_iter().collect();
        assert_eq!(seen.len(), 2, "both concurrent calls must reach the peer");
        assert_eq!(
            seen[0]["id"],
            json!(1),
            "a replacement connection starts its service ids at 1"
        );
        serving.join().expect("serving thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-126：实例信号必须与当前连接的对端绑定；缺失或指向别的进程时校验失败。
    #[tokio::test]
    async fn peer_identity_binds_pid_and_start_id_to_the_connection_peer() {
        let dir = temp_dir("peerid");
        let socket = dir.join("s.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind endpoint");
        let client = tokio::net::UnixStream::connect(&socket)
            .await
            .expect("connect endpoint");
        let (server_side, _) = listener.accept().await.expect("accept");
        let own_pid = std::process::id();
        let identity = peer_identity(&client, Some(own_pid), &socket).expect("bound identity");
        assert_eq!(
            identity,
            PeerIdentity {
                pid: own_pid,
                start_id: process_start_id(own_pid).expect("own start id"),
            }
        );
        // 连接对端描述符指向本进程：换个 PID 就是「无法绑定」，不发请求也不回退。
        let error = peer_identity(&client, Some(own_pid + 1), &socket)
            .expect_err("a mismatching peer pid must fail the identity check");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains("peer descriptor names another process"),
            "{message}"
        );
        let error = peer_identity(&client, None, &socket).expect_err("no pid cannot be bound");
        assert!(
            expect_transport(error, RpcErrorCode::DaemonUnavailable).contains("no PID"),
            "a missing pid is a binding failure"
        );
        drop(server_side);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-126：同路径换实例被拒且不发请求；新 MCP 会话可重新选择当前实例。
    ///
    /// 环境变量锁跨 await 持有是有意的：与其它改 `AGENT_SHELL_SOCKET` 的用例互斥，
    /// 首接选择才不会被别的用例改写。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn resident_replacement_rejects_a_different_instance_without_sending() {
        let dir = temp_dir("instance");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
        let serving = std::thread::spawn(move || {
            // 两次 accept：被拒的候选连接（无请求）与新会话的连接（一条请求）。
            for stream in listener.incoming().take(2) {
                let Ok(stream) = stream else {
                    return;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => continue,
                    Ok(_) => {}
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let _ = lines_tx.send(line.clone());
                let _ = writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": request["id"], "result": {"ok": true}})
                );
            }
        });
        let recorded = PeerIdentity {
            pid: std::process::id(),
            start_id: process_start_id(std::process::id()).expect("own start id") + 1,
        };
        let session = Session::with_state(
            None,
            Some(ServiceForm::Resident {
                path: socket.clone(),
                instance: recorded,
            }),
        );
        let error = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect_err("a different instance must be rejected");
        let message = expect_transport(error, RpcErrorCode::DaemonUnavailable);
        assert!(
            message.contains("cannot reach the daemon instance"),
            "{message}"
        );
        assert!(
            lines_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a rejected candidate must not carry a request"
        );
        // 新 MCP 会话按同一路径重新选择：这次记录的是当前实例身份。
        let _guard = env_lock();
        let previous = std::env::var_os("AGENT_SHELL_SOCKET");
        std::env::set_var("AGENT_SHELL_SOCKET", &socket);
        let fresh = Session::new();
        let ok = fresh
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("a new session reattaches to the current instance");
        assert_eq!(ok, json!({"ok": true}));
        match previous {
            Some(value) => std::env::set_var("AGENT_SHELL_SOCKET", value),
            None => std::env::remove_var("AGENT_SHELL_SOCKET"),
        }
        if let Some(conn) = fresh.current_connection() {
            conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
                .await;
            conn.wait_closed().await;
        }
        drop(fresh);
        if let Some(conn) = session.current_connection() {
            conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
                .await;
            conn.wait_closed().await;
        }
        serving.join().expect("serving thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-129：瞬态形态的调用预算同样是入口给的死线，不由派生/排队重算。
    #[tokio::test(start_paused = true)]
    async fn transient_form_call_budget_is_the_entry_deadline() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("transient_budget");
        let script = dir.join("silent-daemon.sh");
        std::fs::write(&script, "#!/bin/sh\ncat > /dev/null\n").expect("write silent daemon");
        let mut perms = std::fs::metadata(&script)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("mark script executable");
        let session = Session::with_state(
            None,
            Some(ServiceForm::Transient {
                bin: script.display().to_string(),
            }),
        );
        let received = Instant::now();
        let error = session
            .call(
                method::SCREENSHOT_CAPTURE,
                json!({"output_path": "/tmp/tsi-5288-budget.png", "wait_ms": 60_000u64}),
                Budget::from_receipt(received, screenshot_rpc_timeout(60_000)),
            )
            .await
            .expect_err("a silent transient service must hit the entry deadline");
        let message = expect_transport(error, RpcErrorCode::BackendError);
        assert!(message.contains("screenshot.capture"), "{message}");
        let elapsed = Instant::now().duration_since(received);
        assert!(
            elapsed >= Duration::from_secs(62) && elapsed < Duration::from_secs(63),
            "the transient call must keep the 62s entry deadline: {elapsed:?}"
        );
        if let Some(conn) = session.current_connection() {
            conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
                .await;
            conn.wait_closed().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-127：放弃标识上的坏应答按第 4 条退役连接。
    #[tokio::test]
    async fn bad_answer_on_an_abandoned_id_retires_the_connection() {
        let (conn, mut peer) = spawn_peer();
        let call = {
            let conn = Arc::clone(&conn);
            tokio::spawn(async move {
                conn.request(
                    "slow",
                    Value::Null,
                    Budget::starting_now(Duration::from_millis(50)),
                )
                .await
            })
        };
        let id = request_id(&peer.next_request().await);
        call.await
            .expect("call task")
            .expect_err("the call must time out first");
        peer.raw(&format!(r#"{{"jsonrpc":"2.0","id":{id}}}"#));
        wait_until(|| conn.is_retired()).await;
    }

    fn tool_error_text(response: &Value) -> String {
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// C-162 第 1 条 / AC-129：收包台账不按时间清理——旧请求的 handler 越过 60 秒
    /// 才被调度、期间又收到下一条请求时，旧调用仍按自己的收包时刻判死线：
    /// 状态调用过期的被拒绝且不写服务，截图仍守原 62 秒而不是重获新预算。
    #[tokio::test(start_paused = true)]
    async fn receipts_stay_with_their_call_across_later_receipts() {
        let written = Arc::new(StdMutex::new(Vec::new()));
        let conn = Connection::spawn(
            "socket test".into(),
            false,
            None,
            None,
            Box::new(Silent),
            Box::new(RecordingWrite {
                written: Arc::clone(&written),
            }),
        );
        let receipts: Receipts = Arc::new(StdMutex::new(HashMap::new()));
        let server = AgentShellMcpServer::with_state_and_receipts(
            Some(ServiceForm::Transient {
                bin: "/nonexistent/agent-shell-daemon".into(),
            }),
            Some(conn),
            Arc::clone(&receipts),
        );
        let (mut client_out, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_in) = tokio::io::duplex(64 * 1024);
        // 每次调度延迟 65 秒：handler 被调度时早已越过旧的 60 秒保留窗口。
        let transport = DispatchDelay::new(
            ReceiptTransport {
                inner: RawTransport {
                    reader: BufReader::new(server_in),
                    writer: Arc::new(Mutex::new(server_out)),
                },
                receipts,
            },
            Duration::from_secs(65),
        );
        let task = tokio::spawn(async move {
            if let Ok(running) = serve_server(server, transport).await {
                let _ = running.waiting().await;
            }
        });
        let mut client_in = BufReader::new(client_in);
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "receipts", "version": "0.1.0"}
                }
            }),
        )
        .await;
        let _ = read_json_unbounded(&mut client_in).await;
        send_line(
            &mut client_out,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;

        // 同一时刻发出：状态调用先到，截图后到（它的收包会触发任何「清理」）。
        let sent = Instant::now();
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "daemon_status", "arguments": {}}
            }),
        )
        .await;
        send_line(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "screenshot",
                    "arguments": {"target": "screen", "wait": "60s"}
                }
            }),
        )
        .await;

        let status = read_json_unbounded(&mut client_in).await;
        let status_elapsed = Instant::now().duration_since(sent);
        let status_text = tool_error_text(&status);
        assert!(
            status_text.contains("RPC error 1005") && status_text.contains("no response"),
            "the delayed status call must expire on its original receipt: {status_text}"
        );
        assert!(
            status_elapsed >= Duration::from_secs(65) && status_elapsed < Duration::from_secs(70),
            "a fresh 10s budget would answer at 75s: {status_elapsed:?}"
        );

        let shot = read_json_unbounded(&mut client_in).await;
        let shot_elapsed = Instant::now().duration_since(sent);
        let shot_text = tool_error_text(&shot);
        assert!(
            shot_text.contains("RPC error 1005") && shot_text.contains("no response"),
            "the delayed screenshot must expire on its original receipt: {shot_text}"
        );
        assert!(
            shot_elapsed >= Duration::from_secs(130) && shot_elapsed < Duration::from_secs(135),
            "a fresh 62s budget would answer at 192s: {shot_elapsed:?}"
        );
        assert!(
            written.lock().expect("written log").is_empty(),
            "expired calls must not write to the service"
        );
        task.abort();
    }

    /// 测试开关守卫：开启 `FORCE_PIDFD_OPEN`，作用域结束时恢复。
    struct ForcedPidfdOpen(bool);

    impl ForcedPidfdOpen {
        fn enter() -> Self {
            Self(FORCE_PIDFD_OPEN.with(|flag| flag.replace(true)))
        }
    }

    impl Drop for ForcedPidfdOpen {
        fn drop(&mut self) {
            FORCE_PIDFD_OPEN.with(|flag| flag.set(self.0));
        }
    }

    /// C-162 第 5 条 / C-101 / C-123：内核没有 `SO_PEERPIDFD`（Linux < 6.5，如
    /// Debian bullseye）时，显式端点的首次接入与同实例恢复仍可用，换实例仍被拒。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn resident_attach_and_recovery_work_without_so_peerpidfd() {
        let _forced = ForcedPidfdOpen::enter();
        let _guard = env_lock();
        let _env = EnvGuard("AGENT_SHELL_SOCKET");
        let dir = temp_dir("no-peerpidfd");
        let socket = dir.join("agent-shell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (requests_tx, requests_rx) = std::sync::mpsc::channel::<Value>();
        let serving = std::thread::spawn(move || {
            // 三次连接：被拒候选（无请求）、首次接入、同实例恢复。
            for stream in listener.incoming().take(3) {
                let Ok(stream) = stream else {
                    return;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                    let _ = requests_tx.send(request.clone());
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"ok": true}})
                    );
                }
            }
        });
        // 换实例仍被拒：同路径同 PID、不同启动标识。
        let recorded = PeerIdentity {
            pid: std::process::id(),
            start_id: process_start_id(std::process::id()).expect("own start id") + 1,
        };
        let rejected = Session::with_state(
            None,
            Some(ServiceForm::Resident {
                path: socket.clone(),
                instance: recorded,
            }),
        );
        let error = rejected
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect_err("a different instance must be rejected without SO_PEERPIDFD");
        assert!(expect_transport(error, RpcErrorCode::DaemonUnavailable)
            .contains("cannot reach the daemon instance"));

        std::env::set_var("AGENT_SHELL_SOCKET", &socket);
        let session = Session::new();
        let first = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("first attach with the pidfd_open fallback");
        assert_eq!(first, json!({"ok": true}));
        let conn = session.current_connection().expect("connection installed");
        conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
            .await;
        tokio::time::timeout(Duration::from_secs(2), conn.wait_closed())
            .await
            .expect("the old connection must close");
        let second = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("same-instance recovery with the pidfd_open fallback");
        assert_eq!(second, json!({"ok": true}));
        assert_eq!(
            requests_rx.try_iter().count(),
            2,
            "each accepted connection carries one status request"
        );
        let conn = session.current_connection().expect("replacement installed");
        conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
            .await;
        tokio::time::timeout(Duration::from_secs(2), conn.wait_closed())
            .await
            .expect("the replacement must close");
        serving.join().expect("serving thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认入口（无 `AGENT_SHELL_SOCKET`）在 `SO_PEERPIDFD` 不可用时仍接入可应答的
    /// 常驻端点，而不是放弃它去派生瞬态 daemon。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn default_entry_attaches_resident_without_so_peerpidfd() {
        let _forced = ForcedPidfdOpen::enter();
        let _guard = env_lock();
        let _env = EnvGuard("AGENT_SHELL_SOCKET");
        std::env::remove_var("AGENT_SHELL_SOCKET");
        let previous_xdg = std::env::var_os("XDG_RUNTIME_DIR");
        let dir = temp_dir("no-peerpidfd-default");
        let socket = dir.join("agent-shell.sock");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind endpoint");
        let (methods_tx, methods_rx) = std::sync::mpsc::channel::<String>();
        let serving = std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let Ok(stream) = stream else {
                    return;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                    let _ =
                        methods_tx.send(request["method"].as_str().unwrap_or_default().to_string());
                    let result = if request["method"] == "daemon.ping" {
                        json!({"pong": true})
                    } else {
                        json!({"ok": true})
                    };
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                    );
                }
            }
        });
        let session = Session::new();
        let result = session
            .call(
                "daemon.status",
                json!({}),
                Budget::starting_now(Duration::from_secs(2)),
            )
            .await
            .expect("the default entry must attach the answering resident endpoint");
        assert_eq!(result, json!({"ok": true}));
        let methods: Vec<String> = methods_rx.try_iter().collect();
        assert_eq!(
            methods,
            vec!["daemon.ping".to_string(), "daemon.status".to_string()],
            "the default entry must probe and use the resident endpoint"
        );
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        let conn = session.current_connection().expect("connection installed");
        conn.retire(Arc::new(RetireReason::Io("test teardown".into())))
            .await;
        tokio::time::timeout(Duration::from_secs(2), conn.wait_closed())
            .await
            .expect("closed");
        serving.join().expect("serving thread");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
