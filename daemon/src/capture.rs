//! daemon 侧截图捕获：经 capture 模块三级降级链（静默 portal Screenshot →
//! ScreenCast → X11 原生，§13），并保留窗口直捕（X11-only）与区域裁剪。
//!
//! CLI 传 `--window` 时走 X11 窗口直捕（portal 无法定位 X11 window id）；
//! 传 `--area` 走原始像素链（静默 Screenshot 的 PNG 在 capture 模块内解码为
//! 像素 / ScreenCast / X11）后在 daemon 侧裁剪——CLI 不持有任何显示服务连接。
//! 窗口目标解析与 windows 子命令同口径（`id:` 前缀 / `{uuid}` 花括号均可
//! 剥离），但直捕仍需要 X11 十进制窗口 id——原生 Wayland `{uuid}` 无对应
//! X11 id。

use agent_shell_capture::{ActiveBackend, CaptureDispatcher, CapturedFrame, Frame, PixelFormat};
use agent_shell_core::error::AgentShellError;
use agent_shell_rpc::{CaptureResult, RpcErrorCode};

/// 截图目标路由（纯函数，可单测）：`--window` → X11 窗口直捕；`--area` →
/// 原始像素链；其余 → 全链降级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureRoute {
    /// X11 窗口直捕（portal 无法定位 X11 window id）。
    Window,
    /// 区域裁剪：原始像素链（静默 Screenshot 解码 → ScreenCast → X11）。
    Area,
    /// 全屏：静默 Screenshot → ScreenCast → X11 全链降级。
    Full,
}

/// 据 `window`/`area` 参数选择捕获路由（纯函数，可单测）。
///
/// `window` 优先于 `area`（窗口直捕后仍可按 `area` 裁剪）；无 `window` 时
/// `area` 触发原始像素链；两者皆无走全链降级。
fn capture_route(window: Option<&str>, area: Option<[i32; 4]>) -> CaptureRoute {
    if window.is_some() {
        CaptureRoute::Window
    } else if area.is_some() {
        CaptureRoute::Area
    } else {
        CaptureRoute::Full
    }
}

/// 区域捕获源抽象：真实实现为 [`CaptureDispatcher`]，测试可用受控实现验证
/// 并发下帧与后端的归属。
#[async_trait::async_trait]
trait AreaCaptureSource: Send + Sync {
    async fn capture_pixels_with_backend(
        &self,
        wait: std::time::Duration,
    ) -> Result<agent_shell_capture::PixelCapture, AgentShellError>;
}

#[async_trait::async_trait]
impl AreaCaptureSource for CaptureDispatcher {
    async fn capture_pixels_with_backend(
        &self,
        wait: std::time::Duration,
    ) -> Result<agent_shell_capture::PixelCapture, AgentShellError> {
        self.capture_pixels_with_backend_wait(
            agent_shell_capture::CaptureTarget::Monitor,
            true,
            wait,
        )
        .await
    }
}

/// 捕获区域帧并按**本次操作**携带的后端编码；不读取跨请求共享的活动后端。
async fn capture_and_write_area<S: AreaCaptureSource + ?Sized>(
    source: &S,
    area: Option<[i32; 4]>,
    path: &str,
    wait: std::time::Duration,
) -> Result<CaptureResult, (RpcErrorCode, String)> {
    let captured = source
        .capture_pixels_with_backend(wait)
        .await
        .map_err(map_capture_err)?;
    write_area_frame(&captured.frame, area, captured.backend, path)
}

/// 截图并落盘。`window` 为窗口目标（`id:`/`{uuid}` 形式均可，解析后须为
/// X11 十进制窗口 id；None=root）；`area` 为 X,Y,W,H 裁剪区域（对捕获画面
/// 坐标空间，先截后裁）。
///
/// 区域裁剪需要原始像素帧——静默 Screenshot 的 PNG 在 capture 模块内解码为
/// 像素帧（`decode_png_frame`），故 `area` 同样走
/// [`agent_shell_capture::CaptureDispatcher::capture_pixels`]
/// （静默 Screenshot 解码 → ScreenCast → X11 像素链）。
///
/// `wait` 是交互确认界面的等待预算：GNOME 的 portal Screenshot 在方法返回后
/// 才等用户点击，窗口太短会在确认前放弃。
pub async fn capture_to_file(
    capture: &CaptureDispatcher,
    window: Option<&str>,
    area: Option<[i32; 4]>,
    path: &str,
    wait: std::time::Duration,
) -> Result<CaptureResult, (RpcErrorCode, String)> {
    match capture_route(window, area) {
        CaptureRoute::Window => {
            // 窗口直捕：portal 无法定位 X11 window id，仅走 X11 路径
            //（连接由 dispatcher 惰性建立并复用——审查项 #5）。
            // route==Window ⟺ window.is_some()，此处必然 Some。
            let win = parse_window_id(window.expect("capture_route Window requires window"))?;
            let frame = capture.capture_window(win).await.map_err(map_capture_err)?;
            write_frame_to_ppm(&frame, area, path)
        }
        CaptureRoute::Area => {
            // 区域裁剪需原始像素帧：静默 Screenshot 的 PNG 由 capture 模块
            // 解码为像素帧，与 ScreenCast / X11 同属像素链；后端随本次捕获
            // 结果一起返回，避免并发请求改写共享 active 后错配编码。
            capture_and_write_area(capture, area, path, wait).await
        }
        CaptureRoute::Full => {
            // 全链降级：静默 Screenshot → ScreenCast → X11 根窗口。
            // ScreenCast 需弹窗授权（§21.22），daemon 场景允许交互。
            let captured = capture
                .capture_with_wait(agent_shell_capture::CaptureTarget::Monitor, true, wait)
                .await
                .map_err(map_capture_err)?;
            match captured {
                CapturedFrame::Pixels(frame) => write_frame_to_ppm(&frame, None, path),
                CapturedFrame::Png(src) => copy_png(&src, path),
            }
        }
    }
}

/// 规范化并解析 `--window` 目标为 X11 窗口 id（十进制）。
///
/// 与 windows 子命令的 `native_id_matches` 同口径：剥离 `id:` 前缀与单层
/// `{...}` 花括号，覆盖 `windows list` 输出的 `{uuid}` 与裸 `uuid` 写法。
/// 剥离后仍非数字（KWin `{uuid}` 等原生 Wayland id）无法映射到 X11 窗口——
/// 窗口直捕是 X11-only 路径，返回带说明的参数错误而非裸 `invalid digit`。
fn parse_window_id(spec: &str) -> Result<u32, (RpcErrorCode, String)> {
    let trimmed = spec.trim();
    let bare = trimmed.strip_prefix("id:").unwrap_or(trimmed).trim();
    // 成对剥离：仅首尾同时为 `{`/`}` 才剥，`{42`/`42}`/`{{42}}` 原样保留
    // 交给 parse 报错（与 windows 子命令的 `strip_braces` 同口径）。
    let bare = bare
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or(bare)
        .trim();
    bare.parse::<u32>().map_err(|e| {
        (
            RpcErrorCode::InvalidParams,
            format!(
                "invalid window id {spec:?}: {e} (window capture is X11-only; \
                 Wayland `{{uuid}}` ids have no X11 window id)"
            ),
        )
    })
}

/// capture 组件错误 → RPC 错误码。
///
/// `Permission`（portal AccessDenied / 用户取消 / 无活跃图形会话）归一到
/// `Denied`，`BackendUnavailable` 保持其码，`NotSupported`（后端可用但无法
/// 满足请求参数语义）归 `InvalidParams`，其余归 `BackendError`——避免把
/// portal 会话权限问题误报为「后端不可用」。
fn map_capture_err(e: AgentShellError) -> (RpcErrorCode, String) {
    match e {
        AgentShellError::Permission(msg) => (RpcErrorCode::Denied, msg),
        AgentShellError::BackendUnavailable(msg) => (RpcErrorCode::BackendUnavailable, msg),
        AgentShellError::NotSupported(msg) => (RpcErrorCode::InvalidParams, msg),
        other => (RpcErrorCode::BackendError, other.to_string()),
    }
}
/// 区域路径按本次捕获结果的后端选编码：portal Screenshot 写 PNG，屏幕流/X11 写 PPM。
///
/// 编码与输出路径扩展名无关（C-061/AC-43）：捕获后端决定魔数。
fn write_area_frame(
    frame: &Frame,
    area: Option<[i32; 4]>,
    backend: ActiveBackend,
    path: &str,
) -> Result<CaptureResult, (RpcErrorCode, String)> {
    match backend {
        ActiveBackend::ScreenshotPortal => write_frame_to_png(frame, area, path),
        _ => write_frame_to_ppm(frame, area, path),
    }
}

/// 校验区域并夹取到帧边界。
fn crop_spec(frame: &Frame, area: Option<[i32; 4]>) -> Result<CropSpec, (RpcErrorCode, String)> {
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    let [ax, ay, aw_raw, ah_raw] = area.unwrap_or([0, 0, fw, fh]);
    if ax < 0 || ay < 0 || aw_raw < 0 || ah_raw < 0 {
        return Err((
            RpcErrorCode::InvalidParams,
            format!(
                "area coordinates must be non-negative, got X={ax} Y={ay} W={aw_raw} H={ah_raw}"
            ),
        ));
    }
    let (aw, ah) = (aw_raw.min(fw - ax).max(0), ah_raw.min(fh - ay).max(0));
    if aw == 0 || ah == 0 {
        return Err((
            RpcErrorCode::InvalidParams,
            "area outside capture bounds".into(),
        ));
    }
    Ok(CropSpec {
        ax: ax as usize,
        ay: ay as usize,
        aw: aw as usize,
        ah: ah as usize,
        stride: frame.stride,
        bpp: frame.format.bytes_per_pixel(),
        format: frame.format,
    })
}

/// 裁剪后的几何与访问参数。
struct CropSpec {
    ax: usize,
    ay: usize,
    aw: usize,
    ah: usize,
    stride: usize,
    bpp: usize,
    format: PixelFormat,
}

/// 按行基址提取裁剪后的紧凑 RGB8 数据，追加到 `out`。
///
/// bpp 与通道序按 `Frame.format` 解析（审查项 #1/#2）：X11 depth 16/8
/// 帧为 2/1 字节像素，PipeWire 可能协商 RGBA——硬编码会像素错位或红蓝反转。
fn extract_rgb(
    frame: &Frame,
    spec: &CropSpec,
    mut out: Vec<u8>,
) -> Result<Vec<u8>, (RpcErrorCode, String)> {
    out.reserve(spec.aw * spec.ah * 3);
    let data = &frame.data;

    /// 从行内第 col 个像素提取 (R, G, B)；越界返回 None（防御 stride 异常帧）。
    fn pixel_rgb(data: &[u8], base: usize, format: PixelFormat) -> Option<(u8, u8, u8)> {
        let px = data.get(base..)?;
        match format {
            // B,G,R,x → RGB。
            PixelFormat::Bgra | PixelFormat::Bgrx => {
                let p = px.get(..4)?;
                Some((p[2], p[1], p[0]))
            }
            // R,G,B,A。
            PixelFormat::Rgba => {
                let p = px.get(..4)?;
                Some((p[0], p[1], p[2]))
            }
            // RGB565 little-endian → 各通道扩展到 8 位。
            PixelFormat::Rgb565 => {
                let lo = *px.first()?;
                let hi = *px.get(1)?;
                let v = u16::from_le_bytes([lo, hi]);
                Some((
                    ((v >> 11) & 0x1F) as u8,
                    ((v >> 5) & 0x3F) as u8,
                    (v & 0x1F) as u8,
                ))
            }
            // 调色板索引：无调色板信息时按灰阶近似（depth 8 罕见，如实降级）。
            PixelFormat::Clut8 => {
                let idx = *px.first()?;
                Some((idx, idx, idx))
            }
        }
    }

    for row in 0..spec.ah {
        let row_base = (spec.ay + row) * spec.stride + spec.ax * spec.bpp;
        for col in 0..spec.aw {
            match pixel_rgb(data, row_base + col * spec.bpp, spec.format) {
                Some((r, g, b)) => {
                    // 5/6 位通道线性放大到 8 位。
                    let (r, g, b) = if spec.format == PixelFormat::Rgb565 {
                        (
                            (r << 3) | (r >> 2),
                            (g << 2) | (g >> 4),
                            (b << 3) | (b >> 2),
                        )
                    } else {
                        (r, g, b)
                    };
                    out.push(r);
                    out.push(g);
                    out.push(b);
                }
                None => {
                    return Err((
                        RpcErrorCode::BackendError,
                        format!(
                            "frame pixel out of bounds: row {row} col {col} (stride {}, bpp {})",
                            spec.stride, spec.bpp
                        ),
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// 原始像素帧写为 PPM (P6)，带可选区域裁剪。
///
/// 行基址按 stride 跳过行尾 padding；负坐标先拒绝（`as usize` 回绕会
/// 越界 panic，违反 dispatch 永不 panic 契约），W/H 夹取到捕获边界。
fn write_frame_to_ppm(
    frame: &Frame,
    area: Option<[i32; 4]>,
    path: &str,
) -> Result<CaptureResult, (RpcErrorCode, String)> {
    let spec = crop_spec(frame, area)?;
    let header = format!("P6\n{} {}\n255\n", spec.aw, spec.ah);
    let mut ppm = Vec::with_capacity(header.len() + spec.aw * spec.ah * 3);
    ppm.extend_from_slice(header.as_bytes());
    let ppm = extract_rgb(frame, &spec, ppm)?;
    write_file(path, &ppm)?;
    Ok(CaptureResult {
        width: spec.aw as u32,
        height: spec.ah as u32,
        path: path.to_string(),
    })
}

/// 裁剪后的 RGB8 像素帧写为 PNG（扩展名无关，C-061/AC-43）。
fn write_frame_to_png(
    frame: &Frame,
    area: Option<[i32; 4]>,
    path: &str,
) -> Result<CaptureResult, (RpcErrorCode, String)> {
    let spec = crop_spec(frame, area)?;
    let rgb = extract_rgb(frame, &spec, Vec::new())?;
    let mut bytes = Vec::with_capacity(rgb.len() + 64);
    {
        let mut encoder = png::Encoder::new(&mut bytes, spec.aw as u32, spec.ah as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(png_encode_error)?;
        writer.write_image_data(&rgb).map_err(png_encode_error)?;
    }
    write_file(path, &bytes)?;
    Ok(CaptureResult {
        width: spec.aw as u32,
        height: spec.ah as u32,
        path: path.to_string(),
    })
}

fn png_encode_error(e: png::EncodingError) -> (RpcErrorCode, String) {
    (RpcErrorCode::BackendError, format!("encode png: {e}"))
}

/// portal Screenshot 落盘的 PNG 复制到目标路径并读回尺寸。
///
/// 复制成功后删除源文件：门户把它落在用户图片目录（KDE 为 `~/Pictures`），
/// 调用方已按 `-f` 指定目标路径，留一份重复的全屏截图只会累积隐私残留。
///
/// 区域裁剪不经过此路径——`--area` 走 [`agent_shell_capture::CaptureDispatcher::capture_pixels`]
/// 像素链，PNG 无法裁剪，故此处无需 area 参数。
fn copy_png(src: &std::path::Path, path: &str) -> Result<CaptureResult, (RpcErrorCode, String)> {
    let data = std::fs::read(src).map_err(|e| {
        (
            RpcErrorCode::BackendError,
            format!("read {}: {e}", src.display()),
        )
    })?;
    let (w, h) = png_dimensions(&data).map_err(|e| (RpcErrorCode::BackendError, e))?;
    write_file(path, &data)?;
    if let Err(e) = std::fs::remove_file(src) {
        // 目标已写入，源清理失败不改变结果——只记日志，不让调用方误判失败。
        tracing::warn!(
            "portal screenshot source cleanup failed {}: {e}",
            src.display()
        );
    }
    Ok(CaptureResult {
        width: w,
        height: h,
        path: path.to_string(),
    })
}

fn write_file(path: &str, data: &[u8]) -> Result<(), (RpcErrorCode, String)> {
    use std::io::Write;
    let target = std::path::Path::new(path);
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    // 基线语义原地写：跟随路径上的符号链接写到它解析出的目标，不改目标 inode，
    // 因此目标的 mode 与扩展 ACL 原样保留、不可写目标仍按 `File::create` 报错。
    //
    // 并发请求可指向同一 `-f`（两个截图请求并排跑）：进程内串行让每次落盘成为
    // 一段完整写，两次截断写不会交错，最终文件必是某一次的完整产物；锁不跨调用
    // 持有，也不需要按路径分表。
    let _serialized = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = std::fs::File::create(target)
        .map_err(|e| (RpcErrorCode::BackendError, format!("create {path}: {e}")))?;
    file.write_all(data)
        .map_err(|e| (RpcErrorCode::BackendError, format!("write {path}: {e}")))
}

/// 截图落盘的进程内串行化：一次截图一次写完。
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 从 PNG 字节解析宽高（IHDR 固定偏移，无外部依赖）。
fn png_dimensions(data: &[u8]) -> Result<(u32, u32), String> {
    const SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if data.len() < 24 {
        return Err("png too short".into());
    }
    if data[..8] != SIG {
        return Err("not a PNG file".into());
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Ok((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 纯逻辑单测：区域校验/夹取语义 + PNG 头解析（不触发 X/portal 连接）。

    #[test]
    fn png_dimensions_parses_ihdr() {
        let mut data = vec![137, 80, 78, 71, 13, 10, 26, 10];
        data.extend_from_slice(&13u32.to_be_bytes()); // IHDR length
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&1920u32.to_be_bytes());
        data.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(png_dimensions(&data).unwrap(), (1920, 1080));
        // 非 PNG。
        assert!(png_dimensions(b"JFIF-something-long-enough....").is_err());
    }

    #[test]
    fn parse_window_id_accepts_braced_and_prefixed_forms() {
        assert_eq!(parse_window_id("42").unwrap(), 42);
        assert_eq!(parse_window_id("{42}").unwrap(), 42);
        assert_eq!(parse_window_id("id:42").unwrap(), 42);
        assert_eq!(parse_window_id("id:{42}").unwrap(), 42);
    }

    #[test]
    fn parse_window_id_rejects_unbalanced_braces() {
        // 成对剥离：非对称花括号不得被静默剥掉。
        for bad in ["{42", "42}", "{{42}}"] {
            let err = parse_window_id(bad).unwrap_err();
            assert_eq!(err.0, RpcErrorCode::InvalidParams, "{bad}");
        }
    }

    #[test]
    fn parse_window_id_rejects_uuid_with_clear_error() {
        // `windows list` 在 Wayland 下输出 `{uuid}`；窗口直捕是 X11-only，
        // 应报 InvalidParams 并说明原因，而非裸 `invalid digit`。
        let err = parse_window_id("{593a298c-79e4-408d-9b5e-7a3c1d2e3f4a}").unwrap_err();
        assert_eq!(err.0, RpcErrorCode::InvalidParams);
        assert!(err.1.contains("X11-only"), "{}", err.1);
    }

    #[test]
    fn area_clamping_semantics() {
        // 夹取语义：W/H 超界被夹到边界内；完全出界 → 0 → 报错。
        let geo_w = 800;
        let ax = 0;
        let aw_raw = 2000;
        let aw = aw_raw.min(geo_w - ax).max(0);
        assert_eq!(aw, 800);
        // 完全出界。
        let ax2 = 900;
        let aw2 = 100i32.min(geo_w - ax2).max(0);
        assert_eq!(aw2, 0);
    }

    #[test]
    fn write_frame_to_ppm_rejects_negative_area() {
        // 负坐标必须先于 `as usize` 回绕拒绝（永不 panic 契约）——真实调用
        // write_frame_to_ppm 锚定该分支，而非仅断言自带字面量。
        let frame = sample_frame(PixelFormat::Rgba);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        let (code, msg) =
            write_frame_to_ppm(&frame, Some([-5, -3, 100, 100]), &path.to_string_lossy())
                .unwrap_err();
        assert_eq!(code, RpcErrorCode::InvalidParams);
        assert!(
            msg.contains("area coordinates must be non-negative"),
            "{msg}"
        );
        // 拒绝发生在任何落盘之前。
        assert!(!path.exists());
    }

    /// 构造 2×1 帧：像素 0 = (R=1,G=2,B=3)，像素 1 = (R=4,G=5,B=6)，
    /// 按给定格式与 stride 打包。
    fn sample_frame(format: PixelFormat) -> agent_shell_capture::Frame {
        let bpp = format.bytes_per_pixel();
        let mut data = vec![0u8; 8 * bpp]; // 2 px/行 × 1 行 + padding 余量
        let mut put = |i: usize, c: [u8; 3]| match format {
            PixelFormat::Bgra | PixelFormat::Bgrx => {
                data[i * bpp..i * bpp + 4].copy_from_slice(&[c[2], c[1], c[0], 0]);
            }
            PixelFormat::Rgba => {
                data[i * bpp..i * bpp + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
            PixelFormat::Rgb565 => {
                let v: u16 =
                    ((c[0] as u16) >> 3) << 11 | ((c[1] as u16) >> 2) << 5 | ((c[2] as u16) >> 3);
                data[i * bpp..i * bpp + 2].copy_from_slice(&v.to_le_bytes());
            }
            PixelFormat::Clut8 => data[i * bpp] = c[0],
        };
        put(0, [1, 2, 3]);
        put(1, [4, 5, 6]);
        agent_shell_capture::Frame {
            data,
            width: 2,
            height: 1,
            stride: 2 * bpp,
            format,
        }
    }

    #[test]
    fn ppm_writer_respects_pixel_format() {
        // 审查项 #1/#2 回归锚定：bpp 与通道序必须按 Frame.format 解析。
        for fmt in [PixelFormat::Bgra, PixelFormat::Bgrx, PixelFormat::Rgba] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("out.ppm");
            let r = write_frame_to_ppm(&sample_frame(fmt), None, &path.to_string_lossy())
                .expect("write");
            assert_eq!((r.width, r.height), (2, 1), "{fmt:?}");
            let body = std::fs::read(&path).unwrap();
            // header "P6\n2 1\n255\n" = 11 字节，其后即像素数据。
            let px = &body[11..];
            assert_eq!(px, &[1, 2, 3, 4, 5, 6], "{fmt:?} must preserve RGB order");
        }
    }

    #[test]
    fn ppm_writer_rgb565_expands_channels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        let r = write_frame_to_ppm(
            &sample_frame(PixelFormat::Rgb565),
            None,
            &path.to_string_lossy(),
        )
        .expect("write");
        assert_eq!((r.width, r.height), (2, 1));
        let body = std::fs::read(&path).unwrap();
        // header "P6\n2 1\n255\n" = 11 字节。(R=1,G=2,B=3) 经 5/6 位量化为
        // (0,0,0)，(4,5,6) → R5=0/G6=1/B5=0 → 放大回 (0,4,0)。锚定通道序不互换。
        let px = &body[11..17];
        assert_eq!(px, &[0, 0, 0, 0, 4, 0], "RGB565 channels: {px:?}");
    }

    #[test]
    fn ppm_writer_short_stride_frame_errors_not_panics() {
        // stride 异常帧（data 短于声明尺寸）：报错而非 panic（永不 panic 契约）。
        let frame = agent_shell_capture::Frame {
            data: vec![0u8; 2],
            width: 100,
            height: 100,
            stride: 400,
            format: PixelFormat::Bgra,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        assert!(write_frame_to_ppm(&frame, None, &path.to_string_lossy()).is_err());
    }

    #[test]
    fn map_capture_err_classifies_portal_permission_as_denied() {
        // portal AccessDenied / 用户取消 / 无活跃图形会话 → Denied（明确错误码），
        // 不得折叠为 BackendUnavailable。
        let (code, msg) = map_capture_err(AgentShellError::Permission("denied".into()));
        assert_eq!(code, RpcErrorCode::Denied);
        assert!(msg.contains("denied"));

        let (code, _) = map_capture_err(AgentShellError::BackendUnavailable("no backend".into()));
        assert_eq!(code, RpcErrorCode::BackendUnavailable);

        let (code, _) = map_capture_err(AgentShellError::Capture("capture failed".into()));
        assert_eq!(code, RpcErrorCode::BackendError);
    }

    #[test]
    fn capture_route_selects_window_area_or_full() {
        // window 优先于 area（窗口直捕后仍可按 area 裁剪）。
        assert_eq!(capture_route(Some("42"), None), CaptureRoute::Window);
        assert_eq!(
            capture_route(Some("42"), Some([0, 0, 1, 1])),
            CaptureRoute::Window
        );
        // 仅 area → 原始像素链（跳过 portal Screenshot PNG 段）。
        assert_eq!(
            capture_route(None, Some([100, 100, 400, 300])),
            CaptureRoute::Area
        );
        // 无 window/area → 全链降级。
        assert_eq!(capture_route(None, None), CaptureRoute::Full);
    }

    #[test]
    fn map_capture_err_classifies_not_supported_as_invalid_params() {
        // 后端可用但无法满足请求参数语义（能力缺口）→ NotSupported →
        // InvalidParams，而非权限/后端错误。
        let (code, msg) = map_capture_err(AgentShellError::NotSupported(
            "requested capture target is unsupported by this backend".into(),
        ));
        assert_eq!(code, RpcErrorCode::InvalidParams);
        assert!(msg.contains("unsupported"), "unexpected msg: {msg}");
    }

    #[test]
    fn ppm_writer_crops_to_area() {
        // 2×2 RGBA 帧，4 像素值各不相同；裁剪 1×1 子区域须只输出该像素。
        // 区域裁剪是 `--area` 分支的终端步骤（capture_pixels 返回原始帧后据此裁剪）。
        let mut data = Vec::new();
        // 行 0: (0,0)=(10,20,30), (1,0)=(40,50,60)
        data.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
        // 行 1: (0,1)=(70,80,90), (1,1)=(100,110,120)
        data.extend_from_slice(&[70, 80, 90, 255, 100, 110, 120, 255]);
        let frame = agent_shell_capture::Frame {
            data,
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Rgba,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        let r =
            write_frame_to_ppm(&frame, Some([1, 1, 1, 1]), &path.to_string_lossy()).expect("write");
        assert_eq!((r.width, r.height), (1, 1));
        let body = std::fs::read(&path).unwrap();
        assert_eq!(&body[..11], b"P6\n1 1\n255\n");
        assert_eq!(&body[11..], &[100, 110, 120], "crop must emit pixel (1,1)");
    }

    /// 2×2 RGBA 帧：四个像素互不相同，用于区域裁剪断言。
    fn crop_fixture_frame() -> agent_shell_capture::Frame {
        let mut data = Vec::new();
        data.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
        data.extend_from_slice(&[70, 80, 90, 255, 100, 110, 120, 255]);
        agent_shell_capture::Frame {
            data,
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Rgba,
        }
    }

    /// portal Screenshot 选中的区域裁剪必须写 PNG，扩展名无关（C-061/AC-43）。
    #[test]
    fn area_crop_writes_png_when_portal_screenshot_selected() {
        let dir = tempfile::tempdir().unwrap();
        // `.out` 既不是 .png 也不是 .ppm：编码由选中后端决定，不由扩展名决定。
        let path = dir.path().join("area.out");
        let r = write_area_frame(
            &crop_fixture_frame(),
            Some([1, 1, 1, 1]),
            ActiveBackend::ScreenshotPortal,
            &path.to_string_lossy(),
        )
        .expect("write");
        assert_eq!((r.width, r.height), (1, 1));
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            &bytes[..8],
            &[137, 80, 78, 71, 13, 10, 26, 10],
            "portal Screenshot area output must be PNG"
        );
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
        let mut reader = decoder.read_info().expect("png info");
        let buf_size = reader.output_buffer_size().expect("png buffer size");
        let mut buf = vec![0u8; buf_size];
        let info = reader.next_frame(&mut buf).expect("png frame");
        assert_eq!((info.width, info.height), (1, 1));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(
            &buf[..info.buffer_size()],
            &[100, 110, 120],
            "cropped pixel (1,1) must be encoded unchanged"
        );
    }

    /// ScreenCast / X11 像素链的区域裁剪保持 PPM(P6)，扩展名无关。
    #[test]
    fn area_crop_stays_ppm_for_screencast_and_x11() {
        for selected in [ActiveBackend::ScreenCast, ActiveBackend::X11] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("area.png");
            let r = write_area_frame(
                &crop_fixture_frame(),
                Some([1, 1, 1, 1]),
                selected,
                &path.to_string_lossy(),
            )
            .expect("write");
            assert_eq!((r.width, r.height), (1, 1));
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                bytes.starts_with(b"P6\n1 1\n255\n"),
                "screencast/x11 area must stay PPM even with a .png name: {:?}",
                &bytes[..12]
            );
            assert_eq!(&bytes[11..], &[100, 110, 120]);
        }
    }

    /// 多线程并发：两个区域请求的真实后端不同，逐帧断言魔数与自身后端一致。
    ///
    /// 测试源在捕获期间让共享活动后端被改写为 ScreenshotPortal：若实现还
    /// 在 `await` 后读共享 `selected_backend()`，ScreenCast 帧会被错写成 PNG。
    struct ConcurrentAreaProbe {
        own: ActiveBackend,
        shared_backend: std::sync::Arc<std::sync::Mutex<Option<ActiveBackend>>>,
        barrier: std::sync::Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl AreaCaptureSource for ConcurrentAreaProbe {
        async fn capture_pixels_with_backend(
            &self,
            _wait: std::time::Duration,
        ) -> Result<agent_shell_capture::PixelCapture, AgentShellError> {
            self.barrier.wait().await;
            {
                let mut active = self.shared_backend.lock().unwrap();
                *active = Some(ActiveBackend::ScreenshotPortal);
            }
            self.barrier.wait().await;
            Ok(agent_shell_capture::PixelCapture {
                frame: crop_fixture_frame(),
                backend: self.own,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_area_captures_pair_each_frame_with_its_own_backend() {
        let shared_backend = std::sync::Arc::new(std::sync::Mutex::new(None));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let dir = tempfile::tempdir().unwrap();
        let screenshot_path = dir.path().join("screenshot.out");
        let screencast_path = dir.path().join("screencast.out");
        let screenshot_output = screenshot_path.to_string_lossy().into_owned();
        let screencast_output = screencast_path.to_string_lossy().into_owned();
        let screenshot_task = tokio::spawn({
            let probe = ConcurrentAreaProbe {
                own: ActiveBackend::ScreenshotPortal,
                shared_backend: std::sync::Arc::clone(&shared_backend),
                barrier: std::sync::Arc::clone(&barrier),
            };
            async move {
                capture_and_write_area(
                    &probe,
                    Some([1, 1, 1, 1]),
                    &screenshot_output,
                    std::time::Duration::ZERO,
                )
                .await
            }
        });
        let screencast_task = tokio::spawn({
            let probe = ConcurrentAreaProbe {
                own: ActiveBackend::ScreenCast,
                shared_backend: std::sync::Arc::clone(&shared_backend),
                barrier: std::sync::Arc::clone(&barrier),
            };
            async move {
                capture_and_write_area(
                    &probe,
                    Some([1, 1, 1, 1]),
                    &screencast_output,
                    std::time::Duration::ZERO,
                )
                .await
            }
        });
        screenshot_task
            .await
            .expect("join screenshot task")
            .expect("screenshot area write");
        screencast_task
            .await
            .expect("join screencast task")
            .expect("screencast area write");

        let png_bytes = std::fs::read(&screenshot_path).unwrap();
        assert_eq!(
            &png_bytes[..8],
            &[137, 80, 78, 71, 13, 10, 26, 10],
            "ScreenshotPortal frame must stay PNG even when shared active was rewritten"
        );
        let ppm_bytes = std::fs::read(&screencast_path).unwrap();
        assert!(
            ppm_bytes.starts_with(b"P6\n1 1\n255\n"),
            "ScreenCast frame must stay PPM(P6), not follow another request's backend: {:?}",
            &ppm_bytes[..ppm_bytes.len().min(12)]
        );
        assert_eq!(
            *shared_backend.lock().unwrap(),
            Some(ActiveBackend::ScreenshotPortal),
            "probe must exercise a rewritten shared active backend"
        );
    }

    /// PNG 落盘路径：读源尺寸 → 复制到目标 → 清理源文件。
    #[test]
    fn copy_png_reads_dimensions_copies_and_removes_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("portal.png");
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        std::fs::write(&src, &png).unwrap();
        let target = dir.path().join("nested/out.png");

        let result = copy_png(&src, &target.to_string_lossy()).expect("copy");
        assert_eq!((result.width, result.height), (640, 480));
        assert_eq!(result.path, target.to_string_lossy());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            png,
            "target bytes must match source"
        );
        assert!(!src.exists(), "portal source must be removed after copy");
    }

    #[test]
    fn copy_png_missing_source_is_backend_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.png");
        let (code, msg) =
            copy_png(&missing, &dir.path().join("out.png").to_string_lossy()).unwrap_err();
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("missing.png"), "{msg}");
    }

    #[test]
    fn png_dimensions_rejects_short_and_bad_signature() {
        assert_eq!(png_dimensions(&[0u8; 23]).unwrap_err(), "png too short");
        let mut bad = vec![0u8; 32];
        bad[..8].copy_from_slice(b"NOTPNG!!");
        assert_eq!(png_dimensions(&bad).unwrap_err(), "not a PNG file");
    }

    #[test]
    fn write_file_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c/out.bin");
        write_file(&path.to_string_lossy(), b"payload").expect("write");
        assert_eq!(std::fs::read(&path).unwrap(), b"payload");
    }

    /// 同一 `-f` 的并发写：落盘序列化后两次截断写不交错——最终文件必是某一次的
    /// 完整产物（叠加或截断的产物会同时含两种字节值），目录里也不留临时文件。
    ///
    /// 不在这里断言「读者任何时刻都看到完整产物」：原地写本来就有截断窗口（基线
    /// 语义），要消除它只能换 inode 改名，那会改变符号链接与 ACL 语义。
    #[test]
    fn concurrent_writes_finish_as_one_complete_capture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.ppm");
        let small = vec![0xAAu8; 1 << 20];
        let large = vec![0xBBu8; 3 << 20];
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut writers = Vec::new();
        for data in [small.clone(), large.clone()] {
            let path = path.clone();
            let stop = std::sync::Arc::clone(&stop);
            writers.push(std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    write_file(&path.to_string_lossy(), &data).expect("concurrent write");
                }
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for writer in writers {
            writer.join().expect("writer");
        }

        let last = std::fs::read(&path).unwrap();
        assert!(
            last == small || last == large,
            "the final file must be exactly one complete capture (mixed or truncated \
             content means the two writes interleaved): {} bytes, ends {:?}",
            last.len(),
            [last.first(), last.last()]
        );
        assert_no_temp_leftovers(dir.path());
    }

    #[test]
    fn write_frame_rejects_area_entirely_outside_bounds() {
        let frame = sample_frame(PixelFormat::Rgba);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        let (code, msg) =
            write_frame_to_ppm(&frame, Some([50, 0, 10, 10]), &path.to_string_lossy()).unwrap_err();
        assert_eq!(code, RpcErrorCode::InvalidParams);
        assert!(msg.contains("outside capture bounds"), "{msg}");
        assert!(
            !path.exists(),
            "invalid area must not create a partial file"
        );
    }

    #[test]
    fn ppm_writer_clut8_expands_index_as_gray() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ppm");
        let r = write_frame_to_ppm(
            &sample_frame(PixelFormat::Clut8),
            None,
            &path.to_string_lossy(),
        )
        .expect("write");
        assert_eq!((r.width, r.height), (2, 1));
        let body = std::fs::read(&path).unwrap();
        // sample_frame 的 Clut8 写入 c[0]：像素 0 = 1、像素 1 = 4。
        assert_eq!(&body[11..], &[1, 1, 1, 4, 4, 4]);
    }

    /// 原地写保持目标 inode：umask 022 下重写 0600 截图仍是 0600（不改、也不放大
    /// 目标权限），新文件按 umask 取 0644。PNG 复制与 PPM 写入同一发布路径。
    #[test]
    fn rewrite_keeps_the_existing_file_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();

        // 基线：新文件受 umask 约束。
        let fresh = dir.path().join("fresh.ppm");
        write_file(&fresh.to_string_lossy(), b"new").expect("write fresh");
        let fresh_mode = std::fs::metadata(&fresh).unwrap().mode() & 0o777;
        assert_eq!(
            fresh_mode & 0o022,
            0,
            "a fresh capture follows umask: {fresh_mode:o}"
        );

        // PPM 路径：已有 0600 重写后仍是 0600。
        let ppm = dir.path().join("shot.ppm");
        std::fs::write(&ppm, b"old").unwrap();
        std::fs::set_permissions(&ppm, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_frame_to_ppm(
            &sample_frame(PixelFormat::Rgba),
            None,
            &ppm.to_string_lossy(),
        )
        .expect("ppm rewrite");
        assert_eq!(
            std::fs::metadata(&ppm).unwrap().mode() & 0o777,
            0o600,
            "rewriting an existing 0600 capture must keep it 0600"
        );

        // PNG 路径（portal 复制）：同样保持原模式。
        let src = dir.path().join("portal.png");
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        png.extend_from_slice(&[0u8; 8]);
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        std::fs::write(&src, &png).unwrap();
        let png_target = dir.path().join("shot.png");
        std::fs::write(&png_target, b"old").unwrap();
        std::fs::set_permissions(&png_target, std::fs::Permissions::from_mode(0o600)).unwrap();
        copy_png(&src, &png_target.to_string_lossy()).expect("copy png");
        assert_eq!(
            std::fs::metadata(&png_target).unwrap().mode() & 0o777,
            0o600,
            "rewriting an existing 0600 portal capture must keep it 0600"
        );
        assert_no_temp_leftovers(dir.path());
    }

    /// 不可写目标：原地写按 `File::create` 的 EACCES 报错，原文件内容与模式不动。
    #[test]
    fn rewrite_refuses_a_read_only_target_without_touching_it() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shot.ppm");
        std::fs::write(&target, b"original").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400)).unwrap();

        let (code, msg) = write_file(&target.to_string_lossy(), b"replacement").unwrap_err();
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("shot.ppm"), "{msg}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"original",
            "a refused write must leave the original capture untouched"
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().mode() & 0o777,
            0o400,
            "a refused write must keep the original mode"
        );
        assert_no_temp_leftovers(dir.path());
    }

    /// 不可写目录：创建目标文件即失败，目标保持原状、目录里不产生临时文件。
    #[test]
    fn write_into_a_read_only_directory_fails_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("shot.ppm");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        // 目录不可写时新建输出文件即失败（原地写语义：已有可写文件仍可重写，
        // 那是基线行为，不在这里断言）。
        let (code, msg) = write_file(&target.to_string_lossy(), b"replacement").unwrap_err();
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("create"), "{msg}");
        assert!(
            !target.exists(),
            "a failed create must not leave a destination file"
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_no_temp_leftovers(&locked);
    }

    /// `-f` 指向符号链接：写穿到链接解析出的目标，链接本身保留（不替换 inode）。
    #[test]
    fn symlink_target_is_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.ppm");
        std::fs::write(&target, b"old").unwrap();
        let link = dir.path().join("link.ppm");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_file(&link.to_string_lossy(), b"payload").expect("write through symlink");

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink itself must survive the write"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"payload",
            "bytes must land in the link's resolved target"
        );
        assert_no_temp_leftovers(dir.path());
    }

    /// 目录里不得残留 `.tmp-` 临时文件。
    fn assert_no_temp_leftovers(dir: &std::path::Path) {
        let leftovers: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files must not be left behind: {leftovers:?}"
        );
    }
}
