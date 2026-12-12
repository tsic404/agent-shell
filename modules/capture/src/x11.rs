//! X11 原生捕获——MIT-SHM 优先，失败退化 XGetImage（设计文档 §13.1 第三级、§6.4）。
//!
//! X11Generic 会话（或 portal 全不可用时）直用 SHM GetImage：server 把像素写进共享
//! 内存段、客户端免大块 socket 拷贝；SHM 不可用回退普通 GetImage。**门控**（§6.4/
//! §13.1）：`DISPLAY` 存在即视为可用候选——纯 Wayland 会话的 XWayland 也导出
//! `DISPLAY`，无合成器内容时直捕得全黑帧，但 portal 不可用时它是唯一后端，宁可全黑
//! 也优于直接 BackendUnavailable（doctor 据此报告降级链真实状态）；原生 X11 始终有内容。

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_displayserver_x11::X11DisplayServer;

use crate::types::{Frame, PixelFormat};

/// X11 原生捕获器：持有独立连接，按需抓取根窗口/指定窗口。
///
/// `X11DisplayServer` 内部是 x11rb `RustConnection`（Send + Sync），
/// 以 `Arc<Mutex<…>>` 串行化跨线程访问。
#[derive(Clone)]
pub struct X11Capture {
    x: std::sync::Arc<std::sync::Mutex<X11DisplayServer>>,
}

impl X11Capture {
    /// 连接 `$DISPLAY` 并探测 MIT-SHM 版本。
    ///
    /// 无 `DISPLAY`（无 X server 可达）返回 [`AgentShellError::BackendUnavailable`]。
    pub fn connect() -> Result<Self> {
        if !has_x_display() {
            return Err(AgentShellError::BackendUnavailable(
                "x11 capture unavailable: no DISPLAY (no X server reachable)".into(),
            ));
        }
        Ok(Self {
            x: std::sync::Arc::new(std::sync::Mutex::new(X11DisplayServer::connect()?)),
        })
    }

    /// X11 捕获是否可用（装配探测）。
    ///
    /// `DISPLAY` 存在且能连上 X server（真实连接探测）才判可用——陈旧/失效
    /// `DISPLAY` 不得误报可用。含纯 Wayland 会话下的 XWayland（portal 不可用
    /// 时的兜底，见模块级门控说明）。
    pub fn display_present() -> bool {
        if !has_x_display() {
            return false;
        }
        X11DisplayServer::connect().is_ok()
    }

    /// 抓取整个屏幕（根窗口），返回原始像素帧。
    pub async fn capture_frame(&self) -> Result<Frame> {
        let this = std::sync::Arc::clone(&self.x);
        tokio::task::spawn_blocking(move || {
            let x = this.lock().unwrap_or_else(|p| p.into_inner());
            capture_with(&x, None)
        })
        .await
        .map_err(|e| AgentShellError::Other(Box::new(e)))?
    }

    /// 抓取指定窗口（native X11 window id）。
    pub async fn capture_window(&self, window: u32) -> Result<Frame> {
        let this = std::sync::Arc::clone(&self.x);
        tokio::task::spawn_blocking(move || {
            let x = this.lock().unwrap_or_else(|p| p.into_inner());
            capture_with(&x, Some(window))
        })
        .await
        .map_err(|e| AgentShellError::Other(Box::new(e)))?
    }
}

/// 单次捕获：优先 MIT-SHM（memfd fd-passing），失败回退 XGetImage。
fn capture_with(x: &X11DisplayServer, window: Option<u32>) -> Result<Frame> {
    use x11rb::protocol::shm::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{ConnectionExt as XProtoExt, Drawable, ImageFormat};

    fn cerr(e: x11rb::errors::ReplyError) -> AgentShellError {
        capture_reply_err(e)
    }
    fn cerr2(e: x11rb::errors::ConnectionError) -> AgentShellError {
        capture_err(e)
    }

    let conn = x.connection();
    let root = window.unwrap_or_else(|| x.root_window());
    let drawable = root as Drawable;

    // 窗口直捕前置检查：`GetImage` 只对 viewable 窗口有效，未映射/不可见窗口
    // 由 server 以 `BadMatch` 拒绝，而原始错误只给 `bad_value <id> (Match)`——
    // 用户无从判断是「窗口没映射」「id 不是客户端窗口」还是抓屏实现有问题
    // （实测 QA 取到 Fcitx 的 1x1 OverrideRedirect 辅助窗口即属此类）。
    if let Some(win) = window {
        let attrs = XProtoExt::get_window_attributes(conn, win)
            .map_err(cerr2)?
            .reply()
            .map_err(cerr)?;
        if let Some(reason) = window_capture_blocker(win, attrs.map_state) {
            return Err(AgentShellError::Capture(reason));
        }
    }

    // 几何 + 位深决定行步长。X 协议 GetImage 回包无 stride 字段：
    // server 端 bytes_per_line = (width × bits-per-pixel) 按 32 位
    // 扫描线对齐（bitmap-format-scanline-pad），可能大于 width × bpp。
    // 硬编码 width×4 在 depth<32 且 width 非 4 对齐时像素错位。
    let geom = XProtoExt::get_geometry(conn, drawable)
        .map_err(cerr2)?
        .reply()
        .map_err(cerr)?;
    if geom.width == 0 || geom.height == 0 {
        return Err(AgentShellError::Capture(format!(
            "degenerate geometry {}x{}",
            geom.width, geom.height
        )));
    }
    let (w, h) = (geom.width as u32, geom.height as u32);
    let format = match geom.depth {
        24 | 32 => PixelFormat::Bgrx,
        16 => PixelFormat::Rgb565,
        8 => PixelFormat::Clut8,
        d => {
            return Err(AgentShellError::Capture(format!(
                "unsupported x11 depth {d}"
            )));
        }
    };
    // 行步长按 32 位边界补齐；段大小同步放大。
    let bpp = format.bytes_per_pixel();
    let stride = (w as usize * bpp).div_ceil(4) * 4;

    let seg_size = (stride * h as usize) as u32;

    // MIT-SHM 探测 + fd-passing 段创建。
    if x11rb::connection::RequestConnection::extension_information(conn, shm::X11_EXTENSION_NAME)
        .ok()
        .flatten()
        .is_some()
    {
        if let Ok(reply) = conn.shm_query_version().map_err(cerr2)?.reply() {
            // 能力门控取 AND：shared_pixmaps 与版本同时满足才走 SHM。
            // major_version 自 X11R6 恒为 1；fd-passing（本实现 memfd +
            // shm_attach_fd）要求 minor_version >= 2，否则回退 GetImage。
            if reply.shared_pixmaps && reply.major_version >= 1 && reply.minor_version >= 2 {
                match shm_capture(conn, drawable, w as u16, h as u16, seg_size) {
                    Ok(data) => {
                        return Ok(Frame {
                            data,
                            width: w,
                            height: h,
                            stride,
                            format,
                        });
                    }
                    Err(e) => {
                        tracing::warn!("MIT-SHM capture failed, falling back to GetImage: {e}");
                    }
                }
            }
        }
    }

    // 回退：普通 GetImage。
    let reply = XProtoExt::get_image(
        conn,
        ImageFormat::Z_PIXMAP,
        drawable,
        0,
        0,
        w as u16,
        h as u16,
        !0,
    )
    .map_err(cerr2)?
    .reply()
    .map_err(cerr)?;
    Ok(Frame {
        data: reply.data,
        width: w,
        height: h,
        stride,
        format,
    })
}

/// MIT-SHM fd-passing 路径：memfd → attach_fd → shm_get_image。
fn shm_capture(
    conn: &x11rb::rust_connection::RustConnection,
    drawable: x11rb::protocol::xproto::Drawable,
    width: u16,
    height: u16,
    seg_size: u32,
) -> std::result::Result<Vec<u8>, String> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::shm::ConnectionExt as _;
    use x11rb::protocol::xproto::ImageFormat;

    // 1. memfd 创建共享内存。
    let mem = rustix::fs::memfd_create("agent-shell-shm", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| format!("memfd_create: {e}"))?;
    rustix::fs::ftruncate(&mem, u64::from(seg_size)).map_err(|e| format!("ftruncate: {e}"))?;

    // 2. server 端 attach（fd passing）+ 本地映射。
    let shmseg = conn
        .generate_id()
        .map_err(|e| format!("generate_id: {e}"))?;
    let dup_fd = mem.try_clone().map_err(|e| format!("dup fd: {e}"))?;
    conn.shm_attach_fd(shmseg, dup_fd, false)
        .map_err(|e| format!("shm_attach_fd: {e}"))?;

    let map = unsafe {
        rustix::mm::mmap(
            std::ptr::null_mut(),
            seg_size as usize,
            rustix::mm::ProtFlags::READ,
            rustix::mm::MapFlags::SHARED,
            &mem,
            0,
        )
        .map_err(|e| format!("mmap: {e}"))?
    };
    struct UnmapGuard(*mut std::ffi::c_void, usize);
    impl Drop for UnmapGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = rustix::mm::munmap(self.0, self.1);
            }
        }
    }
    let _guard = UnmapGuard(map, seg_size as usize);
    // shm_get_image 的回包在 server 写完共享内存段之后才发出：
    // 等 reply 即完成同步（reply() 内部会 flush 并阻塞等待），
    // 否则读到 ftruncate 后的全零段——帧永远全黑。
    conn.shm_get_image(
        drawable,
        0,
        0,
        width,
        height,
        !0,
        ImageFormat::Z_PIXMAP.into(),
        shmseg,
        0,
    )
    .map_err(|e| format!("shm_get_image: {e}"))?
    .reply()
    .map_err(|e| format!("shm_get_image reply: {e}"))?;

    // 4. 从本地映射读出数据。
    let out = unsafe { std::slice::from_raw_parts(map.cast::<u8>(), seg_size as usize) };
    let data = out.to_vec();

    let _ = conn.shm_detach(shmseg);
    conn.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(data)
}
fn capture_err(e: impl std::fmt::Display) -> AgentShellError {
    AgentShellError::Capture(format!("x11 capture: {e}"))
}

/// 窗口直捕前置判定（纯函数，可单测）：非 viewable 窗口返回面向用户的原因，
/// `None` 表示可直捕。
///
/// X11 协议规定 `GetImage` 的目标窗口必须 viewable；不满足时 server 回
/// `BadMatch`，原始错误不含原因。提前判定把「窗口没映射」与「抓屏失败」区分开。
fn window_capture_blocker(
    window: u32,
    map_state: x11rb::protocol::xproto::MapState,
) -> Option<String> {
    use x11rb::protocol::xproto::MapState;
    if map_state == MapState::VIEWABLE {
        return None;
    }
    let detail = if map_state == MapState::UNMAPPED {
        "is not mapped (MapState::IsUnmapped)"
    } else if map_state == MapState::UNVIEWABLE {
        "is mapped but not visible on screen (MapState::IsUnviewable)"
    } else {
        "is not viewable"
    };
    Some(format!(
        "x11 capture: window {window} (0x{window:x}) {detail}; X11 window capture \
         requires a mapped, on-screen window — pick one from `windows list`"
    ))
}

/// `GetGeometry`/`GetImage` 回包错误 → 可读错误，而非只回吐原始 `X11Error` 结构。
/// `Drawable`（桌面窗口 id 等非可绘窗口）补可读提示；`Match`（窗口未映射 /
/// 部分移出屏幕）补协议层原因；其余 X11 错误补一句上下文（bad_value + 错误类型
/// + 请求名）。
fn capture_reply_err(e: x11rb::errors::ReplyError) -> AgentShellError {
    if let x11rb::errors::ReplyError::X11Error(x11) = &e {
        if x11.error_kind == x11rb::protocol::ErrorKind::Drawable {
            return AgentShellError::Capture(format!(
                "x11 capture: window id {} is not a drawable window \
                 (X11 Drawable bad_value); only client windows can be captured",
                x11.bad_value
            ));
        }
        if x11.error_kind == x11rb::protocol::ErrorKind::Match {
            return AgentShellError::Capture(format!(
                "x11 capture: drawable {} rejected by the X server (BadMatch); the target \
                 must be a mapped window fully inside the screen — X11 cannot capture \
                 unmapped, hidden, or partially off-screen windows",
                x11.bad_value
            ));
        }
        // 非 Drawable/Match 类 X11 错误（Window/Value…）补一句可读上下文。
        // bad_value 仅在 Window/Drawable 下才是窗口 ID，故此处用通用标签
        // `bad_value`（X11Error 原始字段名），而非误导性的 `window id`。
        return capture_err(format!(
            "bad_value {} ({:?}); request {}",
            x11.bad_value,
            x11.error_kind,
            x11.request_name.unwrap_or("<unknown>")
        ));
    }
    capture_err(e)
}

/// `DISPLAY` 环境变量是否存在（廉价门控；不含可达性探测）。
///
/// 提取为独立函数而非内联 `var_os("DISPLAY").is_some()`：`connect` 与
/// `display_present` 共用同一判据，避免两处门控漂移。
fn has_x_display() -> bool {
    has_x_display_with(std::env::var_os("DISPLAY").as_deref())
}

/// 纯函数版 `DISPLAY` 存在性判定（可单测，不触碰进程环境变量）。
fn has_x_display_with(display: Option<&std::ffi::OsStr>) -> bool {
    display.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纯函数门控单测：`DISPLAY` 存在性判定不依赖进程环境变量（审查项：
    /// 旧测试在 DISPLAY 设置时断言体为空）。
    #[test]
    fn has_x_display_with_reflects_env_presence() {
        assert!(has_x_display_with(Some(std::ffi::OsStr::new(":0"))));
        assert!(has_x_display_with(Some(std::ffi::OsStr::new(""))));
        assert!(!has_x_display_with(None));
    }

    /// 无 DISPLAY 时 `display_present` 不触碰 X server 即返回 false；有 X server
    /// 的开发者环境由真机冒烟（`capture`/`capture_window` 实跑）覆盖。
    #[test]
    fn display_present_false_without_display_env() {
        if std::env::var_os("DISPLAY").is_none() {
            assert!(!X11Capture::display_present());
        }
    }

    /// `Drawable bad_value`（桌面窗口 id 等非可绘窗口）回吐可读提示，
    /// 而非只暴露 X11 原始错误码。
    #[test]
    fn drawable_bad_value_maps_to_readable_hint() {
        let mapped = capture_reply_err(x11rb::errors::ReplyError::X11Error(
            x11rb::x11_utils::X11Error {
                error_kind: x11rb::protocol::ErrorKind::Drawable,
                error_code: 9,
                sequence: 1,
                bad_value: 40046342,
                minor_opcode: 0,
                major_opcode: 14,
                extension_name: None,
                request_name: Some("GetGeometry"),
            },
        ));
        match mapped {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("40046342"), "should name the bad id: {msg}");
                assert!(
                    msg.contains("is not a drawable window"),
                    "should add readable hint: {msg}"
                );
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// 非 Drawable 类 X11 错误（如 Window）也补一句可读上下文：通用 `bad_value`
    /// 标签（bad_value 仅在 Window/Drawable 下才是窗口 ID）+ 错误类型 + 请求名。
    #[test]
    fn non_drawable_error_adds_context() {
        let mapped = capture_reply_err(x11rb::errors::ReplyError::X11Error(
            x11rb::x11_utils::X11Error {
                error_kind: x11rb::protocol::ErrorKind::Window,
                error_code: 3,
                sequence: 1,
                bad_value: 42,
                minor_opcode: 0,
                major_opcode: 14,
                extension_name: None,
                request_name: Some("GetGeometry"),
            },
        ));
        match mapped {
            AgentShellError::Capture(msg) => {
                assert!(
                    msg.contains("bad_value 42"),
                    "should label the bad value: {msg}"
                );
                assert!(msg.contains("Window"), "should name the error kind: {msg}");
                assert!(
                    msg.contains("GetGeometry"),
                    "should name the request: {msg}"
                );
                assert!(
                    !msg.contains("is not a drawable window"),
                    "non-Drawable error must not use the Drawable hint: {msg}"
                );
                assert!(
                    !msg.contains("window id"),
                    "non-Drawable error must not claim a window id: {msg}"
                );
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// `request_name: None` 时回退为 `<unknown>`；用 `Value` kind 覆盖回退文案，
    /// 同时验证错误类型名不被吞。
    #[test]
    fn non_drawable_error_without_request_name_falls_back() {
        let mapped = capture_reply_err(x11rb::errors::ReplyError::X11Error(
            x11rb::x11_utils::X11Error {
                error_kind: x11rb::protocol::ErrorKind::Value,
                error_code: 2,
                sequence: 1,
                bad_value: 7,
                minor_opcode: 0,
                major_opcode: 14,
                extension_name: None,
                request_name: None,
            },
        ));
        match mapped {
            AgentShellError::Capture(msg) => {
                assert!(
                    msg.contains("bad_value 7"),
                    "should label the bad value: {msg}"
                );
                assert!(msg.contains("Value"), "should name the error kind: {msg}");
                assert!(
                    msg.contains("request <unknown>"),
                    "should fall back on missing request name: {msg}"
                );
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// `BadMatch` 回包必须说明协议层原因（窗口未映射 / 移出屏幕），而非只回吐
    /// `bad_value <id> (Match)`——QA 用十进制 X11 id 截未映射辅助窗口时只拿到
    /// 后者，无法判断是窗口状态问题还是抓屏缺陷。
    #[test]
    fn match_error_explains_window_visibility() {
        let mapped = capture_reply_err(x11rb::errors::ReplyError::X11Error(
            x11rb::x11_utils::X11Error {
                error_kind: x11rb::protocol::ErrorKind::Match,
                error_code: 8,
                sequence: 1,
                bad_value: 4194307,
                minor_opcode: 0,
                major_opcode: 14,
                extension_name: None,
                request_name: Some("GetImage"),
            },
        ));
        match mapped {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("4194307"), "should name the drawable: {msg}");
                assert!(msg.contains("BadMatch"), "should name the error: {msg}");
                assert!(
                    msg.contains("mapped window fully inside the screen"),
                    "should explain the protocol requirement: {msg}"
                );
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// 窗口直捕前置判定：只有 `IsViewable` 放行；未映射/不可见各给出可操作原因
    /// （含十进制与十六进制 id，便于与 `windows list` / `xwininfo` 对照）。
    #[test]
    fn window_capture_blocker_classifies_map_state() {
        use x11rb::protocol::xproto::MapState;
        assert_eq!(window_capture_blocker(4194307, MapState::VIEWABLE), None);
        let unmapped = window_capture_blocker(4194307, MapState::UNMAPPED).unwrap();
        assert!(unmapped.contains("4194307"), "{unmapped}");
        assert!(unmapped.contains("0x400003"), "{unmapped}");
        assert!(unmapped.contains("is not mapped"), "{unmapped}");
        let unviewable = window_capture_blocker(42, MapState::UNVIEWABLE).unwrap();
        assert!(unviewable.contains("not visible on screen"), "{unviewable}");
    }

    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::shm::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        ConnectionExt as _, CreateGCAux, CreateWindowAux, MapState, Rectangle, WindowClass,
    };

    /// 没有图形会话时整个 Xvfb 测试组直接跳过（headless 单测仍绿）。
    fn live_server() -> Option<X11DisplayServer> {
        if std::env::var_os("DISPLAY").is_none() {
            eprintln!("skipped: no DISPLAY for Xvfb-backed capture tests");
            return None;
        }
        match X11DisplayServer::connect() {
            Ok(server) => Some(server),
            Err(e) => {
                eprintln!("skipped: cannot connect to X display: {e}");
                None
            }
        }
    }

    /// 在根窗口画一块白色矩形（轮询同步，保证后续 GetImage 读到内容）。
    fn draw_white_rect(server: &X11DisplayServer) {
        let conn = server.connection();
        let gc = conn.generate_id().expect("gc id");
        conn.create_gc(
            gc,
            server.root_window(),
            &CreateGCAux::new().foreground(0x00FF_FFFF),
        )
        .expect("create gc");
        conn.poly_fill_rectangle(
            server.root_window(),
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            }],
        )
        .expect("fill rectangle");
        conn.free_gc(gc).expect("free gc");
        // GetInputFocus 往返确保 server 已处理绘制请求。
        conn.get_input_focus()
            .expect("sync request")
            .reply()
            .expect("sync reply");
    }

    /// 按深度创建窗口；`map` 决定是否映射并等到 IsViewable。
    fn create_window(
        server: &X11DisplayServer,
        depth: u8,
        width: u16,
        height: u16,
        background: u32,
        map: bool,
    ) -> Option<u32> {
        let conn = server.connection();
        let screen = conn.setup().roots.get(server.screen_index())?;
        let visual = screen
            .allowed_depths
            .iter()
            .find(|d| d.depth == depth)?
            .visuals
            .first()?
            .visual_id;
        let window = conn.generate_id().ok()?;
        conn.create_window(
            depth,
            window,
            server.root_window(),
            10,
            10,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new().background_pixel(background),
        )
        .ok()?;
        if map {
            conn.map_window(window).ok()?;
        }
        conn.flush().ok()?;
        if !map {
            return Some(window);
        }
        for _ in 0..200 {
            if let Ok(attrs) = conn.get_window_attributes(window).ok()?.reply() {
                if attrs.map_state == MapState::VIEWABLE {
                    return Some(window);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }

    fn destroy_window(server: &X11DisplayServer, window: u32) {
        let conn = server.connection();
        let _ = conn.destroy_window(window);
        let _ = conn.flush();
    }

    /// 根窗口捕获：几何/格式/步长与像素内容都来自真实 GetImage。
    #[test]
    fn root_capture_reads_geometry_format_and_pixels() {
        let Some(server) = live_server() else { return };
        draw_white_rect(&server);
        let conn = server.connection();
        let geom = conn
            .get_geometry(server.root_window())
            .expect("geometry request")
            .reply()
            .expect("geometry reply");

        let frame = capture_with(&server, None).expect("root capture");
        assert_eq!(frame.width, u32::from(geom.width));
        assert_eq!(frame.height, u32::from(geom.height));
        assert_eq!(frame.format, PixelFormat::Bgrx, "root depth is 24/32");
        assert_eq!(
            frame.stride,
            (frame.width as usize * 4).div_ceil(4) * 4,
            "stride must be 32-bit scanline aligned"
        );
        assert_eq!(frame.data.len(), frame.stride * frame.height as usize);
        assert_eq!(
            &frame.data[..3],
            &[255, 255, 255],
            "top-left pixel must be the white fill (BGR order)"
        );
    }

    /// 映射窗口直捕：前置 MapState 检查放行，几何来自窗口自身。
    #[test]
    fn mapped_window_capture_returns_window_pixels() {
        let Some(server) = live_server() else { return };
        let Some(window) = create_window(&server, 24, 8, 6, 0x00FF_FFFF, true) else {
            return;
        };
        let frame = capture_with(&server, Some(window)).expect("window capture");
        assert_eq!((frame.width, frame.height), (8, 6));
        assert_eq!(frame.format, PixelFormat::Bgrx);
        assert_eq!(&frame.data[..3], &[255, 255, 255]);
        destroy_window(&server, window);
    }

    /// 未映射窗口在发 GetImage 之前被前置判定拒绝，给出可操作原因。
    #[test]
    fn unmapped_window_capture_is_rejected_before_getimage() {
        let Some(server) = live_server() else { return };
        let Some(window) = create_window(&server, 24, 4, 4, 0, false) else {
            return;
        };
        let err = capture_with(&server, Some(window)).expect_err("unmapped window must fail");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("is not mapped"), "{msg}");
                assert!(msg.contains(&window.to_string()), "{msg}");
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
        destroy_window(&server, window);
    }

    /// 无效窗口 id：GetWindowAttributes 的 X11 错误被包装成可读 Capture 错误。
    #[test]
    fn invalid_window_id_maps_reply_error() {
        let Some(server) = live_server() else { return };
        let err = capture_with(&server, Some(0x0BAD_F00D)).expect_err("bad id must fail");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("bad_value"), "{msg}");
                assert!(msg.contains("195948557"), "decimal bad id: {msg}");
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// 深度 16/8 的窗口：像素格式与按 bpp 补齐的步长都要正确。
    #[test]
    fn capture_maps_depth_16_and_8_to_pixel_formats() {
        let Some(server) = live_server() else { return };
        for (depth, format, bpp) in [
            (16u8, PixelFormat::Rgb565, 2usize),
            (8u8, PixelFormat::Clut8, 1usize),
        ] {
            let Some(window) = create_window(&server, depth, 4, 3, 1, true) else {
                continue;
            };
            let frame = capture_with(&server, Some(window)).expect("depth capture");
            assert_eq!(frame.format, format, "depth {depth}");
            assert_eq!((frame.width, frame.height), (4, 3));
            assert_eq!(
                frame.stride,
                (4 * bpp).div_ceil(4) * 4,
                "depth {depth} stride"
            );
            assert_eq!(frame.data.len(), frame.stride * 3);
            destroy_window(&server, window);
        }
    }

    /// 不支持的深度（1 位）在分配共享内存前就被拒绝。
    #[test]
    fn unsupported_depth_is_rejected() {
        let Some(server) = live_server() else { return };
        let Some(window) = create_window(&server, 1, 4, 4, 0, true) else {
            return;
        };
        let err = capture_with(&server, Some(window)).expect_err("depth 1 is unsupported");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("unsupported x11 depth 1"), "{msg}")
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
        destroy_window(&server, window);
    }

    /// MIT-SHM fd-passing 直测：支持的 server 读出段；拒绝 fd-passing 的
    /// server（如 Xvfb）必须给出可读错误，而不是返回半段数据。
    #[test]
    fn shm_capture_returns_segment_or_surfaces_server_rejection() {
        let Some(server) = live_server() else { return };
        let conn = server.connection();
        let Ok(cookie) = conn.shm_query_version() else {
            return;
        };
        let Ok(version) = cookie.reply() else {
            return;
        };
        if !(version.shared_pixmaps && version.major_version >= 1 && version.minor_version >= 2) {
            eprintln!("skipped: server lacks MIT-SHM fd-passing");
            return;
        }
        draw_white_rect(&server);
        let geom = conn
            .get_geometry(server.root_window())
            .expect("geometry request")
            .reply()
            .expect("geometry reply");
        let (w, h) = (geom.width, geom.height);
        let seg_size = ((u32::from(w) as usize * 4).div_ceil(4) * u32::from(h) as usize) as u32;
        match shm_capture(conn, server.root_window(), w, h, seg_size) {
            Ok(data) => {
                assert_eq!(data.len(), seg_size as usize);
                assert_eq!(&data[..3], &[255, 255, 255]);
            }
            Err(e) => assert!(
                e.contains("shm_get_image")
                    || e.contains("shm_attach_fd")
                    || e.contains("mmap")
                    || e.contains("memfd_create"),
                "SHM failure must name the failing step: {e}"
            ),
        }

        let bad = shm_capture(conn, 0x0BAD_F00D, w, h, seg_size);
        assert!(
            bad.is_err(),
            "invalid drawable must never produce a pixel segment"
        );
    }

    /// 公共异步包装：连接、根窗口捕获、指定窗口捕获都走真实 X 往返。
    #[tokio::test]
    async fn async_capture_wrapper_reads_root_and_window() {
        let Some(server) = live_server() else { return };
        let Some(window) = create_window(&server, 24, 5, 4, 0x00FF_FFFF, true) else {
            return;
        };
        assert!(X11Capture::display_present());
        let capture = X11Capture::connect().expect("connect via DISPLAY");
        let root = capture.capture_frame().await.expect("root frame");
        assert!(root.width >= 5 && root.height >= 4);
        let child = capture.capture_window(window).await.expect("window frame");
        assert_eq!((child.width, child.height), (5, 4));
        assert_eq!(child.format, PixelFormat::Bgrx);
        destroy_window(&server, window);
    }

    /// 嵌套 Xvfb（禁用 MIT-SHM）验证 GetImage 回退路径真实可用。
    struct NoShmXvfb {
        child: Child,
        display: String,
    }

    impl Drop for NoShmXvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn start_no_shm_xvfb() -> Option<NoShmXvfb> {
        if std::env::var_os("DISPLAY").is_none() {
            return None;
        }
        let mut child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "320x240x24",
                "-nolisten",
                "tcp",
                "-extension",
                "MIT-SHM",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).ok()?;
        let number = line.trim();
        if number.is_empty() {
            return None;
        }
        Some(NoShmXvfb {
            child,
            display: format!(":{number}"),
        })
    }

    /// MIT-SHM 扩展缺失时 `capture_with` 必须回退 GetImage 并读到真实像素。
    #[test]
    fn getimage_fallback_used_when_shm_extension_missing() {
        let Some(xvfb) = start_no_shm_xvfb() else {
            return;
        };
        let mut server = None;
        for _ in 0..100 {
            if let Ok(candidate) = X11DisplayServer::connect_to(Some(&xvfb.display)) {
                server = Some(candidate);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let Some(server) = server else {
            eprintln!("skipped: nested Xvfb did not become reachable");
            return;
        };
        let conn = server.connection();
        assert!(
            x11rb::connection::RequestConnection::extension_information(
                conn,
                x11rb::protocol::shm::X11_EXTENSION_NAME,
            )
            .ok()
            .flatten()
            .is_none(),
            "nested Xvfb must hide MIT-SHM"
        );
        draw_white_rect(&server);
        let frame = capture_with(&server, None).expect("GetImage fallback capture");
        assert_eq!(frame.format, PixelFormat::Bgrx);
        assert_eq!(frame.width, 320);
        assert_eq!(frame.height, 240);
        assert_eq!(&frame.data[..3], &[255, 255, 255]);
    }

    /// 无 DISPLAY 时 `connect` 在触碰 X server 前返回 BackendUnavailable。
    #[test]
    fn connect_without_display_reports_backend_unavailable() {
        if std::env::var_os("DISPLAY").is_none() {
            match X11Capture::connect() {
                Err(AgentShellError::BackendUnavailable(msg)) => {
                    assert!(msg.contains("no DISPLAY"), "{msg}")
                }
                Err(other) => panic!("expected BackendUnavailable, got {other:?}"),
                Ok(_) => panic!("connect must not succeed without DISPLAY"),
            }
        }
    }

    /// 非 X11Error 的通道级失败也带 `x11 capture:` 前缀，便于上层归类。
    #[test]
    fn connection_errors_are_wrapped_as_capture_errors() {
        let mapped = capture_reply_err(x11rb::errors::ReplyError::ConnectionError(
            x11rb::errors::ConnectionError::UnknownError,
        ));
        match mapped {
            AgentShellError::Capture(msg) => {
                assert!(msg.starts_with("x11 capture: "), "{msg}");
                assert!(!msg.contains("bad_value"), "{msg}");
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// `capture_err` 统一包装底层错误描述。
    #[test]
    fn capture_err_prefixes_display_message() {
        let mapped = capture_err("broken pipe");
        match mapped {
            AgentShellError::Capture(msg) => assert_eq!(msg, "x11 capture: broken pipe"),
            other => panic!("expected Capture error, got {other:?}"),
        }
    }
}
