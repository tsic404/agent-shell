//! 区域截图裁剪与非法区域（设计用例 TC-capture-03，AC-42，P0）。
//!
//! - 场景：`screenshot --area X,Y,W,H` 的裁剪与边界
//! - 判据：图像尺寸与内容对应指定区域；非法区域行为可解释
//! - 执行：`cargo test -p agent-shell-acceptance --test area-capture-crops-exact-region`
//!
//! 判定面是真实 `screenshot.capture` 的区域路由：门户 PNG 在捕获组件内解码为
//! 像素、daemon 按区域裁剪并按选中后端写 PNG（portal-screenshot）。样例 PNG 的
//! 像素由夹具确定，故可逐像素断言裁剪结果；负坐标/越界/零尺寸给出 InvalidParams 且不落盘。

use std::path::Path;

use acceptance::portal::serve_screenshot_portal;
use acceptance::{sample_png, Fixture, PortalBehaviour, PrivateBus, ScreenshotMock};
use agent_shell_rpc::{method, RpcErrorCode};
use serde_json::json;

/// 样例 PNG 的像素（编码见 `acceptance::sample_png`）。
fn pixel(x: i32, y: i32) -> [u8; 3] {
    [
        ((x * 60 + 10) % 256) as u8,
        ((y * 80 + 20) % 256) as u8,
        (((x + y) * 40 + 30) % 256) as u8,
    ]
}

fn area_params(output: &Path, area: [i32; 4]) -> serde_json::Value {
    json!({
        "window": null,
        "area": area,
        "output_path": output.display().to_string(),
    })
}

fn file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .count()
}

/// 断言 PNG 的尺寸与逐像素内容（裁剪后仍按 portal-screenshot 写 PNG）。
fn assert_png_crop(path: &Path, width: u32, height: u32, pixels: &[(i32, i32)]) {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let bytes = std::fs::read(path).expect("png exists");
    assert_eq!(&bytes[..8], &PNG_MAGIC, "area output must be PNG");
    let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    let mut reader = decoder.read_info().expect("png info");
    assert_eq!(
        (reader.info().width, reader.info().height),
        (width, height),
        "PNG header dimensions must match the cropped area"
    );
    let buf_size = reader.output_buffer_size().expect("png buffer size");
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).expect("png frame");
    assert_eq!((info.width, info.height), (width, height));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    let expected: Vec<u8> = pixels.iter().flat_map(|(x, y)| pixel(*x, *y)).collect();
    assert_eq!(
        &buf[..info.buffer_size()],
        expected.as_slice(),
        "cropped pixels must match the area"
    );
}

#[tokio::test]
async fn area_capture_crops_exact_region_and_rejects_invalid_area() {
    let portal_dir = tempfile::tempdir().expect("portal temp");
    let out_dir = tempfile::tempdir().expect("output temp");
    let bus = PrivateBus::start();
    let mock = ScreenshotMock::new(portal_dir.path().to_path_buf(), sample_png());
    let _portal = serve_screenshot_portal(&bus, mock.clone()).await;
    let mut fixture =
        Fixture::start_with_env(&[("DBUS_SESSION_BUS_ADDRESS", bus.address().to_string())]).await;

    // 内部区域：2×2，逐像素对应。
    let output = out_dir.path().join("area.ppm");
    let result = fixture
        .call_ok(
            method::SCREENSHOT_CAPTURE,
            Some(area_params(&output, [1, 1, 2, 2])),
        )
        .await;
    assert_eq!(result.get("width"), Some(&json!(2)));
    assert_eq!(result.get("height"), Some(&json!(2)));
    assert_png_crop(&output, 2, 2, &[(1, 1), (2, 1), (1, 2), (2, 2)]);

    // 越界区域：裁剪到捕获边界（右下 1×1）。
    let clipped = out_dir.path().join("clipped.ppm");
    let result = fixture
        .call_ok(
            method::SCREENSHOT_CAPTURE,
            Some(area_params(&clipped, [3, 2, 10, 10])),
        )
        .await;
    assert_eq!(result.get("width"), Some(&json!(1)));
    assert_eq!(result.get("height"), Some(&json!(1)));
    assert_png_crop(&clipped, 1, 1, &[(3, 2)]);

    // 非法区域：负坐标 / 零尺寸 / 完全在界外 → InvalidParams 且不落盘。
    let invalid = out_dir.path().join("invalid.ppm");
    for (area, expected) in [
        ([-1, 0, 1, 1], "area coordinates must be non-negative"),
        ([0, 0, 0, 0], "area outside capture bounds"),
        ([9, 9, 1, 1], "area outside capture bounds"),
    ] {
        let calls_before = mock.calls();
        let error = fixture
            .call_err(
                method::SCREENSHOT_CAPTURE,
                Some(area_params(&invalid, area)),
            )
            .await;
        assert_eq!(error.code, RpcErrorCode::InvalidParams as i32);
        assert!(
            error.message.contains(expected),
            "area {area:?} must explain rejection ({expected:?}): {}",
            error.message
        );
        assert!(!invalid.exists(), "invalid area must not write a file");
        assert!(
            mock.calls() > calls_before,
            "area validation happens after capture: the portal call is observable"
        );
    }

    // 形状错误在参数解析层拒绝，不触达捕获链。
    let calls_before = mock.calls();
    let error = fixture
        .call_err(
            method::SCREENSHOT_CAPTURE,
            Some(json!({
                "window": null,
                "area": [0, 0, 10],
                "output_path": invalid.display().to_string(),
            })),
        )
        .await;
    assert_eq!(error.code, RpcErrorCode::InvalidParams as i32);
    assert_eq!(mock.calls(), calls_before);

    // 静默 Screenshot 快速失败、交互 Screenshot 随后成功：区域路径必须消费
    // 交互 PNG 的像素并清理门户产物，而不是报「未解码为像素」。
    mock.set_behaviour(PortalBehaviour::Cancel);
    mock.set_interactive_behaviour(PortalBehaviour::Success);
    assert_eq!(
        file_count(portal_dir.path()),
        0,
        "previous successful portal sources must already be cleaned up"
    );
    let interactive = out_dir.path().join("interactive-area.ppm");
    let result = fixture
        .call_ok(
            method::SCREENSHOT_CAPTURE,
            Some(area_params(&interactive, [1, 1, 2, 2])),
        )
        .await;
    assert_eq!(result.get("width"), Some(&json!(2)));
    assert_eq!(result.get("height"), Some(&json!(2)));
    assert_png_crop(&interactive, 2, 2, &[(1, 1), (2, 1), (1, 2), (2, 2)]);
    assert_eq!(
        file_count(portal_dir.path()),
        0,
        "interactive portal source must be removed after decoding"
    );
}
