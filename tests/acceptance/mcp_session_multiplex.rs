//! 对应设计用例 TC-mcp-02（T，AC-124–AC-129）：MCP 单连接多路复用的技术判据。
//!
//! 判定面是真实 `agent-shell-mcp` 进程经 stdio 接收 MCP 请求，经一条常驻 Unix
//! 套接字连接接入可控制应答顺序、端点与连接的本地服务对端。对端按连接记录
//! 收到的每条请求，由用例决定何时、以何种顺序应答。
//!
//! - AC-124：同一 MCP 会话里截图待确认时任务状态查询在自身预算内返回，
//!   两条调用走同一条服务连接（只接受一次连接）。
//! - AC-125：单次调用超时后，首条合法迟到应答被丢弃且连接不退役；后续调用
//!   在同一连接上仍拿到自己的结果。
//! - AC-126：服务连接断开后，替代连接只在旧连接收尾完成后建立，首个服务
//!   标识从 1 起；原端点不可用时报 1001。
//! - AC-127：坏应答行退役当前连接，坏行之后的合法行不交付；无在途调用时只
//!   退役，下一调用重建。
//! - AC-129：入参非法在 MCP 入口报 -32602 且不触达服务；合法等待值原样送达。
//!
//! 运行：`cargo test -p agent-shell-acceptance --test mcp-session-multiplex`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use acceptance::workspace_root;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
}

fn build_mcp() -> PathBuf {
    let root = workspace_root();
    let output = Command::new(cargo())
        .current_dir(&root)
        .args([
            "build",
            "-q",
            "-p",
            "mcp",
            "--bin",
            "agent-shell-mcp",
            "--no-default-features",
        ])
        .output()
        .expect("build agent-shell-mcp");
    assert!(
        output.status.success(),
        "building agent-shell-mcp must succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let binary = target_dir(&root).join(profile).join("agent-shell-mcp");
    assert!(binary.is_file(), "missing {}", binary.display());
    binary
}

/// 可控服务对端：按连接记录请求，由用例写回应答。
/// 可控服务对端：按连接记录请求与关闭事件，由用例写回应答。
#[derive(Clone)]
struct Peer {
    requests: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<(usize, Value)>>>,
    senders: Arc<Mutex<HashMap<usize, mpsc::UnboundedSender<String>>>>,
    accepts: Arc<AtomicUsize>,
    /// 对端读到 EOF 的连接序号：客户端旧连接两侧关闭的直接证据。
    closed: Arc<Mutex<Vec<usize>>>,
}

impl Peer {
    fn bind(path: &Path) -> Peer {
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind peer endpoint");
        listener
            .set_nonblocking(true)
            .expect("nonblocking endpoint");
        let listener = tokio::net::UnixListener::from_std(listener).expect("tokio endpoint");
        let (tx, rx) = mpsc::unbounded_channel();
        let senders: Arc<Mutex<HashMap<usize, mpsc::UnboundedSender<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let accepts = Arc::new(AtomicUsize::new(0));
        let closed: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let peer = Peer {
            requests: Arc::new(tokio::sync::Mutex::new(rx)),
            senders: Arc::clone(&senders),
            accepts: Arc::clone(&accepts),
            closed: Arc::clone(&closed),
        };
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn = accepts.fetch_add(1, Ordering::SeqCst);
                let (read, mut write) = stream.into_split();
                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                senders.lock().expect("senders").insert(conn, out_tx);
                let tx = tx.clone();
                let closed = Arc::clone(&closed);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(read);
                    loop {
                        let mut line = String::new();
                        tokio::select! {
                            out = out_rx.recv() => match out {
                                Some(text) => {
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
                                        let _ = tx.send((conn, value));
                                    }
                                }
                            },
                        }
                    }
                    closed.lock().expect("closed log").push(conn);
                    // 两半一并丢弃：客户端观察到 EOF。
                    drop(write);
                });
            }
        });
        peer
    }

    async fn next_request(&self) -> (usize, Value) {
        let mut rx = self.requests.lock().await;
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("peer request timeout")
            .expect("peer request channel")
    }

    fn reply(&self, conn: usize, id: u64, result: Value) {
        let sender = self
            .senders
            .lock()
            .expect("senders")
            .get(&conn)
            .cloned()
            .expect("connection sender");
        let _ = sender.send(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string());
    }

    fn raw(&self, conn: usize, line: String) {
        let sender = self
            .senders
            .lock()
            .expect("senders")
            .get(&conn)
            .cloned()
            .expect("connection sender");
        let _ = sender.send(line);
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    /// 等对端读到该连接的 EOF（有界、事件驱动；不是固定睡眠）。
    async fn wait_closed(&self, conn: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.closed.lock().expect("closed log").contains(&conn) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pending: HashMap<u64, Value>,
}

impl Mcp {
    async fn start(binary: &Path, socket: &Path) -> Self {
        let mut command = tokio::process::Command::new(binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("AGENT_SHELL_SOCKET", socket)
            .env("XDG_RUNTIME_DIR", "/nonexistent-tsi-5288-run")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY");
        let mut child = command.spawn().expect("spawn agent-shell-mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            pending: HashMap::new(),
        }
    }

    /// 瞬态形态：不指定 `AGENT_SHELL_SOCKET`、`XDG_RUNTIME_DIR` 下无套接字端点，
    /// 首个工具调用按「同目录二进制」候选派生 `agent-shell-daemon`（stdio）。
    async fn start_transient(binary: &Path, runtime_dir: &Path, daemon_log: &Path) -> Self {
        let mut command = tokio::process::Command::new(binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("AGENT_SHELL_SOCKET")
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("FAKE_DAEMON_LOG", daemon_log)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY");
        let mut child = command.spawn().expect("spawn agent-shell-mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            pending: HashMap::new(),
        }
    }

    async fn handshake(&mut self) {
        let id = self
            .send(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "tc-mcp-02", "version": "0.1.0"}
                }),
            )
            .await;
        let _ = self.response(id).await;
        let line = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        self.write_line(&line).await;
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    async fn write_line(&mut self, value: &Value) {
        let mut text = serde_json::to_string(value).expect("encode MCP message");
        text.push('\n');
        self.stdin
            .write_all(text.as_bytes())
            .await
            .expect("write MCP request");
        self.stdin.flush().await.expect("flush MCP request");
    }

    async fn response(&mut self, id: u64) -> Value {
        if let Some(value) = self.pending.remove(&id) {
            return value;
        }
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
                    .await
                    .expect("MCP response timeout")
                    .expect("read MCP response");
            assert!(read > 0, "MCP server closed stdout");
            let value: Value = serde_json::from_str(line.trim_end()).expect("MCP line JSON");
            let Some(other) = value.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if other == id {
                return value;
            }
            self.pending.insert(other, value);
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn error_text(result: &Value) -> String {
    assert_eq!(
        result.get("isError"),
        Some(&json!(true)),
        "expected a tool error: {result}"
    );
    result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn service_id(request: &Value) -> u64 {
    request["id"].as_u64().expect("service-side request id")
}

#[tokio::test]
async fn mcp_session_multiplexes_and_recovers_over_one_service_connection() {
    let binary = tokio::task::spawn_blocking(build_mcp)
        .await
        .expect("join build");
    let sandbox = tempfile::tempdir().expect("sandbox");
    let socket = sandbox.path().join("agent-shell.sock");
    let peer = Peer::bind(&socket);
    let mut mcp = Mcp::start(&binary, &socket).await;
    mcp.handshake().await;

    // ── AC-124：截图待确认时状态查询返回；两条调用走同一条连接 ─────────
    let shot_id = mcp
        .send(
            "tools/call",
            json!({
                "name": "screenshot",
                "arguments": {"target": "screen", "wait": "60s"}
            }),
        )
        .await;
    let (conn, shot_request) = peer.next_request().await;
    assert_eq!(conn, 0, "first service connection");
    assert_eq!(shot_request["method"], "screenshot.capture");
    assert_eq!(shot_request["params"]["wait_ms"], json!(60_000));

    let status_id = mcp
        .send(
            "tools/call",
            json!({"name": "daemon_status", "arguments": {}}),
        )
        .await;
    let (status_conn, status_request) = peer.next_request().await;
    assert_eq!(
        status_conn, conn,
        "the status query must share the screenshot's service connection"
    );
    assert_eq!(status_request["method"], "daemon.status");

    // 状态先回，截图仍待确认。
    peer.reply(conn, service_id(&status_request), json!({"running": true}));
    let status = mcp.response(status_id).await;
    assert_eq!(
        status["result"]["structuredContent"],
        json!({"running": true}),
        "{status}"
    );

    // 截图随后结束，拿到自己的结果。
    peer.reply(
        conn,
        service_id(&shot_request),
        json!({"path": "/tmp/tc-mcp-02.ppm"}),
    );
    let shot = mcp.response(shot_id).await;
    assert_eq!(
        shot["result"]["structuredContent"],
        json!({"path": "/tmp/tc-mcp-02.ppm"}),
        "{shot}"
    );
    assert_eq!(
        peer.accepts(),
        1,
        "two calls must use one service connection"
    );

    // ── AC-127：坏应答行退役连接；坏行之后的合法行不交付 ───────────────
    let orphan_id = mcp
        .send(
            "tools/call",
            json!({"name": "daemon_status", "arguments": {}}),
        )
        .await;
    let (conn, _request) = peer.next_request().await;
    peer.raw(
        conn,
        json!({"jsonrpc": "2.0", "id": "not-an-integer", "result": {}}).to_string(),
    );
    let orphan = mcp.response(orphan_id).await;
    let text = error_text(&orphan["result"]);
    assert!(
        text.contains("RPC error 1005") && text.contains("protocol error"),
        "a malformed response must retire with a protocol error: {text}"
    );
    // 旧连接收尾完成后，后续调用在一条替代连接上成功，首个服务标识为 1。
    // 不用固定睡眠：等对端真实读到旧连接 EOF（客户端旧连接关闭的直接证据）。
    assert!(
        peer.wait_closed(conn).await,
        "the retired connection must be closed before a replacement is requested"
    );
    let retry_id = mcp
        .send(
            "tools/call",
            json!({"name": "daemon_status", "arguments": {}}),
        )
        .await;
    let (replacement, retry_request) = peer.next_request().await;
    assert_ne!(
        replacement, conn,
        "the retired connection must not be reused after a protocol error"
    );
    assert_eq!(
        service_id(&retry_request),
        1,
        "a replacement connection starts its service ids at 1"
    );
    assert_eq!(peer.accepts(), 2, "exactly one replacement connection");
    peer.reply(replacement, 1, json!({"running": true}));
    let retry = mcp.response(retry_id).await;
    assert_eq!(
        retry["result"]["structuredContent"],
        json!({"running": true}),
        "{retry}"
    );

    // ── AC-129：入参非法在入口报 -32602，且不触达服务 ───────────────────
    let invalid_id = mcp
        .send(
            "tools/call",
            json!({
                "name": "screenshot",
                "arguments": {"target": "screen", "wait": "10x"}
            }),
        )
        .await;
    let invalid = mcp.response(invalid_id).await;
    let text = error_text(&invalid["result"]);
    assert!(
        text.starts_with("RPC error -32602:"),
        "an invalid wait must be rejected at the MCP entry: {text}"
    );
    let mut rx = peer.requests.lock().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "an invalid wait must not reach the service"
    );
    drop(rx);

    // 合法等待值折算后原样送达服务：` 0.5009 S ` → 500 毫秒。
    let valid_id = mcp
        .send(
            "tools/call",
            json!({
                "name": "screenshot",
                "arguments": {"target": "screen", "wait": " 0.5009 S "}
            }),
        )
        .await;
    let (valid_conn, valid_request) = peer.next_request().await;
    assert_eq!(
        valid_request["params"]["wait_ms"],
        json!(500),
        "the normalized wait must reach the service: {valid_request}"
    );
    peer.reply(
        valid_conn,
        service_id(&valid_request),
        json!({"path": "/tmp/shot.ppm"}),
    );
    let valid = mcp.response(valid_id).await;
    assert_eq!(
        valid["result"]["structuredContent"],
        json!({"path": "/tmp/shot.ppm"}),
        "{valid}"
    );

    // ── AC-129 时序：状态调用按 10 秒原死线超时，截图仍按自己的预算在等 ──
    let pending_shot = mcp
        .send(
            "tools/call",
            json!({
                "name": "screenshot",
                "arguments": {"target": "screen", "wait": "60s"}
            }),
        )
        .await;
    let (pending_conn, pending_request) = peer.next_request().await;
    assert_eq!(pending_request["method"], "screenshot.capture");

    let started = Instant::now();
    let slow_status = mcp
        .send(
            "tools/call",
            json!({"name": "daemon_status", "arguments": {}}),
        )
        .await;
    let (status_conn, status_request) = peer.next_request().await;
    assert_eq!(
        status_conn, pending_conn,
        "the status call must share the screenshot's service connection"
    );
    assert_eq!(status_request["method"], "daemon.status");
    // 对端有意不应答：调用必须按入口收到的时刻计满 10 秒，而不是等用例的读上限。
    let timed_out = mcp.response(slow_status).await;
    let elapsed = Instant::now().duration_since(started);
    let timed_out_text = error_text(&timed_out["result"]);
    assert!(
        timed_out_text.contains("RPC error 1005")
            && timed_out_text.contains("no response")
            && timed_out_text.contains("daemon.status"),
        "an unanswered status call must report its own timeout: {timed_out_text}"
    );
    assert!(
        elapsed >= Duration::from_millis(9_500) && elapsed <= Duration::from_millis(11_500),
        "the status budget must expire at 10s from receipt, not later: {elapsed:?}"
    );
    // 截图仍待确认：状态调用的超时没有改写它的预算，也没有退役这条连接。
    peer.reply(
        pending_conn,
        service_id(&pending_request),
        json!({"path": "/tmp/tc-mcp-02-pending.ppm"}),
    );
    let pending = mcp.response(pending_shot).await;
    assert_eq!(
        pending["result"]["structuredContent"],
        json!({"path": "/tmp/tc-mcp-02-pending.ppm"}),
        "the pending screenshot must still answer on its own budget: {pending}"
    );
    assert_eq!(
        peer.accepts(),
        2,
        "a single call timeout must not retire the connection"
    );
}

/// 瞬态 stdio 形态（AC-124 / TC-mcp-02 / C-162 第 1–2 条）：真实 MCP 入口在没有
/// 常驻端点时派生子进程 `agent-shell-daemon`；截图仍挂在确认等待时状态查询在
/// 10 秒内返回，且两条调用复用同一子进程的同一条 stdio 连接、不另起进程。
#[tokio::test]
async fn transient_stdio_multiplexes_status_while_a_screenshot_is_pending() {
    use std::os::unix::fs::PermissionsExt;

    let binary = tokio::task::spawn_blocking(build_mcp)
        .await
        .expect("join build");
    let sandbox = tempfile::tempdir().expect("sandbox");
    // 同目录候选优先于 workspace target：把受控 daemon 放在 mcp 可执行文件旁。
    let exe_dir = sandbox.path().join("bin");
    std::fs::create_dir_all(&exe_dir).expect("exe dir");
    let mcp_binary = exe_dir.join("agent-shell-mcp");
    std::fs::copy(&binary, &mcp_binary).expect("copy mcp binary");
    let fake_daemon = exe_dir.join("agent-shell-daemon");
    std::fs::write(
        &fake_daemon,
        r#"#!/bin/sh
shot_id=""
while IFS= read -r line; do
  printf '%s\t%s\n' "$$" "$line" >> "$FAKE_DAEMON_LOG"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"screenshot.capture"'*)
      shot_id="$id"
      ;;
    *'"method":"daemon.status"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"running":true,"pending_shot":%s}}\n' "$id" "${shot_id:-0}"
      if [ -n "$shot_id" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"path":"/tmp/transient.ppm"}}\n' "$shot_id"
        shot_id=""
      fi
      ;;
  esac
done
"#,
    )
    .expect("write fake daemon");
    let mut perms = std::fs::metadata(&fake_daemon)
        .expect("fake metadata")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_daemon, perms).expect("mark fake daemon executable");
    let runtime_dir = sandbox.path().join("run");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    let daemon_log = sandbox.path().join("daemon.log");

    let mut mcp = Mcp::start_transient(&mcp_binary, &runtime_dir, &daemon_log).await;
    mcp.handshake().await;

    let shot_id = mcp
        .send(
            "tools/call",
            json!({
                "name": "screenshot",
                "arguments": {"target": "screen", "wait": "60s"}
            }),
        )
        .await;
    // 等受控 daemon 真的收到挂起的截图请求再发状态查询：真实场景里截图已在
    // 等门户确认，状态调用是随后到达的。
    let wait_started = Instant::now();
    loop {
        let seen = std::fs::read_to_string(&daemon_log)
            .map(|log| log.contains("\"method\":\"screenshot.capture\""))
            .unwrap_or(false);
        if seen {
            break;
        }
        assert!(
            wait_started.elapsed() < Duration::from_secs(5),
            "the screenshot request must reach the transient daemon"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = Instant::now();
    let status_id = mcp
        .send(
            "tools/call",
            json!({"name": "daemon_status", "arguments": {}}),
        )
        .await;
    let status = mcp.response(status_id).await;
    let elapsed = Instant::now().duration_since(started);
    assert!(
        elapsed < Duration::from_secs(10),
        "the status must return within its own 10s budget while the screenshot is held: {elapsed:?}"
    );
    assert_eq!(
        status["result"]["structuredContent"],
        json!({"running": true, "pending_shot": 1}),
        "the status must be answered while the screenshot is still pending: {status}"
    );

    let shot = mcp.response(shot_id).await;
    assert_eq!(
        shot["result"]["structuredContent"],
        json!({"path": "/tmp/transient.ppm"}),
        "the screenshot must return its own result afterwards: {shot}"
    );

    // 同一瞬态子进程的单条 stdio 连接：请求来自同一个进程，服务侧标识为 1、2。
    let log = std::fs::read_to_string(&daemon_log).expect("read daemon log");
    let entries: Vec<&str> = log.lines().collect();
    assert_eq!(
        entries.len(),
        2,
        "exactly two requests must cross the single transient stdio connection: {entries:?}"
    );
    let (first_pid, first_body) = entries[0].split_once('\t').expect("pid and frame");
    let (second_pid, second_body) = entries[1].split_once('\t').expect("pid and frame");
    assert_eq!(
        first_pid, second_pid,
        "both calls must reuse the same transient child process: {entries:?}"
    );
    let first: Value = serde_json::from_str(first_body).expect("first request json");
    let second: Value = serde_json::from_str(second_body).expect("second request json");
    assert_eq!(first["method"], "screenshot.capture");
    assert_eq!(first["params"]["wait_ms"], json!(60_000));
    assert_eq!(first["id"], json!(1));
    assert_eq!(second["method"], "daemon.status");
    assert_eq!(second["id"], json!(2));
}
