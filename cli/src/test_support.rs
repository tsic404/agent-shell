//! 测试夹具：本地 unix socket 上的假 daemon。
//!
//! 生产代码不引用本模块（`#[cfg(test)]`）；CLI 的 RPC 客户端与命令分派层
//! 在测试中以真实 unix socket 连接本夹具，验证帧格式、错误映射与各子命令
//! 实际发出的请求。夹具逐行读取 JSON-RPC 请求，按闭包给出的应答写回响应，
//! 并记录全部请求供断言。

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 假 daemon 对单条请求的应答形态。
pub enum Reply {
    /// 成功响应，携带 result。
    Result(Value),
    /// 错误响应（code + message）。
    Error { code: i32, message: String },
    /// 直接写出若干原始行（可构造通知、畸形 JSON 或错误响应）。
    Lines(Vec<String>),
    /// 原样写出字节后关闭连接（可构造无换行的半截响应）。
    Raw(String),
    /// 不写任何字节，保持连接——用于驱动客户端超时。
    Silent,
    /// 关闭连接（不写响应）。
    Close,
    /// 写出成功响应后关闭连接——事件订阅的「响应后流结束」形态。
    ResultThenClose(Value),
}

impl Reply {
    pub fn result(value: Value) -> Self {
        Self::Result(value)
    }

    pub fn error(code: i32, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
        }
    }

    pub fn lines(lines: Vec<String>) -> Self {
        Self::Lines(lines)
    }

    pub fn raw(line: impl Into<String>) -> Self {
        Self::Raw(line.into())
    }
}

type Responder = Arc<dyn Fn(&str, &Value) -> Reply + Send + Sync>;

/// 假 daemon：持有绑定好的 socket 路径、接受连接的线程与请求记录。
pub struct FakeDaemon {
    dir: tempfile::TempDir,
    path: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    /// 启动夹具：每个连接逐行读取请求，`responder(method, request)` 决定应答。
    pub fn start<F>(responder: F) -> Self
    where
        F: Fn(&str, &Value) -> Reply + Send + Sync + 'static,
    {
        let dir = tempfile::tempdir().expect("tempdir");
        // 用户私有目录：端点路径不落共享 /tmp。
        let path = dir.path().join("agent-shell.sock");
        let listener = UnixListener::bind(&path).expect("bind fake daemon socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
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

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 按到达顺序快照已收到的完整请求。
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("requests lock").clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| r["method"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    pub fn last_request(&self) -> Value {
        self.requests()
            .pop()
            .expect("fake daemon received no request")
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 唤醒阻塞在 accept 的线程：连接立即关闭，accept 返回后看到 stop 退出。
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = &self.dir;
    }
}

fn serve_connection(stream: UnixStream, responder: &Responder, requests: &Mutex<Vec<Value>>) {
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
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
        let method = request["method"].as_str().unwrap_or_default().to_string();
        requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        match responder(&method, &request) {
            Reply::Result(result) => {
                let _ = writeln!(writer, "{}", response_line(&id, &result));
            }
            Reply::ResultThenClose(result) => {
                let _ = writeln!(writer, "{}", response_line(&id, &result));
                let _ = writer.flush();
                return;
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

fn response_line(id: &Value, result: &Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}
