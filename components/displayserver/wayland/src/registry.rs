//! wl_display 连接与 registry 初始化。
//!
//! 对应设计文档 §1 `registry.rs` / §5.2：`registry_queue_init` 建立初始
//! globals 快照；本层不消费动态 global 变化（协议热插拔极少见，T3b 事件
//! 任务如需感知可在派发线程扩展）。

use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle};

use std::time::Instant;

use crate::core_protocols::protocol_versions;
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::wayland_session;

/// registry 初始化状态：本层不消费任何协议事件。
#[derive(Debug)]
pub struct RegistryState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for RegistryState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _udata: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for RegistryState {
    fn event(
        _state: &mut Self,
        _seat: &WlSeat,
        _event: wayland_client::protocol::wl_seat::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

/// Wayland 显示服务器（**纯 Wayland core 协议通道基础**，设计文档 §5）。
///
/// 只负责 `wl_display` 连接生命周期、registry 遍历与 global 接口探测，
/// **不绑定 wlr 协议**——wlr 标准协议绑定已下移至
/// `WlrWaylandCompositor`（`components/compositor/wlr-wayland/`），各 DE
/// 私有协议属于具体合成器。不实现 `CompositorComponent`——它是
/// `WaylandCompositor`（`components/compositor/wayland-core`）系合成器的
/// 协议通道基础；窗口/工作区语义由上层合成器组件实现。
#[derive(Debug)]
pub struct WaylandDisplayServer {
    conn: Connection,
    globals: std::sync::Arc<wayland_client::globals::GlobalList>,
    /// 绑定失败的协议名 → 错误描述（doctor 报告用，§5.5 验证输出数据源）。
    bind_failures: Vec<(&'static str, String)>,
}

impl WaylandDisplayServer {
    /// 连接 `$WAYLAND_DISPLAY` 并遍历 registry 建立 globals 快照。
    ///
    /// 纯 Wayland core：只做连接管理与接口探测。wlr 标准协议与各 DE 私有
    /// 协议由上层（`WlrWaylandCompositor` / 各合成器）基于
    /// [`connection`](Self::connection) + [`globals`](Self::globals) 叠加绑定。
    /// 绑定失败不视为连接失败——`bind_failures` 始终为空，仅为 doctor
    /// 报告接口保留（纯 core 层没有可失败的协议绑定）。
    pub fn connect() -> Result<Self> {
        Self::connect_until(Instant::now() + wayland_session::ASSEMBLY_BUDGET)
    }

    /// 与 [`connect`](Self::connect) 相同，但整次建连与 registry 初始化共享截止时间。
    ///
    /// 缓存的继承连接需先通过一次有界 registry 往返验证：对端已断开时丢弃缓存并
    /// 尝试同名端点恢复，避免继续复用失效连接；socket-only 会话仍复用原连接。
    pub fn connect_until(deadline: Instant) -> Result<Self> {
        if let Some(session) = wayland_session::cached_session() {
            match Self::init_until(session.connection.clone(), deadline) {
                Ok(server) => return Ok(server),
                Err(error) => {
                    wayland_session::forget_session(&session.connection);
                    if !wayland_session::named_endpoint_available() {
                        return Err(AgentShellError::BackendUnavailable(format!(
                            "wayland inherited session unavailable: {error}"
                        )));
                    }
                }
            }
        }
        let (conn, inherited, _display) = wayland_session::connect_endpoint_within(deadline)
            .map_err(AgentShellError::BackendUnavailable)?;
        let server = Self::init_until(conn.clone(), deadline)?;
        wayland_session::remember_session(conn, std::sync::Arc::clone(&server.globals), inherited);
        Ok(server)
    }

    /// 基于既有连接初始化（测试与多会话场景用）。
    pub fn connect_with(conn: Connection) -> Result<Self> {
        Self::init_until(conn, Instant::now() + wayland_session::ASSEMBLY_BUDGET)
    }

    fn init_until(conn: Connection, deadline: Instant) -> Result<Self> {
        let budget_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        let worker_conn = conn.clone();
        let result = wayland_session::run_blocking_within(&conn, deadline, move || {
            wayland_client::globals::registry_queue_init::<RegistryState>(&worker_conn)
                .map_err(|e| format!("wayland registry init: {e}"))
                .and_then(|(globals, mut queue)| {
                    // registry 快照建立即完成——本层不绑定任何协议扩展。
                    queue
                        .roundtrip(&mut RegistryState)
                        .map_err(|e| format!("wayland roundtrip: {e}"))?;
                    Ok(globals)
                })
        });
        let globals = match result {
            Some(Ok(globals)) => globals,
            Some(Err(message)) => {
                wayland_session::forget_session(&conn);
                return Err(AgentShellError::BackendUnavailable(message));
            }
            None => {
                wayland_session::forget_session(&conn);
                return Err(AgentShellError::BackendUnavailable(format!(
                    "wayland registry init timed out after {budget_ms}ms"
                )));
            }
        };
        Ok(Self {
            conn,
            globals: std::sync::Arc::new(globals),
            bind_failures: Vec::new(),
        })
    }

    /// 底层连接句柄（子类叠加私有协议时复用同一 `wl_display`）。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// registry 全局列表（子类按接口名自行绑定 DE 私有协议）。
    pub fn globals(&self) -> &wayland_client::globals::GlobalList {
        &self.globals
    }

    /// 绑定失败明细（doctor 报告）。
    pub fn bind_failures(&self) -> &[(&'static str, String)] {
        &self.bind_failures
    }

    /// registry 中已探测到的 global 接口数（doctor 报告「globals : N」）。
    pub fn global_count(&self) -> usize {
        self.globals.contents().clone_list().len()
    }

    /// 懒绑定默认 seat（`wl_seat`，纯 core 接口；activate 等请求的参数）。
    ///
    /// seat 缺失返回 `None`：请求无 seat 无法发出，调用方降级。
    pub fn default_seat(
        &self,
        qh: &QueueHandle<impl Dispatch<WlSeat, ()> + 'static>,
    ) -> Option<WlSeat> {
        self.globals
            .bind(qh, protocol_versions::SEAT..=protocol_versions::SEAT, ())
            .ok()
    }

    /// 冲刷请求队列。
    pub fn flush(&self) -> Result<()> {
        self.conn
            .flush()
            .map_err(|e| AgentShellError::DBus(format!("wayland flush: {e}")))
    }
}

/// 快速检查某接口是否被当前 compositor 公布（子类私有协议探测复用）。
pub fn global_is_advertised(
    globals: &wayland_client::globals::GlobalList,
    interface: &str,
) -> bool {
    globals
        .contents()
        .clone_list()
        .iter()
        .any(|g| g.interface == interface)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_fails_cleanly_without_wayland_display() {
        // 无 WAYLAND_DISPLAY 的 CI/容器环境：connect 必须返回结构化错误而非 panic，
        // 且错误类别为 BackendUnavailable（降级链据此切换 X11/D-Bus 通道）。
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WAYLAND_SOCKET").is_some()
        {
            // 存在真实 display 的环境无法断言失败，跳过（本地开发机）。
            return;
        }
        let err = WaylandDisplayServer::connect().unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got: {err:?}"
        );
    }

    // ---- 伪 compositor：直接用 UnixStream::pair 实现最小 wl_display 线协议 ----
    //
    // 只处理 registry 初始化需要的三类消息：wl_display.get_registry、
    // wl_display.sync、wl_registry.bind。不发真实协议对象事件。

    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Duration;

    use wayland_client::Proxy as _;

    /// 服务端记录到的 bind 请求：(接口名, 版本, global name)。
    type Bind = (String, u32, u32);

    fn send_message(sock: &mut UnixStream, object_id: u32, opcode: u16, payload: &[u8]) {
        let size = 8 + payload.len();
        let mut msg = Vec::with_capacity(size);
        msg.extend_from_slice(&object_id.to_ne_bytes());
        msg.extend_from_slice(&(((size as u32) << 16) | u32::from(opcode)).to_ne_bytes());
        msg.extend_from_slice(payload);
        sock.write_all(&msg).expect("write wayland message");
    }

    fn send_global(
        sock: &mut UnixStream,
        registry_id: u32,
        (name, interface, version): (u32, &str, u32),
    ) {
        let mut payload = Vec::new();
        payload.extend_from_slice(&name.to_ne_bytes());
        let bytes = interface.as_bytes();
        payload.extend_from_slice(&((bytes.len() as u32) + 1).to_ne_bytes());
        payload.extend_from_slice(bytes);
        payload.push(0);
        while payload.len() % 4 != 0 {
            payload.push(0);
        }
        payload.extend_from_slice(&version.to_ne_bytes());
        send_message(sock, registry_id, 0, &payload);
    }

    fn send_done(sock: &mut UnixStream, callback_id: u32) {
        send_message(sock, callback_id, 0, &0u32.to_ne_bytes());
    }

    fn read_string(payload: &[u8]) -> (String, &[u8]) {
        let len = u32::from_ne_bytes(payload[0..4].try_into().unwrap()) as usize;
        let bytes = &payload[4..4 + len.saturating_sub(1)];
        let padded = (len + 3) & !3;
        (
            String::from_utf8_lossy(bytes).into_owned(),
            &payload[4 + padded..],
        )
    }

    /// 扮演 wl_display：回 global 列表与 sync done，并记录 bind 请求。
    fn serve(mut sock: UnixStream, globals: Vec<(u32, &'static str, u32)>) -> Vec<Bind> {
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        let mut binds = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = match sock.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => panic!("fake compositor read: {e}"),
            };
            buf.extend_from_slice(&chunk[..n]);
            loop {
                if buf.len() < 8 {
                    break;
                }
                let object_id = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
                let word = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if size < 8 || buf.len() < size {
                    break;
                }
                let payload = buf[8..size].to_vec();
                buf.drain(..size);
                match (object_id, opcode) {
                    // wl_display.get_registry(new_id)
                    (1, 1) => {
                        let registry_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                        for global in &globals {
                            send_global(&mut sock, registry_id, *global);
                        }
                    }
                    // wl_display.sync(new_id)
                    (1, 0) => {
                        let callback_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                        send_done(&mut sock, callback_id);
                    }
                    // wl_registry.bind(name, interface, version, new_id)
                    (_, 0) => {
                        let name = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                        let (interface, rest) = read_string(&payload[4..]);
                        let version = u32::from_ne_bytes(rest[0..4].try_into().unwrap());
                        binds.push((interface, version, name));
                    }
                    _ => {}
                }
            }
        }
        binds
    }

    fn connect_fake(
        globals: Vec<(u32, &'static str, u32)>,
    ) -> (WaylandDisplayServer, thread::JoinHandle<Vec<Bind>>) {
        let (client, server) = UnixStream::pair().expect("socketpair");
        let handle = thread::spawn(move || serve(server, globals));
        let conn = Connection::from_socket(client).expect("wrap socket");
        let display = WaylandDisplayServer::connect_with(conn).expect("registry init");
        (display, handle)
    }

    #[test]
    fn registry_snapshot_lists_globals_and_seat_binds_at_core_version() {
        let (display, handle) = connect_fake(vec![
            (1, "wl_compositor", 6),
            (2, "wl_seat", 9),
            (3, "wl_output", 4),
        ]);
        assert_eq!(display.global_count(), 3);
        assert!(global_is_advertised(display.globals(), "wl_compositor"));
        assert!(global_is_advertised(display.globals(), "wl_seat"));
        assert!(!global_is_advertised(display.globals(), "wl_shm"));
        assert!(display.bind_failures().is_empty());

        let qh = display
            .connection()
            .new_event_queue::<RegistryState>()
            .handle();
        let seat = display.default_seat(&qh).expect("advertised wl_seat binds");
        // 请求版本是 min(核心最低版本 1, 公布版本 9)，不是公布版本。
        assert_eq!(seat.version(), protocol_versions::SEAT);
        display.flush().expect("flush bind request");
        drop(seat);
        drop(qh);
        drop(display);

        let binds = handle.join().expect("fake compositor thread");
        assert_eq!(binds, vec![("wl_seat".to_string(), 1, 2)]);
    }

    #[test]
    fn default_seat_is_absent_when_seat_global_is_not_advertised() {
        let (display, handle) = connect_fake(vec![(1, "wl_compositor", 4)]);
        assert_eq!(display.global_count(), 1);
        assert!(global_is_advertised(display.globals(), "wl_compositor"));
        assert!(!global_is_advertised(display.globals(), "wl_seat"));

        let qh = display
            .connection()
            .new_event_queue::<RegistryState>()
            .handle();
        assert!(display.default_seat(&qh).is_none());
        drop(qh);
        drop(display);
        assert!(handle.join().expect("fake compositor thread").is_empty());
    }

    #[test]
    fn seat_advertised_below_core_minimum_version_is_not_bound() {
        let (display, handle) = connect_fake(vec![(7, "wl_seat", 0)]);
        assert!(global_is_advertised(display.globals(), "wl_seat"));

        let qh = display
            .connection()
            .new_event_queue::<RegistryState>()
            .handle();
        assert!(
            display.default_seat(&qh).is_none(),
            "version 0 is below the core minimum"
        );
        drop(qh);
        drop(display);
        assert!(handle.join().expect("fake compositor thread").is_empty());
    }

    #[test]
    fn connect_with_closed_peer_reports_backend_unavailable() {
        let (client, server) = UnixStream::pair().expect("socketpair");
        drop(server);
        let conn = Connection::from_socket(client).expect("wrap socket");
        let err = WaylandDisplayServer::connect_with(conn).unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got {err:?}"
        );
        assert!(err.to_string().contains("wayland"), "got {err}");
    }
}
