//! 检测成功后装配连接静默时 daemon 必须在预算内报告通道不可用及根因（C-034 / C-035）。

use agent_shell_rpc::{method, DoctorResult, Request, Response};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn send_message(sock: &mut UnixStream, object_id: u32, opcode: u16, payload: &[u8]) {
    let size = 8 + payload.len();
    let mut msg = Vec::with_capacity(size);
    msg.extend_from_slice(&object_id.to_le_bytes());
    msg.extend_from_slice(&(((size as u32) << 16) | u32::from(opcode)).to_le_bytes());
    msg.extend_from_slice(payload);
    sock.write_all(&msg).expect("write wayland message");
}

fn send_global(sock: &mut UnixStream, registry_id: u32, name: u32, interface: &str, version: u32) {
    let mut payload = Vec::new();
    payload.extend_from_slice(&name.to_le_bytes());
    payload.extend_from_slice(&(interface.len() as u32 + 1).to_le_bytes());
    payload.extend_from_slice(interface.as_bytes());
    payload.push(0);
    while payload.len() % 4 != 0 {
        payload.push(0);
    }
    payload.extend_from_slice(&version.to_le_bytes());
    send_message(sock, registry_id, 0, &payload);
}

fn send_sync_done(sock: &mut UnixStream, payload: &[u8]) {
    let callback_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    send_message(sock, callback_id, 0, &1u32.to_le_bytes());
    send_message(sock, 1, 1, &callback_id.to_le_bytes());
}

fn registry_bind_interface(payload: &[u8]) -> Option<String> {
    if payload.len() < 12 {
        return None;
    }
    let name_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
    let raw = payload.get(8..8 + name_len.checked_sub(1)?)?;
    String::from_utf8(raw.to_vec()).ok()
}

fn serve_until_wlr_bind_sync_silent(
    mut sock: UnixStream,
    stop: &AtomicBool,
    bind_tx: &std::sync::mpsc::Sender<String>,
) {
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut registry_id: Option<u32> = None;
    let mut registry_syncs = 0usize;
    while !stop.load(Ordering::SeqCst) {
        let n = match sock.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        while buf.len() >= 8 {
            let object_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
            let word = u32::from_le_bytes(buf[4..8].try_into().unwrap());
            let size = (word >> 16) as usize;
            let opcode = (word & 0xffff) as u16;
            if size < 8 || buf.len() < size {
                break;
            }
            let payload = buf[8..size].to_vec();
            buf.drain(..size);
            match (object_id, opcode) {
                (1, 1) => {
                    let reg_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    registry_id = Some(reg_id);
                    send_global(&mut sock, reg_id, 1, "zwlr_foreign_toplevel_manager_v1", 3);
                    send_global(&mut sock, reg_id, 2, "wl_seat", 9);
                }
                (1, 0) => {
                    if registry_syncs >= 2 {
                        continue;
                    }
                    registry_syncs += 1;
                    send_sync_done(&mut sock, &payload);
                }
                (id, 0) if Some(id) == registry_id => {
                    if let Some(interface) = registry_bind_interface(&payload) {
                        let _ = bind_tx.send(interface);
                    }
                }
                _ => {}
            }
        }
    }
}

struct DaemonProcess {
    child: Option<Child>,
}

impl DaemonProcess {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[test]
fn silent_assembly_after_detection_reports_failure_within_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    for sub in ["bin", "config", "data", "runtime", "state"] {
        std::fs::create_dir(dir.path().join(sub)).expect("create sandbox dir");
    }
    let runtime = dir.path().join("runtime");

    let wayland_path = runtime.join("wayland-silent");
    let wayland_listener = UnixListener::bind(&wayland_path).expect("bind fake wayland");
    wayland_listener.set_nonblocking(true).unwrap();
    let wayland_stop = Arc::new(AtomicBool::new(false));
    let wayland_thread_stop = Arc::clone(&wayland_stop);
    let (bind_tx, bind_rx) = std::sync::mpsc::channel();
    let wayland_thread = thread::spawn(move || {
        while !wayland_thread_stop.load(Ordering::SeqCst) {
            match wayland_listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    serve_until_wlr_bind_sync_silent(stream, &wayland_thread_stop, &bind_tx);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-shell-daemon"))
        .env_clear()
        .env("PATH", dir.path().join("bin"))
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_DIRS", dir.path().join("data"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-silent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn agent-shell-daemon");
    let pid = child.id() as i32;
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog_finished = Arc::clone(&finished);
    let watchdog = thread::spawn(move || {
        for _ in 0..250 {
            if watchdog_finished.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !watchdog_finished.load(Ordering::SeqCst) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    });
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut process = DaemonProcess::new(child);

    let started = Instant::now();
    let request = Request::without_params(1, method::DOCTOR);
    stdin
        .write_all(request.to_line().as_bytes())
        .expect("write doctor request");
    stdin.flush().expect("flush doctor request");
    let mut line = String::new();
    let read = stdout.read_line(&mut line).expect("read doctor response");
    let elapsed = started.elapsed();
    finished.store(true, Ordering::SeqCst);
    assert!(read != 0, "daemon closed stdout without responding: {}", {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let response = Response::from_line(&line).expect("doctor response line");
    assert!(
        response.error.is_none(),
        "doctor failed: {:?}",
        response.error
    );
    let result: DoctorResult = serde_json::from_value(response.result.expect("doctor result"))
        .expect("DoctorResult payload");
    let body = result.lines.join("\n");
    assert!(
        body.contains("✗ 合成器") && body.contains("装配失败"),
        "doctor must report the compositor slot unavailable:\n{body}"
    );
    assert!(
        body.contains("shared window channel connect failed")
            && body.contains("wlr roundtrip timed out"),
        "doctor must preserve the wlr bind roundtrip timeout root cause:\n{body}"
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "daemon must answer doctor within the assembly budget instead of hanging: {elapsed:?}"
    );

    let mut interfaces = Vec::new();
    while let Ok(interface) = bind_rx.try_recv() {
        interfaces.push(interface);
    }
    assert!(
        interfaces.iter().any(|i| i == "zwlr_foreign_toplevel_manager_v1")
            && interfaces.iter().any(|i| i == "wl_seat"),
        "daemon must reach registry.bind for window and seat interfaces before timing out: {interfaces:?}"
    );

    let followup = Request::without_params(2, method::DOCTOR);
    stdin
        .write_all(followup.to_line().as_bytes())
        .expect("write follow-up doctor request");
    stdin.flush().expect("flush follow-up doctor request");
    let (followup_tx, followup_rx) = std::sync::mpsc::channel();
    let reader_thread = thread::spawn(move || {
        let mut line = String::new();
        let read = stdout.read_line(&mut line);
        let _ = followup_tx.send((read, line));
    });
    let (followup_read, followup_line) = match followup_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => {
            let _ = reader_thread.join();
            result
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            finished.store(true, Ordering::SeqCst);
            process.terminate();
            let _ = reader_thread.join();
            panic!(
                "daemon must answer the second doctor request within 5s instead of staying silent"
            );
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            finished.store(true, Ordering::SeqCst);
            process.terminate();
            let _ = reader_thread.join();
            panic!("follow-up doctor response reader exited without a result");
        }
    };
    let followup_read = followup_read.expect("read follow-up doctor response");
    assert!(
        followup_read != 0,
        "daemon must stay responsive after the assembly timeout"
    );
    let followup_response =
        Response::from_line(&followup_line).expect("follow-up doctor response line");
    assert!(
        followup_response.error.is_none() && followup_response.result.is_some(),
        "daemon must serve a second doctor request after timing out assembly: {:?}",
        followup_response.error
    );

    finished.store(true, Ordering::SeqCst);
    process.terminate();
    let _ = watchdog.join();
    wayland_stop.store(true, Ordering::SeqCst);
    let _ = wayland_thread.join();
}
