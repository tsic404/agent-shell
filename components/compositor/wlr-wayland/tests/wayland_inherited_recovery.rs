//! 继承 Wayland 会话在对端断开后，同名端点恢复可重新装配（C-035 / C-036）。
#![cfg(feature = "shared-window")]

use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::types::DesktopEnvironment;
use std::io::{Read as _, Write as _};
use std::os::fd::IntoRawFd as _;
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

fn serve_wayland(mut sock: UnixStream, stop: &AtomicBool, binds: &Arc<Mutex<Vec<String>>>) {
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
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
fn disconnecting_inherited_peer_with_same_display_name_rebinds_recovered_endpoint() {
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
    std::env::set_var("WAYLAND_DISPLAY", "wayland-inherit");
    let path = runtime.path().join("wayland-inherit");

    let (server, client) = UnixStream::pair().expect("socketpair");
    let old_stop = Arc::new(AtomicBool::new(false));
    let old_binds = Arc::new(Mutex::new(Vec::new()));
    let old_thread_stop = Arc::clone(&old_stop);
    let old_thread_binds = Arc::clone(&old_binds);
    let old_peer =
        thread::spawn(move || serve_wayland(server, &old_thread_stop, &old_thread_binds));

    let fd = client.into_raw_fd();
    std::env::set_var("WAYLAND_SOCKET", fd.to_string());
    assert_eq!(detect_desktop_environment(), DesktopEnvironment::WLRWayland);

    old_stop.store(true, Ordering::SeqCst);
    old_peer.join().expect("old inherited peer");

    let listener = UnixListener::bind(&path).expect("bind recovered endpoint");
    let stop = Arc::new(AtomicBool::new(false));
    let binds = Arc::new(Mutex::new(Vec::new()));
    let server_stop = Arc::clone(&stop);
    let server_binds = Arc::clone(&binds);
    let recovered = thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        while !server_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking stream");
                    serve_wayland(stream, &server_stop, &server_binds);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let compositor = WlrWaylandCompositor::connect()
        .expect("assembly must rebind the recovered endpoint after the inherited peer disconnects");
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
    recovered.join().expect("recovered endpoint peer");
}
