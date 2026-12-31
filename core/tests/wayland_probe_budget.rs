//! registry 探测整次预算与 worker 回收（C-034 / C-150 / C-154）。

use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::types::DesktopEnvironment;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn probe_worker_threads() -> usize {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|name| {
                    let name = name.trim();
                    name == "wayland-registr"
                        || name == "wayland-registry-probe"
                        || name == "wayland-worker"
                })
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn silent_registry_peer_returns_within_budget_without_worker_backlog() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let path = runtime.path().join("wayland-silent");
    let listener = UnixListener::bind(&path).expect("bind silent wayland endpoint");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept() {
            held.push(stream);
        }
    });
    std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
    std::env::set_var("WAYLAND_DISPLAY", "wayland-silent");

    for _ in 0..2 {
        let started = Instant::now();
        let _ = detect_desktop_environment();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2500),
            "probe must respect its budget: {elapsed:?}"
        );
        assert_eq!(
            probe_worker_threads(),
            0,
            "timed-out worker must not accumulate"
        );
    }
}

#[test]
fn saturated_connect_queue_returns_within_probe_budget() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let path = runtime.path().join("wayland-blocked");
    let listener = UnixListener::bind(&path).expect("bind blocked endpoint");
    let accepted = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let filler_path = path.clone();
    let filler_accepted = Arc::clone(&accepted);
    let filler_stop = Arc::clone(&stop);
    let filler = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !filler_stop.load(Ordering::SeqCst) {
            match UnixStream::connect(&filler_path) {
                Ok(stream) => {
                    filler_accepted.fetch_add(1, Ordering::SeqCst);
                    held.push(stream);
                }
                Err(_) => break,
            }
        }
        drop(held);
    });
    let mut last = 0;
    let mut stable = 0;
    for _ in 0..300 {
        std::thread::sleep(Duration::from_millis(10));
        let current = accepted.load(Ordering::SeqCst);
        if current > 0 && current == last {
            stable += 1;
            if stable >= 10 {
                break;
            }
        } else {
            stable = 0;
            last = current;
        }
    }
    assert!(
        accepted.load(Ordering::SeqCst) > 0,
        "filler must fill the accept queue"
    );
    std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
    std::env::set_var("WAYLAND_DISPLAY", "wayland-blocked");

    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let started = Instant::now();
        let de = detect_desktop_environment();
        let _ = tx.send((de, started.elapsed()));
    });
    let (de, elapsed) = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("connect phase must return within the probe budget");
    assert_eq!(de, DesktopEnvironment::Unknown);
    assert!(
        elapsed < Duration::from_millis(2500),
        "connect wait exceeded probe budget: {elapsed:?}"
    );
    assert_eq!(
        probe_worker_threads(),
        0,
        "connect timeout must not leave worker threads"
    );
    worker.join().expect("probe caller");

    drop(listener);
    stop.store(true, Ordering::SeqCst);
    filler.join().expect("filler thread");
}
