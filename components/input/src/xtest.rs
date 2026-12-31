//! XTest 后端（设计文档 §12.1「X11 原生」行、§6.3）。
//!
//! 仅原生 X11 会话可用（XWayland 下 XTest 被合成器禁用，探测即失败）。
//! 通过 x11rb 直连 `$DISPLAY`，注入走 `xtest_fake_input`；键码为 Xorg
//! 默认 keymap（PC/AT evdev+8）。构造失败（无 DISPLAY / 连接拒绝 /
//! 扩展不可用）由 dispatcher 跳过该候选。

use std::sync::Arc;

use x11rb::connection::Connection as _;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{Key, KeyCombo, KeyName, MouseButton};
use async_trait::async_trait;
use tokio::sync::Mutex;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::dispatcher::InputService;
use super::keymap::LETTER_EVDEV;

/// XTest 注入后端：持有独立 X11 连接。
pub struct XTestInput {
    conn: Arc<RustConnection>,
    root: Window,
    /// 扩展版本协商结果（构造时探测）。
    available: bool,
    /// 串行化注入：fake_input 是异步请求 + flush，多线程交错会打乱
    /// press/release 次序。异步 Mutex 保证一个组合的完整序列原子提交
    /// （guard 持有跨 .await，故用 tokio 锁而非 std/parking_lot）。
    inject_lock: Mutex<()>,
}

impl XTestInput {
    /// 连接 `$DISPLAY` 并探测 XTest 扩展；任一步失败返回 `Err`，
    /// dispatcher 不压入该候选。
    pub fn new() -> Result<Self> {
        Self::connect(None)
    }

    /// 连接指定 display（`None` 取 `$DISPLAY`）并执行同一探测。
    ///
    /// 显式 display 参数让测试不依赖宿主环境变量也能走到连接失败分支。
    fn connect(display: Option<&str>) -> Result<Self> {
        let (conn, screen_index) = RustConnection::connect(display)
            .map_err(|e| AgentShellError::BackendUnavailable(format!("x11 connect: {e}")))?;
        let setup = conn.setup();
        let screen = setup.roots.get(screen_index).ok_or_else(|| {
            AgentShellError::BackendUnavailable("x11: screen index out of range".into())
        })?;
        let root = screen.root;
        let available = conn
            .xtest_get_version(2, 2)
            .map(|c| c.reply().is_ok())
            .unwrap_or(false);
        if !available {
            return Err(AgentShellError::BackendUnavailable(
                "XTest extension unavailable (XWayland or missing extension)".into(),
            ));
        }
        Ok(Self {
            conn: Arc::new(conn),
            root,
            available,
            inject_lock: Mutex::new(()),
        })
    }

    fn require_xtest(&self) -> Result<()> {
        if self.available {
            Ok(())
        } else {
            Err(AgentShellError::BackendUnavailable(
                "XTest extension unavailable".into(),
            ))
        }
    }

    /// 在阻塞线程池上执行同步 x11rb I/O，避免长 `type_text` 饿死 tokio
    /// worker（事件订阅等并发任务）——见 §19 审查项：XTest 是同步协议。
    async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&RustConnection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || f(&conn))
            .await
            .map_err(|e| AgentShellError::Input(format!("x11 blocking task join: {e}")))?
    }

    async fn fake_key(&self, keycode: u8, is_press: bool) -> Result<()> {
        let type_ = if is_press {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        let root = self.root;
        self.with_conn(move |conn| {
            conn.xtest_fake_input(type_, keycode, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .map_err(xerr)?;
            conn.flush().map_err(xerr)
        })
        .await
    }

    async fn fake_button(&self, button: u8, is_press: bool) -> Result<()> {
        let type_ = if is_press {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        let root = self.root;
        self.with_conn(move |conn| {
            conn.xtest_fake_input(type_, button, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .map_err(xerr)?;
            conn.flush().map_err(xerr)
        })
        .await
    }

    /// 键码序列注入：修饰键 → 实体键按下，整体逆序释放；临时 shift 补齐。
    async fn send_sequence(&self, combo: &KeyCombo) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        let mut seq: Vec<(u8, bool)> = Vec::new(); // (keycode, is_temp_shift)

        if combo.modifiers.ctrl {
            seq.push((37, false)); // Left Control = evdev 29 + 8
        }
        if combo.modifiers.alt {
            seq.push((64, false)); // Left Alt = evdev 56 + 8
        }
        if combo.modifiers.shift {
            seq.push((50, false)); // Left Shift = evdev 42 + 8
        }
        if combo.modifiers.meta {
            seq.push((133, false)); // Left Super = evdev 125 + 8
        }
        for key in &combo.keys {
            match key {
                Key::Named(n) => {
                    let code = named_keycode(*n).ok_or_else(|| {
                        AgentShellError::Input(format!("no keycode mapped for {n:?}"))
                    })?;
                    seq.push((code, false));
                }
                Key::Char(c) => {
                    let (code, shift) = char_keycode(*c).ok_or_else(|| {
                        AgentShellError::Input(format!("cannot inject character {c:?}"))
                    })?;
                    if shift && !combo.modifiers.shift {
                        seq.push((50, true)); // 临时 shift：释放时最先弹起
                    }
                    seq.push((code, false));
                }
            }
        }

        for (code, _) in &seq {
            self.fake_key(*code, true).await?;
        }
        // 逆序释放；临时 shift 在其实体键之后弹起（逆序自然满足）。
        for (code, _) in seq.iter().rev() {
            self.fake_key(*code, false).await?;
        }
        Ok(())
    }

    /// 单字符键入：press/release 一对，含临时 shift。
    async fn type_char(&self, c: char) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        let (code, shift) = char_keycode(c)
            .ok_or_else(|| AgentShellError::Input(format!("cannot type character {c:?}")))?;
        if shift {
            self.fake_key(50, true).await?;
        }
        self.fake_key(code, true).await?;
        self.fake_key(code, false).await?;
        if shift {
            self.fake_key(50, false).await?;
        }
        Ok(())
    }

    /// 鼠标按键编号（X11 协议按钮序号）。
    fn mouse_button(b: MouseButton) -> u8 {
        match b {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        }
    }

    async fn click_at(&self, button: u8) -> Result<()> {
        let _guard = self.inject_lock.lock().await;
        self.fake_button(button, true).await?;
        self.fake_button(button, false).await
    }
}

/// 命名键 → Xorg 默认 keymap 键码（PC/AT evdev+8）。
fn named_keycode(name: KeyName) -> Option<u8> {
    use KeyName::*;
    Some(match name {
        Return => 36,
        Escape => 9,
        BackSpace => 22,
        Tab => 23,
        Space => 65,
        Left => 113,
        Right => 114,
        Up => 111,
        Down => 116,
        Home => 110,
        End => 115,
        PageUp => 112,
        PageDown => 117,
        Insert => 118,
        Delete => 119,
        Menu => 135,
        F1 => 67,
        F2 => 68,
        F3 => 69,
        F4 => 70,
        F5 => 71,
        F6 => 72,
        F7 => 73,
        F8 => 74,
        F9 => 75,
        F10 => 76,
        F11 => 95,
        F12 => 96,
    })
}

/// 单字符 → (键码, 是否需要 shift)，US QWERTY 常见字符。
fn char_keycode(c: char) -> Option<(u8, bool)> {
    // Shift 符号先折回其底键（US QWERTY），再查键码。
    let base = match c {
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        '_' => '-',
        '+' => '=',
        '{' => '[',
        '}' => ']',
        '|' => '\\',
        ':' => ';',
        '"' => '\'',
        '<' => ',',
        '>' => '.',
        '?' => '/',
        '~' => '`',
        other => other,
    };
    let folded = match c {
        '!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(' | ')' | '_' | '+' | '{' | '}' | '|'
        | ':' | '"' | '<' | '>' | '?' | '~' => base,
        other => other,
    };
    let lower = folded.to_ascii_lowercase();
    let code: u8 = match lower {
        // X11 键码 = evdev + 8；字母按物理键位编号，不能按字母顺序递增。
        'a'..='z' => (LETTER_EVDEV[(lower as u8 - b'a') as usize] + 8) as u8,
        '1'..='9' => 10 + (lower as u8 - b'1'), // 1=10..9=18
        '0' => 19,
        ' ' => 65,
        '.' => 60,
        ',' => 59,
        '/' => 61,
        ';' => 47,
        '\'' => 48,
        '[' => 34,
        ']' => 35,
        '\\' => 51,
        '`' => 49,
        '-' => 20,
        '=' => 21,
        _ => return None,
    };
    let shifted = c.is_ascii_uppercase()
        || matches!(
            c,
            '!' | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '('
                | ')'
                | '_'
                | '+'
                | '{'
                | '}'
                | '|'
                | ':'
                | '"'
                | '<'
                | '>'
                | '?'
                | '~'
        );
    Some((code, shifted))
}

fn xerr(e: x11rb::errors::ConnectionError) -> AgentShellError {
    AgentShellError::Input(format!("x11 request: {e}"))
}

#[async_trait]
impl InputService for XTestInput {
    fn name(&self) -> &'static str {
        "xtest"
    }

    async fn is_available(&self) -> bool {
        self.available
    }

    async fn send_key(&self, combo: &KeyCombo) -> Result<()> {
        self.require_xtest()?;
        self.send_sequence(combo).await
    }

    async fn type_text(&self, text: &str, delay_ms: u32) -> Result<()> {
        self.require_xtest()?;
        for c in text.chars() {
            self.type_char(c).await?;
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
            }
        }
        self.with_conn(|conn| conn.flush().map_err(xerr)).await
    }

    async fn mouse_move(&self, x: i32, y: i32) -> Result<()> {
        self.require_xtest()?;
        let _guard = self.inject_lock.lock().await;
        let (x, y) = (i16::try_from(x), i16::try_from(y));
        let (x, y) = match (x, y) {
            (Ok(x), Ok(y)) => (x, y),
            _ => {
                return Err(AgentShellError::Input(format!(
                    "mouse_move coordinates out of i16 range: ({x:?}, {y:?})"
                )))
            }
        };
        let root = self.root;
        self.with_conn(move |conn| {
            conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, root, x, y, 0)
                .map_err(xerr)?;
            conn.flush().map_err(xerr)
        })
        .await
    }

    async fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.require_xtest()?;
        self.click_at(Self::mouse_button(button)).await
    }

    async fn mouse_scroll(&self, dx: i32, dy: i32) -> Result<()> {
        self.require_xtest()?;
        // dy>0 向下（button 5）、dy<0 向上（4）；dx 同理走 7/6。
        let steps_v = dy.unsigned_abs();
        let steps_h = dx.unsigned_abs();
        let v_btn: u8 = if dy > 0 { 5 } else { 4 };
        let h_btn: u8 = if dx > 0 { 7 } else { 6 };
        // V/H 轴独立循环：max 合并会让短轴多点击 |Δsteps| 格。
        for _ in 0..steps_v {
            self.click_at(v_btn).await?;
        }
        for _ in 0..steps_h {
            self.click_at(h_btn).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::connection::RequestConnection as _;

    #[test]
    fn keycodes_match_pc_at_evdev_plus_8() {
        assert_eq!(named_keycode(KeyName::Return), Some(36));
        assert_eq!(named_keycode(KeyName::Escape), Some(9));
        assert_eq!(char_keycode('a'), Some((38, false)));
        assert_eq!(char_keycode('b'), Some((56, false)));
        assert_eq!(char_keycode('c'), Some((54, false)));
        assert_eq!(char_keycode('z'), Some((52, false)));
        assert_eq!(char_keycode('A'), Some((38, true)));
        assert_eq!(char_keycode('1'), Some((10, false)));
        assert_eq!(char_keycode('!'), Some((10, true)));
        assert_eq!(char_keycode('\n'), None); // 文本路径不处理换行 → 明确报错
    }

    #[test]
    fn mouse_button_numbers_match_x_protocol() {
        assert_eq!(XTestInput::mouse_button(MouseButton::Left), 1);
        assert_eq!(XTestInput::mouse_button(MouseButton::Middle), 2);
        assert_eq!(XTestInput::mouse_button(MouseButton::Right), 3);
        assert_eq!(XTestInput::mouse_button(MouseButton::Back), 8);
        assert_eq!(XTestInput::mouse_button(MouseButton::Forward), 9);
    }

    /// 不可达显示：构造必须返回可归因的 `BackendUnavailable`，不得 panic。
    ///
    /// 显式 display 参数让负例与宿主 `$DISPLAY` 无关——headless 与桌面会话
    /// 得到同一结论，不是「环境缺失时零断言通过」。
    #[test]
    fn construction_fails_cleanly_on_unreachable_display() {
        let Err(err) = XTestInput::connect(Some(":999")) else {
            panic!("unreachable display must not construct");
        };
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got: {err:?}"
        );
    }

    /// CI 的 Xvfb 步骤以本变量声明「`$DISPLAY` 必为带 XTEST 扩展的 X server」。
    const LIVE_X11_ENV: &str = "AGENT_SHELL_LIVE_X11";

    /// CI 的不广告 XTEST 步骤以本变量声明「`$DISPLAY` 可连接但不广告 XTEST」。
    const NO_XTEST_ENV: &str = "AGENT_SHELL_X11_NO_XTEST";

    /// 构造门控必须与服务端 XTEST 扩展广告一致（§12.1 X11 行、C-054）。
    ///
    /// 无 `DISPLAY`：断言可归因的构造失败（默认 CI 的 headless 面）。
    /// 有 `DISPLAY`：独立连接读扩展表作对照，断言构造成功 ⇔ 服务端广告
    /// XTEST。Xvfb 面（置位 `AGENT_SHELL_LIVE_X11`）要求广告且构造成功；
    /// 不广告 XTEST 面（置位 `AGENT_SHELL_X11_NO_XTEST`）要求不广告且构造以
    /// `BackendUnavailable` 失败——跳过探测（可用恒真）只在该面暴露。
    #[tokio::test]
    async fn construction_gate_matches_server_xtest_advertisement() {
        let live_required = std::env::var_os(LIVE_X11_ENV).is_some();
        let no_xtest_required = std::env::var_os(NO_XTEST_ENV).is_some();
        if std::env::var_os("DISPLAY").is_none() {
            let Err(err) = XTestInput::new() else {
                panic!("connect(None) must fail without DISPLAY");
            };
            assert!(
                matches!(err, AgentShellError::BackendUnavailable(_)),
                "got: {err:?}"
            );
            assert!(
                !live_required,
                "{LIVE_X11_ENV} 已置位但 DISPLAY 未设置：Xvfb 夹具未生效"
            );
            assert!(
                !no_xtest_required,
                "{NO_XTEST_ENV} 已置位但 DISPLAY 未设置：不广告 XTEST 的夹具未生效"
            );
            return;
        }

        let conn = match RustConnection::connect(None) {
            Ok((conn, _)) => conn,
            Err(e) => {
                // `$DISPLAY` 指向不可达套接字：构造同样必须失败且可归因。
                let Err(err) = XTestInput::new() else {
                    panic!("unreachable DISPLAY must not construct");
                };
                assert!(
                    matches!(err, AgentShellError::BackendUnavailable(_)),
                    "got: {err:?}"
                );
                assert!(
                    !live_required,
                    "{LIVE_X11_ENV} 已置位但 DISPLAY 不可连接：{e:?}"
                );
                assert!(
                    !no_xtest_required,
                    "{NO_XTEST_ENV} 已置位但 DISPLAY 不可连接：{e:?}"
                );
                return;
            }
        };
        let advertised = conn
            .extension_information(x11rb::protocol::xtest::X11_EXTENSION_NAME)
            .expect("查询扩展表需要可用连接")
            .is_some();
        if live_required {
            assert!(advertised, "Xvfb 夹具必须广告 XTEST 扩展");
        }
        if no_xtest_required {
            assert!(
                !advertised,
                "{NO_XTEST_ENV} 已置位但服务端仍广告 XTEST：不广告 XTEST 的夹具未生效"
            );
        }
        match XTestInput::new() {
            Ok(xt) => {
                assert!(advertised, "构造成功但服务端未广告 XTEST 扩展");
                assert!(xt.is_available().await, "构造成功后 is_available 必须为真");
            }
            Err(AgentShellError::BackendUnavailable(_)) => {
                assert!(!advertised, "服务端广告 XTEST 时构造不得报告不可用");
            }
            Err(other) => panic!("构造失败必须可归因（BackendUnavailable），got: {other:?}"),
        }
    }

    // ---- 假 X11 服务端 -------------------------------------------------------
    //
    // 只实现 XTest 后端用到的握手/扩展查询/注入请求，让构造门控、键码序列与
    // 错误映射在无 X server（无 `$DISPLAY`）的机器上可确定断言。

    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::Mutex as StdMutex;
    use x11rb::protocol::xproto::{Screen, Setup};
    use x11rb::x11_utils::Serialize as _;

    #[derive(Clone, Debug, PartialEq)]
    enum XEvent {
        Key(u8, bool),
        Button(u8, bool),
        Motion(i16, i16),
    }

    type XEvents = Arc<StdMutex<Vec<XEvent>>>;

    /// x11rb 只把 `:N` 显示号解析到 `/tmp/.X11-unix/XN`，故夹具在该目录
    /// 下用互不冲突的显示号绑定假 server（无需真实 X server / Xvfb）。
    static NEXT_DISPLAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(400);

    struct FakeXServer {
        path: std::path::PathBuf,
        display: String,
        events: XEvents,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for FakeXServer {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl FakeXServer {
        fn start(advertise_xtest: bool, close_after_version: bool) -> Self {
            let socket_dir = std::path::Path::new("/tmp/.X11-unix");
            if !socket_dir.is_dir() {
                std::fs::create_dir_all(socket_dir)
                    .expect("create /tmp/.X11-unix for fake X sockets");
            }
            let events: XEvents = Arc::new(StdMutex::new(Vec::new()));
            loop {
                let display = NEXT_DISPLAY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let path = socket_dir.join(format!("X{display}"));
                if path.exists() {
                    continue;
                }
                let Ok(listener) = UnixListener::bind(&path) else {
                    continue;
                };
                let thread_events = Arc::clone(&events);
                let handle = std::thread::spawn(move || {
                    run_fake_x_server(
                        listener,
                        advertise_xtest,
                        close_after_version,
                        thread_events,
                    )
                });
                return Self {
                    path,
                    display: format!(":{display}"),
                    events,
                    handle: Some(handle),
                };
            }
        }

        fn display(&self) -> String {
            self.display.clone()
        }

        fn connect(&self) -> Result<XTestInput> {
            XTestInput::connect(Some(&self.display()))
        }
    }

    fn fake_x_setup() -> Setup {
        Setup {
            status: 1,
            protocol_major_version: 11,
            protocol_minor_version: 0,
            length: 0,
            release_number: 1,
            resource_id_base: 0x0040_0000,
            resource_id_mask: 0x003f_ffff,
            motion_buffer_size: 0,
            maximum_request_length: 0xffff,
            image_byte_order: 0u8.into(),
            bitmap_format_bit_order: 0u8.into(),
            bitmap_format_scanline_unit: 32,
            bitmap_format_scanline_pad: 32,
            min_keycode: 8,
            max_keycode: 255,
            vendor: b"agent-shell-test".to_vec(),
            pixmap_formats: Vec::new(),
            roots: vec![Screen {
                root: 0x1234,
                default_colormap: 0,
                white_pixel: 0x00ff_ffff,
                black_pixel: 0,
                current_input_masks: 0u32.into(),
                width_in_pixels: 1920,
                height_in_pixels: 1080,
                width_in_millimeters: 500,
                height_in_millimeters: 280,
                min_installed_maps: 1,
                max_installed_maps: 1,
                root_visual: 0,
                backing_stores: 0u8.into(),
                save_unders: false,
                root_depth: 24,
                allowed_depths: Vec::new(),
            }],
        }
    }

    fn write_x_reply(stream: &mut std::os::unix::net::UnixStream, reply: &[u8]) {
        let _ = stream.write_all(reply);
    }

    fn run_fake_x_server(
        listener: UnixListener,
        advertise_xtest: bool,
        close_after_version: bool,
        events: XEvents,
    ) {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };

        // X11 setup 请求：12 字节头 + 认证名/数据（各补齐到 4 字节）。
        let mut header = [0u8; 12];
        if stream.read_exact(&mut header).is_err() {
            return;
        }
        let name_len = u16::from_ne_bytes([header[6], header[7]]) as usize;
        let data_len = u16::from_ne_bytes([header[8], header[9]]) as usize;
        let padded = |n: usize| n + (4 - n % 4) % 4;
        let mut auth = vec![0u8; padded(name_len) + padded(data_len)];
        if stream.read_exact(&mut auth).is_err() {
            return;
        }
        let mut setup = fake_x_setup().serialize();
        let length = ((setup.len() - 8) / 4) as u16;
        setup[6..8].copy_from_slice(&length.to_ne_bytes());
        write_x_reply(&mut stream, &setup);

        let mut sequence: u16 = 0;
        loop {
            let mut head = [0u8; 4];
            if stream.read_exact(&mut head).is_err() {
                return;
            }
            let opcode = head[0];
            let minor = head[1];
            let request_len = u16::from_ne_bytes([head[2], head[3]]) as usize * 4;
            let mut body = vec![0u8; request_len.saturating_sub(4)];
            if stream.read_exact(&mut body).is_err() {
                return;
            }
            sequence = sequence.wrapping_add(1);
            match opcode {
                // QueryExtension：按夹具决定是否广告 XTEST。
                98 => {
                    let name_len = u16::from_ne_bytes([body[0], body[1]]) as usize;
                    let name = &body[4..4 + name_len];
                    let present = advertise_xtest && name == b"XTEST";
                    let mut reply = [0u8; 32];
                    reply[0] = 1;
                    reply[2..4].copy_from_slice(&sequence.to_ne_bytes());
                    reply[8] = u8::from(present);
                    reply[9] = 200; // XTEST major opcode
                    write_x_reply(&mut stream, &reply);
                }
                // XTEST 扩展请求（major opcode 由 QueryExtension 回复给出）。
                200 => match minor {
                    0 => {
                        let mut reply = [0u8; 32];
                        reply[0] = 1;
                        reply[1] = 2; // major_version
                        reply[2..4].copy_from_slice(&sequence.to_ne_bytes());
                        reply[8..10].copy_from_slice(&2u16.to_ne_bytes());
                        write_x_reply(&mut stream, &reply);
                        if close_after_version {
                            // 给客户端留出读取协商应答的时间，随后关闭连接，
                            // 使下一次注入的 flush 得到可归因的 x11 错误。
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            return;
                        }
                    }
                    // FakeInput：记录键/按钮/移动事件，不回包。
                    2 => {
                        let event_type = body[0];
                        let detail = body[1];
                        let x = i16::from_ne_bytes([body[20], body[21]]);
                        let y = i16::from_ne_bytes([body[22], body[23]]);
                        let event = match event_type {
                            2 | 3 => Some(XEvent::Key(detail, event_type == 2)),
                            4 | 5 => Some(XEvent::Button(detail, event_type == 4)),
                            6 => Some(XEvent::Motion(x, y)),
                            _ => None,
                        };
                        if let Some(event) = event {
                            events.lock().expect("x events").push(event);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    async fn wait_x_events(events: &XEvents, count: usize) -> Vec<XEvent> {
        for _ in 0..200 {
            {
                let guard = events.lock().expect("x events");
                if guard.len() >= count {
                    return guard.clone();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!(
            "timed out waiting for fake X events: {:?}",
            events.lock().expect("x events")
        );
    }

    #[tokio::test]
    async fn connects_to_server_advertising_xtest() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X advertises XTEST");
        assert!(xt.is_available().await);
        assert!(xt.require_xtest().is_ok());
    }

    #[tokio::test]
    async fn construction_fails_when_server_does_not_advertise_xtest() {
        let server = FakeXServer::start(false, false);
        match server.connect() {
            Ok(_) => panic!("missing XTEST extension must not construct"),
            Err(err) => assert!(
                matches!(&err, AgentShellError::BackendUnavailable(m)
                    if m.contains("XTest extension unavailable")),
                "got: {err:?}"
            ),
        }
    }

    #[tokio::test]
    async fn send_key_emits_modifier_press_and_reverse_release() {
        use agent_shell_core::types::{Key, KeyCombo, ModifierMask};
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        let combo = KeyCombo {
            keys: vec![Key::Char('A')],
            modifiers: ModifierMask::CTRL,
        };
        xt.send_key(&combo).await.expect("inject ctrl+A");
        let events = wait_x_events(&server.events, 6).await;
        assert_eq!(
            events,
            vec![
                XEvent::Key(37, true), // Left Control
                XEvent::Key(50, true), // temporary shift
                XEvent::Key(38, true), // 'a'
                XEvent::Key(38, false),
                XEvent::Key(50, false),
                XEvent::Key(37, false),
            ]
        );
    }

    #[tokio::test]
    async fn type_text_injects_shifted_symbols() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        xt.type_text("a!", 0).await.expect("type two characters");
        let events = wait_x_events(&server.events, 6).await;
        assert_eq!(
            events,
            vec![
                XEvent::Key(38, true),
                XEvent::Key(38, false),
                XEvent::Key(50, true),
                XEvent::Key(10, true), // '1'
                XEvent::Key(10, false),
                XEvent::Key(50, false),
            ]
        );
    }

    #[tokio::test]
    async fn type_text_emits_us_keycodes_for_every_letter() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        xt.type_text("abcdefghijklmnopqrstuvwxyz", 0)
            .await
            .expect("type lowercase alphabet");
        let keycodes = [
            38, 56, 54, 40, 26, 41, 42, 43, 31, 44, 45, 46, 58, 57, 32, 33, 24, 27, 39, 28, 30, 55,
            25, 53, 29, 52,
        ];
        let mut expected = Vec::with_capacity(keycodes.len() * 2);
        for code in keycodes {
            expected.push(XEvent::Key(code, true));
            expected.push(XEvent::Key(code, false));
        }
        assert_eq!(
            wait_x_events(&server.events, expected.len()).await,
            expected
        );
    }

    #[tokio::test]
    async fn mouse_move_and_clicks_map_to_xtest_events() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        xt.mouse_move(120, 340).await.expect("move");
        xt.mouse_click(MouseButton::Left).await.expect("left click");
        xt.mouse_click(MouseButton::Back).await.expect("back click");
        let events = wait_x_events(&server.events, 5).await;
        assert_eq!(
            events,
            vec![
                XEvent::Motion(120, 340),
                XEvent::Button(1, true),
                XEvent::Button(1, false),
                XEvent::Button(8, true),
                XEvent::Button(8, false),
            ]
        );
    }

    #[tokio::test]
    async fn mouse_scroll_uses_separate_buttons_per_axis() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        xt.mouse_scroll(2, -1).await.expect("scroll up and right");
        let events = wait_x_events(&server.events, 6).await;
        assert_eq!(
            events,
            vec![
                XEvent::Button(4, true), // wheel up
                XEvent::Button(4, false),
                XEvent::Button(7, true), // wheel right (x2)
                XEvent::Button(7, false),
                XEvent::Button(7, true),
                XEvent::Button(7, false),
            ]
        );
    }

    #[tokio::test]
    async fn mouse_move_rejects_coordinates_outside_i16() {
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        let err = xt.mouse_move(40_000, 0).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("out of i16 range")),
            "got: {err:?}"
        );
        assert!(
            server.events.lock().unwrap().is_empty(),
            "rejected coordinates must not reach the server"
        );
    }

    #[tokio::test]
    async fn unmapped_characters_are_rejected_before_injection() {
        use agent_shell_core::types::{Key, KeyCombo, ModifierMask};
        let server = FakeXServer::start(true, false);
        let xt = server.connect().expect("fake X");
        let combo = KeyCombo {
            keys: vec![Key::Char('€')],
            modifiers: ModifierMask::NONE,
        };
        let err = xt.send_key(&combo).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("cannot inject character")),
            "got: {err:?}"
        );
        let err = xt.type_text("€", 0).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("cannot type character")),
            "got: {err:?}"
        );
        assert!(server.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unavailable_instance_rejects_every_operation() {
        use agent_shell_core::types::{Key, KeyCombo, ModifierMask};
        let server = FakeXServer::start(true, false);
        let connected = server.connect().expect("fake X");
        let unavailable = XTestInput {
            conn: Arc::clone(&connected.conn),
            root: connected.root,
            available: false,
            inject_lock: tokio::sync::Mutex::new(()),
        };
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::NONE,
        };
        let mut results = vec![
            unavailable.send_key(&combo).await,
            unavailable.type_text("a", 0).await,
            unavailable.mouse_move(1, 2).await,
            unavailable.mouse_click(MouseButton::Left).await,
            unavailable.mouse_scroll(0, 1).await,
        ];
        assert!(!unavailable.is_available().await);
        for result in results.drain(..) {
            assert!(
                matches!(&result, Err(AgentShellError::BackendUnavailable(m))
                    if m.contains("XTest extension unavailable")),
                "got: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn connection_failure_maps_to_input_error() {
        use agent_shell_core::types::{Key, KeyCombo, ModifierMask};
        let server = FakeXServer::start(true, true); // 协商后关闭连接
        let xt = server.connect().expect("handshake completes before close");
        // 等对端真正关闭连接，下一次 flush 才会得到 EPIPE。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let combo = KeyCombo {
            keys: vec![Key::Named(KeyName::Return)],
            modifiers: ModifierMask::NONE,
        };
        let err = xt.send_key(&combo).await.unwrap_err();
        assert!(
            matches!(&err, AgentShellError::Input(m) if m.contains("x11 request")),
            "got: {err:?}"
        );
    }

    /// 每个命名键都必须映射到 Xorg 默认 keymap 的 PC/AT evdev+8 键码；
    /// 表项缺一即该键无法注入。
    #[test]
    fn named_keycode_covers_every_named_key() {
        use KeyName::*;
        let expected: &[(KeyName, u8)] = &[
            (Return, 36),
            (Escape, 9),
            (BackSpace, 22),
            (Tab, 23),
            (Space, 65),
            (Left, 113),
            (Right, 114),
            (Up, 111),
            (Down, 116),
            (Home, 110),
            (End, 115),
            (PageUp, 112),
            (PageDown, 117),
            (Insert, 118),
            (Delete, 119),
            (Menu, 135),
            (F1, 67),
            (F2, 68),
            (F3, 69),
            (F4, 70),
            (F5, 71),
            (F6, 72),
            (F7, 73),
            (F8, 74),
            (F9, 75),
            (F10, 76),
            (F11, 95),
            (F12, 96),
        ];
        for (name, code) in expected {
            assert_eq!(named_keycode(*name), Some(*code), "{name:?}");
        }
    }

    /// US QWERTY 的字母、数字、标点与 shift 符号折叠：可键入字符给出确定的
    /// 键码与 shift 需求，不可键入字符返回 None（文本路径据此明确报错）。
    #[test]
    fn char_keycode_maps_letters_digits_punctuation_and_shift_symbols() {
        // 字母按 US 键盘物理键位映射到 evdev+8 键码（a=38、b=56、c=54），
        // 不是字母表顺序递增；大写复用同一键码并要求 shift。
        let letters: &[(char, u8)] = &[
            ('a', 38),
            ('b', 56),
            ('c', 54),
            ('d', 40),
            ('e', 26),
            ('f', 41),
            ('g', 42),
            ('h', 43),
            ('i', 31),
            ('j', 44),
            ('k', 45),
            ('l', 46),
            ('m', 58),
            ('n', 57),
            ('o', 32),
            ('p', 33),
            ('q', 24),
            ('r', 27),
            ('s', 39),
            ('t', 28),
            ('u', 30),
            ('v', 55),
            ('w', 25),
            ('x', 53),
            ('y', 29),
            ('z', 52),
        ];
        for (c, code) in letters {
            assert_eq!(char_keycode(*c), Some((*code, false)), "{c}");
            assert_eq!(
                char_keycode(c.to_ascii_uppercase()),
                Some((*code, true)),
                "{c}"
            );
        }
        // 1..9 连续，0 固定在 19。
        for (i, c) in ('1'..='9').enumerate() {
            assert_eq!(char_keycode(c), Some((10 + i as u8, false)), "{c}");
        }
        assert_eq!(char_keycode('0'), Some((19, false)));
        // 未折回的标点基键。
        let base: &[(char, u8)] = &[
            ('.', 60),
            (',', 59),
            ('/', 61),
            (';', 47),
            ('\'', 48),
            ('[', 34),
            (']', 35),
            ('\\', 51),
            ('`', 49),
            ('-', 20),
            ('=', 21),
            (' ', 65),
        ];
        for (c, code) in base {
            assert_eq!(char_keycode(*c), Some((*code, false)), "{c}");
        }
        // shift 符号折回底键并标记 shift。
        let shifted: &[(char, u8)] = &[
            ('!', 10),
            ('@', 11),
            ('#', 12),
            ('$', 13),
            ('%', 14),
            ('^', 15),
            ('&', 16),
            ('*', 17),
            ('(', 18),
            (')', 19),
            ('_', 20),
            ('+', 21),
            ('{', 34),
            ('}', 35),
            ('|', 51),
            (':', 47),
            ('\"', 48),
            ('<', 59),
            ('>', 60),
            ('?', 61),
            ('~', 49),
        ];
        for (c, code) in shifted {
            assert_eq!(char_keycode(*c), Some((*code, true)), "{c}");
        }
        assert_eq!(
            char_keycode('é'),
            None,
            "outside US QWERTY must be rejected"
        );
        assert_eq!(char_keycode('\n'), None, "newline is not typed as a key");
    }
}
