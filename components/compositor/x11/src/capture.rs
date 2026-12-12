//! MIT-SHM / XGetImage 截图的合成器层封装（设计文档 §11 模块结构表 `capture.rs`）。
//!
//! [`X11DisplayServer`] 已在协议层（§6.4）实现 `capture_window`（首选
//! MIT-SHM 零拷贝，失败自动降级 XGetImage）；本模块提供 thin wrapper，
//! 供 [`crate::X11Compositor::screenshot`] 与 `CaptureComponent` 复用。
//!
//! 截图优先级：MIT-SHM（零拷贝）→ XGetImage（socket 传输）。两条路径
//! 均不依赖 ImageMagick `import` / `xwd` 等外部工具。

use agent_shell_core::error::Result;
use agent_shell_displayserver_x11::X11DisplayServer;

/// 抓取指定窗口内容（原生 x11rb，无需外部工具）。
///
/// 返回原始像素数据（Z_PIXMAP，bytes-per-row 按 32 位对齐）。
/// 调用方按窗口几何的 depth/stride 解释。
pub fn capture_window(ds: &X11DisplayServer, window: u32) -> Result<Vec<u8>> {
    ds.capture_window(window)
}

/// 抓取整个屏幕（根窗口）。
pub fn capture_root(ds: &X11DisplayServer) -> Result<Vec<u8>> {
    ds.capture_window(ds.root_window())
}

/// MIT-SHM 零拷贝路径是否可用（doctor 报告）。
pub fn is_shm_available(ds: &X11DisplayServer) -> bool {
    ds.is_shm_available()
}

/// 真实 X server（CI 的 Xvfb 腿）上的截图通道用例。
#[cfg(test)]
mod live_tests {
    use super::*;
    use agent_shell_displayserver_x11::test_fixture::PrivateDisplay;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, MapState, Window, WindowClass};

    /// 创建并映射窗口：`GetImage` 只接受 viewable 窗口。
    fn create_mapped_window(ds: &X11DisplayServer) -> Window {
        let conn = ds.connection();
        let window = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_FROM_PARENT as u8,
            window,
            ds.root_window(),
            0,
            0,
            64,
            48,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &Default::default(),
        )
        .expect("create_window");
        conn.map_window(window).expect("map_window");
        conn.flush().expect("flush");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let state = conn
                .get_window_attributes(window)
                .expect("get_window_attributes")
                .reply()
                .expect("attributes reply")
                .map_state;
            if state == MapState::VIEWABLE {
                return window;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "window never became viewable"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn live_capture_wrappers_route_to_display_server() {
        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let ds = fixture.connect();
        let window = create_mapped_window(&ds);

        let pixels = capture_window(&ds, window).expect("capture window");
        assert_eq!(
            pixels.len(),
            64 * 48 * 4,
            "Z_PIXMAP 32 位对齐：64x48 窗口应产出完整像素缓冲"
        );
        let root = capture_root(&ds).expect("capture root");
        assert!(!root.is_empty(), "根窗口截图不得为空");
        assert_eq!(is_shm_available(&ds), ds.is_shm_available());

        let conn = ds.connection();
        conn.destroy_window(window).expect("destroy_window");
        conn.flush().expect("flush");
        ds.sync().expect("sync");
    }
}
