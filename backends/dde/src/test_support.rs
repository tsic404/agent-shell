//! 测试专用设施：独立私有 D-Bus session bus 与最小 Wayland 假服务端。
//!
//! 生产代码无任何引用；仅 `#[cfg(test)]` 编译。私有总线避免依赖（或污染）
//! 测试机的真实 session/system bus；假 Wayland 服务端让 Treeland 协议绑定
//! 路径无需真实合成器即可覆盖。

#![cfg(test)]

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::process::Stdio;

use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// 独立私有 session bus（`dbus-daemon --session --print-address`）。
pub struct TestBus {
    pub addr: String,
    child: std::process::Child,
}

impl TestBus {
    pub async fn start() -> Self {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for DDE tests");
        let stdout = child.stdout.take().expect("piped stdout");
        let addr = read_address_line(stdout);
        assert!(
            addr.starts_with("unix:"),
            "dbus-daemon printed unexpected address: {addr:?}"
        );
        Self { addr, child }
    }

    pub async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.addr.as_str())
            .expect("dbus-daemon address must parse")
            .build()
            .await
            .expect("connect to private session bus")
    }

    /// 在私有总线上注册一个接口对象并申请 well-known 名（服务端连接）。
    pub async fn serve<I>(&self, name: &str, path: &str, iface: I) -> zbus::Connection
    where
        I: zbus::object_server::Interface + 'static,
    {
        let conn = self.connect().await;
        conn.object_server()
            .at(path, iface)
            .await
            .expect("register interface on private bus");
        claim_name(&conn, name).await;
        conn
    }
}

/// 在既有连接上申请 well-known 名。
pub async fn claim_name(conn: &zbus::Connection, name: &str) {
    use zbus::names::WellKnownName;
    let parsed = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
    conn.request_name(parsed)
        .await
        .unwrap_or_else(|e| panic!("claim {name}: {e}"));
}

impl Drop for TestBus {
    fn drop(&mut self) {
        // SIGTERM（非 SIGKILL）让 dbus-daemon 走正常退出路径并 unlink 其
        // /tmp/dbus-* socket，避免 stale 文件累积。
        // SAFETY: `child.id()` 是存活的子进程 PID，发 SIGTERM 无内存安全风险。
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

/// 逐字节读地址行（`--print-address=1` 恰好一行）。
fn read_address_line(stdout: std::process::ChildStdout) -> String {
    let mut reader = std::io::BufReader::new(stdout);
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0u8; 1];
        match reader.read_exact(&mut buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => panic!("read dbus-daemon address: {e}"),
        }
        bytes.push(buf[0]);
        if buf[0] == b'\n' {
            break;
        }
    }
    let line = String::from_utf8(bytes).expect("dbus-daemon address must be UTF-8");
    assert!(!line.is_empty(), "dbus-daemon printed no address line");
    line.trim_end_matches('\n').to_string()
}

/// 启动假 Wayland 服务端并完成 `WaylandDisplayServer` 初始化。
///
/// 广播的 globals 由调用方给定（接口名 + 公布版本）；其余请求（bind、
/// 各协议方法）一律忽略——客户端只关心 bind 是否成功与 roundtrip 是否
/// 收到 `wl_callback.done`。服务端线程随连接关闭自行退出。
///
/// `globals` 的版本号可为 0：客户端按 `1..=N` 绑定时会得到 BindError，
/// 用于覆盖「协议未公布可用版本」的回退分支。
pub fn fake_wayland(globals: Vec<(&'static str, u32)>) -> WaylandDisplayServer {
    let (client, server) = UnixStream::pair().expect("wayland socketpair");
    std::thread::spawn(move || serve_wayland(server, globals));
    let conn = wayland_client::Connection::from_socket(client)
        .expect("wayland client connection from socketpair");
    WaylandDisplayServer::connect_with(conn).expect("registry init on fake wayland display")
}

fn serve_wayland(mut sock: UnixStream, globals: Vec<(&'static str, u32)>) {
    let mut registry_id: Option<u32> = None;
    loop {
        let Some((object, opcode, body)) = read_wire_message(&mut sock) else {
            return;
        };
        match (object, opcode) {
            // wl_display.sync(new_id) → wl_callback.done(serial)
            (1, 0) => {
                let Some(id) = read_u32(&body, 0) else { return };
                write_wire_message(&mut sock, id, 0, &0u32.to_ne_bytes());
            }
            // wl_display.get_registry(new_id) → N × wl_registry.global
            (1, 1) => {
                let Some(id) = read_u32(&body, 0) else { return };
                registry_id = Some(id);
                for (index, (iface, version)) in globals.iter().enumerate() {
                    let mut payload = Vec::new();
                    payload.extend_from_slice(&(index as u32 + 1).to_ne_bytes());
                    put_wire_string(&mut payload, iface);
                    payload.extend_from_slice(&version.to_ne_bytes());
                    write_wire_message(&mut sock, id, 0, &payload);
                }
            }
            // wl_registry.bind / destroy：无应答。
            (object, _) if Some(object) == registry_id => {}
            _ => {}
        }
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_exact_or_eof(sock: &mut UnixStream, buf: &mut [u8]) -> bool {
    let mut read = 0;
    while read < buf.len() {
        match sock.read(&mut buf[read..]) {
            Ok(0) => return false,
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    true
}

/// 读一条 Wayland wire 消息：头 8 字节（object u32 / size u16 / opcode u16）。
fn read_wire_message(sock: &mut UnixStream) -> Option<(u32, u16, Vec<u8>)> {
    let mut header = [0u8; 8];
    if !read_exact_or_eof(sock, &mut header) {
        return None;
    }
    // wire 头第二个 u32 = `(size << 16) | opcode`（wayland-backend rs/wire.rs）：
    // 小端下 opcode 位于 4..6、size 位于 6..8。
    let object = u32::from_ne_bytes(header[0..4].try_into().expect("object id bytes"));
    let opcode = u16::from_ne_bytes(header[4..6].try_into().expect("opcode bytes"));
    let size = u16::from_ne_bytes(header[6..8].try_into().expect("size bytes")) as usize;
    if size < 8 {
        return None;
    }
    let mut body = vec![0u8; size - 8];
    if !body.is_empty() && !read_exact_or_eof(sock, &mut body) {
        return None;
    }
    Some((object, opcode, body))
}

fn write_wire_message(sock: &mut UnixStream, object: u32, opcode: u16, body: &[u8]) {
    let mut msg = Vec::with_capacity(8 + body.len());
    msg.extend_from_slice(&object.to_ne_bytes());
    msg.extend_from_slice(&((((8 + body.len()) as u32) << 16) | u32::from(opcode)).to_ne_bytes());
    msg.extend_from_slice(body);
    // 忽略写错误：客户端断开后服务端线程自然退出。
    let _ = sock.write_all(&msg);
}

fn put_wire_string(buf: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    buf.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
    buf.extend_from_slice(bytes);
    buf.push(0);
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}
