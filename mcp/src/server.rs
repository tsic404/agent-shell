//! MCP server 实现——18 tools registered via rmcp ServerHandler。
//!
//! 工具调用经 stdio JSON-RPC 转发到 agent-shell daemon。连接选择与命令面同一条
//! 规则（§22.2 激活策略）：`AGENT_SHELL_SOCKET` 给出显式端点时直连该实例；
//! 未指定时优先接入随包常驻端点，不可应答再派生瞬态 daemon（ADR-017）；每个
//! MCP 进程同时只保持一条连接，复用于每次工具调用。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_shell_rpc::{method, RpcErrorCode};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{serve_server, RequestContext, RoleServer};
use rmcp::transport::stdio;
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{error, info};

/// 单次请求的上限：端点连接（含对端不响应）与首个应答行各用同一上限。
///
/// 连接也受同一上限约束——调用方持着连接锁，端点卡住时不得让后续调用整体无响应。
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// 默认入口探测随包常驻端点的连接上限：不可达/无监听即回退瞬态，不把端点
/// 故障拖成一次工具调用的 10 秒超时。
const RESIDENT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// 连上之后的应答判定上限：一次 `daemon.ping` 往返。监听方可能接受连接
/// 却从不读写，只连上不能算可用。
const RESIDENT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// 派生形态保留的 daemon stderr 上限（字节）。进程在应答前退出时，尾部输出
/// 就是根因（如单实例锁竞争的 `daemon already running`），不得丢弃。
const STDERR_TAIL_CAP: usize = 64 * 1024;

/// 工具调用的失败来源，决定错误码归属。
///
/// 远程方法错误保留 daemon 给出的错误码（C-013 投影不变量）；连接层失败没有
/// 远程码，按项目段取值——daemon 未运行/派生失败取 1001，已连接却无响应的
/// 后端失败取 1005。两者都不得退化成裸 `timeout`。
#[derive(Debug)]
enum CallError {
    /// daemon 返回的 JSON-RPC 错误（项目码或规范码）。
    Rpc { code: i32, message: String },
    /// 传输不可用（派生/连接失败、进程提前退出、无响应）。
    Transport { code: i32, message: String },
    /// 未经远程方法的本地失败（未知工具、入参适配）。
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

    fn is_transport(&self) -> bool {
        matches!(self, Self::Transport { .. })
    }

    /// MCP 错误内容行：带码的失败保持 `RPC error <code>: <message>` 形状。
    fn render(&self) -> String {
        match self {
            Self::Rpc { code, message } | Self::Transport { code, message } => {
                format!("RPC error {code}: {message}")
            }
            Self::Local(message) => message.clone(),
        }
    }
}

/// daemon 传输：显式端点上的常驻实例，或派生的瞬态子进程。
struct DaemonConnection {
    /// 派生形态的子进程；显式端点形态为 None（daemon 不由本进程拉起）。
    child: Option<Child>,
    stdin: Box<dyn AsyncWrite + Unpin + Send>,
    reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    /// 派生形态的 stderr 尾部；显式端点形态无 stderr 管道。
    stderr_tail: Option<Arc<Mutex<VecDeque<u8>>>>,
    next_id: u64,
    /// 诊断用的端点描述：错误信息必须指认本连接连到哪。
    endpoint: String,
}

impl DaemonConnection {
    /// 建立连接：显式端点优先，否则派生瞬态 daemon。
    async fn connect() -> Result<Self, CallError> {
        match socket_endpoint() {
            Some(path) => Self::connect_socket(&path).await,
            None => Self::connect_default().await,
        }
    }

    /// 默认入口：随包常驻端点可应答时复用它，否则派生瞬态（ADR-017）。
    /// 对端凭据不可接受必须报错，不回退——否则会把工具负载交给冒充端点的人。
    ///
    /// 「可应答」是一次短超时的 `daemon.ping` 往返：同 uid 的监听方可能接受
    /// 连接却从不读写，只连上会把业务请求拖到整条调用预算耗尽。ping 在
    /// daemon 侧不取状态锁，长命令占锁期间仍立即应答。
    async fn connect_default() -> Result<Self, CallError> {
        let resident = agent_shell_rpc::endpoint::resident_socket_path();
        Self::connect_default_at(resident.as_deref()).await
    }

    /// [`Self::connect_default`] 的显式路径形态（测试可注入端点）。
    async fn connect_default_at(resident: Option<&Path>) -> Result<Self, CallError> {
        if let Some(path) = resident {
            match Self::connect_socket_with_timeout(path, RESIDENT_CONNECT_TIMEOUT).await {
                Ok(mut conn) => {
                    if conn.probe(RESIDENT_PROBE_TIMEOUT).await {
                        return Ok(conn);
                    }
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
        Self::connect_spawned().await
    }

    /// 常驻端点的可应答判定：一次短超时、无副作用的 `daemon.ping` 往返。
    ///
    /// 只要求「有匹配请求的应答」：旧版 daemon 对未知方法回的 MethodNotFound
    /// 同样是应答，不得因此判为不可用。
    async fn probe(&mut self, timeout: Duration) -> bool {
        match tokio::time::timeout(timeout, self.call(method::DAEMON_PING, Value::Null)).await {
            Ok(Ok(_)) | Ok(Err(CallError::Rpc { .. })) => true,
            Ok(Err(_)) | Err(_) => false,
        }
    }

    /// 直连显式端点。连不上不回退派生：端点由操作方指定，回退会把「常驻实例
    /// 没起来」伪装成一次成功的临时实例调用。
    async fn connect_socket(path: &Path) -> Result<Self, CallError> {
        Self::connect_socket_with_timeout(path, RESPONSE_TIMEOUT).await
    }

    async fn connect_socket_with_timeout(
        path: &Path,
        timeout: Duration,
    ) -> Result<Self, CallError> {
        let unavailable =
            |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
        // tokio 的 connect 是「非阻塞 connect + 等可写」：backlog 满或端点进程被
        // SIGSTOP 时永不就绪。调用方持着连接锁，不设上限就会让此后每次 tools/call
        // 整体无响应且没有错误行——上限与应答死线同值，超时按 1001 显式失败。
        let stream = tokio::time::timeout(timeout, UnixStream::connect(path))
            .await
            .map_err(|_| {
                unavailable(format!(
                    "cannot connect to daemon socket {} within {}s (AGENT_SHELL_SOCKET names \
                     the resident endpoint; drop it to auto-spawn a transient daemon)",
                    path.display(),
                    timeout.as_secs_f32()
                ))
            })?
            .map_err(|e| {
                unavailable(format!(
                    "cannot connect to daemon socket {}: {e} (AGENT_SHELL_SOCKET names the \
                     resident endpoint; drop it to auto-spawn a transient daemon)",
                    path.display()
                ))
            })?;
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
        let (read, write) = stream.into_split();
        Ok(Self {
            child: None,
            stdin: Box::new(write),
            reader: BufReader::new(Box::new(read)),
            stderr_tail: None,
            next_id: 1,
            endpoint: format!("socket {}", path.display()),
        })
    }

    /// 自动激活：派生瞬态 daemon（stdio 承载 JSON-RPC），stderr 收尾部供诊断。
    async fn connect_spawned() -> Result<Self, CallError> {
        let unavailable =
            |detail: String| CallError::transport(RpcErrorCode::DaemonUnavailable, detail);
        let bin = find_daemon_binary().map_err(unavailable)?;
        let mut child = Command::new(&bin)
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
        Ok(Self {
            child: Some(child),
            stdin: Box::new(stdin),
            reader: BufReader::new(Box::new(stdout)),
            stderr_tail,
            next_id: 1,
            endpoint: format!("spawned {bin}"),
        })
    }

    /// 复用连接发送一条 JSON-RPC 请求并读取对应响应。
    ///
    /// 事件订阅生效后，daemon 会在同一 stdio 行流上推送 `events.notify`
    /// 通知（无 `id`）。本方法循环读取并按 `id` 有无区分：通知直接跳过，
    /// 直到拿到匹配本请求 id 的响应——避免后续任何工具调用把通知误解析
    /// 为响应。
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = agent_shell_rpc::Request::new(id, method, params);
        let line = req.to_line();
        let endpoint = self.endpoint.clone();
        let spawned = self.child.is_some();

        self.stdin.write_all(line.as_bytes()).await.map_err(|e| {
            CallError::transport(
                RpcErrorCode::DaemonUnavailable,
                format!("write to {endpoint}: {e}"),
            )
        })?;
        self.stdin.flush().await.map_err(|e| {
            CallError::transport(
                RpcErrorCode::DaemonUnavailable,
                format!("flush to {endpoint}: {e}"),
            )
        })?;

        // 仅首个读使用死线；订阅激活期间 `events.notify` 会持续流入，每次读到
        // 通知后重入循环即重置死线，避免后续工具调用因活跃订阅误报超时。
        let mut first = true;
        loop {
            let mut buf = String::new();
            let read = if first {
                first = false;
                tokio::time::timeout(RESPONSE_TIMEOUT, self.reader.read_line(&mut buf))
                    .await
                    .map_err(|_| no_response_error(&endpoint, spawned, method))?
            } else {
                self.reader.read_line(&mut buf).await
            }
            .map_err(|e| {
                CallError::transport(
                    RpcErrorCode::BackendError,
                    format!("read from {endpoint}: {e}"),
                )
            })?;
            if read == 0 {
                // 派生形态下 stdout 随子进程退出而关闭，EOF 即「应答前退出」；
                // 不再另起 select 观察进程退出，避免已入管道但未成行的应答被丢弃。
                let status = match self.child.as_mut() {
                    Some(child) => child.try_wait().ok().flatten(),
                    None => None,
                };
                return Err(closed_error(&endpoint, &self.stderr_tail, status).await);
            }
            let msg: Value = serde_json::from_str(&buf).map_err(|e| {
                CallError::transport(
                    RpcErrorCode::BackendError,
                    format!("malformed response line from {endpoint}: {e}"),
                )
            })?;
            if msg.get("id").is_none() {
                // events.notify 通知：不属于本请求，继续等待响应。
                continue;
            }
            let resp = agent_shell_rpc::Response::from_line(&buf).map_err(|e| {
                CallError::transport(
                    RpcErrorCode::BackendError,
                    format!("malformed response line from {endpoint}: {e}"),
                )
            })?;
            if resp.id != id {
                return Err(CallError::transport(
                    RpcErrorCode::BackendError,
                    format!(
                        "response id mismatch from {endpoint}: got {} want {}",
                        resp.id, id
                    ),
                ));
            }
            if let Some(err) = resp.error {
                return Err(CallError::Rpc {
                    code: err.code,
                    message: err.message,
                });
            }
            return resp.result.ok_or_else(|| {
                CallError::transport(
                    RpcErrorCode::BackendError,
                    format!("empty result from {endpoint} for {method}"),
                )
            });
        }
    }

    /// 清理关闭 daemon 子进程。
    fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            // 关闭 stdin 以提示 daemon 退出；如未自行退出则 kill。
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
    }
}

impl Drop for DaemonConnection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 连接在应答前结束（EOF）：daemon 退出或端点对端关闭。
///
/// 派生形态 stdout 随子进程退出而关闭，`try_wait` 通常已能给出退出状态；未收割到
/// 时只少一行状态，不改变「显式失败 + stderr 根因」的语义。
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
fn no_response_error(endpoint: &str, spawned: bool, method: &str) -> CallError {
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
            RESPONSE_TIMEOUT.as_secs()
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
    /// 懒建立的 daemon 连接；传输层失败后丢弃，下次调用重新建立。
    conn: Mutex<Option<DaemonConnection>>,
}

impl AgentShellMcpServer {
    /// 构造 MCP server。连接按需建立：daemon 不可达是工具调用的错误（1001），
    /// 不是进程启动失败——客户端拿到的必须是可读的项目错误码。
    pub fn new() -> Self {
        Self {
            conn: Mutex::new(None),
        }
    }

    /// 一次远程方法调用：连接按需建立并串行复用（每个进程同时一条连接）。
    async fn rpc(&self, method: &str, params: Value) -> Result<Value, CallError> {
        let mut slot = self.conn.lock().await;
        if slot.is_none() {
            *slot = Some(DaemonConnection::connect().await?);
        }
        let conn = slot.as_mut().ok_or_else(|| {
            CallError::transport(
                RpcErrorCode::DaemonUnavailable,
                "daemon connection not established",
            )
        })?;
        let result = conn.call(method, params).await;
        if matches!(&result, Err(e) if e.is_transport()) {
            // 断链不留在槽里：下次调用重新建立连接（失败的调用本身不重试）。
            *slot = None;
        }
        result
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
                "截图：全屏/窗口/区域，返回文件路径",
                json!({
                    "type": "object",
                    "properties": { "target": {"type":"string","enum":["screen","window","area"]}, "window": {"type":"string"}, "area": {"type":"array","items":{"type":"integer"},"minItems":4,"maxItems":4} }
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
    async fn execute_tool(&self, tool_name: &str, args: &Value) -> Result<Value, CallError> {
        match tool_name {
            "focus_window" => self.execute_focus_window(args).await,
            "wait_for_window" => self.execute_wait_for_window(args).await,
            "click_element" => self.execute_click_element(args).await,
            "screenshot" => self.execute_screenshot(args).await,
            _ => {
                let (method, params) =
                    match Self::map_tool(tool_name, args).map_err(CallError::local)? {
                        Some(m) => m,
                        None => return Err(CallError::local(format!("unknown tool: {tool_name}"))),
                    };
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
    async fn execute_screenshot(&self, args: &Value) -> Result<Value, CallError> {
        let params = screenshot_params(args).map_err(CallError::local)?;
        self.rpc("screenshot.capture", params).await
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
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        let tool_name = request.name.to_string();
        let args: Value = request
            .arguments
            .as_ref()
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);

        async move {
            let result = self.execute_tool(&tool_name, &args).await;
            match result {
                Ok(value) => {
                    let text =
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                    result.structured_content = Some(value);
                    Ok(result.into())
                }
                Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "error: {}",
                    e.render()
                ))])
                .into()),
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
    let output_path = format!("/tmp/agent-shell-mcp-{}.ppm", std::process::id());
    Ok(json!({ "window": window, "area": area, "output_path": output_path }))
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
            .filter(|window| u64::from(window.pid) == pid)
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
    let server = AgentShellMcpServer::new();
    info!("MCP server starting (stdio), 18 tools registered");

    let serve_result = serve_server(server, (stdin, stdout)).await;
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
            pid,
            x: None,
            y: None,
            width: None,
            height: None,
            workspace: None,
            stacking_order: 0,
            states: vec![],
            window_type: "Normal".into(),
            keep_above: false,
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

    /// 模糊档零命中要落空并继续尝试下一档，最终按未命中报错（不静默取首个）。
    #[test]
    fn resolve_target_falls_through_unmatched_fuzzy_selectors() {
        let windows = vec![window_entry("w1", "Terminal", "kitty", 10)];
        let err = resolve_target(&json!({"title": "zzz", "pid": 9999}), &windows)
            .expect_err("neither fuzzy selector matches")
            .render();
        assert!(
            err.contains("window not found: title=\"zzz\", pid=9999"),
            "{err}"
        );
        assert!(err.contains("[w1] Terminal"), "{err}");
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

        let mut conn =
            DaemonConnection::connect_socket_with_timeout(&socket, Duration::from_secs(1))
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

        let mut conn =
            DaemonConnection::connect_socket_with_timeout(&socket, Duration::from_secs(1))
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
    #[tokio::test]
    async fn default_entry_does_not_adopt_silent_listener() {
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
        let outcome = DaemonConnection::connect_default_at(Some(&socket)).await;
        let elapsed = started.elapsed();
        accepted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("default entry must probe the silent endpoint");
        release_tx.send(()).ok();
        silent.join().expect("silent listener thread");
        let _ = std::fs::remove_dir_all(&dir);

        match outcome {
            Ok(conn) => assert!(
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
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};

    enum Reply {
        Result(Value),
        Error { code: i32, message: String },
        Lines(Vec<String>),
        Raw(String),
        Silent,
        Close,
    }

    impl Reply {
        fn result(value: Value) -> Self {
            Self::Result(value)
        }

        fn error(code: i32, message: &str) -> Self {
            Self::Error {
                code,
                message: message.to_string(),
            }
        }
    }

    type Responder = Arc<dyn Fn(&str, &Value) -> Reply + Send + Sync>;

    /// 本地假 daemon：逐行读 JSON-RPC、记录请求、按闭包应答。
    struct FakeDaemon {
        dir: PathBuf,
        path: PathBuf,
        requests: Arc<std::sync::Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDaemon {
        fn start<F>(tag: &str, responder: F) -> Self
        where
            F: Fn(&str, &Value) -> Reply + Send + Sync + 'static,
        {
            let dir = probe_dir(tag);
            let path = dir.join("agent-shell.sock");
            let listener = UnixListener::bind(&path).expect("bind fake daemon socket");
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let responder: Responder = Arc::new(responder);

            let worker_requests = Arc::clone(&requests);
            let worker_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || loop {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(_) => break,
                };
                if worker_stop.load(Ordering::SeqCst) {
                    break;
                }
                serve_connection(stream, &responder, &worker_requests);
            });

            Self {
                dir,
                path,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn requests(&self) -> Vec<Value> {
            self.requests.lock().expect("requests").clone()
        }

        fn methods(&self) -> Vec<String> {
            self.requests()
                .iter()
                .map(|request| request["method"].as_str().unwrap_or_default().to_string())
                .collect()
        }

        fn last_request(&self) -> Value {
            self.requests()
                .pop()
                .expect("fake daemon received no request")
        }
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.path);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn serve_connection(
        stream: UnixStream,
        responder: &Responder,
        requests: &std::sync::Mutex<Vec<Value>>,
    ) {
        let mut writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(_) => return,
        };
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { return };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let method_name = request["method"].as_str().unwrap_or_default().to_string();
            requests.lock().expect("requests").push(request.clone());
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            match responder(&method_name, &request) {
                Reply::Result(result) => {
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    );
                }
                Reply::Error { code, message } => {
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": code, "message": message },
                        })
                    );
                }
                Reply::Lines(lines) => {
                    for line in lines {
                        let _ = writer.write_all(line.as_bytes());
                        let _ = writer.write_all(b"\n");
                    }
                }
                Reply::Raw(raw) => {
                    let _ = writer.write_all(raw.as_bytes());
                    let _ = writer.flush();
                    return;
                }
                Reply::Silent => {}
                Reply::Close => return,
            }
            let _ = writer.flush();
        }
    }

    async fn connect(daemon: &FakeDaemon) -> DaemonConnection {
        DaemonConnection::connect_socket(daemon.path())
            .await
            .expect("connect fake daemon")
    }

    /// 预置连接的 server：绕过按环境变量选端点，直接驱动工具执行层。
    async fn server_with(daemon: &FakeDaemon) -> AgentShellMcpServer {
        AgentShellMcpServer {
            conn: Mutex::new(Some(connect(daemon).await)),
        }
    }

    fn window_json() -> Value {
        json!({
            "native_id": "0x1",
            "title": "Editor",
            "app_id": "kate",
            "pid": 42,
            "x": 0, "y": 0, "width": 800, "height": 600,
            "workspace": "1", "stacking_order": 1,
            "states": [], "window_type": "Normal", "keep_above": false
        })
    }

    fn request_for(daemon: &FakeDaemon, method_name: &str) -> Value {
        daemon
            .requests()
            .into_iter()
            .find(|request| request["method"] == method_name)
            .unwrap_or_else(|| panic!("no request for {method_name}"))
    }

    /// 连接复用：请求帧完整，通知行被跳过，result 原样返回。
    #[tokio::test]
    async fn connection_call_skips_notifications_and_returns_result() {
        let daemon = FakeDaemon::start("call-roundtrip", |_method, request| {
            let id = request["id"].clone();
            Reply::Lines(vec![
                json!({
                    "jsonrpc": "2.0",
                    "method": "events.notify",
                    "params": {"event": "WindowOpened"}
                })
                .to_string(),
                json!({"jsonrpc": "2.0", "id": id, "result": {"windows": []}}).to_string(),
            ])
        });
        let mut conn = connect(&daemon).await;

        let value = conn
            .call(method::WINDOWS_LIST, json!({ "filter": "kate" }))
            .await
            .expect("call succeeds after notification");
        assert_eq!(value, json!({"windows": []}));

        let request = daemon.last_request();
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["id"], 1);
        assert_eq!(request["method"], "windows.list");
        assert_eq!(request["params"]["filter"], "kate");
    }

    /// 远程方法错误保留 daemon 的 code（C-013 投影不变量）。
    #[tokio::test]
    async fn connection_call_maps_remote_error_code() {
        let daemon = FakeDaemon::start("call-error", |_method, _request| {
            Reply::error(1003, "window gone")
        });
        let mut conn = connect(&daemon).await;

        let error = conn
            .call(method::WINDOW_OP, json!({}))
            .await
            .expect_err("remote error must fail the call");
        match &error {
            CallError::Rpc { code, message } => {
                assert_eq!(*code, 1003);
                assert_eq!(message, "window gone");
            }
            other => panic!("expected rpc error, got {}", other.render()),
        }
        assert_eq!(error.render(), "RPC error 1003: window gone");
    }

    /// 响应 id 不符、畸形行与空结果都必须成为带端点的传输层错误。
    #[tokio::test]
    async fn connection_call_rejects_protocol_violations() {
        let mismatched = FakeDaemon::start("call-mismatch", |_method, _request| {
            Reply::Lines(vec![
                json!({"jsonrpc": "2.0", "id": 99, "result": {}}).to_string()
            ])
        });
        let mut conn = connect(&mismatched).await;
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("mismatched id must fail");
        assert!(
            error.render().contains("response id mismatch"),
            "{}",
            error.render()
        );

        let garbled = FakeDaemon::start("call-garbled", |_method, _request| {
            Reply::Lines(vec!["not json".into()])
        });
        let mut conn = connect(&garbled).await;
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("garbled line must fail");
        assert!(
            error.render().contains("malformed response line"),
            "{}",
            error.render()
        );

        let empty = FakeDaemon::start("call-empty", |_method, request| {
            let id = request["id"].clone();
            Reply::Lines(vec![json!({"jsonrpc": "2.0", "id": id}).to_string()])
        });
        let mut conn = connect(&empty).await;
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("result-less response must fail");
        assert!(
            error.render().contains("empty result"),
            "{}",
            error.render()
        );
    }

    /// 对端提前关闭：错误指认端点，并带 DaemonUnavailable 码。
    #[tokio::test]
    async fn connection_close_reports_endpoint_and_unavailable_code() {
        let daemon = FakeDaemon::start("call-close", |_method, _request| Reply::Close);
        let mut conn = connect(&daemon).await;

        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("closed peer must fail");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert!(
                    message.contains(&format!("socket {}", daemon.path().display())),
                    "{message}"
                );
                assert!(
                    message.contains("closed the connection before responding"),
                    "{message}"
                );
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
    }

    /// 半截行（EOF 无换行）同样按传输层错误处理。
    #[tokio::test]
    async fn connection_call_reports_truncated_line() {
        let daemon = FakeDaemon::start("call-truncated", |_method, _request| {
            Reply::Raw("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":".to_string())
        });
        let mut conn = connect(&daemon).await;

        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("truncated line must fail");
        assert!(
            matches!(error, CallError::Transport { .. }),
            "{}",
            error.render()
        );
    }

    /// 错误应答也证明对端在读在写：probe 视为可应答。
    #[tokio::test]
    async fn probe_accepts_rpc_error_response() {
        let daemon = FakeDaemon::start("probe-error", |_method, _request| {
            Reply::error(RpcErrorCode::MethodNotFound as i32, "method not found")
        });
        let mut conn = connect(&daemon).await;
        assert!(
            conn.probe(Duration::from_secs(1)).await,
            "an error response still proves the peer responds"
        );
    }

    /// 错误文本辅助：空 stderr 不追加分隔符；派生形态提示单实例锁根因。
    #[test]
    fn error_helpers_keep_messages_single_line_and_actionable() {
        assert_eq!(with_stderr("base".into(), ""), "base");
        assert_eq!(
            with_stderr("base".into(), "boom"),
            "base; daemon stderr: boom"
        );

        let spawned = no_response_error("spawned /bin/agent-shell-daemon", true, "daemon.ping");
        assert_eq!(
            spawned.render(),
            format!(
                "RPC error {}: no response from spawned /bin/agent-shell-daemon within {}s for \
                 daemon.ping; a spawned daemon waits up to 30s on the session single-instance \
                 lock when a resident daemon holds it — point AGENT_SHELL_SOCKET at the resident \
                 endpoint to reuse it",
                RpcErrorCode::BackendError as i32,
                RESPONSE_TIMEOUT.as_secs()
            )
        );
        let socket = no_response_error(
            "socket /run/user/1000/agent-shell.sock",
            false,
            "daemon.ping",
        );
        assert!(!socket.render().contains("single-instance lock"));
    }

    /// map_tool：单步工具的 method 与参数逐项核对（含 Null 转发语义）。
    #[test]
    fn map_tool_forwards_every_single_step_tool() {
        let cases: Vec<(&str, Value, &str, Value)> = vec![
            ("daemon_status", json!({}), "daemon.status", json!({})),
            (
                "ime_set_engine",
                json!({"engine": "pinyin"}),
                "ime.engine.set",
                json!({"engine": "pinyin"}),
            ),
            (
                "ime_type",
                json!({"text": "你好"}),
                "ime.type",
                json!({"text": "你好"}),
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
                json!({"path": "/tmp/a"}),
                "file.trash",
                json!({"path": "/tmp/a"}),
            ),
            (
                "default_app_get",
                json!({"mime": "text/plain"}),
                "mime.get",
                json!({"mime": "text/plain"}),
            ),
            (
                "default_app_set",
                json!({"mime": "text/plain", "app": "kate"}),
                "mime.set",
                json!({"mime": "text/plain", "app": "kate"}),
            ),
            ("bluetooth_scan", json!({}), "bluetooth.scan", json!({})),
            ("list_timers", json!({}), "timer.list", json!({})),
        ];
        for (tool, args, expected_method, expected_params) in cases {
            let (method_name, params) = AgentShellMcpServer::map_tool(tool, &args)
                .unwrap_or_else(|e| panic!("{tool}: {e}"))
                .unwrap_or_else(|| panic!("{tool} must map to a single RPC"));
            assert_eq!(method_name, expected_method, "{tool}");
            assert_eq!(params, expected_params, "{tool}");
        }

        let (method_name, params) = AgentShellMcpServer::map_tool("list_windows", &json!({}))
            .unwrap()
            .unwrap();
        assert_eq!(method_name, "windows.list");
        assert_eq!(params, json!({"filter": null, "workspace": null}));
    }

    /// 单步工具经 server.rpc 真正到达 daemon，并复用同一条连接。
    #[tokio::test]
    async fn execute_tool_dispatches_single_step_tools_over_one_connection() {
        let daemon = FakeDaemon::start(
            "execute-single",
            |method_name, _request| match method_name {
                "daemon.status" => Reply::result(json!({"running": true})),
                "timer.list" => Reply::result(json!({"timers": []})),
                other => panic!("unexpected method {other}"),
            },
        );
        let server = server_with(&daemon).await;

        assert_eq!(
            server
                .execute_tool("daemon_status", &json!({}))
                .await
                .expect("daemon_status"),
            json!({"running": true})
        );
        assert_eq!(
            server
                .execute_tool("list_timers", &json!({}))
                .await
                .expect("list_timers"),
            json!({"timers": []})
        );
        assert_eq!(daemon.methods(), vec!["daemon.status", "timer.list"]);
        assert!(
            server.conn.lock().await.is_some(),
            "successful calls keep the connection cached"
        );
    }

    /// focus_window：先列表按 app_id 解析，再发 windows.op focus。
    #[tokio::test]
    async fn execute_focus_window_resolves_and_sends_focus() {
        let daemon =
            FakeDaemon::start("execute-focus", |method_name, _request| match method_name {
                "windows.list" => Reply::result(json!({"windows": [window_json()]})),
                "windows.op" => Reply::result(json!({"ok": true})),
                other => panic!("unexpected method {other}"),
            });
        let server = server_with(&daemon).await;

        let result = server
            .execute_tool("focus_window", &json!({"app_id": "kate"}))
            .await
            .expect("focus_window");
        assert_eq!(result, json!({"ok": true}));
        let op = request_for(&daemon, "windows.op");
        assert_eq!(op["params"]["op"], "focus");
        assert_eq!(op["params"]["target"], "0x1");
    }

    /// 空选择条件是参数非法：先于任何 RPC 失败。
    #[tokio::test]
    async fn execute_focus_window_rejects_empty_selector_before_rpc() {
        let daemon = FakeDaemon::start("execute-focus-empty", |_method, _request| {
            Reply::result(json!({}))
        });
        let server = server_with(&daemon).await;

        let error = server
            .execute_tool("focus_window", &json!({}))
            .await
            .expect_err("missing selector must fail");
        assert!(
            error.render().contains("focus_window requires one of"),
            "{}",
            error.render()
        );
        assert!(daemon.methods().is_empty());
    }

    /// wait_for_window：命中即返回窗口；0ms 预算对空列表立即超时。
    #[tokio::test]
    async fn execute_wait_for_window_reports_found_and_timeout() {
        let found = FakeDaemon::start("execute-wait-found", |_method, _request| {
            Reply::result(json!({"windows": [window_json()]}))
        });
        let server = server_with(&found).await;
        let result = server
            .execute_tool("wait_for_window", &json!({"app_id": "kate"}))
            .await
            .expect("wait_for_window");
        assert_eq!(result["found"], true);
        assert_eq!(result["app_id"], "kate");
        assert_eq!(result["window"]["native_id"], "0x1");

        let empty = FakeDaemon::start("execute-wait-timeout", |_method, _request| {
            Reply::result(json!({"windows": []}))
        });
        let server = server_with(&empty).await;
        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kate", "timeout_ms": 0}),
            )
            .await
            .expect("wait_for_window");
        assert_eq!(result["found"], false);
        assert_eq!(result["timeout_ms"], 0);
    }

    /// click_element：唯一命中触发动作；零命中走坐标兜底；多命中报歧义。
    #[tokio::test]
    async fn execute_click_element_actions_fallbacks_and_ambiguity() {
        let single =
            FakeDaemon::start(
                "execute-click-single",
                |method_name, _request| match method_name {
                    "a11y.query" => Reply::result(json!({
                        "count": 1,
                        "elements": [{
                            "bus_name": "org.kde.kate",
                            "path": "/org/a11y/atspi/accessible/1",
                            "name": "Save",
                            "role": "push button",
                            "role_code": 43,
                            "states": 0
                        }]
                    })),
                    "a11y.action" => Reply::result(json!({"dispatched": true})),
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&single).await;
        let result = server
            .execute_tool("click_element", &json!({"role": "button", "name": "Save"}))
            .await
            .expect("click_element");
        assert_eq!(result, json!({"dispatched": true}));
        let action = request_for(&single, "a11y.action");
        assert_eq!(action["params"]["path"], "/org/a11y/atspi/accessible/1");
        assert_eq!(action["params"]["bus"], "org.kde.kate");

        let empty =
            FakeDaemon::start(
                "execute-click-fallback",
                |method_name, _request| match method_name {
                    "a11y.query" => Reply::result(json!({"count": 0, "elements": []})),
                    "input.send" => Reply::result(json!({"backend": "libei"})),
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&empty).await;
        server
            .execute_tool(
                "click_element",
                &json!({"name": "Go", "fallback_coordinate": [10, 20]}),
            )
            .await
            .expect("coordinate fallback");
        let click = request_for(&empty, "input.send");
        assert_eq!(click["params"]["kind"], "click");
        assert_eq!(
            click["params"]["payload"],
            json!({"button": "left", "at": [10, 20]})
        );

        let ambiguous = FakeDaemon::start("execute-click-ambiguous", |_method, _request| {
            Reply::result(json!({
                "count": 2,
                "elements": [
                    {"name": "Save", "role": "push button", "path": "/a"},
                    {"name": "Save", "role": "push button", "path": "/b"}
                ]
            }))
        });
        let server = server_with(&ambiguous).await;
        let error = server
            .execute_tool("click_element", &json!({"name": "Save"}))
            .await
            .expect_err("two matches must be ambiguous");
        let message = error.render();
        assert!(message.contains("ambiguous"), "{message}");
        assert!(
            message.contains("/a") && message.contains("/b"),
            "{message}"
        );

        let missing_selector =
            FakeDaemon::start("execute-click-noselector", |_method, _request| {
                Reply::result(json!({}))
            });
        let server = server_with(&missing_selector).await;
        let error = server
            .execute_tool("click_element", &json!({}))
            .await
            .expect_err("role/name are required");
        assert!(
            error.render().contains("requires `role` and/or `name`"),
            "{}",
            error.render()
        );
    }

    /// click_element：无障碍查询失败时，坐标兜底仍可执行。
    #[tokio::test]
    async fn execute_click_element_falls_back_when_a11y_unavailable() {
        let daemon =
            FakeDaemon::start(
                "execute-click-a11y-down",
                |method_name, _request| match method_name {
                    "a11y.query" => Reply::error(1002, "a11y bus unavailable"),
                    "input.send" => Reply::result(json!({"backend": "libei"})),
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&daemon).await;
        server
            .execute_tool(
                "click_element",
                &json!({"role": "button", "fallback_coordinate": [1, 2]}),
            )
            .await
            .expect("fallback click");
        assert_eq!(
            request_for(&daemon, "input.send")["params"]["payload"]["at"],
            json!([1, 2])
        );
    }

    /// screenshot 工具按 target 选择器构造截图参数。
    #[tokio::test]
    async fn execute_screenshot_forwards_capture_scope() {
        let daemon =
            FakeDaemon::start(
                "execute-screenshot",
                |method_name, _request| match method_name {
                    "screenshot.capture" => {
                        Reply::result(json!({"width": 800, "height": 600, "path": "/tmp/shot.ppm"}))
                    }
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&daemon).await;

        let result = server
            .execute_tool("screenshot", &json!({"target": "window", "window": "42"}))
            .await
            .expect("screenshot");
        assert_eq!(result["width"], 800);
        let capture = request_for(&daemon, "screenshot.capture");
        assert_eq!(capture["params"]["window"], "42");
        assert!(capture["params"]["area"].is_null());
        assert!(
            capture["params"]["output_path"]
                .as_str()
                .is_some_and(|path| path.starts_with("/tmp/agent-shell-mcp-")),
            "{capture}"
        );
    }

    /// 未知工具是本地错误，不触达 daemon。
    #[tokio::test]
    async fn execute_tool_rejects_unknown_tool_locally() {
        let daemon = FakeDaemon::start("execute-unknown", |_method, _request| {
            Reply::result(json!({}))
        });
        let server = server_with(&daemon).await;

        let error = server
            .execute_tool("frobnicate", &json!({}))
            .await
            .expect_err("unknown tool must fail");
        assert_eq!(error.render(), "unknown tool: frobnicate");
        assert!(daemon.methods().is_empty());
    }

    /// 传输层失败后连接槽被清空，下次调用重建连接。
    #[tokio::test]
    async fn rpc_drops_transport_failures_from_the_connection_slot() {
        let daemon = FakeDaemon::start("rpc-drop", |_method, _request| Reply::Close);
        let server = server_with(&daemon).await;

        let error = server
            .rpc("daemon.status", json!({}))
            .await
            .expect_err("closed peer");
        assert!(error.is_transport(), "{}", error.render());
        assert!(
            server.conn.lock().await.is_none(),
            "transport failures must drop the cached connection"
        );
    }

    /// `AgentShellMcpServer::new` 初始无连接，`Default` 与之一致。
    #[tokio::test]
    async fn server_starts_without_a_connection() {
        let server = AgentShellMcpServer::new();
        assert!(server.conn.lock().await.is_none());
        let server = AgentShellMcpServer::default();
        assert!(server.conn.lock().await.is_none());
    }

    /// click_element 无兜底时的失败面：a11y 不可达、零命中、缺 path、动作失败。
    #[tokio::test]
    async fn execute_click_element_without_fallback_reports_errors() {
        let unavailable = FakeDaemon::start("execute-click-unavailable", |_method, _request| {
            Reply::error(
                RpcErrorCode::BackendUnavailable as i32,
                "a11y bus unavailable",
            )
        });
        let server = server_with(&unavailable).await;
        let error = server
            .execute_tool("click_element", &json!({"role": "button"}))
            .await
            .expect_err("a11y failure without fallback must propagate");
        match &error {
            CallError::Rpc { code, .. } => {
                assert_eq!(*code, RpcErrorCode::BackendUnavailable as i32)
            }
            other => panic!("expected rpc error, got {}", other.render()),
        }

        let empty =
            FakeDaemon::start(
                "execute-click-empty",
                |method_name, _request| match method_name {
                    "a11y.query" => Reply::result(json!({"elements": []})),
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&empty).await;
        let error = server
            .execute_tool("click_element", &json!({"name": "Go"}))
            .await
            .expect_err("zero matches without fallback must fail");
        let message = error.render();
        assert!(message.contains("a11y element not found"), "{message}");
        assert!(message.contains("fallback_coordinate"), "{message}");

        let missing_path = FakeDaemon::start("execute-click-nopath", |_method, _request| {
            Reply::result(json!({"elements": [{"name": "Save", "role": "push button"}]}))
        });
        let server = server_with(&missing_path).await;
        let error = server
            .execute_tool("click_element", &json!({"name": "Save"}))
            .await
            .expect_err("element without path must fail");
        assert!(
            error.render().contains("missing path"),
            "{}",
            error.render()
        );

        let action_failed =
            FakeDaemon::start("execute-click-action-failed", |method_name, _request| {
                match method_name {
                    "a11y.query" => Reply::result(json!({
                        "elements": [{"name": "Save", "path": "/p", "bus_name": "org.kde.kate"}]
                    })),
                    "a11y.action" => {
                        Reply::error(RpcErrorCode::BackendError as i32, "action failed")
                    }
                    other => panic!("unexpected method {other}"),
                }
            });
        let server = server_with(&action_failed).await;
        let error = server
            .execute_tool("click_element", &json!({"name": "Save"}))
            .await
            .expect_err("action failure without fallback must propagate");
        match &error {
            CallError::Rpc { code, message } => {
                assert_eq!(*code, RpcErrorCode::BackendError as i32);
                assert_eq!(message, "action failed");
            }
            other => panic!("expected rpc error, got {}", other.render()),
        }
    }

    /// windows.list 的载荷畸形时 focus_window 必须报传输层错误而非静默空列表。
    #[tokio::test]
    async fn execute_focus_window_rejects_malformed_list_payload() {
        let daemon = FakeDaemon::start("execute-focus-malformed", |_method, _request| {
            Reply::result(json!({"windows": "not-an-array"}))
        });
        let server = server_with(&daemon).await;

        let error = server
            .execute_tool("focus_window", &json!({"app_id": "kate"}))
            .await
            .expect_err("malformed list must fail");
        assert!(
            error.render().contains("malformed windows.list response"),
            "{}",
            error.render()
        );
    }

    /// wait_for_window 缺少 app_id 是参数非法：先于任何 RPC 失败。
    #[tokio::test]
    async fn execute_wait_for_window_requires_app_id() {
        let daemon = FakeDaemon::start("execute-wait-noappid", |_method, _request| {
            Reply::result(json!({}))
        });
        let server = server_with(&daemon).await;

        let error = server
            .execute_tool("wait_for_window", &json!({}))
            .await
            .expect_err("missing app_id must fail");
        assert!(
            error.render().contains("missing required param: app_id"),
            "{}",
            error.render()
        );
        assert!(daemon.methods().is_empty());
    }

    /// 轮询窗口出现：首轮空、次轮命中，期间按上限短睡。
    #[tokio::test]
    async fn execute_wait_for_window_polls_until_a_window_appears() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let daemon = FakeDaemon::start("execute-wait-poll", move |_method, _request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::result(json!({"windows": []}))
            } else {
                Reply::result(json!({"windows": [window_json()]}))
            }
        });
        let server = server_with(&daemon).await;

        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kate", "timeout_ms": 1_000}),
            )
            .await
            .expect("poll until found");
        assert_eq!(result["found"], true);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// subscribe_events 未给 events 键：与空数组同义，订阅全部。
    #[test]
    fn map_tool_subscribe_events_without_events_subscribes_all() {
        let (method_name, params) = AgentShellMcpServer::map_tool("subscribe_events", &json!({}))
            .unwrap()
            .unwrap();
        assert_eq!(method_name, "events.subscribe");
        assert_eq!(params["filter"], Value::Null);
    }

    /// 截图选择器缺省为全屏；非字符串 target 必须报错而非静默忽略。
    #[test]
    fn screenshot_params_defaults_to_screen_and_rejects_non_string_target() {
        let params = screenshot_params(&json!({})).unwrap();
        assert!(params["window"].is_null());
        assert!(params["area"].is_null());
        assert!(params["output_path"].as_str().is_some());

        assert!(screenshot_params(&json!({"target": 5})).is_err());
    }

    /// 区域分量必须落在 32 位像素域且为整数。
    #[test]
    fn parse_area_rejects_out_of_range_and_non_integer_components() {
        assert!(parse_area(&json!({"area": [0, 0, 1, 2_147_483_648i64]})).is_err());
        assert!(parse_area(&json!({"area": [0, 0, 1, "x"]})).is_err());
        assert!(parse_area(&json!({"area": "0,0,1,1"})).is_err());
    }

    /// 兜底坐标必须是两个整数。
    #[test]
    fn fallback_coordinate_rejects_non_integer_components() {
        assert!(parse_fallback_coordinate(&json!({"fallback_coordinate": [1, "x"]})).is_err());
        assert!(parse_fallback_coordinate(&json!({"fallback_coordinate": ["x", 1]})).is_err());
    }

    // ---- 端点选择与连接建立 ----

    /// 环境变量跨测试共享：改写它们的测试必须先取这把锁。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 改写进程环境变量并在离开作用域时恢复原值。
    struct ScopedEnv {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedEnv {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// 环境变量跨测试共享：改写它们的测试必须先取这把锁。
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 显式端点原样读取；空白值等同于未设置（`is_blank` 判据）。
    #[test]
    fn socket_endpoint_reads_the_environment_and_treats_blank_as_unset() {
        let _lock = env_lock();
        {
            let _guard = ScopedEnv::set("AGENT_SHELL_SOCKET", "/run/user/1000/explicit.sock");
            assert_eq!(
                socket_endpoint(),
                Some(PathBuf::from("/run/user/1000/explicit.sock"))
            );
        }
        {
            let _guard = ScopedEnv::set("AGENT_SHELL_SOCKET", "   ");
            assert_eq!(socket_endpoint(), None, "whitespace-only endpoint is unset");
        }
        {
            let _guard = ScopedEnv::set("AGENT_SHELL_SOCKET", "");
            assert_eq!(socket_endpoint(), None, "empty endpoint is unset");
        }
    }

    /// 有显式端点时直连该实例，错误信息里的端点就是连接目标。
    #[tokio::test]
    async fn connect_uses_the_explicit_endpoint_from_the_environment() {
        let _lock = env_lock();
        let daemon = FakeDaemon::start("connect-explicit", |method_name, _request| {
            assert_eq!(method_name, method::DAEMON_STATUS);
            Reply::result(json!({"running": true}))
        });
        let _guard = ScopedEnv::set("AGENT_SHELL_SOCKET", daemon.path());

        let mut conn = DaemonConnection::connect()
            .await
            .expect("explicit endpoint must be reachable");
        assert_eq!(
            conn.endpoint,
            format!("socket {}", daemon.path().display()),
            "endpoint description must name the explicit socket"
        );
        assert_eq!(
            conn.call(method::DAEMON_STATUS, json!({}))
                .await
                .expect("call over the explicit endpoint"),
            json!({"running": true})
        );
    }

    /// 默认入口：常驻端点应答 `daemon.ping` 时直接复用，不派生瞬态 daemon。
    #[tokio::test]
    async fn default_entry_adopts_a_responding_resident_endpoint() {
        let daemon =
            FakeDaemon::start("default-adopt", |method_name, _request| match method_name {
                "daemon.ping" => Reply::result(json!({"pong": true})),
                "daemon.status" => Reply::result(json!({"running": true})),
                other => panic!("unexpected method {other}"),
            });

        let mut conn = DaemonConnection::connect_default_at(Some(daemon.path()))
            .await
            .expect("responding resident endpoint must be adopted");
        assert_eq!(
            conn.endpoint,
            format!("socket {}", daemon.path().display()),
            "a responding resident endpoint is used as-is"
        );
        assert!(
            daemon.methods().iter().any(|m| m == method::DAEMON_PING),
            "readiness must be proven by a daemon.ping round trip: {:?}",
            daemon.methods()
        );
        assert_eq!(
            conn.call(method::DAEMON_STATUS, json!({}))
                .await
                .expect("adopted connection stays usable"),
            json!({"running": true})
        );
    }

    /// 未设显式端点时走默认入口：`$XDG_RUNTIME_DIR/agent-shell.sock` 应答即复用。
    #[tokio::test]
    async fn default_entry_uses_the_resident_endpoint_from_xdg_runtime_dir() {
        let _lock = env_lock();
        let daemon = FakeDaemon::start("default-xdg", |method_name, _request| match method_name {
            "daemon.ping" => Reply::result(json!({"pong": true})),
            "daemon.status" => Reply::result(json!({"running": true})),
            other => panic!("unexpected method {other}"),
        });
        let _endpoint = ScopedEnv::unset("AGENT_SHELL_SOCKET");
        let _runtime_dir = ScopedEnv::set("XDG_RUNTIME_DIR", &daemon.dir);
        assert_eq!(
            agent_shell_rpc::endpoint::resident_socket_path().as_deref(),
            Some(daemon.path()),
            "the resident endpoint must resolve inside the runtime dir"
        );

        let mut conn = DaemonConnection::connect()
            .await
            .expect("resident endpoint must be adopted without spawning");
        assert_eq!(conn.endpoint, format!("socket {}", daemon.path().display()));
        assert_eq!(
            conn.call(method::DAEMON_STATUS, json!({}))
                .await
                .expect("adopted connection stays usable"),
            json!({"running": true})
        );
    }

    /// 显式端点连不上：报 1001 并指认路径，同时给出可操作提示；不回退派生。
    #[tokio::test]
    async fn connect_socket_reports_unreachable_endpoint_with_actionable_hint() {
        let dir = probe_dir("connect-missing");
        let missing = dir.join("absent.sock");

        let error = match DaemonConnection::connect_socket(&missing).await {
            Ok(_) => panic!("missing socket must fail"),
            Err(error) => error,
        };
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert!(
                    message.contains(&format!(
                        "cannot connect to daemon socket {}",
                        missing.display()
                    )),
                    "{message}"
                );
                assert!(
                    message.contains("AGENT_SHELL_SOCKET names the resident endpoint"),
                    "the failure must say how to change the endpoint: {message}"
                );
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 首次 `rpc` 调用建立连接并留在槽里复用（懒连接）。
    #[tokio::test]
    async fn rpc_opens_the_daemon_connection_on_first_use() {
        let _lock = env_lock();
        let daemon = FakeDaemon::start("rpc-lazy-connect", |_method, _request| {
            Reply::result(json!({"timers": 3}))
        });
        let _guard = ScopedEnv::set("AGENT_SHELL_SOCKET", daemon.path());
        let server = AgentShellMcpServer::new();
        assert!(server.conn.lock().await.is_none(), "no connection up front");

        assert_eq!(
            server
                .rpc(method::TIMER_LIST, json!({}))
                .await
                .expect("lazy connect"),
            json!({"timers": 3})
        );
        assert_eq!(daemon.methods(), vec![method::TIMER_LIST]);
        assert!(
            server.conn.lock().await.is_some(),
            "the established connection must be cached"
        );
    }

    // ---- 帧读写失败映射 ----

    enum WriterFailure {
        Write,
        Flush,
    }

    struct FailureWriter {
        failure: WriterFailure,
    }

    impl tokio::io::AsyncWrite for FailureWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            match self.failure {
                WriterFailure::Write => std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe on write",
                ))),
                WriterFailure::Flush => std::task::Poll::Ready(Ok(buf.len())),
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            match self.failure {
                WriterFailure::Write => std::task::Poll::Ready(Ok(())),
                WriterFailure::Flush => std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe on flush",
                ))),
            }
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct FailureReader;

    impl tokio::io::AsyncRead for FailureReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset while reading",
            )))
        }
    }

    /// 无子进程的合成连接：只驱动 `call` 的帧读写路径。
    fn synthetic_connection<W>(
        writer: W,
        reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
    ) -> DaemonConnection
    where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        DaemonConnection {
            child: None,
            stdin: Box::new(writer),
            reader: tokio::io::BufReader::new(reader),
            stderr_tail: None,
            next_id: 1,
            endpoint: "synthetic endpoint".into(),
        }
    }

    /// 写/刷失败都是传输不可用（1001），错误行指认端点与失败动作。
    #[tokio::test]
    async fn call_maps_write_and_flush_failures_to_daemon_unavailable() {
        let mut conn = synthetic_connection(
            FailureWriter {
                failure: WriterFailure::Write,
            },
            Box::new(tokio::io::empty()),
        );
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("write failure must fail the call");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert_eq!(message, "write to synthetic endpoint: broken pipe on write");
            }
            other => panic!("expected transport error, got {}", other.render()),
        }

        let mut conn = synthetic_connection(
            FailureWriter {
                failure: WriterFailure::Flush,
            },
            Box::new(tokio::io::empty()),
        );
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("flush failure must fail the call");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert_eq!(message, "flush to synthetic endpoint: broken pipe on flush");
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
    }

    /// 读失败是后端错误（1005）：连接还在，但应答通道坏了。
    #[tokio::test]
    async fn call_maps_read_failures_to_backend_error() {
        let mut conn = synthetic_connection(tokio::io::sink(), Box::new(FailureReader));
        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("read failure must fail the call");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::BackendError as i32);
                assert_eq!(message, "read from synthetic endpoint: reset while reading");
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
    }

    /// JSON 合法但不是 JSON-RPC 响应：同样按畸形应答行（1005）报错。
    #[tokio::test]
    async fn call_reports_json_that_is_not_a_response_line() {
        let daemon = FakeDaemon::start("call-not-a-response", |_method, _request| {
            Reply::Lines(vec![r#"{"id": 1}"#.to_string()])
        });
        let mut conn = connect(&daemon).await;

        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("a non-response line must fail");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::BackendError as i32);
                assert!(
                    message.contains("malformed response line from socket"),
                    "{message}"
                );
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
    }

    /// 派生形态在应答前退出：EOF 路径带上子进程退出状态，按 1001 报错。
    #[tokio::test]
    async fn call_reports_a_child_that_exited_before_responding() {
        let child = tokio::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .kill_on_drop(true)
            .spawn()
            .expect("spawn exiting child");
        let pid = child.id().expect("child pid");
        assert!(
            wait_until_child_exited(pid).await,
            "helper child must exit before the call"
        );
        let mut conn = synthetic_connection(tokio::io::sink(), Box::new(tokio::io::empty()));
        conn.child = Some(child);

        let error = conn
            .call(method::DOCTOR, json!({}))
            .await
            .expect_err("EOF from an exited child must fail");
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert!(
                    message.contains("synthetic endpoint"),
                    "the failure must name the endpoint: {message}"
                );
                assert!(
                    message.contains("exited before responding (exit status: 3)"),
                    "the exit status is the root cause: {message}"
                );
            }
            other => panic!("expected transport error, got {}", other.render()),
        }
    }

    /// 提前退出的 daemon：错误行带退出状态；stderr 尾部追加在同一行里。
    #[tokio::test]
    async fn closed_error_reports_exit_status_and_stderr_tail() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .status()
            .expect("run sh");
        let error = closed_error("spawned /bin/agent-shell-daemon", &None, Some(status)).await;
        match &error {
            CallError::Transport { code, message } => {
                assert_eq!(*code, RpcErrorCode::DaemonUnavailable as i32);
                assert!(
                    message.contains("exited before responding (exit status: 7)"),
                    "{message}"
                );
            }
            other => panic!("expected transport error, got {}", other.render()),
        }

        // 未收割到状态时只说连接被关闭，不编造退出码。
        let closed = closed_error("socket /run/user/1000/agent-shell.sock", &None, None).await;
        assert!(closed
            .render()
            .contains("closed the connection before responding"));

        let tail = Some(Arc::new(Mutex::new(VecDeque::from(
            b"boom\nsecond line\n".to_vec(),
        ))));
        let rendered = closed_error("socket /tmp/x.sock", &tail, None)
            .await
            .render();
        assert!(
            rendered.ends_with("; daemon stderr: boom | second line"),
            "{rendered}"
        );
        assert!(!rendered.contains('\n'), "{rendered}");
    }

    // ---- 子进程生命周期 ----

    /// 排空 stderr 的尾部缓冲：短输出原文保留，超长输出只留最近 `STDERR_TAIL_CAP` 字节。
    #[tokio::test]
    async fn spawn_stderr_drain_keeps_a_bounded_tail() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("printf 'fatal: boom\\nsecond\\n' >&2")
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn stderr writer");
        let tail = Some(spawn_stderr_drain(
            child.stderr.take().expect("piped stderr"),
        ));
        child.wait().await.expect("child exit");
        wait_for_tail(&tail, |buf| buf.ends_with(b"second\n")).await;
        assert_eq!(
            stderr_tail_text(&tail).await,
            "fatal: boom | second",
            "short stderr is preserved verbatim"
        );

        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("i=0; while [ $i -lt 14000 ]; do printf '%05d' $i; i=$((i+1)); done >&2")
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn noisy stderr writer");
        let tail = Some(spawn_stderr_drain(
            child.stderr.take().expect("piped stderr"),
        ));
        child.wait().await.expect("child exit");
        let snapshot = wait_for_tail(&tail, |buf| buf.len() >= STDERR_TAIL_CAP).await;
        assert_eq!(
            snapshot.len(),
            STDERR_TAIL_CAP,
            "the drain keeps at most {STDERR_TAIL_CAP} bytes"
        );
        assert!(
            snapshot.ends_with(b"13999"),
            "the newest bytes are the ones kept"
        );
    }

    /// 关闭连接即终止并收割派生的子进程；重复关闭是幂等的。
    #[tokio::test]
    async fn shutdown_terminates_the_spawned_child() {
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("child pid");
        let mut conn = synthetic_connection(tokio::io::sink(), Box::new(tokio::io::empty()));
        conn.child = Some(child);

        conn.shutdown();
        assert!(
            conn.child.is_none(),
            "shutdown must take (and drop) the child handle"
        );
        conn.shutdown();
        assert!(
            wait_until_child_exited(pid).await,
            "shutdown must terminate the spawned child (pid {pid})"
        );
    }

    /// 轮询 stderr 尾部缓冲，直到谓词成立；超时即测试失败而不是静默放过。
    async fn wait_for_tail(
        tail: &Option<Arc<Mutex<VecDeque<u8>>>>,
        predicate: impl Fn(&[u8]) -> bool,
    ) -> Vec<u8> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            {
                let buf = tail.as_ref().expect("tail buffer").lock().await;
                let snapshot: Vec<u8> = buf.iter().copied().collect();
                if predicate(&snapshot) {
                    return snapshot;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stderr drain did not settle before the deadline"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 子进程被 SIGKILL 后要么消失，要么以僵尸态等待收割——两者都算已退出。
    async fn wait_until_child_exited(pid: u32) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => return true,
                Ok(stat) => {
                    // 状态字段紧跟在 `(comm)` 之后：`... (sleep) Z ...`。
                    if stat
                        .rsplit_once(')')
                        .and_then(|(_, rest)| rest.trim_start().chars().next())
                        == Some('Z')
                    {
                        return true;
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ---- 工具执行层的剩余分支 ----

    /// 动作接口失败但有坐标兜底：改用坐标点击，不把失败上抛。
    #[tokio::test]
    async fn click_element_falls_back_when_the_a11y_action_fails() {
        let daemon =
            FakeDaemon::start(
                "click-action-fallback",
                |method_name, _request| match method_name {
                    "a11y.query" => Reply::result(json!({
                        "elements": [{"name": "Save", "path": "/p", "bus_name": "org.kde.kate"}]
                    })),
                    "a11y.action" => {
                        Reply::error(RpcErrorCode::BackendError as i32, "action failed")
                    }
                    "input.send" => Reply::result(json!({"backend": "libei"})),
                    other => panic!("unexpected method {other}"),
                },
            );
        let server = server_with(&daemon).await;

        let result = server
            .execute_tool(
                "click_element",
                &json!({"name": "Save", "fallback_coordinate": [3, 4]}),
            )
            .await
            .expect("coordinate fallback after a failed action");
        assert_eq!(result, json!({"backend": "libei"}));
        assert_eq!(
            request_for(&daemon, "input.send")["params"]["payload"]["at"],
            json!([3, 4])
        );
        assert_eq!(
            daemon.methods(),
            vec!["a11y.query", "a11y.action", "input.send"]
        );
    }

    /// 列表载荷没有 `windows` 数组时不能当成命中：按超时结果返回。
    #[tokio::test]
    async fn wait_for_window_times_out_when_the_list_payload_has_no_window_array() {
        let daemon = FakeDaemon::start("wait-no-array", |_method, _request| {
            Reply::result(json!({"windows": "not-an-array"}))
        });
        let server = server_with(&daemon).await;

        let result = server
            .execute_tool(
                "wait_for_window",
                &json!({"app_id": "kate", "timeout_ms": 0}),
            )
            .await
            .expect("timeout result");
        assert_eq!(
            result,
            json!({"found": false, "app_id": "kate", "timeout_ms": 0})
        );
    }

    // ---- ServerHandler 协议面（进程内 stdio 帧） ----

    /// 进程内 MCP 会话：`serve_server` 走一对 duplex 管道，客户端按行收发 JSON-RPC。
    struct McpSession {
        writer: tokio::io::DuplexStream,
        reader: tokio::io::BufReader<tokio::io::DuplexStream>,
        task: tokio::task::JoinHandle<()>,
        next_id: u64,
    }

    impl McpSession {
        async fn start(server: AgentShellMcpServer) -> Self {
            let (client_read, server_write) = tokio::io::duplex(64 * 1024);
            let (server_read, client_write) = tokio::io::duplex(64 * 1024);
            let task = tokio::spawn(async move {
                match serve_server(server, (server_read, server_write)).await {
                    Ok(running) => {
                        let _ = running.waiting().await;
                    }
                    Err(error) => panic!("MCP server failed to initialize: {error}"),
                }
            });
            let mut session = Self {
                writer: client_write,
                reader: tokio::io::BufReader::new(client_read),
                task,
                next_id: 1,
            };
            let initialized = session
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": rmcp::model::ProtocolVersion::LATEST.to_string(),
                        "capabilities": {},
                        "clientInfo": {"name": "unit-test", "version": "0.0.0"},
                    }),
                )
                .await;
            assert!(
                initialized["result"]["capabilities"]["tools"].is_object(),
                "initialize must declare the tools capability: {initialized}"
            );
            assert!(
                initialized["result"]["instructions"]
                    .as_str()
                    .is_some_and(|text| text.contains("agent-shell")),
                "initialize must carry the server instructions: {initialized}"
            );
            session.notify("notifications/initialized").await;
            session
        }

        async fn notify(&mut self, method_name: &str) {
            let line = json!({"jsonrpc": "2.0", "method": method_name}).to_string();
            self.write_line(&line).await;
        }

        async fn request(&mut self, method_name: &str, params: Value) -> Value {
            let id = self.next_id;
            self.next_id += 1;
            let line = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method_name,
                "params": params,
            })
            .to_string();
            self.write_line(&line).await;
            loop {
                let mut buf = String::new();
                let read = self
                    .reader
                    .read_line(&mut buf)
                    .await
                    .expect("read server output");
                assert!(
                    read > 0,
                    "server closed the stdio stream while awaiting {method_name}"
                );
                let message: Value = serde_json::from_str(&buf).expect("server line is JSON");
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    return message;
                }
            }
        }

        async fn write_line(&mut self, line: &str) {
            self.writer
                .write_all(line.as_bytes())
                .await
                .expect("write request");
            self.writer
                .write_all(b"\n")
                .await
                .expect("terminate request line");
            self.writer.flush().await.expect("flush request");
        }
    }

    impl Drop for McpSession {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// 预置一条应答行的连接：不依赖子进程/线程，专门驱动 `call_tool` 的成功路径。
    fn canned_connection(result: Value) -> DaemonConnection {
        let mut line = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
        line.push('\n');
        synthetic_connection(
            tokio::io::sink(),
            Box::new(std::io::Cursor::new(line.into_bytes())),
        )
    }

    /// 预置连接的 server，供协议面测试使用（不触达真实 daemon）。
    fn server_with_canned_response(result: Value) -> AgentShellMcpServer {
        AgentShellMcpServer {
            conn: Mutex::new(Some(canned_connection(result))),
        }
    }

    /// 握手声明能力；tools/list 列出全部工具；tools/call 成功与失败各走一条帧。
    #[tokio::test]
    async fn stdio_session_serves_handshake_tool_listing_and_calls() {
        let mut session =
            McpSession::start(server_with_canned_response(json!({"running": true}))).await;

        let listed = session.request("tools/list", json!({})).await;
        let tools = listed["result"]["tools"]
            .as_array()
            .expect("tools/list carries a tools array");
        assert_eq!(tools.len(), 18, "tools/list must publish every tool");
        assert!(
            tools.iter().any(|tool| tool["name"] == "daemon_status"),
            "daemon_status must be listed: {tools:?}"
        );
        assert!(
            tools.iter().all(|tool| tool["inputSchema"].is_object()),
            "every tool advertises an object input schema"
        );

        // 成功应答来自预置连接：id 匹配说明请求帧完整发出且应答被正确配对。
        let called = session
            .request(
                "tools/call",
                json!({"name": "daemon_status", "arguments": {}}),
            )
            .await;
        let result = &called["result"];
        assert_eq!(
            result["structuredContent"],
            json!({"running": true}),
            "structuredContent carries the daemon result: {called}"
        );
        assert_eq!(result["isError"], false, "{called}");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("text content block");
        assert_eq!(
            serde_json::from_str::<Value>(text).expect("content text is JSON"),
            json!({"running": true})
        );

        // 无 arguments 键：参数按 Null 处理，未知工具是本地错误（isError + 错误行）。
        let failed = session
            .request("tools/call", json!({"name": "frobnicate"}))
            .await;
        let result = &failed["result"];
        assert_eq!(result["isError"], true, "{failed}");
        assert_eq!(
            result["content"][0]["text"],
            "error: unknown tool: frobnicate"
        );
    }
}
