//! 无响应 Sway IPC 时降级共享窗口通道（C-035 / TC-doctor-08）。

use agent_shell_rpc::{method, DoctorResult, Request, Response};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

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

fn serve_wayland(mut sock: UnixStream, stop: &AtomicBool) {
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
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
                    let registry_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    send_global(
                        &mut sock,
                        registry_id,
                        1,
                        "zwlr_foreign_toplevel_manager_v1",
                        3,
                    );
                    send_global(&mut sock, registry_id, 2, "wl_seat", 9);
                }
                (1, 0) => {
                    let callback_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    send_message(&mut sock, callback_id, 0, &1u32.to_le_bytes());
                    send_message(&mut sock, 1, 1, &callback_id.to_le_bytes());
                }
                _ => {}
            }
        }
    }
}

struct DaemonProcess {
    child: Child,
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn unresponsive_sway_ipc_falls_back_to_shared_window_channel() {
    let dir = tempfile::tempdir().expect("tempdir");
    for sub in ["bin", "config", "data", "runtime", "state"] {
        std::fs::create_dir(dir.path().join(sub)).expect("create sandbox dir");
    }
    let runtime = dir.path().join("runtime");

    let wayland_path = runtime.join("wayland-fake");
    let wayland_listener = UnixListener::bind(&wayland_path).expect("bind fake wayland");
    wayland_listener.set_nonblocking(true).unwrap();
    let wayland_stop = Arc::new(AtomicBool::new(false));
    let wayland_thread_stop = Arc::clone(&wayland_stop);
    let wayland_thread = thread::spawn(move || {
        while !wayland_thread_stop.load(Ordering::SeqCst) {
            match wayland_listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    serve_wayland(stream, &wayland_thread_stop);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let sway_path = runtime.join("sway-ipc.sock");
    let sway_listener = UnixListener::bind(&sway_path).expect("bind silent sway ipc");
    sway_listener.set_nonblocking(true).unwrap();
    let sway_stop = Arc::new(AtomicBool::new(false));
    let sway_thread_stop = Arc::clone(&sway_stop);
    let sway_thread = thread::spawn(move || {
        let mut held = Vec::new();
        while !sway_thread_stop.load(Ordering::SeqCst) {
            match sway_listener.accept() {
                Ok((stream, _)) => held.push(stream),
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
        .env("XDG_CURRENT_DESKTOP", "Sway")
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-fake")
        .env("SWAYSOCK", &sway_path)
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
    let process = DaemonProcess { child };

    let request = Request::without_params(1, method::DOCTOR);
    stdin
        .write_all(request.to_line().as_bytes())
        .expect("write doctor request");
    stdin.flush().expect("flush doctor request");
    let mut line = String::new();
    let read = stdout.read_line(&mut line).expect("read doctor response");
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
        body.contains("共享窗口通道") || body.contains("shared window channel"),
        "doctor must report the shared window channel:\n{body}"
    );
    assert!(
        body.contains("native IPC unavailable") && body.contains("timed out"),
        "doctor must preserve the native IPC fallback reason:\n{body}"
    );

    drop(process);
    finished.store(true, Ordering::SeqCst);
    let _ = watchdog.join();
    wayland_stop.store(true, Ordering::SeqCst);
    sway_stop.store(true, Ordering::SeqCst);
    let _ = wayland_thread.join();
    let _ = sway_thread.join();
}
