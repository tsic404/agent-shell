//! 长期运行事件脚本管理（设计文档 §7.3 关键点 / §7.4 event_monitor.js，
//! `event_script.rs`）。
//!
//! 长驻脚本与一次性脚本的分界（§7.5）：
//! - 一次性脚本（查询）：run → 等回传 → **stop**；
//! - 长驻脚本（[`ScriptTemplate::EventMonitor`]）：run 后**永不 stop**，
//!   持续把 `windowOpened/windowClosed/windowFocused` 推送到响应服务的
//!   **独立事件队列**（与一次性查询的按 id 路由表隔离）。
//!
//! [`EventScriptHandle`] 负责生命周期：启动、状态查询、显式卸载
//! （compositor 会话结束 / 组件 drop 前）。重复启动先卸载旧实例，
//! 避免 loadScript 堆积。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use zbus::Connection;

use crate::dbus_bridge::{KWinBridge, RegistrationOutcome, SCRIPT_TIMEOUT};
use crate::error::{KWinError, Result};
use crate::scripts::{ScriptTemplate, RESPONSE_IFACE, RESPONSE_PATH, RESPONSE_SERVICE};

/// `/Scripting` 就绪探测的重试参数：KWin 启动早期 `Scripting` 单例可能
/// 尚未注册对象（UnknownObject/UnknownInterface 是时序现象），
/// 以固定间隔重试至多 [`SCRIPT_TIMEOUT`]。
const PROBE_INTERVAL: Duration = Duration::from_millis(200);
const START_GRACE: Duration = Duration::from_millis(300);

/// 长驻 `event_monitor` 的固定插件名：启动时按此名 `unloadScript` 清理
/// 上次会话异常退出（SIGKILL/panic）残留的实例，保证同一时刻至多一个。
pub(crate) const EVENT_MONITOR_PLUGIN: &str = "agent_shell_event_monitor";

/// 长驻事件脚本句柄。
#[derive(Debug)]
pub struct EventScriptHandle {
    /// 脚本对象路径（loadScript 返回的 `/Scripting/Script<N>`）。
    object_path: String,
    /// 是否仍在运行。
    running: Arc<Mutex<bool>>,
    /// 脚本体暂存文件：KWin run 是异步读盘，句柄存活期间
    /// 必须保留文件；Drop（或 stop 后）才删除。
    staged: Option<crate::dbus_bridge::StagedScript>,
}

impl EventScriptHandle {
    /// 脚本对象路径（诊断日志用）。
    pub fn object_path(&self) -> &str {
        &self.object_path
    }

    /// 运行状态位的共享克隆（组件保存句柄副本用）。
    pub fn running_clone(&self) -> Arc<Mutex<bool>> {
        Arc::clone(&self.running)
    }

    /// 是否处于运行状态。
    pub async fn is_running(&self) -> bool {
        *self.running.lock().await
    }
}

/// 启动长驻 `event_monitor.js`：QTimer 轮询窗口列表差分（信号名/访问器随
/// KWin 5/6 分派，信号仅作低延迟补充）。
///
/// 幂等：已有运行中的实例先停止再启动（handle 换新）。
pub async fn ensure_event_script(bridge: &KWinBridge, v6: bool) -> Result<EventScriptHandle> {
    let js = bridge.render_script(ScriptTemplate::EventMonitor, v6, &[])?;
    start_event_script(bridge.connection(), &js, v6).await
}

/// 底层启动入口：确认 /Scripting 可达 → 先卸载上次残留 → loadScript + run，
/// 不 stop；返回句柄供后续 stop。
async fn start_event_script(conn: &Connection, js: &str, v6: bool) -> Result<EventScriptHandle> {
    // 先探测再加载：KWin 启动早期 Scripting 单例尚未注册
    // /Scripting 时 load_script_via 会直接失败——以固定间隔重试探测至
    // SCRIPT_TIMEOUT 覆盖该窗口；探测通过即 loadScript/run 的目标必然存在。
    let deadline = tokio::time::Instant::now() + SCRIPT_TIMEOUT;
    loop {
        match crate::dbus_bridge::probe_scripting(conn).await {
            Ok(()) => break,
            Err(e) if tokio::time::Instant::now() + PROBE_INTERVAL <= deadline => {
                tracing::debug!(error = %e, "scripting not ready yet; retrying");
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
            Err(e) => return Err(e),
        }
    }
    // 启动即收敛：卸载上次会话因异常退出残留的固定名实例。卸载失败仅告警——
    // 残留实例会被归一化前去重兜底，不阻塞本次装配。
    if let Err(e) = crate::dbus_bridge::unload_event_monitor(conn, EVENT_MONITOR_PLUGIN).await {
        tracing::warn!(
            plugin = EVENT_MONITOR_PLUGIN,
            "unload residual event script failed: {e}"
        );
    }
    // loadScript 走落盘文件——staged 必须随句柄存活（KWin run
    // 是异步读盘，提前 Drop 会删掉脚本体）。
    let (path, staged) =
        crate::dbus_bridge::load_script_via(conn, js, v6, EVENT_MONITOR_PLUGIN).await?;
    let script = crate::dbus_bridge::ScriptInstance::new(conn, &path).await?;
    script
        .run()
        .await
        .map_err(|e| crate::error::KWinError::Scripting(format!("event script run: {e}")))?;
    // run 仅是发起执行（异步读盘 + 求值）；给脚本启动轮询/注册信号的时间。
    tokio::time::sleep(START_GRACE).await;
    Ok(EventScriptHandle {
        object_path: path,
        running: Arc::new(Mutex::new(true)),
        staged: Some(staged),
    })
}

impl EventScriptHandle {
    /// 停止并卸载长驻脚本（组件关闭时调用；幂等）。同时释放暂存文件——
    /// stop 之后 KWin 不会再读盘。失败向上抛，由调用方决定是否致命——
    /// 不在此处吞掉，避免残留实例静默遗留。
    pub async fn stop(&mut self, conn: &Connection) -> Result<()> {
        let mut running = self.running.lock().await;
        if !*running {
            return Ok(());
        }
        let script = crate::dbus_bridge::ScriptInstance::new(conn, &self.object_path).await?;
        script
            .stop()
            .await
            .map_err(|e| crate::error::KWinError::Scripting(format!("event script stop: {e}")))?;
        *running = false;
        // 释放暂存文件（Drop 删除磁盘脚本体）；stop 后 KWin 不再读盘。
        if let Some(staged) = self.staged.take() {
            drop(staged);
        }
        Ok(())
    }
}

/// 便捷封装：在 bridge 上确保事件脚本运行并返回句柄。
///
/// 事件推送进入 bridge 的独立事件队列（`KWinBridge::take_event_stream`），
/// 与一次性查询完全隔离；本模块只负责脚本生命周期。
///
/// 启动后**校验监视器实际启动**：脚本在 QTimer 轮询启动后推送 `__ready__`、
/// 启动失败推送 `__error__`；两者都未在时限内到达则判为「脚本已加载但未启动」。
/// 失败时卸载脚本并返回可见错误，使 `events subscribe` 直接暴露问题而不必查
/// journalctl。信号 `connect` 失败是非致命的（脚本推 `__signal_error__`）：
/// 轮询才是事件保证通道。
pub async fn spawn_event_monitor(bridge: &KWinBridge, v6: bool) -> Result<EventScriptHandle> {
    // 注册验证通道必须在 run 之前 prepare——脚本可能先于 run 返回发出标记，
    // 由响应服务路由至此而非事件队列。
    let registered = bridge.prepare_registration().await;
    let mut handle = ensure_event_script(bridge, v6).await?;

    match tokio::time::timeout(SCRIPT_TIMEOUT, registered).await {
        Ok(Ok(RegistrationOutcome::Ready)) => Ok(handle),
        Ok(Ok(RegistrationOutcome::Failed(msg))) => {
            let _ = handle.stop(bridge.connection()).await;
            Err(KWinError::Scripting(format!(
                "event monitor failed to start: {msg}"
            )))
        }
        Ok(Err(_)) => {
            let _ = handle.stop(bridge.connection()).await;
            Err(KWinError::Scripting(
                "event script registration waiter dropped".to_string(),
            ))
        }
        Err(_) => {
            let _ = handle.stop(bridge.connection()).await;
            Err(KWinError::Scripting(format!(
                "event script loaded but monitor start not confirmed within {}s \
                 (QTimer/workspace.windowList unavailable in this KWin version?)",
                SCRIPT_TIMEOUT.as_secs()
            )))
        }
    }
}

// 引用常量避免 unused 警告（脚本模板与响应服务契约保持单一来源）。
const _: (&str, &str, &str) = (RESPONSE_SERVICE, RESPONSE_PATH, RESPONSE_IFACE);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus_bridge::tests::{spawn_fake_scripting, TestBus};

    async fn bridge_on(bus: &TestBus) -> KWinBridge {
        KWinBridge::with_connection(bus.connect().await)
            .await
            .expect("build bridge on private bus")
    }

    /// 启动长驻脚本：句柄指向 loadScript 返回的实例路径，运行位为真；
    /// stop 后运行位翻假并释放暂存文件，重复 stop 幂等。
    #[tokio::test]
    async fn ensure_event_script_starts_and_stops_idempotently() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let bridge = bridge_on(&bus).await;

        let mut handle = ensure_event_script(&bridge, true)
            .await
            .expect("event script starts");
        assert_eq!(handle.object_path(), "/Scripting/Script0");
        assert!(handle.is_running().await);
        let running = handle.running_clone();
        assert!(*running.lock().await);
        assert!(handle.staged.is_some(), "staged file must live with handle");

        handle
            .stop(bridge.connection())
            .await
            .expect("stop succeeds");
        assert!(!handle.is_running().await);
        assert!(!*running.lock().await);
        assert!(handle.staged.is_none(), "stop releases staged file");
        assert_eq!(fake.state.lock().unwrap().stop_calls, 1);

        // 幂等：已停止的句柄不再发 D-Bus stop。
        handle
            .stop(bridge.connection())
            .await
            .expect("second stop is a no-op");
        assert_eq!(fake.state.lock().unwrap().stop_calls, 1);
    }

    /// stop 的 D-Bus 失败必须上抛，且运行位保持真（下次仍可重试）。
    #[tokio::test]
    async fn stop_failure_is_surfaced_and_keeps_running_state() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let bridge = bridge_on(&bus).await;
        let mut handle = ensure_event_script(&bridge, true)
            .await
            .expect("event script starts");
        fake.set(|s| s.fail_stop = Some("stop denied".into()));

        let err = handle
            .stop(bridge.connection())
            .await
            .expect_err("stop failure must surface");
        assert!(err.to_string().contains("event script stop"), "got: {err}");
        assert!(err.to_string().contains("stop denied"), "got: {err}");
        assert!(handle.is_running().await);
    }

    /// 手动句柄指向非法路径：stop 报 bad path，运行位不被误翻。
    #[tokio::test]
    async fn stop_with_invalid_object_path_reports_bad_path() {
        let bus = TestBus::start().await;
        let bridge = bridge_on(&bus).await;
        let mut handle = EventScriptHandle {
            object_path: "not-a-path".to_string(),
            running: Arc::new(Mutex::new(true)),
            staged: None,
        };
        let err = handle
            .stop(bridge.connection())
            .await
            .expect_err("invalid path must fail");
        assert!(err.to_string().contains("bad path"), "got: {err}");
        assert!(handle.is_running().await);
    }

    /// 监视器装配成功以 `__ready__` 为证据：句柄返回且运行中。
    #[tokio::test]
    async fn spawn_event_monitor_accepts_ready_marker() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let bridge = bridge_on(&bus).await;
        fake.push_payload(r#"{"event":"__ready__"}"#);

        let mut handle = spawn_event_monitor(&bridge, true)
            .await
            .expect("ready marker confirms monitor start");
        assert!(handle.is_running().await);
        handle
            .stop(bridge.connection())
            .await
            .expect("stop after successful spawn");
    }

    /// `__error__` 是致命装配失败：必须卸载脚本并报出脚本侧原因。
    #[tokio::test]
    async fn spawn_event_monitor_reports_error_marker_and_unloads() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let bridge = bridge_on(&bus).await;
        fake.push_payload(r#"{"event":"__error__","error":"QTimer unavailable"}"#);

        let err = spawn_event_monitor(&bridge, true)
            .await
            .expect_err("error marker must fail the spawn");
        let msg = err.to_string();
        assert!(msg.contains("event monitor failed to start"), "got: {msg}");
        assert!(msg.contains("QTimer unavailable"), "got: {msg}");
        assert_eq!(
            fake.state.lock().unwrap().stop_calls,
            1,
            "failed spawn must unload the script"
        );
    }
}
