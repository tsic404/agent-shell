//! 检测成功后装配连接静默必须在预算内报根因并回收任务（C-035 / TC-doctor-08）。
#![cfg(feature = "shared-window")]

use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::types::DesktopEnvironment;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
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

/// 完整应答 registry 的两次同步并记录 registry.bind，随后对 wlr 绑定后的
/// roundtrip 同步保持静默——故障必须发生在 wlr 绑定阶段而非 registry 初始化。
fn serve_until_wlr_bind_sync_silent(
    mut sock: UnixStream,
    stop: &AtomicBool,
    bind_tx: &mpsc::Sender<String>,
) -> bool {
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut registry_id: Option<u32> = None;
    let mut registry_syncs = 0usize;
    let mut saw_silent_sync = false;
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
                        saw_silent_sync = true;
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
    saw_silent_sync
}

fn wayland_worker_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("proc task dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|name| {
                    let name = name.trim();
                    name == "wayland-worker" || name.starts_with("wayland-registr")
                })
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn silent_assembly_roundtrip_fails_within_budget_and_reclaims_task_and_connection() {
    for key in [
        "WAYLAND_SOCKET",
        "XDG_CURRENT_DESKTOP",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "DBUS_SESSION_BUS_ADDRESS",
        "DISPLAY",
    ] {
        std::env::remove_var(key);
    }
    let runtime = tempfile::tempdir().expect("tempdir");
    std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
    std::env::set_var("WAYLAND_DISPLAY", "wayland-silent-assembly");
    let path = runtime.path().join("wayland-silent-assembly");

    let listener = UnixListener::bind(&path).expect("bind fake endpoint");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    let (closed_tx, closed_rx) = mpsc::channel();
    let (bind_tx, bind_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        while !server_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking stream");
                    if serve_until_wlr_bind_sync_silent(stream, &server_stop, &bind_tx) {
                        let _ = closed_tx.send(());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    assert_eq!(detect_desktop_environment(), DesktopEnvironment::WLRWayland);

    let (result_tx, result_rx) = mpsc::channel();
    let driver = thread::spawn(move || {
        let started = Instant::now();
        let result = WlrWaylandCompositor::connect()
            .map(|_| ())
            .map_err(|e| e.to_string());
        let _ = result_tx.send((result, started.elapsed()));
    });

    let (result, elapsed) = result_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("assembly must return within the budget instead of waiting forever");
    let error = result.expect_err("silent assembly endpoint must fail");
    assert!(
        error.contains("wlr roundtrip timed out"),
        "assembly failure must name the wlr bind roundtrip timeout root cause: {error}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "assembly must wait for the deadline before timing out: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(3000),
        "assembly must not outlive the budget: {elapsed:?}"
    );
    driver.join().expect("assembly driver");

    closed_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("timed-out assembly connection must be closed so the peer observes EOF");
    assert_eq!(
        wayland_worker_threads(),
        0,
        "blocked Wayland worker thread must be reclaimed after timeout"
    );

    let mut interfaces = Vec::new();
    while let Ok(interface) = bind_rx.try_recv() {
        interfaces.push(interface);
    }
    assert!(
        interfaces.iter().any(|i| i == "zwlr_foreign_toplevel_manager_v1")
            && interfaces.iter().any(|i| i == "wl_seat"),
        "registry.bind must be observed for window and seat interfaces before the WLR roundtrip hangs: {interfaces:?}"
    );

    stop.store(true, Ordering::SeqCst);
    server.join().expect("fake endpoint server");
}
