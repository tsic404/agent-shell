//! 检测与装配共享同一 Wayland 会话的生命周期回归（C-030 / C-036）。
#![cfg(feature = "shared-window")]

use agent_shell_compositor_wlr_wayland::WlrWaylandCompositor;
use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::types::DesktopEnvironment;
use std::io::{Read as _, Write as _};
use std::os::fd::IntoRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

fn serve(mut sock: UnixStream, stop: Arc<AtomicBool>, binds: Arc<Mutex<Vec<String>>>) {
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
fn detection_consumes_inherited_socket_and_assembly_binds_same_session() {
    for key in [
        "WAYLAND_DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        std::env::remove_var(key);
    }
    std::env::set_var("XDG_RUNTIME_DIR", "/nonexistent-agent-shell-probe-runtime");
    std::env::set_var("DISPLAY", ":99");

    let (server, client) = UnixStream::pair().expect("socketpair");
    let stop = Arc::new(AtomicBool::new(false));
    let binds = Arc::new(Mutex::new(Vec::new()));
    let thread_stop = Arc::clone(&stop);
    let thread_binds = Arc::clone(&binds);
    let handle = thread::spawn(move || serve(server, thread_stop, thread_binds));

    let fd = client.into_raw_fd();
    std::env::set_var("WAYLAND_SOCKET", fd.to_string());

    assert_eq!(detect_desktop_environment(), DesktopEnvironment::WLRWayland);
    assert!(
        std::env::var_os("WAYLAND_SOCKET").is_none(),
        "probe owns and consumes the inherited endpoint"
    );

    let compositor =
        WlrWaylandCompositor::connect().expect("assembly reuses the detected Wayland session");
    assert!(compositor.foreign_toplevel().is_some());
    assert!(compositor.seat_available());
    let bound = binds.lock().unwrap().clone();
    assert!(bound
        .iter()
        .any(|i| i == "zwlr_foreign_toplevel_manager_v1"));
    assert!(bound.iter().any(|i| i == "wl_seat"));

    // 继承的 FD 已被消费，后续检测/doctor 仍要从同一会话得出 wlroots。
    assert_eq!(detect_desktop_environment(), DesktopEnvironment::WLRWayland);
    assert_eq!(
        agent_shell_core::de_detection::detect_report_for_doctor(),
        "wlroots (Wayland, zwlr_foreign_toplevel_manager_v1)"
    );

    drop(compositor);
    stop.store(true, Ordering::SeqCst);
    handle.join().expect("fake session server");
}
