//! `input` 成功/失败回执 e2e（AC-110；AC-116 步 3 入口收场分类）。
//!
//! 判定面是真实 `agent-shell` 二进制经 `--socket` 连夹具 daemon：成功注入必须
//! 在 stdout 留下带实际后端的回执，失败必须走 RPC 错误（非 0 退出码 + stderr），
//! `rc=0 且 stdout 为空` 不得与成功混淆。daemon 侧真实注入由 acceptance 用例
//! 覆盖，这里钉 CLI 的入口收场。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;

fn cli_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agent-shell"))
}

/// 单请求夹具 daemon：读一行 JSON-RPC，按给定 `result`/`error` 回一行响应。
///
/// `response` 是响应对象去掉 `id` 的部分，例如 `"result":{"ok":true,...}`。
struct StubDaemon {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StubDaemon {
    fn start(response_payload: &'static str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("stub.sock");
        let listener = UnixListener::bind(&socket).expect("bind stub socket");
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept CLI connection");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request");
            let req: serde_json::Value = serde_json::from_str(&line).expect("request is JSON-RPC");
            assert_eq!(
                req["method"], "input.send",
                "CLI must call input.send for `input type`"
            );
            let id = req["id"].clone();
            let reply = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},{response_payload}}}\n");
            let mut out = stream;
            out.write_all(reply.as_bytes()).expect("write response");
            out.flush().expect("flush response");
        });
        Self {
            _dir: dir,
            socket,
            handle: Some(handle),
        }
    }
}

impl Drop for StubDaemon {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_input(stub: &StubDaemon, args: &[&str]) -> std::process::Output {
    Command::new(cli_binary())
        .arg("--socket")
        .arg(&stub.socket)
        .args(args)
        .output()
        .expect("run agent-shell")
}

#[test]
fn successful_injection_prints_backend_receipt() {
    let stub = StubDaemon::start(r#""result":{"ok":true,"backend":"xtest"}"#);
    let out = run_input(&stub, &["input", "type", "hello-from-agent-shell"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "successful injection exits 0: {stderr}"
    );
    assert_eq!(
        stdout, "injected via xtest\n",
        "success must name the backend on stdout, never exit 0 with no output"
    );
    assert!(out.stderr.is_empty(), "no error line on success: {stderr}");
}

#[test]
fn successful_injection_json_receipt_carries_backend() {
    let stub = StubDaemon::start(r#""result":{"ok":true,"backend":"xtest"}"#);
    let out = run_input(
        &stub,
        &["--output-format", "json", "input", "type", "hello"],
    );

    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json receipt on stdout");
    assert_eq!(v["ok"], true);
    assert_eq!(v["backend"], "xtest");
}

#[test]
fn failed_injection_is_loud_not_silent_success() {
    let stub =
        StubDaemon::start(r#""error":{"code":1002,"message":"input unavailable in this session"}"#);
    let out = run_input(&stub, &["input", "type", "hello-from-agent-shell"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "unavailable input must not exit 0 (stdout: {stdout})"
    );
    assert!(
        stdout.is_empty(),
        "failure must not print a success receipt"
    );
    assert!(
        stderr.contains("input unavailable in this session"),
        "failure must name the cause on stderr: {stderr}"
    );
}
