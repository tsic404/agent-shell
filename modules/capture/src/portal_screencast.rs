//! portal ScreenCast → PipeWire 流式捕获（设计文档 §13.2）。
//!
//! 流程固定五步：CreateSession → SelectSources → Start →
//! OpenPipeWireRemote 拿 (node_id, fd) → PipeWireNode 订阅节点取帧。
//!
//! 会话由常驻 daemon 持有复用（§21.22/21.24）：CLI 瞬态建会话会反复弹窗。
//! ScreenCast 超时 10s / 重试 1 次（§19.3）。
//!
//! **无交互授权路径**（§22.7 D5）：`SelectSources` 携带 `persist_mode` +
//! `restore_token`——portal 静默恢复先前会话，Start 不弹窗；
//! Start 响应返回新 `restore_token` 由调用方持久化（token 单次有效）。

use std::collections::HashMap;
use std::time::Duration;

use agent_shell_core::error::{dbus_error, AgentShellError, Result};
use zbus::zvariant::{self, ObjectPath};

use crate::portal_common::{
    drain_response_with_timeout, portal_proxy, prepare_response_stream, sender_part,
    wait_for_response, PORTAL_SERVICE,
};
use crate::types::{CaptureTarget, Frame, PixelFormat};

/// portal 会话持久化模式（xdg-desktop-portal ScreenCast §SelectSources persist_mode）。
///
/// 0 = 不持久化；1 = 应用运行期间持久；2 = 持久至显式撤销。
/// 设计文档 §22.7 用 3 表示 persist_until_revoked，实际 portal 规范值为 2。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistMode {
    /// 不持久化（默认）。
    None,
    /// 应用运行期间持久。
    WhileRunning,
    /// 持久至显式撤销——daemon 重启后可静默恢复。
    UntilRevoked,
}

impl PersistMode {
    fn as_u32(self) -> u32 {
        match self {
            PersistMode::None => 0,
            PersistMode::WhileRunning => 1,
            PersistMode::UntilRevoked => 2,
        }
    }
}

/// 建立 ScreenCast 会话的可选参数。
///
/// `restore_token` 用于尝试恢复先前持久化的会话（避免弹窗）；
/// `persist_mode` 控制本次会话是否持久化、返回新 token。
#[derive(Clone, Debug, Default)]
pub struct ScreenCastOptions {
    /// 尝试恢复的 restore_token（上次 Start 返回的新 token）。
    pub restore_token: Option<String>,
    /// 本次会话的持久化模式。None = 不设 persist_mode（portal 默认 0）。
    pub persist_mode: Option<PersistMode>,
}

/// ScreenCast 通道默认超时（§19.3）。
pub const SCREENCAST_TIMEOUT: Duration = Duration::from_secs(10);

/// ScreenCast 子预算内为释放 portal 资源预留的固定清理时间。
///
/// 取消未完成的 `org.freedesktop.portal.Request` 与关闭已创建的
/// `org.freedesktop.portal.Session` 各占一半。调用方须从 ScreenCast
/// 探测预算中扣除它，保证超时清理不挤占后续交互截图。
pub const SCREENCAST_CLEANUP_BUDGET: Duration = Duration::from_millis(200);

/// 清理预算中等待 PipeWire worker 退出的上限。
const SCREENCAST_WORKER_SHUTDOWN_BUDGET: Duration = Duration::from_millis(100);

/// 清理预算中用于 Request.Close / Session.Close 的总额。
const SCREENCAST_PORTAL_CLOSE_BUDGET: Duration = Duration::from_millis(100);

/// 通过 ScreenCast portal 建立 PipeWire 流并持续取帧。
///
/// 内部线程运行 PipeWire main loop；`capture_frame` 从共享槽位
/// 取最新帧。会话句柄由本对象持有，Drop 时关闭 portal session。
pub struct ScreenCastCapture {
    conn: zbus::Connection,
    session_path: ObjectPath<'static>,
    /// 是否已成功显式关闭 portal 会话；Drop 据此决定是否补发 Close。
    closed: std::sync::atomic::AtomicBool,
    /// 关闭信号：Drop 时通知内部线程退出 main loop 并释放资源。
    shutdown: std::sync::mpsc::Sender<()>,
    /// worker 退出通知；Drop 用它把同步 join 限制在清理预算内。
    /// 用 Mutex 包裹使接收端满足 `Sync`（捕获器放入 `Arc` 共享）。
    worker_done: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// 清理是否已由显式 shutdown 或 Drop 接管；避免 Drop 二次计时。
    shutdown_handled: std::sync::atomic::AtomicBool,
    /// worker 是否已在清理截止内退出；Drop 只在确认退出后同步 join。
    worker_finished: std::sync::atomic::AtomicBool,
    /// 最新帧共享槽位（worker 写，capture_frame 读）。
    latest: std::sync::Arc<(std::sync::Mutex<Option<Frame>>, std::sync::Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// `start_with_options` 产出：捕获器 + Start 返回的新 `restore_token`。
///
/// 调用方应在持久化存储中用此新 token 覆盖旧值（token 单次有效）。
pub struct ScreenCastSession {
    /// 捕获器（`capture_frame` / `close_session` 委托给它）。
    pub capture: ScreenCastCapture,
    /// Start 响应返回的新 restore_token（persist_mode 授权后才有）。
    pub restore_token: Option<String>,
}

impl ScreenCastCapture {
    /// 走完整 portal 五步流程建立流（无持久化/恢复）。
    ///
    /// 阻塞直至用户在 portal 弹窗确认（或超时 `SCREENCAST_TIMEOUT`）。
    pub async fn start(conn: zbus::Connection, target: CaptureTarget) -> Result<Self> {
        let session = Self::start_with_options(conn, target, &ScreenCastOptions::default()).await?;
        Ok(session.capture)
    }

    /// 走完整 portal 五步流程，携带 `persist_mode` / `restore_token`。
    ///
    /// 传 `restore_token` 时 portal 尝试静默恢复先前会话——恢复成功则
    /// Start 不弹窗；失败则正常弹窗（portal 忽略无效 token）。
    /// 设 `persist_mode` 后 Start 响应携带新 `restore_token`，经返回值
    /// [`ScreenCastSession::restore_token`] 交调用方持久化。
    pub async fn start_with_options(
        conn: zbus::Connection,
        target: CaptureTarget,
        opts: &ScreenCastOptions,
    ) -> Result<ScreenCastSession> {
        let proxy = portal_proxy(&conn, "org.freedesktop.portal.ScreenCast")
            .await
            .map_err(|e| AgentShellError::DBus(format!("ScreenCast proxy: {e}")))?;
        Self::start_via_proxy(&conn, &proxy, target, opts, None).await
    }

    /// 在绝对截止前走完五步流程。
    ///
    /// `deadline` 覆盖全部建立等待，包括 Request 订阅注册（总线 AddMatch）与
    /// 调用方已消耗的前置时间。截止到达后先取消未完成的 Request、再关闭已
    /// 创建的 portal Session，之后才返回错误；调用方另需预留
    /// [`SCREENCAST_CLEANUP_BUDGET`]。
    pub async fn start_with_deadline(
        conn: zbus::Connection,
        target: CaptureTarget,
        opts: &ScreenCastOptions,
        deadline: tokio::time::Instant,
    ) -> Result<ScreenCastSession> {
        // 截止已过：不得再触碰 portal。请求一旦发出就必须有对应的取消/关闭，
        // 而过期预算不留给清理；文档承诺过期截止以 Timeout 结束。
        if deadline <= tokio::time::Instant::now() {
            return Err(AgentShellError::Timeout(
                "portal ScreenCast deadline expired before session establishment".into(),
            ));
        }
        let proxy = match tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            portal_proxy(&conn, "org.freedesktop.portal.ScreenCast"),
        )
        .await
        {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(e)) => return Err(AgentShellError::DBus(format!("ScreenCast proxy: {e}"))),
            Err(_) => {
                return Err(AgentShellError::Timeout(
                    "portal ScreenCast proxy exceeded the ScreenCast deadline".into(),
                ))
            }
        };
        Self::start_via_proxy(&conn, &proxy, target, opts, Some(deadline)).await
    }

    async fn start_via_proxy(
        conn: &zbus::Connection,
        proxy: &zbus::Proxy<'_>,
        target: CaptureTarget,
        opts: &ScreenCastOptions,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ScreenCastSession> {
        let pid = std::process::id();
        // 每步使用不同的 handle_token——portal Request 路径由
        // `/org/freedesktop/portal/desktop/request/<sender>/<token>` 计算，
        // 重用同一 token 会导致路径冲突，后端仅响应首个请求。
        let sender = sender_part(conn)
            .ok_or_else(|| AgentShellError::DBus("no unique name on session bus".into()))?;
        let create_token = format!("agent_shell_sc_create_{pid}");
        let select_token = format!("agent_shell_sc_select_{pid}");
        let start_token = format!("agent_shell_sc_start_{pid}");
        let req_prefix = "/org/freedesktop/portal/desktop/request/";
        // 每步等待上限：有总预算时取剩余时间，且不超过单步默认值。
        let remaining = |deadline: Option<tokio::time::Instant>| match deadline {
            Some(d) => d
                .saturating_duration_since(tokio::time::Instant::now())
                .min(SCREENCAST_TIMEOUT),
            None => SCREENCAST_TIMEOUT,
        };
        let mut cleanup = PortalSessionCleanup::new(conn.clone());

        // 1. CreateSession：方法返回值是 **Request 对象路径**；
        //    真正的 session_handle 在其 Response 信号的
        //    results["session_handle"] 里（xdg-desktop-portal 规范）。
        let create_path = ObjectPath::try_from(format!("{req_prefix}{sender}/{create_token}"))
            .map_err(|e| AgentShellError::DBus(format!("create path: {e}")))?;
        let mut create_stream = match wait_within(
            deadline,
            "CreateSession subscription",
            prepare_response_stream(conn, &create_path),
        )
        .await
        {
            Ok(stream) => stream,
            Err(e) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
        };
        cleanup.track_request(create_path.as_str().to_owned());
        let mut o = std::collections::HashMap::<&str, zvariant::Value>::new();
        o.insert("handle_token", zvariant::Value::from(create_token.as_str()));
        o.insert(
            "session_handle_token",
            zvariant::Value::from(format!("agent_shell_{pid}")),
        );
        // CreateSession 非幂等（服务端真实创建 portal session）——重试若首次
        // 调用已到达 portal 而回复丢失，会留下永不被 Close 的孤儿 session。
        // 故不重试：瞬时失败由 capture 组件的三级降级链（ScreenCast → Screenshot
        // → X11）兜底，AccessDenied 经 dbus_error 归一到 Permission（不重试）。
        let create_body = (o,);
        let step = remaining(deadline);
        let create_request: zvariant::OwnedObjectPath =
            match tokio::time::timeout(step, proxy.call("CreateSession", &create_body)).await {
                Ok(Ok(path)) => path,
                Ok(Err(e)) => {
                    let e = dbus_error(format!("CreateSession: {e}"));
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
                Err(_) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(AgentShellError::Timeout(format!(
                        "portal CreateSession method timed out after {}ms",
                        step.as_millis()
                    )));
                }
            };
        if create_request.as_str() != create_path.as_str() {
            cleanup.track_request(create_request.as_str().to_owned());
        }
        // 注意：wait_for_response 在方法返回后才订阅 Response 信号，
        // 重新引入竞态——但此路径仅在后端不按规范返回路径时触发（非默认路径）。
        let (_, create_results) = if create_request.as_str() == create_path.as_str() {
            match drain_response_with_timeout(
                &mut create_stream,
                remaining(deadline),
                "CreateSession",
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        } else {
            tracing::warn!(
                "CreateSession path mismatch: expected {}, got {}",
                create_path,
                create_request
            );
            match wait_within(
                deadline,
                "CreateSession response (path mismatch)",
                wait_for_response(conn, &create_request, remaining(deadline)),
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        };
        cleanup.clear_request();
        let Some(session_handle) =
            crate::portal_common::string_field(&create_results, "session_handle")
        else {
            cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
            return Err(AgentShellError::Capture(
                "ScreenCast: no session_handle in CreateSession response".into(),
            ));
        };
        let session_path: ObjectPath<'static> =
            match zvariant::ObjectPath::try_from(session_handle.to_owned()) {
                Ok(path) => path.into_owned(),
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(AgentShellError::Capture(format!("bad session_handle: {e}")));
                }
            };
        // CreateSession 成功即持有远端会话：此后任何失败/超时都必须 Close。
        cleanup.track_session(session_path.clone());

        // 2. SelectSources：persist_mode + restore_token 在此传入
        //    （xdg-desktop-portal ScreenCast §SelectSources）。
        let select_path = ObjectPath::try_from(format!("{req_prefix}{sender}/{select_token}"))
            .map_err(|e| AgentShellError::DBus(format!("select path: {e}")))?;
        let mut select_stream = match wait_within(
            deadline,
            "SelectSources subscription",
            prepare_response_stream(conn, &select_path),
        )
        .await
        {
            Ok(stream) => stream,
            Err(e) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
        };
        cleanup.track_request(select_path.as_str().to_owned());
        let mut o = std::collections::HashMap::<&str, zvariant::Value>::new();
        o.insert("handle_token", zvariant::Value::from(select_token.as_str()));
        o.insert("types", zvariant::Value::from(target.source_type_u32()));
        o.insert("multiple", zvariant::Value::from(false));
        if let Some(pm) = opts.persist_mode {
            o.insert("persist_mode", zvariant::Value::from(pm.as_u32()));
        }
        if let Some(rt) = &opts.restore_token {
            o.insert("restore_token", zvariant::Value::from(rt.as_str()));
        }
        let step = remaining(deadline);
        let select_request: zvariant::OwnedObjectPath = match tokio::time::timeout(
            step,
            proxy.call::<_, (
                &ObjectPath<'_>,
                std::collections::HashMap<&str, zvariant::Value>,
            ), zvariant::OwnedObjectPath>("SelectSources", &(&session_path, o)),
        )
        .await
        {
            Ok(Ok(path)) => path,
            Ok(Err(e)) => {
                let e = dbus_error(format!("SelectSources: {e}"));
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
            Err(_) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(AgentShellError::Timeout(format!(
                    "portal SelectSources method timed out after {}ms",
                    step.as_millis()
                )));
            }
        };
        if select_request.as_str() != select_path.as_str() {
            cleanup.track_request(select_request.as_str().to_owned());
        }
        if select_request.as_str() == select_path.as_str() {
            match drain_response_with_timeout(
                &mut select_stream,
                remaining(deadline),
                "SelectSources",
            )
            .await
            {
                Ok(_) => {}
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        } else {
            // 同 CreateSession 路径失配回退：wait_for_response 在方法返回后
            // 才订阅 Response 信号，重新引入竞态——但此路径仅在后端不按规范
            // 返回路径时触发（非默认路径）。
            tracing::warn!(
                "SelectSources path mismatch: expected {}, got {}",
                select_path,
                select_request
            );
            match wait_within(
                deadline,
                "SelectSources response (path mismatch)",
                wait_for_response(conn, &select_request, remaining(deadline)),
            )
            .await
            {
                Ok(_) => {}
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        }
        cleanup.clear_request();

        // 3. Start：触发用户确认弹窗（或静默恢复）；Response 携带 streams
        //    数组与可选的新 restore_token。
        let start_path = ObjectPath::try_from(format!("{req_prefix}{sender}/{start_token}"))
            .map_err(|e| AgentShellError::DBus(format!("start path: {e}")))?;
        let mut start_stream = match wait_within(
            deadline,
            "Start subscription",
            prepare_response_stream(conn, &start_path),
        )
        .await
        {
            Ok(stream) => stream,
            Err(e) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
        };
        cleanup.track_request(start_path.as_str().to_owned());
        let mut o = std::collections::HashMap::<&str, zvariant::Value>::new();
        o.insert("handle_token", zvariant::Value::from(start_token.as_str()));
        let step = remaining(deadline);
        let start_request: zvariant::OwnedObjectPath = match tokio::time::timeout(
            step,
            proxy.call::<_, (
                &ObjectPath<'_>,
                &str,
                std::collections::HashMap<&str, zvariant::Value>,
            ), zvariant::OwnedObjectPath>("Start", &(&session_path, "", o)),
        )
        .await
        {
            Ok(Ok(path)) => path,
            Ok(Err(e)) => {
                let e = dbus_error(format!("Start: {e}"));
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
            Err(_) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(AgentShellError::Timeout(format!(
                    "portal Start method timed out after {}ms",
                    step.as_millis()
                )));
            }
        };
        if start_request.as_str() != start_path.as_str() {
            cleanup.track_request(start_request.as_str().to_owned());
        }
        let (_, results) = if start_request.as_str() == start_path.as_str() {
            match drain_response_with_timeout(&mut start_stream, remaining(deadline), "Start").await
            {
                Ok(v) => v,
                Err(e @ AgentShellError::Timeout(_)) => {
                    // KDE 后端在 PipeWire 目标解析失败时不会发送 Response
                    // （`Stream error: target not found`），
                    // 超时是 agent-shell 的预期兜底——提示操作者查 portal 日志。
                    tracing::warn!(
                        "ScreenCast Start: portal Response never arrived (check PipeWire state and \
                         `journalctl --user -u plasma-xdg-desktop-portal-kde.service`): {e}"
                    );
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        } else {
            // 同 CreateSession 路径失配回退：wait_for_response 在方法返回后
            // 才订阅 Response 信号，重新引入竞态——但此路径仅在后端不按规范
            // 返回路径时触发（非默认路径）。
            tracing::warn!(
                "Start path mismatch: expected {}, got {}",
                start_path,
                start_request
            );
            match wait_within(
                deadline,
                "Start response (path mismatch)",
                wait_for_response(conn, &start_request, remaining(deadline)),
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                    return Err(e);
                }
            }
        };
        cleanup.clear_request();
        let Some(node_id) = extract_node_id(&results) else {
            cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
            return Err(AgentShellError::Capture(
                "ScreenCast: no stream node in response".into(),
            ));
        };
        // Start 响应可能携带新 restore_token（persist_mode 授权后）。
        let new_restore_token =
            crate::portal_common::string_field(&results, "restore_token").map(str::to_owned);

        // 4. OpenPipeWireRemote → fd
        let step = remaining(deadline);
        let fd: zbus::zvariant::OwnedFd = match tokio::time::timeout(
            step,
            proxy.call(
                "OpenPipeWireRemote",
                &(&session_path, HashMap::<&str, zvariant::Value>::new()),
            ),
        )
        .await
        {
            Ok(Ok(fd)) => fd,
            Ok(Err(e)) => {
                let e = dbus_error(format!("OpenPipeWireRemote: {e}"));
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(e);
            }
            Err(_) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(AgentShellError::Timeout(format!(
                    "portal OpenPipeWireRemote timed out after {}ms",
                    step.as_millis()
                )));
            }
        };

        // 5. 启动 PipeWire 订阅线程
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();
        let (worker_done_tx, worker_done) = std::sync::mpsc::channel::<()>();
        let latest = std::sync::Arc::new((
            std::sync::Mutex::<Option<Frame>>::new(None),
            std::sync::Condvar::new(),
        ));
        let latest_for_thread = std::sync::Arc::clone(&latest);
        // OwnedFd 是 RawFd 包装；跨线程交给 pw 前复制出 owned fd。
        use std::os::fd::AsFd as _;
        let raw_fd = match fd.as_fd().try_clone_to_owned() {
            Ok(fd) => fd,
            Err(e) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(AgentShellError::Capture(format!("dup pipewire fd: {e}")));
            }
        };
        let worker = match std::thread::Builder::new()
            .name("pw-screencast".into())
            .spawn(move || {
                #[cfg(feature = "portal-test-hooks")]
                crate::portal_common::test_hooks::apply_worker_start_delay();
                run_pipewire_node(raw_fd, node_id, latest_for_thread, shutdown_rx);
                let _ = worker_done_tx.send(());
            }) {
            Ok(worker) => worker,
            Err(e) => {
                cleanup.release(SCREENCAST_CLEANUP_BUDGET).await;
                return Err(AgentShellError::Other(Box::new(e)));
            }
        };

        let session_path = cleanup.take_session();
        Ok(ScreenCastSession {
            capture: Self {
                conn: conn.clone(),
                session_path,
                closed: std::sync::atomic::AtomicBool::new(false),
                shutdown: shutdown_tx,
                worker_done: std::sync::Mutex::new(Some(worker_done)),
                shutdown_handled: std::sync::atomic::AtomicBool::new(false),
                worker_finished: std::sync::atomic::AtomicBool::new(false),
                latest,
                worker: Some(worker),
            },
            restore_token: new_restore_token,
        })
    }

    /// portal 服务是否可达（装配探测用；不弹窗）。
    pub async fn available(conn: &zbus::Connection) -> bool {
        use zbus::fdo::DBusProxy;
        match DBusProxy::new(conn).await {
            Ok(dbus) => dbus
                .name_has_owner(PORTAL_SERVICE.try_into().unwrap())
                .await
                .unwrap_or(false),
            Err(_) => false,
        }
    }

    /// 取最新一帧（自上次调用以来的最新帧；尚无帧则阻塞等待至多一个超时周期）。
    pub async fn capture_frame(&self) -> Result<Frame> {
        #[cfg(feature = "portal-test-hooks")]
        if let Some(frame) = crate::portal_common::test_hooks::synthetic_frame() {
            return Ok(frame);
        }
        let slot = std::sync::Arc::clone(&self.latest);
        let wait = frame_wait_timeout();
        tokio::task::spawn_blocking(move || {
            let (lock, cvar) = &*slot;
            let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (mut guard, _timeout) = cvar
                .wait_timeout_while(guard, wait, |f| f.is_none())
                .unwrap_or_else(|p| p.into_inner());
            guard
                .take()
                .ok_or_else(|| AgentShellError::Timeout("no PipeWire frame arrived in time".into()))
        })
        .await
        .map_err(|e| AgentShellError::Other(Box::new(e)))?
    }

    /// portal session 对象路径（PortalSessionManager 登记用）。
    pub fn session_path(&self) -> &ObjectPath<'static> {
        &self.session_path
    }

    /// 关闭 portal session（`org.freedesktop.portal.Session.Close`；幂等）。
    pub async fn close_session(&self) -> Result<()> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        close_portal_session(&self.conn, self.session_path.as_str()).await?;
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// 在绝对 `deadline` 前完成显式 Close 与 worker 退出。
    ///
    /// 两项清理并发进行并共享同一个截止；截止用尽即返回，由调用方降级。
    /// 之后的 Drop 只做无阻塞收尾，不会再次等待或补发。
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) {
        use std::sync::atomic::Ordering;

        if self.shutdown_handled.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.shutdown.send(());

        let wait_worker = async {
            let receiver = self
                .worker_done
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let Some(receiver) = receiver else {
                return;
            };
            let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
            if budget.is_zero() {
                return;
            }
            let finished = tokio::time::timeout(
                budget,
                tokio::task::spawn_blocking(move || receiver.recv_timeout(budget).is_ok()),
            )
            .await;
            if matches!(finished, Ok(Ok(true))) {
                self.worker_finished.store(true, Ordering::SeqCst);
            }
        };

        let close_portal = async {
            if self.closed.load(Ordering::SeqCst) {
                return;
            }
            let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
            if budget.is_zero() {
                return;
            }
            let closed = tokio::time::timeout(
                budget,
                close_portal_session(&self.conn, self.session_path.as_str()),
            )
            .await;
            if matches!(closed, Ok(Ok(()))) {
                self.closed.store(true, Ordering::SeqCst);
            }
        };

        tokio::join!(wait_worker, close_portal);
    }
}

fn frame_wait_timeout() -> Duration {
    #[cfg(feature = "portal-test-hooks")]
    if let Some(timeout) = crate::portal_common::test_hooks::frame_wait_timeout() {
        return timeout;
    }
    SCREENCAST_TIMEOUT
}

impl Drop for ScreenCastCapture {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;

        if !self.shutdown_handled.swap(true, Ordering::SeqCst) {
            let _ = self.shutdown.send(());
            let deadline = tokio::time::Instant::now() + SCREENCAST_CLEANUP_BUDGET;
            if !self.closed.load(Ordering::SeqCst) {
                spawn_portal_cleanup_until(
                    self.conn.clone(),
                    None,
                    Some(self.session_path.clone()),
                    deadline,
                );
            }
            let receiver = self
                .worker_done
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(receiver) = receiver {
                let budget = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(SCREENCAST_WORKER_SHUTDOWN_BUDGET);
                if receiver.recv_timeout(budget).is_ok() {
                    self.worker_finished.store(true, Ordering::SeqCst);
                }
            }
        }

        if self.worker_finished.load(Ordering::SeqCst) {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

/// 在绝对截止前等待一个建立步骤；无截止时退回单步默认超时。
async fn wait_within<T>(
    deadline: Option<tokio::time::Instant>,
    label: &str,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let budget = match deadline {
        Some(d) => d
            .saturating_duration_since(tokio::time::Instant::now())
            .min(SCREENCAST_TIMEOUT),
        None => SCREENCAST_TIMEOUT,
    };
    tokio::time::timeout(budget, fut).await.map_err(|_| {
        AgentShellError::Timeout(format!("portal {label} exceeded the ScreenCast deadline"))
    })?
}

/// 从 CreateSession 成功起持有的 portal 资源清理守卫。
///
/// 记录已创建的会话与最后一个未完成的 Request。显式失败/超时路径调用
/// [`Self::release`] 在固定预算内发出 `Request.Close` 与 `Session.Close`；
/// 建立 future 被硬取消时由 Drop 在总线 executor 上补发一次有界清理。
struct PortalSessionCleanup {
    conn: zbus::Connection,
    session_path: Option<ObjectPath<'static>>,
    pending_request: Option<String>,
}

impl PortalSessionCleanup {
    fn new(conn: zbus::Connection) -> Self {
        Self {
            conn,
            session_path: None,
            pending_request: None,
        }
    }

    fn track_request(&mut self, path: String) {
        self.pending_request = Some(path);
    }

    fn clear_request(&mut self) {
        self.pending_request = None;
    }

    fn track_session(&mut self, path: ObjectPath<'static>) {
        self.session_path = Some(path);
    }

    fn take_session(&mut self) -> ObjectPath<'static> {
        self.session_path
            .take()
            .expect("session tracked after CreateSession")
    }

    /// 在 `budget` 内先取消未完成 Request、再关闭已创建的 Session。
    async fn release(&mut self, budget: Duration) {
        let step = budget.min(SCREENCAST_PORTAL_CLOSE_BUDGET) / 2;
        if let Some(request) = self.pending_request.take() {
            let _ = tokio::time::timeout(step, close_portal_request(&self.conn, &request)).await;
        }
        if let Some(session) = self.session_path.take() {
            let _ = tokio::time::timeout(step, close_portal_session(&self.conn, session.as_str()))
                .await;
        }
    }
}

impl Drop for PortalSessionCleanup {
    fn drop(&mut self) {
        let request = self.pending_request.take();
        let session = self.session_path.take();
        if request.is_none() && session.is_none() {
            return;
        }
        spawn_portal_cleanup(self.conn.clone(), request, session);
    }
}

/// 在当前 Tokio 运行时上补发一次有界清理；无运行时时放弃（进程退出场景）。
fn spawn_portal_cleanup(
    conn: zbus::Connection,
    request: Option<String>,
    session: Option<ObjectPath<'static>>,
) {
    let deadline = tokio::time::Instant::now() + SCREENCAST_CLEANUP_BUDGET;
    spawn_portal_cleanup_until(conn, request, session, deadline);
}

/// 在同一个绝对截止前补发请求取消与会话关闭。
fn spawn_portal_cleanup_until(
    conn: zbus::Connection,
    request: Option<String>,
    session: Option<ObjectPath<'static>>,
    deadline: tokio::time::Instant,
) {
    if request.is_none() && session.is_none() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("no tokio runtime for ScreenCast portal cleanup; skipping");
        return;
    };
    handle.spawn(async move {
        if let Some(request) = request {
            let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
            if !budget.is_zero() {
                let _ = tokio::time::timeout(budget, close_portal_request(&conn, &request)).await;
            }
        }
        if let Some(session) = session {
            let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
            if !budget.is_zero() {
                let _ = tokio::time::timeout(budget, close_portal_session(&conn, session.as_str()))
                    .await;
            }
        }
    });
}

/// 取消未完成的 portal Request（`org.freedesktop.portal.Request.Close`）。
async fn close_portal_request(conn: &zbus::Connection, path: &str) -> Result<()> {
    crate::portal_common::close_portal_request(conn, path).await
}

/// 关闭已创建的 portal 会话（`org.freedesktop.portal.Session.Close`）。
async fn close_portal_session(conn: &zbus::Connection, path: &str) -> Result<()> {
    conn.call_method(
        Some(PORTAL_SERVICE),
        path,
        Some("org.freedesktop.portal.Session"),
        "Close",
        &(),
    )
    .await
    .map_err(|e| AgentShellError::DBus(format!("Close session {path}: {e}")))?;
    Ok(())
}

/// 从 Start 的 Response 结果字典提取第一个流的 node id。
///
/// `streams` 类型为 `a(ua{sv})`。
fn extract_node_id(results: &HashMap<String, zvariant::OwnedValue>) -> Option<u32> {
    let streams = results.get("streams")?;
    let arr = streams.downcast_ref::<zvariant::Array>().ok()?;
    let first = arr.first()?;
    let structure = first.downcast_ref::<zvariant::Structure>().ok()?;
    let fields = structure.fields();
    let node = fields.first()?.downcast_ref::<u32>().ok()?;
    Some(node)
}

/// PipeWire 端：连 fd、订阅 node、把最新帧写进共享槽位。
///
/// 在专用线程上运行独立 main loop（pipewire crate 的回调是同步的，
/// 不与 tokio 运行时耦合）；`shutdown_rx` 收到消息即 quit。
fn run_pipewire_node(
    fd: std::os::fd::OwnedFd,
    node_id: u32,
    latest: std::sync::Arc<(std::sync::Mutex<Option<Frame>>, std::sync::Condvar)>,
    shutdown_rx: std::sync::mpsc::Receiver<()>,
) {
    use pipewire as pw;
    use pipewire::spa;
    use pipewire::spa::param::format_utils;
    use pipewire::spa::pod::Pod;
    pw::init();
    let Ok(mainloop) = pw::main_loop::MainLoopRc::new(None) else {
        tracing::error!("pipewire: MainLoop creation failed");
        return;
    };
    let Ok(context) = pw::context::ContextRc::new(&mainloop, None) else {
        tracing::error!("pipewire: Context creation failed");
        return;
    };
    // connect_fd：通过 portal 下发的 fd 连接远端 graph（非本地默认实例）。
    let core = match context.connect_fd(fd, None) {
        Ok(core) => core,
        Err(e) => {
            tracing::error!("pipewire: connect_fd failed: {e}");
            return;
        }
    };

    struct UserData {
        format: spa::param::video::VideoInfoRaw,
        latest: std::sync::Arc<(std::sync::Mutex<Option<Frame>>, std::sync::Condvar)>,
        negotiated: bool,
        /// 协商出的像素格式；None = 未协商或协商出不受支持格式。
        pixel_format: Option<PixelFormat>,
    }

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let Ok(stream) = pw::stream::StreamBox::new(&core, "agent-shell-screencast", props) else {
        tracing::error!("pipewire: Stream creation failed");
        return;
    };

    let data = UserData {
        format: spa::param::video::VideoInfoRaw::new(),
        latest,
        negotiated: false,
        pixel_format: None,
    };

    let listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(|_stream, user_data, id, param| {
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else { return };
            if format_utils::parse_format(param).is_err() {
                return;
            }
            if user_data.format.parse(param).is_ok() {
                user_data.pixel_format = match user_data.format.format() {
                    pw::spa::param::video::VideoFormat::BGRA => Some(PixelFormat::Bgra),
                    pw::spa::param::video::VideoFormat::BGRx => Some(PixelFormat::Bgrx),
                    pw::spa::param::video::VideoFormat::RGBA => Some(PixelFormat::Rgba),
                    other => {
                        tracing::warn!("pipewire: unexpected negotiated format {other:?}");
                        None
                    }
                };
                user_data.negotiated = true;
            }
        })
        .process(|stream, user_data| {
            // 未协商出受支持的格式时不产帧（消费方按 Frame.format 解析）。
            let Some(pixel_format) = user_data.pixel_format else {
                return;
            };
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data0 = &mut datas[0];
            let size = data0.chunk().size() as usize;
            let Some(bytes) = data0.data() else { return };
            if size == 0 || size > bytes.len() {
                return;
            }
            let rect = user_data.format.size();
            let frame = Frame {
                data: bytes[..size].to_vec(),
                width: rect.width.max(1),
                height: rect.height.max(1),
                stride: (size / rect.height.max(1) as usize),
                format: pixel_format,
            };
            let (lock, cvar) = &*user_data.latest;
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(frame);
                cvar.notify_all();
            }
        })
        .register();
    let _listener = match listener {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("pipewire: listener register failed: {e}");
            return;
        }
    };

    // 枚举常见 BGRA/BGRx/RGBA 布局；实际格式由 portal 端协商，
    // 协商结果在 param_changed 回调里解析。
    use pw::spa::param::format::FormatProperties;
    use pw::spa::param::video::VideoFormat;
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|v| v.0.into_inner())
    .unwrap_or_default();
    let Some(pod) = Pod::from_bytes(&values) else {
        tracing::error!("pipewire: pod serialization failed");
        return;
    };

    if let Err(e) = stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut [pod],
    ) {
        tracing::error!("pipewire: stream connect failed: {e}");
        return;
    }

    // mainloop.run() 永久阻塞无法外部退出；改为 iterate 轮询驱动，
    // 每 50ms 处理一轮事件并检查 shutdown channel。
    loop {
        if shutdown_rx.recv_timeout(Duration::from_millis(50)).is_ok() {
            break;
        }
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_mode_as_u32_matches_portal_spec() {
        // xdg-desktop-portal ScreenCast §SelectSources persist_mode：
        // 0=none, 1=while_running, 2=until_revoked。
        assert_eq!(PersistMode::None.as_u32(), 0);
        assert_eq!(PersistMode::WhileRunning.as_u32(), 1);
        assert_eq!(PersistMode::UntilRevoked.as_u32(), 2);
    }

    #[test]
    fn options_default_has_no_persistence() {
        // 默认选项不设 persist_mode、不传 restore_token——弹窗路径。
        let opts = ScreenCastOptions::default();
        assert!(opts.restore_token.is_none());
        assert!(opts.persist_mode.is_none());
    }

    #[test]
    fn options_with_token_and_persist_mode() {
        // 完整无交互路径：restore_token + persist_mode=UntilRevoked。
        let opts = ScreenCastOptions {
            restore_token: Some("abc123".into()),
            persist_mode: Some(PersistMode::UntilRevoked),
        };
        assert_eq!(opts.restore_token.as_deref(), Some("abc123"));
        assert_eq!(opts.persist_mode, Some(PersistMode::UntilRevoked));
    }

    #[test]
    fn handle_tokens_are_unique_per_step() {
        // 三步 portal 调用各需不同 handle_token——重复 token 导致
        // Request 路径冲突，后端仅响应首步（10s 挂起根因）。
        let pid = std::process::id();
        let create = format!("agent_shell_sc_create_{pid}");
        let select = format!("agent_shell_sc_select_{pid}");
        let start = format!("agent_shell_sc_start_{pid}");
        let mut tokens = vec![create.as_str(), select.as_str(), start.as_str()];
        tokens.sort();
        tokens.dedup();
        assert_eq!(tokens.len(), 3, "handle_token must be unique per step");
    }

    #[test]
    fn cleanup_budget_covers_worker_shutdown_and_portal_close() {
        // Drop 的同步 worker 等待与随后的 Request/Session Close 共用 200ms。
        assert_eq!(
            SCREENCAST_WORKER_SHUTDOWN_BUDGET + SCREENCAST_PORTAL_CLOSE_BUDGET,
            SCREENCAST_CLEANUP_BUDGET
        );
    }

    // ---- portal ScreenCast 五步流程（私有 session bus + mock portal）----

    use std::collections::HashMap as StdHashMap;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue};

    /// 独立私有 session bus；`Drop` 发 SIGTERM 让 dbus-daemon 清理 socket。
    struct TestBus {
        addr: String,
        child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for ScreenCast tests");
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_bus_address(stdout);
            assert!(
                addr.starts_with("unix:"),
                "dbus-daemon printed unexpected address: {addr:?}"
            );
            Self { addr, child }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("dbus-daemon address must parse")
                .build()
                .await
                .expect("connect to private session bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            // SAFETY: `id()` 是存活子进程 PID，发 SIGTERM 无内存安全风险。
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            let _ = self.child.wait();
        }
    }

    /// 逐字节读 `dbus-daemon --print-address=1` 的地址行（恰好一行）。
    fn read_bus_address(stdout: std::process::ChildStdout) -> String {
        use std::io::Read as _;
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

    /// portal 请求对象：记录 `Close` 调用。
    struct RequestMock {
        closes: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl RequestMock {
        fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// portal 会话对象：记录 `Close` 调用。
    struct SessionMock {
        closes: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl SessionMock {
        fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 各步骤响应行为。
    #[derive(Clone, Default)]
    struct Behaviour {
        deny_create: bool,
        deny_select: bool,
        deny_start: bool,
        missing_session: bool,
        bad_session: bool,
        no_streams: bool,
        mismatch_paths: bool,
        /// 方法本身返回 D-Bus 错误（非 Response code）。
        error_create: bool,
        error_select: bool,
        error_start: bool,
        error_pipewire: bool,
        /// 方法挂住不返回：调用方的单步超时兜底。
        hang_create: bool,
        hang_select: bool,
        hang_start: bool,
        hang_pipewire: bool,
        /// 不发出 Response 信号：drain/wait_for_response 等待截止。
        silent_create: bool,
        silent_select: bool,
        silent_start: bool,
        /// 只让某一步返回非规范路径（单独触发回退路径等待）。
        mismatch_create: bool,
        mismatch_select: bool,
        mismatch_start: bool,
    }

    /// mock `org.freedesktop.portal.ScreenCast`；每步返回按 handle_token 预算的
    /// Request 路径，并在返回前（或延迟后）发出 `Response`。
    #[derive(Clone, Default)]
    struct MockPortal {
        behaviour: Arc<Mutex<Behaviour>>,
        create_calls: Arc<AtomicUsize>,
        select_calls: Arc<AtomicUsize>,
        start_calls: Arc<AtomicUsize>,
        pipewire_calls: Arc<AtomicUsize>,
        request_closes: Arc<AtomicUsize>,
        session_closes: Arc<AtomicUsize>,
        select_options: Arc<Mutex<Option<StdHashMap<String, OwnedValue>>>>,
    }

    impl MockPortal {
        fn set(&self, behaviour: Behaviour) -> Self {
            *self.behaviour.lock().expect("behaviour") = behaviour;
            self.clone()
        }
    }

    fn header_sender(header: &zbus::message::Header<'_>) -> String {
        header
            .sender()
            .map(|s| s.as_str().trim_start_matches(':').replace('.', "_"))
            .unwrap_or_else(|| "unknown".into())
    }

    fn request_path(
        header: &zbus::message::Header<'_>,
        options: &StdHashMap<String, OwnedValue>,
        fallback: &str,
    ) -> String {
        let token = options
            .get("handle_token")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_else(|| fallback.to_owned());
        format!(
            "/org/freedesktop/portal/desktop/request/{}/{}",
            header_sender(header),
            token
        )
    }

    async fn register_request(conn: &zbus::Connection, path: &str, closes: Arc<AtomicUsize>) {
        let _ = conn.object_server().at(path, RequestMock { closes }).await;
    }

    async fn register_session(conn: &zbus::Connection, path: &str, closes: Arc<AtomicUsize>) {
        let _ = conn.object_server().at(path, SessionMock { closes }).await;
    }

    async fn emit_response(
        conn: &zbus::Connection,
        path: &str,
        code: u32,
        results: StdHashMap<String, OwnedValue>,
    ) {
        let _ = conn
            .emit_signal(
                None::<&str>,
                path,
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await;
    }

    /// 路径失配回退在方法返回后才订阅信号，故延迟发出，避免信号早于订阅被丢弃。
    async fn emit_response_maybe_late(
        conn: &zbus::Connection,
        path: &str,
        code: u32,
        results: StdHashMap<String, OwnedValue>,
        late: bool,
    ) {
        if late {
            let conn = conn.clone();
            let path = path.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                emit_response(&conn, &path, code, results).await;
            });
        } else {
            emit_response(conn, path, code, results).await;
        }
    }

    /// 挂住的方法调用睡眠时长：远大于测试截止，确保调用方超时先行。
    const HANG: Duration = Duration::from_secs(5);

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl MockPortal {
        async fn create_session(
            &self,
            options: StdHashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &zbus::Connection,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            self.create_calls.fetch_add(1, Ordering::SeqCst);
            let behaviour = self.behaviour.lock().expect("behaviour").clone();
            let path = request_path(&header, &options, "agent_shell_sc_create");
            register_request(conn, &path, Arc::clone(&self.request_closes)).await;
            if behaviour.hang_create {
                tokio::time::sleep(HANG).await;
            }
            if behaviour.error_create {
                return Err(zbus::fdo::Error::Failed("create boom".into()));
            }
            let mismatch = behaviour.mismatch_paths || behaviour.mismatch_create;
            let reply = if mismatch {
                format!("{path}/portal")
            } else {
                path
            };
            register_request(conn, &reply, Arc::clone(&self.request_closes)).await;
            let session = format!(
                "/org/freedesktop/portal/desktop/session/{}/s1",
                header_sender(&header)
            );
            register_session(conn, &session, Arc::clone(&self.session_closes)).await;
            let mut results = StdHashMap::new();
            if behaviour.bad_session {
                results.insert(
                    "session_handle".to_owned(),
                    OwnedValue::try_from(zvariant::Value::from("not-an-object-path"))
                        .expect("bad session handle value"),
                );
            } else if !behaviour.missing_session {
                results.insert(
                    "session_handle".to_owned(),
                    OwnedValue::try_from(zvariant::Value::from(session.clone()))
                        .expect("session handle value"),
                );
            }
            let code = if behaviour.deny_create { 1 } else { 0 };
            if !behaviour.silent_create {
                emit_response_maybe_late(conn, &reply, code, results, mismatch).await;
            }
            OwnedObjectPath::try_from(reply)
                .map_err(|e| zbus::fdo::Error::Failed(format!("request path: {e}")))
        }

        async fn select_sources(
            &self,
            _session: OwnedObjectPath,
            options: StdHashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &zbus::Connection,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            self.select_calls.fetch_add(1, Ordering::SeqCst);
            *self.select_options.lock().expect("select options") = Some(options.clone());
            let behaviour = self.behaviour.lock().expect("behaviour").clone();
            let path = request_path(&header, &options, "agent_shell_sc_select");
            register_request(conn, &path, Arc::clone(&self.request_closes)).await;
            if behaviour.hang_select {
                tokio::time::sleep(HANG).await;
            }
            if behaviour.error_select {
                return Err(zbus::fdo::Error::Failed("select boom".into()));
            }
            let mismatch = behaviour.mismatch_paths || behaviour.mismatch_select;
            let reply = if mismatch {
                format!("{path}/portal")
            } else {
                path
            };
            register_request(conn, &reply, Arc::clone(&self.request_closes)).await;
            let code = if behaviour.deny_select { 1 } else { 0 };
            if !behaviour.silent_select {
                emit_response_maybe_late(conn, &reply, code, StdHashMap::new(), mismatch).await;
            }
            OwnedObjectPath::try_from(reply)
                .map_err(|e| zbus::fdo::Error::Failed(format!("request path: {e}")))
        }

        async fn start(
            &self,
            _session: OwnedObjectPath,
            _parent_window: String,
            options: StdHashMap<String, OwnedValue>,
            #[zbus(connection)] conn: &zbus::Connection,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            let behaviour = self.behaviour.lock().expect("behaviour").clone();
            let path = request_path(&header, &options, "agent_shell_sc_start");
            register_request(conn, &path, Arc::clone(&self.request_closes)).await;
            if behaviour.hang_start {
                tokio::time::sleep(HANG).await;
            }
            if behaviour.error_start {
                return Err(zbus::fdo::Error::Failed("start boom".into()));
            }
            let mismatch = behaviour.mismatch_paths || behaviour.mismatch_start;
            let reply = if mismatch {
                format!("{path}/portal")
            } else {
                path
            };
            register_request(conn, &reply, Arc::clone(&self.request_closes)).await;
            let mut results = StdHashMap::new();
            if !behaviour.no_streams {
                let streams: Vec<(u32, StdHashMap<String, OwnedValue>)> =
                    vec![(7u32, StdHashMap::new())];
                results.insert(
                    "streams".to_owned(),
                    OwnedValue::try_from(zvariant::Value::from(streams)).expect("streams value"),
                );
            }
            results.insert(
                "restore_token".to_owned(),
                OwnedValue::try_from(zvariant::Value::from("new-token".to_owned()))
                    .expect("restore token value"),
            );
            let code = if behaviour.deny_start { 1 } else { 0 };
            if !behaviour.silent_start {
                emit_response_maybe_late(conn, &reply, code, results, mismatch).await;
            }
            OwnedObjectPath::try_from(reply)
                .map_err(|e| zbus::fdo::Error::Failed(format!("request path: {e}")))
        }

        #[zbus(name = "OpenPipeWireRemote")]
        async fn open_pipewire_remote(
            &self,
            _session: OwnedObjectPath,
            _options: StdHashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<zvariant::OwnedFd> {
            self.pipewire_calls.fetch_add(1, Ordering::SeqCst);
            let behaviour = self.behaviour.lock().expect("behaviour").clone();
            if behaviour.hang_pipewire {
                tokio::time::sleep(HANG).await;
            }
            if behaviour.error_pipewire {
                return Err(zbus::fdo::Error::Failed("pipewire boom".into()));
            }
            // 对端随即关闭：PipeWire worker 连不上远端 graph，立即退出，
            // 建会话本身仍应成功返回。
            let (stream, peer) = std::os::unix::net::UnixStream::pair().expect("socketpair");
            drop(peer);
            let fd: std::os::fd::OwnedFd = stream.into();
            Ok(fd.into())
        }
    }

    /// 在私有 bus 上占用 portal 服务名并注册 ScreenCast mock。
    async fn serve_portal(bus: &TestBus, mock: MockPortal) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at("/org/freedesktop/portal/desktop", mock)
            .await
            .expect("register ScreenCast mock");
        let name = zbus::names::WellKnownName::try_from(PORTAL_SERVICE.to_owned())
            .expect("valid portal bus name");
        conn.request_name(name).await.expect("claim portal name");
        conn
    }

    /// 完整五步成功：会话、restore_token、SelectSources 参数与 Close 幂等。
    #[tokio::test]
    async fn screencast_start_passes_options_and_returns_restore_token() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let opts = ScreenCastOptions {
            restore_token: Some("old-token".into()),
            persist_mode: Some(PersistMode::UntilRevoked),
        };
        let session =
            ScreenCastCapture::start_with_options(client.clone(), CaptureTarget::Monitor, &opts)
                .await
                .expect("ScreenCast session");

        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            session.restore_token.as_deref(),
            Some("new-token"),
            "Start 响应携带的新 token 必须交回调用方持久化"
        );
        assert!(session
            .capture
            .session_path()
            .as_str()
            .contains("/session/"));
        let selected = mock
            .select_options
            .lock()
            .expect("select options")
            .clone()
            .expect("SelectSources options captured");
        assert_eq!(
            u32::try_from(selected["persist_mode"].clone()).ok(),
            Some(2),
            "persist_mode=UntilRevoked must reach SelectSources"
        );
        assert_eq!(
            String::try_from(selected["restore_token"].clone())
                .ok()
                .as_deref(),
            Some("old-token")
        );
        assert_eq!(
            u32::try_from(selected["types"].clone()).ok(),
            Some(1),
            "monitor target requests MONITOR source type"
        );

        session
            .capture
            .close_session()
            .await
            .expect("close session");
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "explicit close must reach Session.Close exactly once"
        );
        session
            .capture
            .close_session()
            .await
            .expect("close is idempotent");
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "second close must not re-issue Session.Close"
        );
    }

    /// CreateSession 被拒（code 1）归一到 Permission，并取消该 Request。
    #[tokio::test]
    async fn screencast_create_denied_is_permission_and_closes_request() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            deny_create: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("denied CreateSession must fail");
        assert!(
            matches!(err, AgentShellError::Permission(_)),
            "response code 1 must map to Permission, got {err:?}"
        );
        assert!(
            mock.request_closes.load(Ordering::SeqCst) >= 1,
            "the pending CreateSession request must be cancelled"
        );
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 0);
    }

    /// CreateSession 响应缺 session_handle → Capture 错误。
    #[tokio::test]
    async fn screencast_missing_session_handle_is_capture_error() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            missing_session: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("missing session_handle must fail");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(
                    msg.contains("session_handle"),
                    "diagnostic must name the field: {msg}"
                )
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// session_handle 不是对象路径 → Capture 错误。
    #[tokio::test]
    async fn screencast_bad_session_handle_is_capture_error() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            bad_session: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("non-path session_handle must fail");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("bad session_handle"), "got {msg}")
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
    }

    /// SelectSources 被拒时已创建的会话必须关闭。
    #[tokio::test]
    async fn screencast_select_denied_closes_created_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            deny_select: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("denied SelectSources must fail");
        assert!(
            matches!(err, AgentShellError::Permission(_)),
            "response code 1 must map to Permission, got {err:?}"
        );
        assert_eq!(
            mock.create_calls.load(Ordering::SeqCst),
            1,
            "CreateSession ran before the denial"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "an already-created portal session must be closed on later failure"
        );
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 0);
    }

    /// Start 被拒 → Permission。
    #[tokio::test]
    async fn screencast_start_denied_is_permission() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            deny_start: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("denied Start must fail");
        assert!(
            matches!(err, AgentShellError::Permission(_)),
            "response code 1 must map to Permission, got {err:?}"
        );
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 1);
    }

    /// Start 响应无 streams → Capture 错误（不能拿 0 个流去开 PipeWire）。
    #[tokio::test]
    async fn screencast_missing_streams_is_capture_error() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            no_streams: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("missing streams must fail");
        match err {
            AgentShellError::Capture(msg) => {
                assert!(msg.contains("no stream node"), "got {msg}")
            }
            other => panic!("expected Capture error, got {other:?}"),
        }
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 1);
    }

    /// 后端不按规范返回 Request 路径时，回退到「方法返回后才订阅」路径仍成功。
    #[tokio::test]
    async fn screencast_path_mismatch_uses_returned_request_path() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            mismatch_paths: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let session = ScreenCastCapture::start_with_options(
            client,
            CaptureTarget::Window,
            &ScreenCastOptions::default(),
        )
        .await
        .expect("path-mismatch fallback must still establish the session");
        assert_eq!(
            mock.create_calls.load(Ordering::SeqCst),
            1,
            "fallback path is exercised once per step"
        );
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 1);
        assert!(session
            .capture
            .session_path()
            .as_str()
            .contains("/session/"));
    }

    /// `available()` 跟随 portal 服务名占用状态。
    #[tokio::test]
    async fn screencast_available_follows_portal_owner() {
        let bus = TestBus::start().await;
        let client = bus.connect().await;
        assert!(
            !ScreenCastCapture::available(&client).await,
            "no owner before the mock claims the name"
        );
        let _portal = serve_portal(&bus, MockPortal::default()).await;
        assert!(
            ScreenCastCapture::available(&client).await,
            "owner present after the mock claims the name"
        );
    }

    /// 已过期的截止必须先于任何方法调用返回 Timeout。
    #[tokio::test]
    async fn screencast_expired_deadline_times_out() {
        let bus = TestBus::start().await;
        let client = bus.connect().await;
        let deadline =
            tokio::time::Instant::from_std(std::time::Instant::now() - Duration::from_secs(1));
        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline,
        )
        .await
        .map(|_| ())
        .expect_err("expired deadline must fail");
        assert!(
            matches!(err, AgentShellError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
    }

    /// 过期截止的 `shutdown_until` 不发 Close、不阻塞。
    #[tokio::test]
    async fn screencast_shutdown_past_deadline_skips_portal_close() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;
        let session = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .expect("session");
        let deadline =
            tokio::time::Instant::from_std(std::time::Instant::now() - Duration::from_secs(1));
        session.shutdown_until(deadline).await;
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            0,
            "no budget left — Session.Close must not be attempted"
        );
    }

    /// `extract_node_id`：取第一个流的 node id。
    #[test]
    fn extract_node_id_reads_first_stream_node() {
        let mut results = StdHashMap::new();
        let streams: Vec<(u32, StdHashMap<String, OwnedValue>)> =
            vec![(11u32, StdHashMap::new()), (12u32, StdHashMap::new())];
        results.insert(
            "streams".to_owned(),
            OwnedValue::try_from(zvariant::Value::from(streams)).expect("streams"),
        );
        assert_eq!(extract_node_id(&results), Some(11));
    }

    /// `extract_node_id`：缺字段 / 空数组 / 形状不符都返回 None。
    #[test]
    fn extract_node_id_rejects_missing_or_malformed_streams() {
        assert_eq!(extract_node_id(&StdHashMap::new()), None);

        let mut empty = StdHashMap::new();
        let streams: Vec<(u32, StdHashMap<String, OwnedValue>)> = Vec::new();
        empty.insert(
            "streams".to_owned(),
            OwnedValue::try_from(zvariant::Value::from(streams)).expect("empty streams"),
        );
        assert_eq!(extract_node_id(&empty), None);

        let mut wrong = StdHashMap::new();
        wrong.insert(
            "streams".to_owned(),
            OwnedValue::try_from(zvariant::Value::from(7u32)).expect("scalar"),
        );
        assert_eq!(extract_node_id(&wrong), None);
    }

    /// `PortalSessionCleanup`：请求/会话跟踪与提取。
    #[tokio::test]
    async fn portal_session_cleanup_tracks_and_takes_resources() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let mut cleanup = PortalSessionCleanup::new(conn);
        assert!(cleanup.pending_request.is_none());
        assert!(cleanup.session_path.is_none());
        cleanup.track_request("/org/freedesktop/portal/desktop/request/1_1/t".into());
        assert_eq!(
            cleanup.pending_request.as_deref(),
            Some("/org/freedesktop/portal/desktop/request/1_1/t")
        );
        cleanup.clear_request();
        assert!(cleanup.pending_request.is_none());
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/1_1/s")
            .expect("session path")
            .into_owned();
        cleanup.track_session(path.clone());
        assert_eq!(cleanup.take_session(), path);
        assert!(cleanup.session_path.is_none());
    }

    #[tokio::test]
    async fn portal_session_cleanup_release_closes_request_and_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let server = serve_portal(&bus, mock.clone()).await;
        let request_path = "/org/freedesktop/portal/desktop/request/1_1/create";
        let session_path = "/org/freedesktop/portal/desktop/session/1_1/s";
        register_request(&server, request_path, Arc::clone(&mock.request_closes)).await;
        register_session(&server, session_path, Arc::clone(&mock.session_closes)).await;

        let mut cleanup = PortalSessionCleanup::new(bus.connect().await);
        cleanup.track_request(request_path.to_owned());
        cleanup.track_session(
            ObjectPath::try_from(session_path.to_owned())
                .expect("session path")
                .into_owned(),
        );
        cleanup.release(Duration::from_secs(5)).await;

        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "created Session must be closed"
        );
        assert!(cleanup.pending_request.is_none());
        assert!(cleanup.session_path.is_none());
    }

    #[tokio::test]
    async fn portal_session_cleanup_drop_spawns_bounded_cleanup() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let server = serve_portal(&bus, mock.clone()).await;
        let request_path = "/org/freedesktop/portal/desktop/request/1_1/drop";
        let session_path = "/org/freedesktop/portal/desktop/session/1_1/drop";
        register_request(&server, request_path, Arc::clone(&mock.request_closes)).await;
        register_session(&server, session_path, Arc::clone(&mock.session_closes)).await;

        let mut cleanup = PortalSessionCleanup::new(bus.connect().await);
        cleanup.track_request(request_path.to_owned());
        cleanup.track_session(
            ObjectPath::try_from(session_path.to_owned())
                .expect("session path")
                .into_owned(),
        );
        drop(cleanup);

        for _ in 0..50 {
            if mock.request_closes.load(Ordering::SeqCst) == 1
                && mock.session_closes.load(Ordering::SeqCst) == 1
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "drop cleanup did not close resources: request={} session={}",
            mock.request_closes.load(Ordering::SeqCst),
            mock.session_closes.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn screencast_shutdown_until_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;
        let session = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .expect("session");
        session
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(5))
            .await;
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "shutdown with budget must close the portal session"
        );
    }

    fn deadline_in(ms: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_millis(ms)
    }

    /// 构造不启动 PipeWire worker 的捕获器：清理路径可单独驱动。
    fn capture_without_worker(
        conn: zbus::Connection,
        session_path: &str,
        closed: bool,
        shutdown_handled: bool,
        worker_finished: bool,
        worker: Option<std::thread::JoinHandle<()>>,
    ) -> ScreenCastCapture {
        let (shutdown, _shutdown_rx) = std::sync::mpsc::channel::<()>();
        ScreenCastCapture {
            conn,
            session_path: ObjectPath::try_from(session_path)
                .expect("valid session path")
                .into_owned(),
            closed: std::sync::atomic::AtomicBool::new(closed),
            shutdown,
            worker_done: std::sync::Mutex::new(None),
            shutdown_handled: std::sync::atomic::AtomicBool::new(shutdown_handled),
            worker_finished: std::sync::atomic::AtomicBool::new(worker_finished),
            latest: std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
            worker,
        }
    }

    /// 单步方法返回 D-Bus 错误：归一为 DBus 错误，且已发出的 Request 被取消。
    #[tokio::test]
    async fn screencast_create_method_error_is_dbus_and_cancels_request() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            error_create: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("CreateSession D-Bus error must fail");
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("CreateSession:") && msg.contains("create boom"),
                "diagnostic must name the failing method and cause: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending CreateSession Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            0,
            "no portal session was created"
        );
    }

    /// CreateSession 方法挂住：单步超时返回 Timeout 并取消 Request。
    #[tokio::test]
    async fn screencast_create_method_timeout_cancels_request() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            hang_create: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("hung CreateSession must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.contains("portal CreateSession method timed out"),
                "timeout must name the step: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending CreateSession Request must be cancelled"
        );
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 0);
    }

    /// SelectSources 方法返回 D-Bus 错误：关闭已创建的 Session 并取消 Request。
    #[tokio::test]
    async fn screencast_select_method_error_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            error_select: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("SelectSources D-Bus error must fail");
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("SelectSources:") && msg.contains("select boom"),
                "diagnostic must name the failing method and cause: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending SelectSources Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// SelectSources 方法挂住：单步超时返回 Timeout，Session 仍被关闭。
    #[tokio::test]
    async fn screencast_select_method_timeout_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            hang_select: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("hung SelectSources must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.contains("portal SelectSources method timed out"),
                "timeout must name the step: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending SelectSources Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// Start 方法返回 D-Bus 错误：关闭 Session 并取消 Request。
    #[tokio::test]
    async fn screencast_start_method_error_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            error_start: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("Start D-Bus error must fail");
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("Start:") && msg.contains("start boom"),
                "diagnostic must name the failing method and cause: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending Start Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// Start 方法挂住：单步超时返回 Timeout，Session 仍被关闭。
    #[tokio::test]
    async fn screencast_start_method_timeout_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            hang_start: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("hung Start must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.contains("portal Start method timed out"),
                "timeout must name the step: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "pending Start Request must be cancelled"
        );
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 1);
    }

    /// OpenPipeWireRemote 返回 D-Bus 错误：关闭 Session，不启动 worker。
    #[tokio::test]
    async fn screencast_pipewire_method_error_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            error_pipewire: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .map(|_| ())
            .expect_err("OpenPipeWireRemote D-Bus error must fail");
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("OpenPipeWireRemote:") && msg.contains("pipewire boom"),
                "diagnostic must name the failing method and cause: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// OpenPipeWireRemote 挂住：单步超时返回 Timeout，Session 被关闭。
    #[tokio::test]
    async fn screencast_pipewire_method_timeout_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            hang_pipewire: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("hung OpenPipeWireRemote must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.contains("portal OpenPipeWireRemote timed out"),
                "timeout must name the step: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// CreateSession 路径失配且无 Response：回退等待在截止内超时并取消 Request。
    #[tokio::test]
    async fn screencast_create_mismatch_response_timeout_cancels_request() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            mismatch_paths: true,
            silent_create: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("missing Response on the fallback path must time out");
        match err {
            // 回退等待的内层超时与建立截止同刻，内层先于 wait_within 报错；
            // 无论哪一层先到，失败都必须指名缺失的 Response。
            AgentShellError::Timeout(msg) => assert!(
                msg.to_lowercase().contains("response"),
                "timeout must identify the missing Request Response: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "the returned Request path must be cancelled"
        );
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 0);
    }

    /// SelectSources 路径失配且无 Response：超时后关闭已创建的 Session。
    #[tokio::test]
    async fn screencast_select_mismatch_response_timeout_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            mismatch_select: true,
            silent_select: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("missing Response on the fallback path must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.to_lowercase().contains("response"),
                "timeout must identify the missing Request Response: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.select_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "the returned Request path must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// Start 路径失配且无 Response：超时后关闭 Session，不启动 worker。
    #[tokio::test]
    async fn screencast_start_mismatch_response_timeout_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            mismatch_start: true,
            silent_start: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("missing Response on the fallback path must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.to_lowercase().contains("response"),
                "timeout must identify the missing Request Response: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "the returned Request path must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// Start 的 Response 始终不到（KDE 解析失败场景）：超时兜底并清理资源。
    #[tokio::test]
    async fn screencast_start_response_missing_times_out_and_cleans_up() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default().set(Behaviour {
            silent_start: true,
            ..Behaviour::default()
        });
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(80),
        )
        .await
        .map(|_| ())
        .expect_err("missing Start Response must time out");
        match err {
            AgentShellError::Timeout(msg) => assert!(
                msg.contains("Start Response timed out"),
                "timeout must name the missing Response: {msg}"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert_eq!(mock.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.pipewire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            mock.request_closes.load(Ordering::SeqCst),
            1,
            "the pending Start Request must be cancelled"
        );
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the created portal session must be closed"
        );
    }

    /// 客户端连接已关闭：Response 订阅失败即返回 DBus 错误，不触碰 portal。
    #[tokio::test]
    async fn screencast_closed_connection_fails_subscription_setup() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;
        client
            .clone()
            .close()
            .await
            .expect("close the client connection");

        let err = ScreenCastCapture::start_with_deadline(
            client,
            CaptureTarget::Monitor,
            &ScreenCastOptions::default(),
            deadline_in(500),
        )
        .await
        .map(|_| ())
        .expect_err("a closed connection must fail before any portal call");
        match err {
            AgentShellError::DBus(msg) => assert!(
                msg.contains("signal stream"),
                "subscription failure must surface the AddMatch error: {msg}"
            ),
            other => panic!("expected DBus error, got {other:?}"),
        }
        assert_eq!(mock.create_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mock.request_closes.load(Ordering::SeqCst), 0);
        assert_eq!(mock.session_closes.load(Ordering::SeqCst), 0);
    }

    /// `shutdown_until` 重复调用：第二次直接返回，不再发 Session.Close。
    #[tokio::test]
    async fn screencast_shutdown_until_is_idempotent() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let _portal = serve_portal(&bus, mock.clone()).await;
        let client = bus.connect().await;
        let session = ScreenCastCapture::start(client, CaptureTarget::Monitor)
            .await
            .expect("session");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        session.shutdown_until(deadline).await;
        session.shutdown_until(deadline).await;
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "the second shutdown_until must be a no-op"
        );
    }

    /// worker 退出通知已被取走：`shutdown_until` 跳过等待但仍关闭 Session。
    #[tokio::test]
    async fn screencast_shutdown_until_without_worker_receiver_closes_session() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let server = serve_portal(&bus, mock.clone()).await;
        let session_path = "/org/freedesktop/portal/desktop/session/1_1/no_worker";
        register_session(&server, session_path, Arc::clone(&mock.session_closes)).await;

        let capture =
            capture_without_worker(bus.connect().await, session_path, false, false, false, None);
        capture
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(1))
            .await;
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            1,
            "missing worker receiver must not skip the portal close"
        );
    }

    /// 已显式关闭的捕获器：`shutdown_until` 不再重复 Session.Close。
    #[tokio::test]
    async fn screencast_shutdown_until_skips_close_when_already_closed() {
        let bus = TestBus::start().await;
        let mock = MockPortal::default();
        let server = serve_portal(&bus, mock.clone()).await;
        let session_path = "/org/freedesktop/portal/desktop/session/1_1/already_closed";
        register_session(&server, session_path, Arc::clone(&mock.session_closes)).await;

        let capture =
            capture_without_worker(bus.connect().await, session_path, true, false, false, None);
        capture
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(1))
            .await;
        assert_eq!(
            mock.session_closes.load(Ordering::SeqCst),
            0,
            "an already closed session must not be closed again"
        );
    }

    /// Drop 在确认 worker 已退出后同步 join 其线程。
    #[tokio::test]
    async fn screencast_drop_joins_finished_worker() {
        let bus = TestBus::start().await;
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished_in_thread = Arc::clone(&finished);
        let worker = std::thread::spawn(move || {
            finished_in_thread.store(true, Ordering::SeqCst);
        });
        let capture = capture_without_worker(
            bus.connect().await,
            "/org/freedesktop/portal/desktop/session/1_1/drop_join",
            true,
            true,
            true,
            Some(worker),
        );
        drop(capture);
        assert!(
            finished.load(Ordering::SeqCst),
            "Drop must join the finished worker thread"
        );
    }

    /// 无测试钩子时，无帧等待上限就是 ScreenCast 默认超时。
    #[test]
    fn frame_wait_timeout_defaults_to_screencast_timeout() {
        assert_eq!(frame_wait_timeout(), SCREENCAST_TIMEOUT);
    }
}
