//! freedesktop portal 公共设施（设计文档 §13.2/§13.3）。
//!
//! portal 调用的响应通过 `org.freedesktop.portal.Request` 对象的
//! `Response` 信号返回；调用方在 options 里传 `handle_token`，
//! Request 路径即 `/<sender>/<token>`。本模块提供：
//! - [`portal_proxy`]：构造指向 `org.freedesktop.portal.Desktop` 的通用代理；
//! - [`prepare_response_stream`] / [`drain_response_with_timeout`]：先订阅 `Response` 信号再发请求（避免竞态）；
//! - [`wait_for_response`]：调用后订阅的旧路径（仅适用于 `Screenshot` 等单步调用）。

use std::future::Future;
use std::time::Duration;

use agent_shell_core::error::{AgentShellError, Result};
use ordered_stream::OrderedStreamExt as _;
use zbus::zvariant::ObjectPath;

pub const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// portal/DBus 方法调用的短退避（§19 短退避）。portal GetSession 就绪竞态
/// 通常在百毫秒级恢复；Screenshot 与 ScreenCast 建会话共用此值，避免分叉调参。
pub const PORTAL_RETRY_BACKOFF: Duration = Duration::from_millis(150);

/// 构造指向 portal 服务的通用代理（interface 由调用方给定）。
pub async fn portal_proxy<'a>(
    conn: &zbus::Connection,
    interface: &'a str,
) -> zbus::Result<zbus::Proxy<'a>> {
    zbus::Proxy::new(conn, PORTAL_SERVICE, PORTAL_PATH, interface).await
}

/// 取消未完成的 portal Request（`org.freedesktop.portal.Request.Close`）。
///
/// 调用方负责用 [`tokio::time::timeout`] 给该调用封顶：portal 无响应时
/// Close 本身也可能挂住。对已结束的请求调用会返回错误，调用方可忽略。
pub async fn close_portal_request(conn: &zbus::Connection, path: &str) -> Result<()> {
    conn.call_method(
        Some(PORTAL_SERVICE),
        path,
        Some("org.freedesktop.portal.Request"),
        "Close",
        &(),
    )
    .await
    .map_err(|e| AgentShellError::DBus(format!("Close request {path}: {e}")))?;
    Ok(())
}

/// 将 D-Bus unique name 编码为 portal Request 路径的 sender 段。
///
/// `":1.42"` → `"1_42"`——xdg-desktop-portal handle_token 路径编码规则：
/// 去掉前导 `':'`，将 `'.'` 替换为 `'_'`。
fn encode_sender_part(unique_name: &str) -> String {
    unique_name.trim_start_matches(':').replace('.', "_")
}

/// 从连接的 unique name 计算 portal Request 路径的 sender 段。
///
/// 返回 `None` 当连接尚未获得 unique name（理论上 session bus 总有）。
pub fn sender_part(conn: &zbus::Connection) -> Option<String> {
    conn.unique_name().map(|n| encode_sender_part(n.as_str()))
}

/// 在发送 portal 方法调用 **之前** 订阅指定 Request 路径上的 `Response` 信号。
///
/// `request_path` 由调用方按 `handle_token` 规则预算：
/// `/org/freedesktop/portal/desktop/request/<sender>/<token>`。
/// 先订阅再发请求，避免后端在订阅前就回复导致信号丢失（竞态）。
/// 流交给 [`drain_response_with_timeout`] 消费。
pub async fn prepare_response_stream(
    conn: &zbus::Connection,
    request_path: &ObjectPath<'_>,
) -> Result<zbus::MessageStream, AgentShellError> {
    #[cfg(feature = "portal-test-hooks")]
    test_hooks::apply(request_path).await;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .map_err(|e| AgentShellError::DBus(format!("match rule interface: {e}")))?
        .member("Response")
        .map_err(|e| AgentShellError::DBus(format!("match rule member: {e}")))?
        .path(request_path.clone())
        .map_err(|e| AgentShellError::DBus(format!("match rule path: {e}")))?
        .build();
    zbus::MessageStream::for_match_rule(rule, conn, Some(4))
        .await
        .map_err(|e| AgentShellError::DBus(format!("signal stream: {e}")))
}

/// 验收夹具专用：在订阅注册（总线 AddMatch）前注入延迟。
///
/// 生产构建不编译本模块；仅 `portal-test-hooks` feature 开启时，
/// [`prepare_response_stream`] 才读取该配置。用于证明建立截止覆盖
/// `MessageStream::for_match_rule` 的等待，而不只是后续方法调用。
#[cfg(feature = "portal-test-hooks")]
pub mod test_hooks {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use zbus::zvariant::ObjectPath;

    static DELAY_MS: AtomicU64 = AtomicU64::new(0);
    static PATH_CONTAINS: Mutex<Option<String>> = Mutex::new(None);
    static WORKER_START_DELAY_MS: Mutex<u64> = Mutex::new(0);
    static FRAME_WAIT_TIMEOUT_MS: Mutex<Option<u64>> = Mutex::new(None);
    static SYNTHETIC_FRAME: Mutex<Option<crate::types::Frame>> = Mutex::new(None);

    /// 对包含 `path_contains` 的 Request 路径延迟 `delay` 后注册订阅。
    pub fn set_subscribe_delay(path_contains: &str, delay: Duration) {
        *PATH_CONTAINS.lock().expect("subscribe delay path") = Some(path_contains.to_owned());
        DELAY_MS.store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    /// 清除延迟；后续订阅立即注册。
    pub fn clear_subscribe_delay() {
        DELAY_MS.store(0, Ordering::SeqCst);
        *PATH_CONTAINS.lock().expect("subscribe delay path") = None;
    }

    /// 延迟 PipeWire worker 启动，模拟清理截止内 worker 尚未退出。
    pub fn set_worker_start_delay(delay: Duration) {
        *WORKER_START_DELAY_MS.lock().expect("worker delay") = delay.as_millis() as u64;
    }

    /// 清除 worker 启动延迟。
    pub fn clear_worker_start_delay() {
        *WORKER_START_DELAY_MS.lock().expect("worker delay") = 0;
    }

    pub(crate) fn apply_worker_start_delay() {
        let ms = *WORKER_START_DELAY_MS.lock().expect("worker delay");
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    /// 覆盖 `capture_frame` 的无帧等待上限，避免回归用例遗留长阻塞任务。
    pub fn set_frame_wait_timeout(timeout: Duration) {
        *FRAME_WAIT_TIMEOUT_MS.lock().expect("frame wait timeout") =
            Some(timeout.as_millis() as u64);
    }

    /// 恢复默认的无帧等待上限。
    pub fn clear_frame_wait_timeout() {
        *FRAME_WAIT_TIMEOUT_MS.lock().expect("frame wait timeout") = None;
    }

    pub(crate) fn frame_wait_timeout() -> Option<Duration> {
        FRAME_WAIT_TIMEOUT_MS
            .lock()
            .expect("frame wait timeout")
            .map(Duration::from_millis)
    }

    /// 用给定帧替代 PipeWire worker 的产出：验收环境没有真实屏幕流，
    /// 暖会话回归仍需证明已建会话能直接出图。
    pub fn set_synthetic_frame(frame: crate::types::Frame) {
        *SYNTHETIC_FRAME.lock().expect("synthetic frame") = Some(frame);
    }

    /// 恢复真实 PipeWire 取帧。
    pub fn clear_synthetic_frame() {
        *SYNTHETIC_FRAME.lock().expect("synthetic frame") = None;
    }

    pub(crate) fn synthetic_frame() -> Option<crate::types::Frame> {
        SYNTHETIC_FRAME.lock().expect("synthetic frame").clone()
    }

    pub(crate) async fn apply(request_path: &ObjectPath<'_>) {
        let ms = DELAY_MS.load(Ordering::SeqCst);
        if ms == 0 {
            return;
        }
        let matches = {
            let guard = PATH_CONTAINS.lock().expect("subscribe delay path");
            guard
                .as_deref()
                .is_none_or(|needle| request_path.as_str().contains(needle))
        };
        if matches {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }
}

/// 消费 [`prepare_response_stream`] 预订阅的流，等待 `Response` 信号。
///
/// 返回 `(response_code, results)`；超时按 §19.3 各通道配置由调用方控制。
/// response_code：0 = 成功，1 = 用户取消，2 = 其它错误。
///
/// `format_step` 为调用方提供的步骤标签（如 `Start`），超时时拼进错误
/// 信息——ScreenCast 多步流程里便于直接定位卡在哪一步。
pub async fn drain_response_with_timeout(
    stream: &mut zbus::MessageStream,
    timeout: Duration,
    format_step: &str,
) -> Result<(u32, std::collections::HashMap<String, zvariant::OwnedValue>), AgentShellError> {
    let wait = async {
        let Some(msg) = stream.next().await else {
            return Err(AgentShellError::DBus(
                "Request signal stream ended before Response".into(),
            ));
        };
        let msg = msg.map_err(|e| AgentShellError::DBus(format!("signal read: {e}")))?;
        let body = msg.body();
        let (code, results): (u32, std::collections::HashMap<String, zvariant::OwnedValue>) = body
            .deserialize()
            .map_err(|e| AgentShellError::DBus(format!("Response body: {e}")))?;
        if code != 0 {
            return Err(AgentShellError::Permission(format!(
                "portal request denied (response code {code})"
            )));
        }
        Ok((code, results))
    };
    tokio::time::timeout(timeout, wait).await.map_err(|_| {
        AgentShellError::Timeout(format!(
            "portal {format_step} Response timed out after {}s (no Response signal on the request path)",
            timeout.as_secs()
        ))
    })?
}

/// 等待 portal Request 的 Response 信号，返回 `(response_code, results)`。
///
/// `request_path` 来自 portal 方法的返回值；超时按 §19.3 各通道配置由调用方控制。
/// response_code：0 = 成功，1 = 用户取消，2 = 其它错误。
pub async fn wait_for_response(
    conn: &zbus::Connection,
    request_path: &ObjectPath<'_>,
    timeout: Duration,
) -> Result<(u32, std::collections::HashMap<String, zvariant::OwnedValue>), AgentShellError> {
    // 兼容路径同样要建立 proxy 并注册 Response 订阅；钩子用于复现慢总线。
    #[cfg(feature = "portal-test-hooks")]
    test_hooks::apply(request_path).await;
    // Request 对象路径以 sender unique name 为前缀，直接在其上监听 Response。
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        request_path,
        "org.freedesktop.portal.Request",
    )
    .await
    .map_err(|e| agent_shell_core::error::AgentShellError::DBus(format!("Request proxy: {e}")))?;

    let mut stream = proxy.receive_signal("Response").await.map_err(|e| {
        agent_shell_core::error::AgentShellError::DBus(format!("Response signal: {e}"))
    })?;

    let wait = async {
        // Response 信号首条即终态（0=成功 / 1=取消 / 2=错误）；流结束视为失败。
        let Some(msg) = stream.next().await else {
            return Err(agent_shell_core::error::AgentShellError::DBus(
                "Request signal stream ended before Response".into(),
            ));
        };
        let body = msg.body();
        let (code, results): (u32, std::collections::HashMap<String, zvariant::OwnedValue>) =
            body.deserialize().map_err(|e| {
                agent_shell_core::error::AgentShellError::DBus(format!("Response body: {e}"))
            })?;
        if code != 0 {
            return Err(agent_shell_core::error::AgentShellError::Permission(
                format!("portal request denied (response code {code})"),
            ));
        }
        Ok((code, results))
    };

    tokio::time::timeout(timeout, wait).await.map_err(|_| {
        agent_shell_core::error::AgentShellError::Timeout(format!(
            "portal Response timed out after {}s",
            timeout.as_secs()
        ))
    })?
}

/// 从结果字典取字符串字段。
pub fn string_field<'v>(
    results: &'v std::collections::HashMap<String, zvariant::OwnedValue>,
    key: &str,
) -> Option<&'v str> {
    let v = results.get(key)?;
    v.downcast_ref::<&str>().ok()
}

/// `file://` URI → 本地路径。
pub fn uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    Some(std::path::PathBuf::from(percent_decode(
        rest.split('?').next()?,
    )))
}

/// 最小百分比解码（file URI 常见 %20 等）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = match std::str::from_utf8(&bytes[i + 1..i + 3]) {
                Ok(h) => h,
                Err(_) => {
                    out.push(bytes[i]);
                    i += 1;
                    continue;
                }
            };
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// 短退避重试 portal/DBus 调用（§19 短退避）。
///
/// 仅重试瞬时错误：`Permission`（用户拒绝 / 无活跃图形会话的 AccessDenied）
/// 与 `Timeout` 语义明确，立即返回不重试；其余（D-Bus 竞态、Capture 失败等）
/// 按短退避重试，至多 `attempts` 次（含首次）。`attempts == 0` 归一到 1 次
/// 尝试（而非 panic）。
pub async fn retry_transient<T, F, Fut>(
    attempts: u32,
    backoff: Duration,
    mut f: F,
) -> agent_shell_core::error::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = agent_shell_core::error::Result<T>>,
{
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e @ (AgentShellError::Permission(_) | AgentShellError::Timeout(_))) => {
                return Err(e);
            }
            Err(e) => {
                if attempt + 1 < attempts {
                    tracing::warn!(attempt, "portal/DBus call failed, retrying: {e}");
                    tokio::time::sleep(backoff).await;
                }
                last = Some(e);
            }
        }
    }
    Err(last.expect("retry loop ran at least once"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_parses() {
        assert_eq!(
            uri_to_path("file:///home/u/screenshot.png"),
            Some(std::path::PathBuf::from("/home/u/screenshot.png"))
        );
    }

    #[test]
    fn file_uri_with_query_and_percent() {
        assert_eq!(
            uri_to_path("file:///tmp/a%20b.png?token=1"),
            Some(std::path::PathBuf::from("/tmp/a b.png"))
        );
    }

    #[test]
    fn non_file_uri_rejected() {
        assert_eq!(uri_to_path("https://example.com/x.png"), None);
    }

    #[test]
    fn percent_decode_plain() {
        assert_eq!(percent_decode("/a/b%20c"), "/a/b c");
        assert_eq!(percent_decode("/plain"), "/plain");
    }

    #[test]
    fn encode_sender_part_strips_colon_and_dots() {
        // ":1.42" → "1_42"——portal handle_token 路径编码规则。
        assert_eq!(encode_sender_part(":1.42"), "1_42");
        assert_eq!(encode_sender_part(":1.99"), "1_99");
        assert_eq!(encode_sender_part(":1.0"), "1_0");
    }

    #[tokio::test]
    async fn retry_transient_retries_db_errors_and_gives_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let err = retry_transient(3, Duration::from_millis(1), || async {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                Err::<(), _>(AgentShellError::DBus("transient".into()))
            } else {
                Err::<(), _>(AgentShellError::Capture("final".into()))
            }
        })
        .await
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(matches!(err, AgentShellError::Capture(_)));
    }
    #[tokio::test]
    async fn retry_transient_succeeds_after_transient_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let v = retry_transient(3, Duration::from_millis(1), || async {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(AgentShellError::DBus("transient".into()))
            } else {
                Ok(42u32)
            }
        })
        .await
        .expect("second attempt succeeds");
        assert_eq!(v, 42);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_transient_does_not_retry_permission_or_timeout() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for kind in ["permission", "timeout"] {
            let calls = AtomicUsize::new(0);
            let ret = retry_transient(3, Duration::from_millis(1), || {
                let calls = &calls;
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let err = if kind == "permission" {
                        AgentShellError::Permission("denied".into())
                    } else {
                        AgentShellError::Timeout("timed out".into())
                    };
                    Err::<u32, _>(err)
                }
            })
            .await;
            assert!(ret.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry for {kind}");
        }
    }

    /// `attempts == 0` 归一到 1 次尝试，返回错误而非 panic。
    #[tokio::test]
    async fn retry_transient_zero_attempts_returns_error_not_panic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let err = retry_transient(0, Duration::from_millis(1), || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(AgentShellError::DBus("fail".into()))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, AgentShellError::DBus(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// `portal_proxy` 使用 portal 服务/对象路径，interface 由调用方给定。
    #[tokio::test]
    async fn portal_proxy_uses_portal_coordinates() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let proxy = portal_proxy(&conn, "org.freedesktop.portal.Screenshot")
            .await
            .expect("proxy construction must not require an owner");
        assert_eq!(proxy.destination(), PORTAL_SERVICE);
        assert_eq!(proxy.path().as_str(), PORTAL_PATH);
        assert_eq!(proxy.interface(), "org.freedesktop.portal.Screenshot");
    }

    /// 私有 bus 上的 unique name 经 portal 路径编码：去 `:`、`.`→`_`。
    #[tokio::test]
    async fn sender_part_encodes_private_bus_unique_name() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let unique = conn.unique_name().expect("private bus assigns a name");
        let expected = unique.as_str().trim_start_matches(':').replace('.', "_");
        assert_eq!(sender_part(&conn).as_deref(), Some(expected.as_str()));
        assert!(!expected.contains(':'));
        assert!(!expected.contains('.'));
    }

    /// 预订阅流收到 Response：解析 code 与 results 字典。
    #[tokio::test]
    async fn prepared_stream_drains_successful_response() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_1/tok").unwrap();
        let mut stream = prepare_response_stream(&conn, &path).await.expect("stream");
        let emitter = conn.clone();
        let emit_path = path.as_str().to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            emit_response(
                &emitter,
                &emit_path,
                0,
                response_with_uri("file:///tmp/x.png"),
            )
            .await;
        });
        let (code, results) =
            drain_response_with_timeout(&mut stream, Duration::from_secs(2), "Screenshot")
                .await
                .expect("response");
        assert_eq!(code, 0);
        assert_eq!(string_field(&results, "uri"), Some("file:///tmp/x.png"));
    }

    /// 非零响应码归一到 Permission（取消/拒绝不重试）。
    #[tokio::test]
    async fn prepared_stream_maps_denied_response_to_permission() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_2/tok").unwrap();
        let mut stream = prepare_response_stream(&conn, &path).await.expect("stream");
        let emitter = conn.clone();
        let emit_path = path.as_str().to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            emit_response(&emitter, &emit_path, 1, std::collections::HashMap::new()).await;
        });
        let err = drain_response_with_timeout(&mut stream, Duration::from_secs(2), "Start")
            .await
            .unwrap_err();
        match err {
            AgentShellError::Permission(msg) => assert!(msg.contains("response code 1"), "{msg}"),
            other => panic!("expected Permission, got {other:?}"),
        }
    }

    /// 无 Response 时超时错误必须带上步骤标签，便于定位卡在哪一步。
    #[tokio::test]
    async fn prepared_stream_timeout_names_the_step() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_3/tok").unwrap();
        let mut stream = prepare_response_stream(&conn, &path).await.expect("stream");
        let err =
            drain_response_with_timeout(&mut stream, Duration::from_millis(30), "SelectSources")
                .await
                .unwrap_err();
        match err {
            AgentShellError::Timeout(msg) => {
                assert!(
                    msg.contains("portal SelectSources Response timed out"),
                    "{msg}"
                );
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    /// Response 体签名不符：报 DBus 解析错误，而非静默成功。
    #[tokio::test]
    async fn prepared_stream_rejects_malformed_response_body() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_4/tok").unwrap();
        let mut stream = prepare_response_stream(&conn, &path).await.expect("stream");
        let emitter = conn.clone();
        let emit_path = path.as_str().to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            emitter
                .emit_signal(
                    None::<&str>,
                    emit_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, "not-a-results-dict"),
                )
                .await
                .expect("emit malformed response");
        });
        let err = drain_response_with_timeout(&mut stream, Duration::from_secs(2), "Start")
            .await
            .unwrap_err();
        match err {
            AgentShellError::DBus(msg) => assert!(msg.contains("Response body"), "{msg}"),
            other => panic!("expected DBus parse error, got {other:?}"),
        }
    }

    /// 兼容路径 `wait_for_response`：调用后订阅仍能收到成功 Response。
    #[tokio::test]
    async fn wait_for_response_receives_late_success() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_5/late").unwrap();
        let server = bus.connect().await;
        crate::test_support::claim(&server, PORTAL_SERVICE).await;
        let emitter = server.clone();
        let emit_path = path.as_str().to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            emit_response(
                &emitter,
                &emit_path,
                0,
                response_with_uri("file:///tmp/late.png"),
            )
            .await;
        });
        let (code, results) = wait_for_response(&conn, &path, Duration::from_secs(2))
            .await
            .expect("late response");
        assert_eq!(code, 0);
        assert_eq!(string_field(&results, "uri"), Some("file:///tmp/late.png"));
    }

    /// 兼容路径同样把非零响应码归一到 Permission。
    #[tokio::test]
    async fn wait_for_response_maps_denied_code() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_6/denied").unwrap();
        let server = bus.connect().await;
        crate::test_support::claim(&server, PORTAL_SERVICE).await;
        let emitter = server.clone();
        let emit_path = path.as_str().to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            emit_response(&emitter, &emit_path, 2, std::collections::HashMap::new()).await;
        });
        let err = wait_for_response(&conn, &path, Duration::from_secs(2))
            .await
            .unwrap_err();
        match err {
            AgentShellError::Permission(msg) => assert!(msg.contains("response code 2"), "{msg}"),
            other => panic!("expected Permission, got {other:?}"),
        }
    }

    /// 兼容路径无 Response 时返回带固定文案的 Timeout。
    #[tokio::test]
    async fn wait_for_response_times_out_without_signal() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_7/none").unwrap();
        let err = wait_for_response(&conn, &path, Duration::from_millis(30))
            .await
            .unwrap_err();
        match err {
            AgentShellError::Timeout(msg) => {
                assert!(msg.contains("portal Response timed out"), "{msg}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    /// `Request.Close` 对不存在的对象报 DBus 错误（调用方可忽略）。
    #[tokio::test]
    async fn close_portal_request_reports_missing_object() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let err = close_portal_request(&conn, "/org/freedesktop/portal/desktop/request/1_8/none")
            .await
            .unwrap_err();
        match err {
            AgentShellError::DBus(msg) => assert!(msg.contains("Close request"), "{msg}"),
            other => panic!("expected DBus error, got {other:?}"),
        }
    }

    /// 总线断开时流结束：报「stream ended before Response」而不是误判成功。
    #[tokio::test]
    async fn prepared_stream_reports_closed_bus() {
        let bus = crate::test_support::PrivateBus::start();
        let conn = bus.connect().await;
        let path =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_9/closed").unwrap();
        let mut stream = prepare_response_stream(&conn, &path).await.expect("stream");
        drop(bus);
        let err = drain_response_with_timeout(&mut stream, Duration::from_secs(2), "Start")
            .await
            .unwrap_err();
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("stream ended") || msg.contains("signal read"),
                "closed bus must surface as a DBus read failure: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
    }

    /// 结果字典取值只接受字符串类型。
    #[test]
    fn string_field_rejects_non_string_values() {
        let mut results = std::collections::HashMap::new();
        results.insert(
            "uri".to_owned(),
            zvariant::OwnedValue::try_from(zvariant::Value::from("file:///a.png")).unwrap(),
        );
        results.insert(
            "code".to_owned(),
            zvariant::OwnedValue::try_from(zvariant::Value::from(7u32)).unwrap(),
        );
        assert_eq!(string_field(&results, "uri"), Some("file:///a.png"));
        assert_eq!(string_field(&results, "code"), None);
        assert_eq!(string_field(&results, "missing"), None);
    }

    /// 最小百分比解码：非法序列原样保留，不以 panic 或丢字节收场。
    #[test]
    fn percent_decode_keeps_malformed_sequences() {
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("tail%2"), "tail%2");
        assert_eq!(percent_decode("%41%42"), "AB");
    }

    async fn emit_response(
        conn: &zbus::Connection,
        path: &str,
        code: u32,
        results: std::collections::HashMap<String, zvariant::OwnedValue>,
    ) {
        conn.emit_signal(
            None::<&str>,
            path,
            "org.freedesktop.portal.Request",
            "Response",
            &(code, results),
        )
        .await
        .expect("emit Response signal");
    }

    fn response_with_uri(uri: &str) -> std::collections::HashMap<String, zvariant::OwnedValue> {
        let mut results = std::collections::HashMap::new();
        results.insert(
            "uri".to_owned(),
            zvariant::OwnedValue::try_from(zvariant::Value::from(uri)).unwrap(),
        );
        results
    }
}
