//! 普通 WAYLAND_DISPLAY 会话断线后同名端点恢复的回归（C-030 / TC-doctor-08）。
#![cfg(feature = "shared-window")]

use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::types::DesktopEnvironment;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

fn serve_wayland(mut sock: UnixStream, stop: Option<&AtomicBool>, binds: &Arc<Mutex<Vec<String>>>) {
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while stop.is_none_or(|s| !s.load(Ordering::SeqCst)) {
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
                (_, 0) => {
                    let len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let interface = std::str::from_utf8(&payload[8..8 + len - 1])
                        .unwrap()
                        .to_string();
                    binds.lock().unwrap().push(interface);
                }
                _ => {}
            }
        }
    }
}

#[test]
fn disconnected_named_endpoint_reassembles_after_same_name_recovers() {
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
    std::env::set_var("WAYLAND_DISPLAY", "wayland-recover");
    let path = runtime.path().join("wayland-recover");

    let first_listener = UnixListener::bind(&path).expect("bind first endpoint");
    let first = thread::spawn(move || {
        let (stream, _) = first_listener
            .accept()
            .expect("accept detection connection");
        let binds = Arc::new(Mutex::new(Vec::new()));
        serve_wayland(stream, None, &binds);
    });
    assert_eq!(detect_desktop_environment(), DesktopEnvironment::WLRWayland);
    first.join().expect("first peer");

    std::fs::remove_file(&path).expect("remove stale socket path");
    let second_listener = UnixListener::bind(&path).expect("bind recovered endpoint");
    let stop = Arc::new(AtomicBool::new(false));
    let binds = Arc::new(Mutex::new(Vec::new()));
    let server_stop = Arc::clone(&stop);
    let server_binds = Arc::clone(&binds);
    let second = thread::spawn(move || {
        second_listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        while !server_stop.load(Ordering::SeqCst) {
            match second_listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking stream");
                    serve_wayland(stream, Some(&server_stop), &server_binds);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let compositor =
        WlrWaylandCompositor::connect().expect("assembly must reconnect to the recovered endpoint");
    assert!(compositor.foreign_toplevel().is_some());
    assert!(compositor.seat_available());

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let bound = binds.lock().unwrap().clone();
        if bound
            .iter()
            .any(|i| i == "zwlr_foreign_toplevel_manager_v1")
            && bound.iter().any(|i| i == "wl_seat")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recovered peer did not receive bind requests: {bound:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    drop(compositor);
    stop.store(true, Ordering::SeqCst);
    second.join().expect("recovered peer");
}
