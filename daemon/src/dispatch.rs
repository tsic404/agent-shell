//! JSON-RPC 方法分派（§22.2 D1：CLI 所有操作经 daemon 统一路由）。
//!
//! 每个方法对应 rpc crate 的一个 `method::` 常量；doctor 的组件行在此
//! 异步收集（合成器 doctor_lines + a11y 探测），CLI 只做渲染。

use crate::state::{Daemon, ASSEMBLY_RECOVERY_HINT, ASSEMBLY_RECOVERY_HINT_EN};
use agent_shell_core::component::{
    ComponentHealth, DesktopComponent, SystemComponent, WindowListProjection,
};
use agent_shell_core::error::AgentShellError;
use agent_shell_core::security::{Operation, PermissionDecision, PermissionLevel, SecurityManager};
use agent_shell_core::types::{
    SemanticTarget, TitleMatchMode, TitleMatcher, WindowInfo, WorkspaceInfo,
};
use agent_shell_rpc::{
    method, A11yElementResult, A11yQueryResult, A11yStatusResult, CapabilityStatus, CaptureParams,
    DoctorResult, ExtensionStatus, InfoResult, InputParams, Request, Response, RpcErrorCode,
    WindowOpKind,
};
use event::EventFilter;
use serde_json::{json, Value};
use uuid::Uuid;

/// 单请求处理入口。返回完整 Response（永不 panic——所有错误走 RPC error）。
pub async fn dispatch(daemon: &mut Daemon, req: &Request) -> Response {
    // 统一权限 gate（审查项 #4）：在真实命令入口 match 之前判定。
    // `security.*` 是策略管理面（bootstrap 可达性）豁免普通级别 gate。
    // 威胁模型（审查项 F2）：daemon stdin/控制 socket 属用户会话（同 UID），
    // caller_id 由同 UID 进程经 env 注入、可伪造——按 caller_id 门禁不构成
    // 额外权限边界。故 grant/revoke 提权原语以 `"*"` 为管理面边界：仅本地
    // 调用方（未注入 agent id 的 CLI/MCP）可授权/撤销；具名 agent 必须经
    // `"*"`。未知方法返回 None 交下方 match 报 MethodNotFound。
    let gated_op = match gate(&daemon.security, &daemon.caller_id, req) {
        Ok(op) => op,
        Err(refusal) => return *refusal,
    };
    let result = match req.method.as_str() {
        method::DOCTOR => doctor(daemon).await,
        method::INFO => info(daemon).await,
        method::WINDOWS_LIST => windows_list(daemon, req).await,
        method::WINDOW_INFO => window_info(daemon, req).await,
        method::WINDOW_OP => window_op(daemon, req).await,
        method::WORKSPACES_LIST => workspaces_list(daemon).await,
        method::WORKSPACE_SWITCH => workspace_switch(daemon, req).await,
        method::INPUT_SEND => input_send(daemon, req).await,
        method::SCREENSHOT_CAPTURE => screenshot_capture(daemon, req).await,
        method::A11Y_STATUS => a11y_status().await,
        method::A11Y_QUERY => a11y_query(daemon, req).await,
        method::A11Y_ACTION => a11y_action(daemon, req).await,
        // ── 事件（§22.5 D4）──
        method::EVENTS_SUBSCRIBE => events_subscribe(daemon, req).await,
        method::EVENTS_UNSUBSCRIBE => events_unsubscribe(daemon, req).await,
        method::EVENTS_REPLAY => events_replay(daemon, req).await,
        // ── daemon 管理（§22.2）──
        method::DAEMON_STATUS => daemon_status(daemon).await,
        method::DAEMON_PING => Ok(daemon_ping_payload()),
        method::DAEMON_SESSIONS => daemon_sessions(daemon).await,
        // ── IME（§22.8 D7）──
        method::IME_ENGINE_LIST => ime_engine_list(daemon).await,
        method::IME_ENGINE_SET => ime_engine_set(daemon, req).await,
        method::IME_ENGINE_CURRENT => ime_engine_current(daemon).await,
        method::IME_TYPE => ime_type(daemon, req).await,
        // ── 安全边界（§22.7 D6）──
        method::SECURITY_STATUS => security_status(daemon, req).await,
        method::SECURITY_GRANT => security_grant(daemon, req).await,
        method::SECURITY_REVOKE => security_revoke(daemon, req).await,
        method::SECURITY_AUDIT => security_audit(daemon, req).await,
        method::BRIGHTNESS_GET => brightness_get(daemon).await,
        method::BRIGHTNESS_SET => brightness_set(daemon, req).await,
        // 未实现服务（§21.35，待 Phase 3 接线）不在此逐条登记：兜底分支按
        // [`placeholder_service`] 回执 not_implemented，安全门禁读同一张表。
        method::MIME_GET => mime_get(daemon, req).await,
        method::MIME_DEFAULT_BROWSER => mime_default_browser(daemon).await,
        method::BLUETOOTH_LIST => bluetooth_list(daemon).await,
        method::FLATPAK_LIST => flatpak_list(daemon).await,
        method::TOUCHPAD_STATUS => touchpad_status(daemon).await,
        method::KBD_LAYOUT_LIST => kbd_layout_list(daemon).await,
        method::SHORTCUT_BIND => shortcut_bind(daemon, req).await,
        method::TIMER_LIST => timer_list(daemon).await,
        method::TIMER_NEXT => timer_next(daemon, req).await,
        // ── GNOME Shell 扩展（§8.1 安装/启用）──
        method::EXTENSION_STATUS => extension_status().await,
        method::EXTENSION_INSTALL => extension_install().await,
        method::EXTENSION_ENABLE => extension_enable().await,
        method::EXTENSION_UNINSTALL => extension_uninstall().await,
        // ── rootd 特权代理（§23.4）──
        method::SERVICE_CONTROL => service_control(daemon, req).await,
        method::DAEMON_RELOAD => daemon_reload(daemon).await,
        method::SYSTEM_LOG_VIEW => system_log_view(daemon, req).await,
        method::PROCESS_KILL => process_kill(daemon, req).await,
        method::JOB_STATUS => job_status(daemon, req).await,
        method::PACKAGE_INSTALL => package_install(daemon, req).await,
        method::PACKAGE_REMOVE => package_remove(daemon, req).await,
        method::PACKAGE_UPDATE => package_update(daemon, req).await,
        method::PACKAGE_REFRESH => package_refresh(daemon).await,
        method::ROOTD_HELLO => rootd_hello(daemon).await,
        method::HOSTNAME_SET => hostname_set(daemon, req).await,
        method::MOUNT => mount(daemon, req).await,
        method::UNMOUNT => unmount(daemon, req).await,
        method::SYSCTL_GET => sysctl_get(daemon, req).await,
        method::SYSCTL_SET => sysctl_set(daemon, req).await,
        other => match placeholder_service(other) {
            Some(service) => Ok(not_implemented_payload(service)),
            None => {
                return Response::err(
                    req.id,
                    RpcErrorCode::MethodNotFound,
                    format!("unknown method: {other}"),
                )
            }
        },
    };
    let executed = result.is_ok();
    if let Some(op) = gated_op {
        // 运行期结果审计：`decision=allow` 的执行态独立于门禁判定——
        // 后端不可用等 handler 失败也留下 allow+false 痕迹。
        daemon
            .security
            .record_execution(&daemon.caller_id, &op, executed);
    }
    match result {
        Ok(v) => Response::ok(req.id, v),
        Err((code, msg)) => Response::err(req.id, code, msg),
    }
}

/// 方法名 → 权限级别表（统一 gate 与判定查询共用同一张表）。
fn operation_levels() -> &'static [(&'static str, PermissionLevel)] {
    use PermissionLevel::*;
    const OPS: &[(&str, PermissionLevel)] = &[
        (method::DOCTOR, L0),
        (method::INFO, L0),
        (method::WINDOWS_LIST, L0),
        (method::WINDOW_INFO, L0),
        (method::WORKSPACES_LIST, L0),
        (method::WORKSPACE_SWITCH, L1),
        (method::INPUT_SEND, L1),
        (method::SCREENSHOT_CAPTURE, L2),
        (method::A11Y_STATUS, L0),
        (method::A11Y_ACTION, L1),
        (method::EVENTS_SUBSCRIBE, L0),
        (method::EVENTS_UNSUBSCRIBE, L0),
        (method::EVENTS_REPLAY, L0),
        (method::DAEMON_STATUS, L0),
        (method::DAEMON_PING, L0),
        (method::DAEMON_SESSIONS, L0),
        (method::IME_ENGINE_LIST, L0),
        (method::IME_ENGINE_SET, L1),
        (method::IME_ENGINE_CURRENT, L0),
        (method::IME_TYPE, L1),
        (method::BRIGHTNESS_GET, L0),
        (method::BRIGHTNESS_SET, L1),
        (method::FILE_PICK, L0),
        (method::FILE_TRASH, L2),
        (method::FILE_OPEN_DIR, L0),
        (method::MIME_GET, L0),
        (method::MIME_SET, L1),
        (method::MIME_DEFAULT_BROWSER, L1),
        (method::BLUETOOTH_SCAN, L0),
        (method::BLUETOOTH_CONNECT, L1),
        (method::BLUETOOTH_DISCONNECT, L1),
        (method::BLUETOOTH_LIST, L0),
        (method::FLATPAK_LIST, L0),
        (method::FLATPAK_INSTALL, L2),
        (method::SOFTWARE_UPDATES, L0),
        (method::TOUCHPAD_STATUS, L0),
        (method::TOUCHPAD_SET, L1),
        (method::KBD_LAYOUT_LIST, L0),
        (method::KBD_LAYOUT_SET, L1),
        (method::SECRET_SET, L3),
        (method::SECRET_GET, L3),
        (method::SHORTCUT_BIND, L1),
        (method::SHORTCUT_TRIGGER, L1),
        (method::TIMER_LIST, L0),
        (method::TIMER_NEXT, L0),
        (method::EXTENSION_STATUS, L0),
        (method::EXTENSION_INSTALL, L1),
        (method::EXTENSION_ENABLE, L1),
        (method::EXTENSION_UNINSTALL, L1),
        (method::SERVICE_CONTROL, L3),
        (method::DAEMON_RELOAD, L3),
        (method::SYSTEM_LOG_VIEW, L0),
        (method::PROCESS_KILL, L3),
        (method::JOB_STATUS, L0),
        (method::PACKAGE_INSTALL, L3),
        (method::PACKAGE_REMOVE, L3),
        (method::PACKAGE_UPDATE, L3),
        (method::PACKAGE_REFRESH, L3),
        (method::ROOTD_HELLO, L0),
        (method::HOSTNAME_SET, L3),
        (method::MOUNT, L4),
        (method::UNMOUNT, L4),
        (method::SYSCTL_GET, L0),
        (method::SYSCTL_SET, L3),
    ];
    OPS
}

/// 每个远程方法入口的统一权限 gate（C-104 / C-105）：判定、错误形状与占位
/// 回执只有这一份实现。
///
/// `Ok(Some(op))` = 放行且该方法受门禁覆盖，执行后须经
/// [`SecurityManager::record_execution`] 追加执行结果；`Ok(None)` = 放行且
/// 无登记操作；`Err(response)` = 已短路（管理面拒绝 / deny / 需确认 / 占位回执）。
pub(crate) fn gate(
    security: &SecurityManager,
    caller_id: &str,
    req: &Request,
) -> Result<Option<Operation>, Box<Response>> {
    if security_operation_for(&req.method) {
        if let Some(reason) = check_management_permission(caller_id) {
            // 管理面 caller 门禁拒绝与普通权限拒绝同审计语义：deny 必须落痕
            //（越权尝试此前零记录）。
            if security.read_config().security.audit_log {
                security.audit.log(caller_id, &req.method, "deny", false);
            }
            return Err(Box::new(Response::err(
                req.id,
                RpcErrorCode::Denied,
                reason,
            )));
        }
    }
    let Some(op) = operation_for(&req.method, &req.params) else {
        return Ok(None);
    };
    match security.check_permission(caller_id, &op) {
        PermissionDecision::Allow => Ok(Some(op)),
        PermissionDecision::Deny(reason) => Err(Box::new(Response::err(
            req.id,
            RpcErrorCode::Denied,
            reason,
        ))),
        PermissionDecision::Confirm(mode) => {
            // 未实现占位没有可授权的执行路径：确认语义不成立。「需确认」
            // 会被读成「确认后可用」，而该操作连后端都没有——回执未实现
            // 状态。占位接线后从 [`placeholder_service`] 摘除，本分支自然
            // 回到 ConfirmationRequired。
            if let Some(service) = placeholder_service(&req.method) {
                return Err(Box::new(Response::ok(
                    req.id,
                    not_implemented_payload(service),
                )));
            }
            Err(Box::new(Response::err(
                req.id,
                RpcErrorCode::ConfirmationRequired,
                format!("{op} ({mode})"),
            )))
        }
    }
}

/// `daemon.ping` 的结果载荷：入口探测与完整分派读同一份定义，避免两条
/// 应答路径的字段漂移。
pub(crate) fn daemon_ping_payload() -> Value {
    json!({
        "service": "agent-shell-daemon",
        "pid": std::process::id(),
    })
}

/// `windows.op` 按 `params.op` 细分的操作名与级别（close=L2，其余写操作=L1）。
fn window_op_operation(kind: &str) -> Option<Operation> {
    use PermissionLevel::*;
    Some(match kind {
        "close" => Operation::new("windows.close", L2),
        "focus" => Operation::new("windows.focus", L1),
        "move" => Operation::new("windows.move", L1),
        "resize" => Operation::new("windows.resize", L1),
        "minimize" => Operation::new("windows.minimize", L1),
        "restore" => Operation::new("windows.restore", L1),
        _ => return None, // 非法/缺省 op 交 handler 报 InvalidParams。
    })
}

/// 方法名 → 权限操作映射（统一 gate 用）。`security.*` 与未知方法返回 `None`。
fn operation_for(method_name: &str, params: &Option<Value>) -> Option<Operation> {
    if method_name == method::WINDOW_OP {
        let kind = params
            .as_ref()
            .and_then(|p| p.get("op"))
            .and_then(|v| v.as_str())?;
        return window_op_operation(kind);
    }
    operation_levels()
        .iter()
        .find(|(m, _)| *m == method_name)
        .map(|(m, l)| Operation::new(m, *l))
}

/// 按操作名反查操作与级别（`security.status` 的判定查询用）。
///
/// 与 [`operation_for`] 同表：表项键即操作名，`windows.op` 的细分名单独展开。
/// 未登记的操作名返回 `None`——判定查询不得对未知操作给出猜测。
fn operation_entry(name: &str) -> Option<Operation> {
    // `windows.op` 的细分操作名形如 `windows.focus`，按 `windows.` 前缀还原 kind。
    if let Some(op) = name.strip_prefix("windows.").and_then(window_op_operation) {
        return Some(op);
    }
    operation_levels()
        .iter()
        .find(|(m, _)| *m == name)
        .map(|(m, l)| Operation::new(m, *l))
}

/// `grant` / `revoke` 为提权原语，门禁策略与普通操作不同：两者按
/// §22.7「所有命令必经」落 caller 校验（F2）。`"*"` 是本地调用方
/// （未注入 `AGENT_SHELL_AGENT_ID` 的 CLI/MCP 子进程），放行；具名 agent
/// 不可自行授予白名单，必须经 `"*"`（本地用户/编排层）完成。其余
/// `security.*` 管理面（status/audit）只读，免 caller 校验。
fn security_operation_for(method_name: &str) -> bool {
    matches!(
        method_name,
        method::SECURITY_GRANT | method::SECURITY_REVOKE
    )
}

/// 管理面 caller 门禁：`"*"` 放行，其余拒绝。
fn check_management_permission(caller_id: &str) -> Option<String> {
    if caller_id == "*" {
        None
    } else {
        Some(format!(
            "security grant/revoke requires local caller (got {caller_id:?}); \
             set AGENT_SHELL_AGENT_ID=* for the local orchestrator"
        ))
    }
}

type RpcResult = Result<Value, (RpcErrorCode, String)>;

fn params_of(req: &Request) -> Result<&Value, (RpcErrorCode, String)> {
    req.params
        .as_ref()
        .ok_or((RpcErrorCode::InvalidParams, "missing params".to_string()))
}

// ───────────────────────── doctor / info ─────────────────────────

async fn doctor(d: &mut Daemon) -> RpcResult {
    // 会话组件常晚于 daemon 就绪：报告前先按与命令路径相同的判定刷新空槽，
    // 健康行不得停留在启动瞬间的失败快照（C-034①）。
    d.ensure_compositor().await;
    d.ensure_input().await;
    let mut lines = Vec::new();
    // 1. DE 检测（core 证据化报告）。
    lines.push(format!(
        "✓ DE 检测        : {}",
        agent_shell_core::de_detection::detect_report_for_doctor()
    ));
    // 2. 合成器通道（daemon 持久化连接的真实状态）。
    match d.compositor_health() {
        Ok(_) => {
            lines.push(format!("✓ 合成器         : {}", d.compositor_report()));
            let comp_lines = compositor_doctor_lines(d).await;
            lines.extend(comp_lines);
        }
        Err(()) => {
            lines.push(format!("✗ 合成器         : {}", d.compositor_report()));
            if let Some(reason) = d.compositor_error.as_deref() {
                if d.compositor_structural {
                    lines.push(format!("    结构性不可用：{reason}"));
                } else {
                    lines.push(format!("    装配失败：{reason}；{ASSEMBLY_RECOVERY_HINT}"));
                }
            }
        }
    }
    // 3. AT-SPI 存活性（分级探测：session bus → a11y bus → Registry）。
    lines.push(crate::a11y::atspi_line().await);
    // 4. capture 组件（三级降级链状态，§13）。
    lines.push(agent_shell_capture::doctor_line(d.capture.as_deref()).await);
    // 5. input 组件（libei → ydotool → uinput → XTest 降级链，§12）。
    lines.push(input_doctor_line(d).await);
    if d.input.is_none() && d.input_error.is_some() {
        lines.push(format!("    恢复：{ASSEMBLY_RECOVERY_HINT}"));
    }
    // 6. GNOME 47+ 合成器唯一通道是 Shell Extension：缺安装机制即窗口
    //    语义整体缺失。仅 GNOME 会话渲染该行，缺失/未启用时给出可执行提示
    //    （其它 DE 无此扩展，不输出噪声）。
    if agent_shell_core::de_detection::detect_desktop_environment()
        == agent_shell_core::types::DesktopEnvironment::GNOME
    {
        lines.push(extension_doctor_line().await);
    }
    let healthy = !lines.iter().any(|l| l.starts_with('✗'));
    let r = DoctorResult { lines, healthy };
    Ok(serde_json::to_value(r).expect("DoctorResult serializable"))
}

/// input 组件 doctor 行（§12 降级链状态；None = TTY/全后端探测失败）。
///
/// 失败行携带 `Daemon::input_error` 装配短摘要（如 portal 缺 ConnectToEIS），
/// 与 `input_send` 路径同源；无摘要时才回落通用「TTY 或无注入后端」。
///
/// 有装配结果时行前缀取组件健康而不是「有 active 即就绪」：libei 是惰性建
/// 会话（portal RemoteDesktop 授权前 session 不存在），此时命令路径尚不可用，
/// 就绪前缀会让健康报告与实际能力相反（AC-110 / C-034①）。
async fn input_doctor_line(d: &Daemon) -> String {
    const LABEL: &str = "输入后端";
    match d.input.as_ref() {
        None => {
            // 装配失败时透出 state 保存的根因（如 portal 缺 ConnectToEIS），
            // 无根因（纯 TTY 无任何候选）回退通用文案。
            let reason = d.input_error.as_deref().unwrap_or("TTY 或无注入后端");
            format!("✗ {LABEL:<12}: 不可用（{reason}）")
        }
        Some(handle) => {
            let chain = handle.dispatcher().backend_names().join(" → ");
            let pending = handle.pending_authorization_name().await;
            let Some(name) = handle.backend_name() else {
                // 全部候选已在本会话摘除；待确认项仍要如实说明（C-024）。
                let reason = pending
                    .map(|pending| format!("{pending} 授权待确认"))
                    .unwrap_or_else(|| "无可选后端".to_string());
                return format!("✗ {LABEL:<12}: {chain}（不可用：{reason}）");
            };
            match handle.health().await {
                // 首选候选待授权、实际经降级候选注入：这是降级态，不是就绪，
                // 也不是不可用——行内同时给出真实选中后端与待恢复候选。
                ComponentHealth::Healthy => match pending {
                    Some(pending) if pending != name => {
                        format!("⚠ {LABEL:<12}: {chain}（选中 {name}；{pending} 待授权确认）")
                    }
                    _ => format!("✓ {LABEL:<12}: {chain}（选中 {name}）"),
                },
                // 降级不是不可用（懒会话可建立），但绝不能再报就绪。
                ComponentHealth::Degraded(reason) => {
                    format!("⚠ {LABEL:<12}: {chain}（选中 {name}；{reason}）")
                }
                // 选中项仍在等授权且没有别的后端注入过：输入不可用（C-024/C-020）。
                ComponentHealth::Unavailable => match pending {
                    Some(pending) if pending == name => {
                        format!("✗ {LABEL:<12}: {chain}（不可用：{pending} 授权待确认）")
                    }
                    _ => format!("✗ {LABEL:<12}: {chain}（选中 {name}，但健康探测不可用）"),
                },
            }
        }
    }
}

async fn compositor_doctor_lines(d: &Daemon) -> Vec<String> {
    if d.has_compositor() {
        // 异步版本先补齐 /Scripting 懒探测，再渲染桥接行；
        // DDE 会话经 DdeCompositor::doctor_lines_async 呈现 Treeland 或 X11 分支。
        d.doctor_lines_async().await
    } else {
        Vec::new()
    }
}

// ───────────────────────── GNOME Shell 扩展（§8.1） ─────────────────────────

/// doctor 的 Shell Extension 行（GNOME 会话专用）。
///
/// 安装态来自落盘真值，就绪态来自当前会话是否注册
/// `org.gnome.Shell.AgentShell`。dconf 的 enabled 只说明下次会话会加载，
/// 不能证明本次会话已装载；两者分开报告，才能区分「未启用」与「已启用但
/// 当前会话未装载」（C-026 / C-034①）。
async fn extension_doctor_line() -> String {
    use agent_shell_compositor_mutter::install;
    let is_installed = install::is_installed();
    let enabled_state = if is_installed {
        install::probe_enabled_for_installed()
    } else {
        install::EnableProbe::Disabled
    };
    let registration = if is_installed {
        agent_shell_compositor_mutter::extension::probe_session_registration().await
    } else {
        Ok(())
    };
    extension_doctor_status(is_installed, &enabled_state, &registration)
}

/// 扩展行的状态判定（纯函数：安装真值、user-enabled 真值、本次会话注册结果）。
fn extension_doctor_status(
    is_installed: bool,
    enabled_state: &agent_shell_compositor_mutter::install::EnableProbe,
    registration: &std::result::Result<(), String>,
) -> String {
    use agent_shell_compositor_mutter::install::EnableProbe;
    const LABEL: &str = "Shell 扩展";
    if !is_installed {
        return format!("✗ {LABEL:<12}: not installed — run `agent-shell extension install`");
    }
    match registration {
        Ok(()) => match enabled_state {
            EnableProbe::Disabled => format!(
                "⚠ {LABEL:<12}: agent-shell-bridge@tsic.top (registered in this session, \
                 but not user-enabled — it will not load after logout; run \
                 `agent-shell extension enable`)"
            ),
            _ => format!(
                "✓ {LABEL:<12}: agent-shell-bridge@tsic.top (installed, enabled, registered)"
            ),
        },
        Err(registration_error) => {
            match enabled_state {
                EnableProbe::Enabled => format!(
                    "⚠ {LABEL:<12}: agent-shell-bridge@tsic.top installed and enabled, but not \
                 loaded in this GNOME session ({registration_error}) — log out and back in \
                 to load it"
                ),
                EnableProbe::Disabled => {
                    format!("⚠ {LABEL:<12}: installed but not enabled — run `agent-shell extension enable`")
                }
                EnableProbe::Unreachable(probe_error) => format!(
                    "⚠ {LABEL:<12}: installed; enabled state unknown ({probe_error}) and the \
                 session has not registered it ({registration_error}) — restart the GNOME \
                 session, then run `agent-shell extension enable`"
                ),
            }
        }
    }
}

/// 组装 `extension.*` 的线格式状态（同步，供 handler 与 doctor 复用）。
fn extension_status_sync() -> ExtensionStatus {
    use agent_shell_compositor_mutter::install::{self, EnableProbe};
    let installed = install::is_installed();
    let enabled = if installed {
        install::probe_enabled_for_installed()
    } else {
        EnableProbe::Disabled
    };
    let is_enabled = matches!(enabled, EnableProbe::Enabled);
    let note = if !installed {
        if install::shell_version_mismatch() {
            Some(
                "installed but shell-version mismatch — GNOME will not load it; update metadata.json shell-version"
                    .to_string(),
            )
        } else {
            Some("not installed — run `agent-shell extension install`".to_string())
        }
    } else {
        match enabled {
            EnableProbe::Enabled => None,
            EnableProbe::Disabled => {
                Some("installed but not enabled — run `agent-shell extension enable`".to_string())
            }
            EnableProbe::Unreachable(reason) => Some(format!(
                "installed but GNOME Shell extension channel unavailable ({reason}); \
                 restart the GNOME session, then run `agent-shell extension enable`"
            )),
        }
    };
    ExtensionStatus {
        id: agent_shell_compositor_mutter::EXTENSION_ID.to_string(),
        installed,
        enabled: is_enabled,
        dir: install::installed_dir().map(|d| d.display().to_string()),
        note,
    }
}

fn extension_status_result() -> RpcResult {
    Ok(serde_json::to_value(extension_status_sync()).expect("ExtensionStatus serializable"))
}

/// extension.status — 查询安装/启用状态（L0 只读；含 GNOME 无扩展环境真值）。
async fn extension_status() -> RpcResult {
    tokio::task::spawn_blocking(extension_status_result)
        .await
        .map_err(|e| (RpcErrorCode::InternalError, e.to_string()))?
}

/// extension.install — 落盘 extension.js + metadata.json 并标记 user-enabled。
///
/// 文件落盘成功但启用失败（无 `gnome-extensions`/`dconf`、shell 未运行或
/// 扩展通道不答）：通道不答按后端不可用回传可执行错误，其余保留
/// `installed=true, enabled=false` 状态 + 可执行 `note`。整段受
/// `EXTENSION_DAEMON_BUDGET` 约束，超时不交给 CLI 传输预算。
async fn extension_install() -> RpcResult {
    let outcome = tokio::time::timeout(
        agent_shell_core::fallback::EXTENSION_DAEMON_BUDGET,
        tokio::task::spawn_blocking(extension_install_sync),
    )
    .await;
    match outcome {
        Ok(joined) => joined.map_err(|e| (RpcErrorCode::InternalError, e.to_string()))?,
        Err(_) => Err((
            RpcErrorCode::BackendUnavailable,
            format!(
                "extension install did not complete within {:?}; \
                 GNOME Shell extension channel unavailable — restart the GNOME session, then retry",
                agent_shell_core::fallback::EXTENSION_DAEMON_BUDGET
            ),
        )),
    }
}

/// 安装+启用的同步段（连同状态回读），由 `extension_install` 统一套端到端预算。
fn extension_install_sync() -> RpcResult {
    let enable_failure = agent_shell_compositor_mutter::install::install_and_enable().err();
    let mut status = extension_status_sync();
    extension_install_failure(&mut status, enable_failure)
}

/// 启用失败 → `extension.install` 的线格式结果：通道不可用是失败（文件已
/// 落盘的提示在消息里），其余失败保留结构化状态供 CLI exit 0。
fn extension_install_failure(
    status: &mut ExtensionStatus,
    failure: Option<agent_shell_compositor_mutter::install::EnableFailure>,
) -> RpcResult {
    if let Some(failure) = failure {
        let note = failure.install_note();
        if matches!(
            failure,
            agent_shell_compositor_mutter::install::EnableFailure::ChannelUnavailable(_)
        ) {
            return Err((RpcErrorCode::BackendUnavailable, note));
        }
        status.note = Some(note);
    }
    Ok(serde_json::to_value(status).expect("ExtensionStatus serializable"))
}

/// extension.enable — 标记 user-enabled（需已安装）。
///
/// 未安装时返回状态（`installed:false` + note）而非后端错误——CLI 据此与
/// `status` 对齐 exit 2（「未就绪」而非 daemon 后端失败）。
async fn extension_enable() -> RpcResult {
    let failure = tokio::task::spawn_blocking(|| {
        if !agent_shell_compositor_mutter::install::is_installed() {
            return None; // 未安装：非错误，交由 status 报告 installed:false。
        }
        agent_shell_compositor_mutter::install::enable_result().err()
    })
    .await
    .map_err(|e| (RpcErrorCode::InternalError, e.to_string()))?;
    if let Some(failure) = failure {
        let code = match failure {
            agent_shell_compositor_mutter::install::EnableFailure::ChannelUnavailable(_) => {
                RpcErrorCode::BackendUnavailable
            }
            _ => RpcErrorCode::BackendError,
        };
        return Err((code, failure.to_string()));
    }
    extension_status().await
}

/// extension.uninstall — 清启用标记并移除用户扩展目录（幂等）。
async fn extension_uninstall() -> RpcResult {
    let result = tokio::task::spawn_blocking(agent_shell_compositor_mutter::install::uninstall)
        .await
        .map_err(|e| (RpcErrorCode::InternalError, e.to_string()))?;
    result.map_err(|e| (RpcErrorCode::BackendError, e))?;
    extension_status_result()
}

/// 能力位 → 展示状态：懒启动能力仅在尚未启用（`!enabled`）时标 Lazy，
/// 其余按布尔真值映射。`info` 与测试共用，避免三态映射逻辑漂移。
fn capability_status(lazy: &'static [&'static str], name: &str, enabled: bool) -> CapabilityStatus {
    if lazy.contains(&name) && !enabled {
        CapabilityStatus::Lazy
    } else {
        CapabilityStatus::from_bool(enabled)
    }
}

async fn info(d: &mut Daemon) -> RpcResult {
    // 能力位表读的是当前装配真值；会话组件晚于 daemon 就绪时不得把启动
    // 快照当作永久状态（与 doctor 共用同一判定）。
    d.ensure_compositor().await;
    let detection = agent_shell_core::de_detection::detect_report_for_doctor();
    // 能力位表逐字段来自合成器声明（不得硬编码）。
    // capture 组件独立于 compositor（纯 X11 会话仍可截图），native_capture
    // 由 capture 探针真值决定（与 Treeland window_management:false 同源）。
    let caps = d.compositor_capabilities();
    let lazy = d.lazy_capabilities();
    let status = |name: &str, enabled: bool| capability_status(lazy, name, enabled);
    let capabilities = vec![
        (
            "window_management".into(),
            status("window_management", caps.window_management),
        ),
        (
            "workspace_management".into(),
            status("workspace_management", caps.workspace_management),
        ),
        (
            "monitor_layout".into(),
            status("monitor_layout", caps.monitor_layout),
        ),
        (
            "window_events".into(),
            status("window_events", caps.window_events),
        ),
        (
            "workspace_events".into(),
            status("workspace_events", caps.workspace_events),
        ),
        (
            "native_input".into(),
            status("native_input", caps.native_input),
        ),
        (
            "native_capture".into(),
            status("native_capture", d.capture.is_some()),
        ),
        (
            "virtual_desktops".into(),
            status("virtual_desktops", caps.virtual_desktops),
        ),
        (
            "effects_control".into(),
            status("effects_control", caps.effects_control),
        ),
    ];
    let r = InfoResult {
        detection,
        backend: Some(d.compositor_report().to_string()),
        capabilities,
    };
    Ok(serde_json::to_value(r).expect("InfoResult serializable"))
}

// ───────────────────────── windows ─────────────────────────

async fn windows_list(d: &mut Daemon, req: &Request) -> RpcResult {
    let filter = req
        .params
        .as_ref()
        .and_then(|p| p.get("filter"))
        .and_then(|v| v.as_str());
    // 可选工作区过滤：按原生标识精确匹配（与 `workspaces.list` 的 id 同源）。
    let workspace = match req.params.as_ref().and_then(|p| p.get("workspace")) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "params.workspace must be a non-empty string".to_string(),
            ))
        }
    };
    // 默认 substring：不传 `match` 时保持既有 `app_id == f || title.contains(f)`
    // 语义，兼容旧 CLI 与 MCP（二者只发 `filter`）。
    let mode = match req.params.as_ref().and_then(|p| p.get("match")) {
        None | Some(serde_json::Value::Null) => TitleMatchMode::Substring,
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            (
                RpcErrorCode::InvalidParams,
                format!("bad params.match: {e}"),
            )
        })?,
    };
    // 会话组件晚于 daemon 就绪时按需恢复通道（与 doctor 同一判定）。
    d.ensure_compositor().await;
    // C-035 / C-043：无工作区通道的后端不能把「按工作区过滤」静默解释为空集。
    if workspace.is_some() && !d.compositor_capabilities().workspace_management {
        return Err((
            RpcErrorCode::BackendUnavailable,
            "params.workspace requires workspace_management capability, which the current \
             compositor backend does not provide"
                .to_string(),
        ));
    }
    let (wins, from_cache) = d.list_windows().await?;
    // 预编译 regex 一次，供逐窗口过滤复用（`windows wait` 200ms 轮询也走此路径）。
    let matcher = filter.map(|f| TitleMatcher::new(mode, f));
    let filtered: Vec<&WindowInfo> = wins
        .iter()
        .filter(|w| filter_matches(w, matcher.as_ref()) && workspace_matches(w, workspace))
        .collect();
    let projection = d.window_list_projection();
    let items: Vec<Value> = filtered
        .iter()
        .map(|w| window_entry_json(w, &projection))
        .collect();
    Ok(json!({ "windows": items, "from_cache": from_cache }))
}

/// `windows.list` 逐项投影：core [`WindowInfo`] → 协议 JSON。
///
/// 既有 9 字段（native_id/title/app_id/pid/x/y/width/height/workspace）之外
/// 增补 stacking_order/states/window_type/keep_above，值形状与 `windows info`
/// （`serde_json::to_value(&WindowInfo)`）一致——states/window_type 为
/// PascalCase 串，避免批量消费方（`windows wait`、事件回放、外部脚本）
/// 逐窗回查。抽为纯函数以脱离合成器单测投影契约。
///
/// 投影关闭的字段（无真实来源）输出 `null`，不得用默认值伪装观测值（C-010）：
/// Treeland 不提供几何/层叠/窗口类型/置顶，这些字段必须以 `null` 交付。
fn window_entry_json(w: &WindowInfo, projection: &WindowListProjection) -> Value {
    let geometry = projection.geometry;
    json!({
        "native_id": w.id.native_id,
        "title": w.title,
        "app_id": w.app_id,
        "pid": w.pid,
        "x": geometry.then_some(w.geometry.x),
        "y": geometry.then_some(w.geometry.y),
        "width": geometry.then_some(w.geometry.width),
        "height": geometry.then_some(w.geometry.height),
        "workspace": w.workspace_id.as_ref().map(|ws| &ws.native_id),
        "stacking_order": projection.stacking_order.then_some(w.stacking_order),
        "states": w.states,
        "window_type": projection.window_type.then_some(w.window_type),
        "keep_above": projection.keep_above.then_some(w.keep_above),
    })
}

/// `windows.list` 过滤谓词：app_id 或标题命中即通过。
///
/// app_id 经 [`TitleMatcher::matches_app_id`] 判定——`Substring`/`Exact` 保持
/// 精确比对（历史兼容，`app_id == f`），`Glob`/`Regex` 将 pattern 作用于
/// app_id；标题经 [`TitleMatcher::matches`] 按 `--match` 模式求值。空标题
/// 窗口（如 plasma 面板）仍可经 app_id glob/regex 命中。
fn filter_matches(w: &WindowInfo, matcher: Option<&TitleMatcher>) -> bool {
    match matcher {
        None => true,
        Some(m) => m.matches_app_id(&w.app_id) || m.matches(&w.title),
    }
}

/// `windows.list` 工作区谓词：`None` 不过滤；`Some(native_id)` 精确匹配。
///
/// 无工作区归属的窗口（如某些后端的面板窗）在给定过滤时不命中——
/// 「未知归属」不得被当作「属于目标工作区」。
fn workspace_matches(w: &WindowInfo, workspace: Option<&str>) -> bool {
    match workspace {
        None => true,
        Some(id) => w.workspace_id.as_ref().is_some_and(|ws| ws.native_id == id),
    }
}

async fn window_info(d: &mut Daemon, req: &Request) -> RpcResult {
    let native_id = params_of(req)?
        .get("target")
        .and_then(Value::as_str)
        .ok_or((RpcErrorCode::InvalidParams, "params.target required".into()))?;
    d.ensure_compositor().await;
    let w = d.window_info(native_id).await?;
    Ok(serde_json::to_value(&w).expect("WindowInfo serializable"))
}

async fn window_op(d: &mut Daemon, req: &Request) -> RpcResult {
    let p: WindowOpParamsDe = serde_json::from_value(params_of(req)?.clone())
        .map_err(|e| (RpcErrorCode::InvalidParams, format!("bad params: {e}")))?;
    let (x, y, w, h) = (
        p.x.unwrap_or(0),
        p.y.unwrap_or(0),
        p.width.unwrap_or(0),
        p.height.unwrap_or(0),
    );
    d.ensure_compositor().await;
    d.window_op(&p.target, p.op, x, y, w, h).await?;
    Ok(json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
struct WindowOpParamsDe {
    op: WindowOpKind,
    target: String,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
}

async fn workspaces_list(d: &mut Daemon) -> RpcResult {
    d.ensure_compositor().await;
    let list = d.list_workspaces().await?;
    let items: Vec<Value> = list.iter().map(workspace_entry_json).collect();
    Ok(json!({ "workspaces": items }))
}

/// `workspaces.list` 逐项投影：core [`WorkspaceInfo`] → 协议 JSON。
///
/// 与 [`window_entry_json`] 对齐——把嵌套的 `id`（`WorkspaceId`）拍平为
/// `id`（native_id 串），`is_active` 保持与 core 同名字段；`monitor_ids`/
/// `window_ids` 不随列表暴露（列表只消费定位/显示所需的编号/名称/活动态）。
fn workspace_entry_json(w: &WorkspaceInfo) -> Value {
    json!({
        "id": w.id.native_id,
        "name": w.name,
        "number": w.number,
        "is_active": w.is_active,
    })
}

async fn workspace_switch(d: &mut Daemon, req: &Request) -> RpcResult {
    let ws = params_of(req)?
        .get("id")
        .and_then(Value::as_str)
        .ok_or((RpcErrorCode::InvalidParams, "params.id required".into()))?;
    d.ensure_compositor().await;
    d.activate_workspace(ws).await?;
    Ok(json!({ "ok": true }))
}

// ───────────────────────── input ─────────────────────────

/// 输入注入：daemon 经 `InputComponentHandle` 降级链（libei → ydotool →
/// uinput → XTest → xdotool）执行。参数校验先于后端探测——坏载荷返回 InvalidParams，
/// 不被 BackendUnavailable 掩盖（CI 无显示服务器环境回归锚定）。
async fn input_send(d: &mut Daemon, req: &Request) -> RpcResult {
    let p: InputParams = serde_json::from_value(params_of(req)?.clone())
        .map_err(|e| (RpcErrorCode::InvalidParams, format!("bad params: {e}")))?;
    let op = crate::input::prepare(p.kind, &p.payload)?;
    // 会话组件可能晚于 daemon 就绪：命令路径与 doctor 共用同一可用性判定与
    // 有界重试（C-034①），首次使用时即可恢复，不必重启 daemon。
    d.ensure_input().await;
    let input = d.input.as_ref().ok_or_else(|| {
        let msg = match d.input_error.as_deref() {
            // 有根因时原文透出并给出恢复动作，不退化成语义更弱的通用文案。
            Some(reason) => format!("{reason}; {ASSEMBLY_RECOVERY_HINT_EN}"),
            None => "input unavailable in this session".to_string(),
        };
        (RpcErrorCode::BackendUnavailable, msg)
    })?;
    // C-154：整条命令（含 click --at 的 move+click）必须在默认调用预算内回包。
    // 输入链的通道建立可能等 portal 授权弹窗；超过预算时给出可归因错误，而不是
    // 让 CLI 先等到自己的 5s 超时、把原因折叠成「daemon 无响应」。
    let budget = d.input_budget;
    let backend =
        match tokio::time::timeout(budget, crate::input::execute(input.dispatcher(), op)).await {
            Ok(result) => result?,
            Err(_) => {
                let backend = input.backend_name().unwrap_or("none");
                return Err((
                    RpcErrorCode::BackendError,
                    format!(
                        "input.send did not complete within {}ms on backend {backend}: the input \
                     channel is still being established (portal RemoteDesktop/EIS authorization) \
                     or the backend is not responding; run `agent-shell doctor` for the current \
                     backend state",
                        budget.as_millis()
                    ),
                ));
            }
        };
    // 回传本次实际完成注入的后端（候选排除时可能与持久的 active 不同）：
    // CLI 据此打印 "injected via …"，用户可分辨原生协议注入与降到 X11/uinput
    // 的兜底注入。
    Ok(json!({ "ok": true, "backend": backend }))
}

// ───────────────────────── screenshot ─────────────────────────

/// 截图捕获：经 capture 模块三级降级链（portal ScreenCast → Screenshot →
/// X11）；窗口直捕仅 X11。链路含 portal 弹窗授权等待——async 直调不占
/// `spawn_blocking`（组件内部已对同步段做 spawn_blocking）。
async fn screenshot_capture(daemon: &mut Daemon, req: &Request) -> RpcResult {
    screenshot_capture_with(daemon.capture.as_deref(), req).await
}

/// 截图执行体：只读 `capture` 句柄，不触碰共享状态，因此可在状态锁外等待。
async fn screenshot_capture_with(
    capture: Option<&agent_shell_capture::CaptureDispatcher>,
    req: &Request,
) -> RpcResult {
    let p: CaptureParams = serde_json::from_value(params_of(req)?.clone())
        .map_err(|e| (RpcErrorCode::InvalidParams, format!("bad params: {e}")))?;
    // 等待预算只影响门户确认界面的等待；默认值与 CLI 的 `--wait` 一致。
    let wait_ms = p
        .wait_ms
        .unwrap_or(agent_shell_rpc::DEFAULT_CAPTURE_WAIT_MS);
    if !(agent_shell_rpc::MIN_CAPTURE_WAIT_MS..=agent_shell_rpc::MAX_CAPTURE_WAIT_MS)
        .contains(&wait_ms)
    {
        return Err((
            RpcErrorCode::InvalidParams,
            format!(
                "screenshot wait_ms must be between {} and {}",
                agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                agent_shell_rpc::MAX_CAPTURE_WAIT_MS
            ),
        ));
    }
    // 单测夹具：在真实执行体里复现「门户待确认」的挂起。仅测试构建存在，
    // 生产路径没有这一行——真实截图在无门户主机上会立即失败，等不到。
    #[cfg(test)]
    crate::test_support::screenshot_hold::wait_if_installed(&p.output_path).await;
    let capture = capture.ok_or_else(|| {
        (
            RpcErrorCode::BackendUnavailable,
            "capture unavailable (no portal backend and no DISPLAY)".into(),
        )
    })?;
    let r = crate::capture::capture_to_file(
        capture,
        p.window.as_deref(),
        p.area,
        &p.output_path,
        std::time::Duration::from_millis(wait_ms),
    )
    .await?;
    Ok(serde_json::to_value(r).expect("CaptureResult serializable"))
}

/// `screenshot.capture` 的锁外执行路径。
///
/// 截图会等门户确认界面，最长到 `--wait` 上限；等待期间不得占着 daemon 状态锁，
/// 否则同一会话的 `windows.list`、`daemon.status`、`a11y.status` 会排队到自身 5s
/// 命令预算耗尽（AC-116、C-023/C-024 要求待确认时健康行仍可读）。门禁结论与
/// `capture` 句柄在锁内取得，执行与执行结果审计都在锁外。
pub(crate) async fn dispatch_screenshot(
    daemon: &tokio::sync::Mutex<Daemon>,
    req: &Request,
) -> Response {
    // 锁内只取门禁结论与 capture 句柄；执行与执行结果审计都在锁外。
    let (gated_op, capture, security, caller_id) = {
        let d = daemon.lock().await;
        let gated_op = match gate(&d.security, &d.caller_id, req) {
            Ok(op) => op,
            Err(refusal) => return *refusal,
        };
        (
            gated_op,
            d.capture.clone(),
            d.security.clone(),
            d.caller_id.clone(),
        )
    };
    let result = screenshot_capture_with(capture.as_deref(), req).await;
    if let Some(op) = gated_op {
        security.record_execution(&caller_id, &op, result.is_ok());
    }
    match result {
        Ok(v) => Response::ok(req.id, v),
        Err((code, msg)) => Response::err(req.id, code, msg),
    }
}

// ───────────────────────── a11y ─────────────────────────

async fn a11y_status() -> RpcResult {
    let line = crate::a11y::atspi_line().await;
    let available = line.starts_with('✓');
    let r = A11yStatusResult {
        available,
        detail: line,
    };
    Ok(serde_json::to_value(r).expect("A11yStatusResult serializable"))
}

/// 语义查询（§14.3）：AT-SPI 树按 (role, name) 定位元素，投影为协议载荷。
///
/// `all=true` 仅放开「必须有 role 或 name」的 gate：无 role/name 时查询全树
/// （locator 以 `(None, None)` 遍历）；同时提供 role/name 时仍作为过滤条件，
/// `all` 不覆盖它们。
async fn a11y_query(d: &Daemon, req: &Request) -> RpcResult {
    // 参数校验先于后端可用性判定：无效请求恒返回 InvalidParams，
    // 与 AT-SPI 是否可达无关（不信任客户端输入）。`role`/`name` 键
    // 缺省或值为 `null` 均视为未提供；存在且非字符串 → InvalidParams。
    // `all` 键同样独立校验：缺省/`null` 视为 false，存在且非 bool →
    // InvalidParams。
    let params = params_of(req)?;
    let role = match params.get("role") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.query role must be a string".to_string(),
            ))
        }
    };
    let name = match params.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.query name must be a string".to_string(),
            ))
        }
    };
    let all = match params.get("all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.query all must be a boolean".to_string(),
            ))
        }
    };
    if !all && role.is_none() && name.is_none() {
        return Err((
            RpcErrorCode::InvalidParams,
            "a11y.query requires `role` and/or `name`".to_string(),
        ));
    }
    let component = d.a11y.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "AT-SPI unavailable".to_string(),
    ))?;
    let target = SemanticTarget::ByAccessibility {
        role,
        name,
        parent_role: None,
        parent_name: None,
    };
    // C-154：桥接层给每次 AT-SPI 调用设了单次 deadline，但逐次上限会被节点数
    // 放大；整条遍历仍需命令预算——本函数在 `serve_connection` 的状态锁内
    // await，超预算的查询会把其它业务命令挡在锁外。
    let budget = d.a11y_query_budget;
    let nodes = match tokio::time::timeout(budget, component.locate(&target)).await {
        Ok(result) => result.map_err(|e| match e {
            AgentShellError::BackendUnavailable(msg) => (RpcErrorCode::BackendUnavailable, msg),
            AgentShellError::Timeout(msg) => (RpcErrorCode::BackendError, msg),
            other => (RpcErrorCode::BackendError, other.to_string()),
        })?,
        Err(_) => {
            let in_flight = component
                .in_flight_node()
                .map(|(bus, path)| format!("{bus} {path}"))
                .unwrap_or_else(|| "none recorded".to_string());
            tracing::warn!(
                ?target,
                in_flight = %in_flight,
                budget_ms = budget.as_millis() as u64,
                "a11y.query exceeded its command budget; the AT-SPI traversal is not progressing"
            );
            return Err((
                RpcErrorCode::BackendError,
                format!(
                    "a11y.query did not complete within {}ms: the AT-SPI tree traversal is not \
                     progressing (in-flight node: {in_flight}); run `agent-shell doctor` for the \
                     current backend state",
                    budget.as_millis()
                ),
            ));
        }
    };
    let elements = nodes
        .into_iter()
        .map(|n| A11yElementResult {
            bus_name: n.bus_name,
            path: n.path,
            name: n.name,
            role: n.role.name,
            role_code: n.role.code,
            states: n.states.0,
        })
        .collect::<Vec<_>>();
    let r = A11yQueryResult {
        count: elements.len(),
        elements,
    };
    Ok(serde_json::to_value(r).expect("A11yQueryResult serializable"))
}

/// 触发元素主动作（§14.4 `ElementActions::click` → Action.DoAction(0)）。
///
/// 元素无动作接口时按 C-074 降级为坐标点击：注入通道取自本会话的输入链
/// （与 `input.send` 同一条降级链）；链缺失时返回后端不可用并透出装配根因，
/// 不与「元素没有可用几何」混为一谈。注入期的权限类失败与 `input.send`
/// 同码（1004），后端失败才是 1005。
///
/// `(bus, path)` 定位：`a11y.query` 结果携带 `bus_name` 与 `path`——对象
/// 路径只在 bus_name 内唯一，故 `bus` 传入时按二元组精确匹配；`bus` 缺省
/// 时按 path 匹配，歧义（多 bus 同 path）返回 NotFound 而非静默取第一个。
/// 参数校验先于后端可用性判定——坏载荷恒返回 InvalidParams，不被 AT-SPI
/// 是否可达掩盖（CI/headless 环境回归锚定）。
async fn a11y_action(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let path = match params.get("path") {
        None | Some(Value::Null) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.action requires `path`".to_string(),
            ))
        }
        Some(Value::String(s)) if s.is_empty() => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.action path must be non-empty".to_string(),
            ))
        }
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.action path must be a string".to_string(),
            ))
        }
    };
    let bus = match params.get("bus") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err((
                RpcErrorCode::InvalidParams,
                "a11y.action bus must be a string".to_string(),
            ))
        }
    };
    // 坐标降级走输入链：与 input.send 同一可用性判定（C-034①）。
    d.ensure_input().await;
    // C-154：整条动作（定位遍历 + 主动作/坐标降级的输入链）必须在命令预算内
    // 回包。AT-SPI 单次调用与输入链各自有固定超时，但没有整体上限时仍可能被
    // 逐次放大到 CLI 的 5s 之外。
    let budget = d.a11y_action_budget;
    match tokio::time::timeout(budget, a11y_action_inner(d, bus.as_deref(), &path)).await {
        Ok(result) => result,
        Err(_) => Err((
            RpcErrorCode::BackendError,
            format!(
                "a11y.action did not complete within {}ms: AT-SPI traversal, the element action, \
                 or the coordinate fallback input channel is not responding; run `agent-shell \
                 doctor` for the current backend state",
                budget.as_millis()
            ),
        )),
    }
}

/// [`a11y_action`] 本体的定位→动作链（超时封顶在外层）。
async fn a11y_action_inner(d: &Daemon, bus: Option<&str>, path: &str) -> RpcResult {
    let component = d.a11y.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "AT-SPI unavailable".to_string(),
    ))?;
    let node = component
        .locate_by_path(bus, path)
        .await
        .map_err(|e| match e {
            AgentShellError::WindowNotFound(msg) => (RpcErrorCode::NotFound, msg),
            AgentShellError::BackendUnavailable(msg) => (RpcErrorCode::BackendUnavailable, msg),
            other => (RpcErrorCode::BackendError, other.to_string()),
        })?;
    component
        .click(&node, &crate::input::pointer_channel(d))
        .await
        // 与 `input.send` 同一映射：降级注入真正触达输入链后，权限类失败
        // （libei/portal 授权被拒）是最常见的真实原因，必须报 1004 而非 1005。
        .map_err(crate::input::map_input_err)?;
    Ok(json!({ "ok": true }))
}

// ───────────────────────── 事件 / daemon / IME ─────────────────────────

// ───────────────────────── 安全边界（§22.7 D6）─────────────────────────

/// 返回当前安全配置真值：默认确认级别、白名单、黑名单、审计路径。
///
/// 可选 `operation`：按操作名请求判定，结果放在 `check` 字段。判定走
/// [`SecurityManager::decide`]（纯函数，不写审计）——查询本身无副作用。
async fn security_status(d: &mut Daemon, req: &Request) -> RpcResult {
    // 策略快照读取只持这一把读锁，且不跨任何 await：判定查询一次构完。
    let mut status = {
        let cfg = d.security.read_config();
        let allow: serde_json::Map<_, _> = cfg
            .permissions
            .allow
            .iter()
            .map(|(agent, levels)| {
                (
                    agent.clone(),
                    serde_json::Value::Array(
                        levels
                            .iter()
                            .map(|l| serde_json::Value::from(l.as_str()))
                            .collect(),
                    ),
                )
            })
            .collect();
        json!({
            "default_confirm_level": cfg.security.default_confirm_level.as_str(),
            "allow": allow,
            "deny": cfg.permissions.deny,
            "audit_path": d.security.audit.path(),
        })
    };
    // 显式 null 与键缺失同义：MCP 投射层把「未提供」物化为 null，两者都返回策略真值。
    if let Some(raw) = req
        .params
        .as_ref()
        .and_then(|p| p.get("operation"))
        .filter(|raw| !raw.is_null())
    {
        let op_name = match raw {
            Value::String(s) if !s.is_empty() => s,
            _ => {
                return Err((
                    RpcErrorCode::InvalidParams,
                    "security.status operation must be a non-empty string".to_string(),
                ))
            }
        };
        let op = operation_entry(op_name).ok_or((
            RpcErrorCode::InvalidParams,
            format!("unknown operation: {op_name}"),
        ))?;
        let caller = d.caller_id.clone();
        let check = match d.security.decide(&caller, &op) {
            PermissionDecision::Allow => json!({
                "operation": op.name(), "level": op.level().as_str(), "decision": "allow",
            }),
            PermissionDecision::Confirm(mode) => json!({
                "operation": op.name(), "level": op.level().as_str(),
                "decision": "confirm", "confirm_mode": mode.to_string(),
            }),
            PermissionDecision::Deny(reason) => json!({
                "operation": op.name(), "level": op.level().as_str(),
                "decision": "deny", "reason": reason,
            }),
        };
        status["check"] = check;
    }
    Ok(status)
}

/// `security.grant {agent_id, level}` —— 授权 agent 到指定级别并持久化。
async fn security_grant(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let agent_id = params
        .get("agent_id")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing agent_id".into()))?;
    let level = params
        .get("level")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing level".into()))?
        .parse::<agent_shell_core::security::PermissionLevel>()
        .map_err(|e| (RpcErrorCode::InvalidParams, e))?;
    d.security.grant(agent_id, level).map_err(|e| {
        tracing::warn!("security.grant failed: {e}");
        (RpcErrorCode::InternalError, e)
    })?;
    Ok(json!({"granted": agent_id, "level": level.as_str()}))
}

/// `security.revoke {agent_id}` —— 撤销 agent 白名单并持久化。
async fn security_revoke(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let agent_id = params
        .get("agent_id")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing agent_id".into()))?;
    d.security.revoke(agent_id).map_err(|e| {
        tracing::warn!("security.revoke failed: {e}");
        (RpcErrorCode::InternalError, e)
    })?;
    Ok(json!({"revoked": agent_id}))
}

/// `security.audit [{agent_id}, {op}, {decision}, {result}]` —— 过滤读回审计日志。
/// `result` 为可选布尔（`true` = 仅已执行成功，`false` = 仅未执行/失败）；
/// 省略 = 不按执行态过滤。`--decision allow` 需结合 `result` 判读（
/// 门禁判定记录恒 `result=false`，执行结果另落一条独立记录）。
async fn security_audit(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = req.params.as_ref().cloned().unwrap_or_default();
    let agent_id = params
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let op = params.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let decision = params
        .get("decision")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let result = params.get("result").and_then(|v| v.as_bool());
    let entries = d.security.audit.query(agent_id, op, decision, result);
    Ok(json!({"entries": entries}))
}

/// 未实现服务方法表（方法名 → 占位回执服务名，§21.35 待 Phase 3 接线）。
///
/// 表是「未实现方法」的唯一真值源，两处消费：dispatch 兜底分支（回执
/// not_implemented）与安全门禁的 Confirm 分支（占位无可授权执行路径，不得
/// 把占位回执换成 `ConfirmationRequired`）。后端接线时删条目即可，两处行为
/// 同步恢复——级别表里为后端预留的目标级别（如 secret.* 的 L3）随之生效。
/// 测试遍历本表逐条 dispatch（`every_placeholder_method_reports_not_implemented`），
/// 故条目错误（漏登记/方法名笔误）会以 MethodNotFound 显形，而非静默漏测。
const PLACEHOLDER_SERVICES: &[(&str, &str)] = &[
    // 文件 / MIME（§21.28–21.29）
    (method::FILE_PICK, "file.pick"),
    (method::FILE_TRASH, "file.trash"),
    (method::FILE_OPEN_DIR, "file.open_directory"),
    (method::MIME_SET, "mime.set"),
    // 蓝牙 / 软件（§21.30）
    (method::BLUETOOTH_SCAN, "bluetooth.scan"),
    (method::BLUETOOTH_CONNECT, "bluetooth.connect"),
    (method::BLUETOOTH_DISCONNECT, "bluetooth.disconnect"),
    (method::FLATPAK_INSTALL, "flatpak.install"),
    (method::SOFTWARE_UPDATES, "software.updates"),
    // 触控板 / 键盘布局 / 密钥环（§21.31–21.32）
    (method::TOUCHPAD_SET, "touchpad.set"),
    (method::KBD_LAYOUT_SET, "kbd.layout.set"),
    (method::SECRET_SET, "secret.set"),
    (method::SECRET_GET, "secret.get"),
    // 快捷键 / timer（§21.33–21.34）
    (method::SHORTCUT_TRIGGER, "shortcut.trigger"),
];

/// 未实现服务方法 → 占位回执服务名（§21.35）。
fn placeholder_service(method_name: &str) -> Option<&'static str> {
    PLACEHOLDER_SERVICES
        .iter()
        .find(|(name, _)| *name == method_name)
        .map(|(_, service)| *service)
}

/// 占位回执载荷：`status=not_implemented` + 服务名（§21.35）。
fn not_implemented_payload(service: &str) -> Value {
    json!({"status": "not_implemented", "service": service})
}

/// 系统服务组件错误 → RPC 错误码：无后端（BackendUnavailable）与后端失败
/// （BackendError）区分，CLI 据此判读退出码（同 brightness_error 口径）。
fn service_error(e: AgentShellError) -> (RpcErrorCode, String) {
    match e {
        AgentShellError::BackendUnavailable(m) => (RpcErrorCode::BackendUnavailable, m),
        other => (RpcErrorCode::BackendError, other.to_string()),
    }
}

/// 取必填字符串参数（去空白；缺失或空串 → InvalidParams）。
fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, (RpcErrorCode, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            (
                RpcErrorCode::InvalidParams,
                format!("missing or empty '{key}'"),
            )
        })
}

// ───────────────────────── 默认应用（§21.27） ─────────────────────────

/// 查询 MIME 类型默认应用：`{ "mime": "text/html" }`。
async fn mime_get(d: &Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let mime = required_str(params, "mime")?;
    let backend = d.mime.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no MIME backend assembled".into(),
    ))?;
    let resolved = backend.default_app(mime).await.map_err(service_error)?;
    Ok(json!({
        "mime": resolved.target,
        "default_app": resolved.desktop_id,
        "source": resolved.source,
    }))
}

/// 查询默认浏览器。
async fn mime_default_browser(d: &Daemon) -> RpcResult {
    let backend = d.mime.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no MIME backend assembled".into(),
    ))?;
    let resolved = backend.default_browser().await.map_err(service_error)?;
    Ok(json!({
        "default_browser": resolved.desktop_id,
        "source": resolved.source,
    }))
}

// ───────────────────────── 蓝牙（§21.29） ─────────────────────────

/// 列出已知蓝牙设备。
async fn bluetooth_list(d: &Daemon) -> RpcResult {
    let backend = d.bluetooth.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no bluetooth backend assembled".into(),
    ))?;
    let devices = backend.list_devices().await.map_err(service_error)?;
    Ok(serde_json::to_value(devices).expect("BtDevice serializable"))
}

// ───────────────────────── 软件（§21.30） ─────────────────────────

/// 列出已安装 Flatpak 应用。
async fn flatpak_list(d: &Daemon) -> RpcResult {
    let backend = d.software.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no software backend assembled".into(),
    ))?;
    let apps = backend.list_flatpaks().await.map_err(service_error)?;
    Ok(serde_json::to_value(apps).expect("FlatpakApp serializable"))
}

// ───────────────────────── 外设（§21.31） ─────────────────────────

/// 查询触控板状态。
async fn touchpad_status(d: &Daemon) -> RpcResult {
    let backend = d.peripherals.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no peripherals backend assembled".into(),
    ))?;
    let status = backend.touchpad_status().await.map_err(service_error)?;
    Ok(serde_json::to_value(status).expect("TouchpadStatus serializable"))
}

/// 列出键盘布局。
async fn kbd_layout_list(d: &Daemon) -> RpcResult {
    let backend = d.peripherals.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no peripherals backend assembled".into(),
    ))?;
    let layouts = backend.keyboard_layouts().await.map_err(service_error)?;
    Ok(serde_json::to_value(layouts).expect("KeyboardLayouts serializable"))
}

// ───────────────────────── 全局快捷键（§21.33） ─────────────────────────

/// 绑定全局快捷键：`{ "combo": "meta+t", "action": "<命令行>" }`。
///
/// 参数校验先于后端判定（同 brightness.set）：组合键语法错误、多键序列、
/// 空动作恒返回 InvalidParams，不被后端可用性掩盖。
async fn shortcut_bind(d: &Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let spec = required_str(params, "combo")?;
    let action = required_str(params, "action")?;
    // 控制字符（换行等）会在这行落进被 DE 解析的配置文件（Hyprland 片段 /
    // desktop `Exec=`），能开启新的配置指令；边界拒绝，错误码为 InvalidParams。
    if action.chars().any(char::is_control) {
        return Err((
            RpcErrorCode::InvalidParams,
            "action must not contain control characters".into(),
        ));
    }
    let combo = crate::input::parse_combo(spec)?;
    if combo.keys.len() != 1 {
        return Err((
            RpcErrorCode::InvalidParams,
            format!("global shortcut requires exactly one key: {spec}"),
        ));
    }
    let backend = d.shortcut.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no shortcut backend assembled".into(),
    ))?;
    let binding = backend.bind(&combo, action).await.map_err(service_error)?;
    Ok(serde_json::to_value(binding).expect("ShortcutBinding serializable"))
}

// ───────────────────────── systemd timer（§21.34） ─────────────────────────

/// 列出 systemd timer（下次/上次触发时间）。
async fn timer_list(d: &Daemon) -> RpcResult {
    let timers = require_systemd(d)?
        .list_timers()
        .await
        .map_err(service_error)?;
    Ok(serde_json::to_value(timers).expect("SystemdTimer serializable"))
}

/// 查询单个 timer 的下次触发：`{ "name": "backup.timer" }`。
async fn timer_next(d: &Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let name = required_str(params, "name")?;
    let timers = require_systemd(d)?
        .list_timers()
        .await
        .map_err(service_error)?;
    let timer = timers
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| (RpcErrorCode::NotFound, format!("timer not found: {name}")))?;
    Ok(serde_json::to_value(timer).expect("SystemdTimer serializable"))
}

/// systemd 组件（timer 查询数据源）。
fn require_systemd(
    d: &Daemon,
) -> Result<&std::sync::Arc<dyn SystemComponent>, (RpcErrorCode, String)> {
    d.systemd.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "systemd unavailable (org.freedesktop.systemd1 not reachable)".into(),
    ))
}

/// 事件订阅（§22.5 D4）：解析过滤器、创建订阅句柄，返回 subscriber_id。
///
/// 推送在 `serve_connection` 层：dispatch 返回订阅句柄后由主循环 spawn
/// 转发任务，把匹配事件序列化为 JSON-RPC notification 写入 stdout。
///
/// 首次订阅时惰性装配事件归一化管线（`ensure_event_pipeline`）：取 compositor
/// 原始事件源 → `EventNormalizer` → hub + ring，使持续推送与 `--replay`
/// 均有真实归一化事件。
async fn events_subscribe(d: &mut Daemon, req: &Request) -> RpcResult {
    let filter = parse_event_filter(req)?;
    // 会话组件晚于 daemon 就绪时先恢复合成器，否则管线会装配到空槽上。
    d.ensure_compositor().await;
    // 先惰性装配管线：失败（KWin 脚本启动失败等）返回 BackendUnavailable，
    // 不创建悬空订阅、不假报成功——否则客户端拿到 subscriber_id 却永远
    // 收不到事件、replay 恒空（验收标准 2 静默失败）。
    d.ensure_event_pipeline().await?;
    let sub = d.hub.subscribe(filter);
    let id = sub.id().to_string();
    // 订阅句柄暂存于 daemon，由 serve_connection 取走并 spawn 转发任务。
    d.subscriptions.push(sub);
    Ok(json!({"subscriber_id": id}))
}

/// 事件取消订阅（§22.5 D4）：幂等，未知 id 同样返回 unsubscribed。
async fn events_unsubscribe(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let raw = params
        .get("subscriber_id")
        .and_then(|v| v.as_str())
        .ok_or((
            RpcErrorCode::InvalidParams,
            "missing subscriber_id".to_string(),
        ))?;
    let id = Uuid::parse_str(raw).map_err(|_| {
        (
            RpcErrorCode::InvalidParams,
            format!("invalid subscriber_id: {raw}"),
        )
    })?;
    d.hub.unsubscribe(id);
    Ok(json!({"unsubscribed": true}))
}

async fn events_replay(d: &mut Daemon, req: &Request) -> RpcResult {
    let filter = parse_event_filter(req)?;
    d.ensure_compositor().await;
    let events = d
        .replay_events(&filter)
        .await
        .into_iter()
        .map(|e| serde_json::to_value(e).expect("DesktopEvent serializable"))
        .collect::<Vec<_>>();
    let count = events.len();
    Ok(json!({"events": events, "count": count}))
}

/// 解析 events.subscribe / events.replay 的可选 `filter` 字符串（逗号分隔）。
///
/// 每项可为类别名（`window`/`workspace`/…，整类）或事件枚举名
/// （`WindowOpened`/`WindowClosed`/…，单个事件），识别与掩码归属逻辑集中在
/// [`EventFilter::apply_token`]，此处只负责切分与错误上抛；错误文案列出
/// 全部可用值，避免用户盲猜枚举名。
fn parse_event_filter(req: &Request) -> Result<EventFilter, (RpcErrorCode, String)> {
    let Some(params) = req.params.as_ref() else {
        return Ok(EventFilter::all());
    };
    let Some(raw) = params.get("filter").and_then(|v| v.as_str()) else {
        return Ok(EventFilter::all());
    };
    if raw.trim().is_empty() {
        return Ok(EventFilter::all());
    }
    let mut f = EventFilter::default();
    for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !f.apply_token(token) {
            return Err((
                RpcErrorCode::InvalidParams,
                format!(
                    "unknown event filter: {token}; valid values: {}",
                    EventFilter::valid_values().join(", ")
                ),
            ));
        }
    }
    Ok(f)
}

async fn daemon_status(d: &mut Daemon) -> RpcResult {
    use agent_shell_rpc::DaemonStatusResult;
    let r = DaemonStatusResult {
        running: true,
        windows_cached: d.windows_cached(),
        subscribers: d.subscriber_count(),
        ime_engine: d.ime_session.current_engine(),
    };
    Ok(serde_json::to_value(r).expect("DaemonStatusResult serializable"))
}

async fn daemon_sessions(d: &mut Daemon) -> RpcResult {
    let sessions = d.portal_sessions.list_sessions();
    Ok(json!({"sessions": sessions}))
}

async fn ime_engine_list(d: &mut Daemon) -> RpcResult {
    Ok(json!({"engines": d.ime_session.list_engines()}))
}

async fn ime_engine_set(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let engine = params
        .get("engine")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing engine".into()))?;
    d.ime_session.set_engine(engine);
    Ok(json!({"set": engine}))
}

async fn ime_engine_current(d: &mut Daemon) -> RpcResult {
    Ok(json!({"engine": d.ime_session.current_engine()}))
}

async fn ime_type(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let text = params
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing text".into()))?;
    let result = d.ime_session.type_text(text);
    Ok(serde_json::to_value(result).expect("ImeTypeResult serializable"))
}

// ───────────────────────── brightness（§21.25） ─────────────────────────

/// 查询亮度：返回 [`BrightnessState`] 列表（KDE powerdevil 优先，brightnessctl 降级）。
async fn brightness_get(d: &Daemon) -> RpcResult {
    let backend = d.brightness.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no brightness backend assembled".into(),
    ))?;
    let states = backend.get().await.map_err(brightness_error)?;
    Ok(serde_json::to_value(states).expect("BrightnessState serializable"))
}

/// 设置亮度：`{ "value": 0-100 }`。参数校验先于后端判定——非法值恒返回
/// InvalidParams，不被后端可用性掩盖（CI 无亮度后端环境回归锚定）。
async fn brightness_set(d: &Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let value = params.get("value").and_then(Value::as_u64).ok_or((
        RpcErrorCode::InvalidParams,
        "missing or invalid 'value' (expected 0-100)".into(),
    ))?;
    if value > 100 {
        return Err((
            RpcErrorCode::InvalidParams,
            format!("brightness value out of range: {value} (expected 0-100)"),
        ));
    }
    let backend = d.brightness.as_ref().ok_or((
        RpcErrorCode::BackendUnavailable,
        "no brightness backend assembled".into(),
    ))?;
    backend.set(value as u8).await.map_err(brightness_error)?;
    Ok(json!({"status": "ok", "value": value}))
}

/// 亮度后端错误 → RPC 错误码：无后端（BackendUnavailable）与底层失败
/// （BackendError）区分，CLI 据此判读退出码。
fn brightness_error(e: AgentShellError) -> (RpcErrorCode, String) {
    match e {
        AgentShellError::BackendUnavailable(m) => (RpcErrorCode::BackendUnavailable, m),
        other => (RpcErrorCode::BackendError, other.to_string()),
    }
}

// ───────────────────────── rootd 特权代理（§23.4） ─────────────────────────

/// rootd 版本对账（§23.4.3：daemon 与 rootd 需匹配安全模型版本）。
///
/// rootd 未安装时返回 "rootd not installed" 并降级（§23.2）。
/// rootd 已安装但版本不匹配时拒绝服务。
async fn rootd_hello(d: &mut Daemon) -> RpcResult {
    match (d.rootd_connect)().await {
        Some(proxy) => {
            let version = proxy
                .hello()
                .await
                .map_err(|e| (RpcErrorCode::BackendError, format!("rootd Hello: {e}")))?;
            // 解析 rootd 返回的 security_model 版本并与 daemon 自身比较
            let parsed: Value = serde_json::from_str(&version).map_err(|e| {
                (
                    RpcErrorCode::BackendError,
                    format!("rootd Hello parse: {e}"),
                )
            })?;
            let rootd_sm = parsed
                .get("security_model")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // daemon 自身安全模型版本（与 rootd lib.rs SECURITY_MODEL_VERSION 一致）
            const DAEMON_SECURITY_MODEL: u64 = 1;
            if rootd_sm != DAEMON_SECURITY_MODEL {
                return Ok(json!({
                    "rootd_installed": true,
                    "version_mismatch": true,
                    "daemon_security_model": DAEMON_SECURITY_MODEL,
                    "rootd_security_model": rootd_sm,
                    "error": "security model version mismatch — refusing service"
                }));
            }
            Ok(json!({
                "rootd_installed": true,
                "version_mismatch": false,
                "version": version
            }))
        }
        None => Ok(json!({ "rootd_installed": false, "error": "rootd not installed" })),
    }
}

/// 控制系统服务（rootd ServiceStart/Stop/Restart/Enable/Disable/Reload）。
///
/// 参数：{ "action": "start|stop|restart|enable|disable|reload", "unit": "nginx.service" }
/// unit 名与 action 的语义校验在 rootd `service_control` 完成——daemon 纯路由，
/// 不重复校验（rootd 是唯一的权威边界）。rootd 未安装时返回降级错误。
async fn service_control(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let action = params
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing action".into()))?;
    let unit = params
        .get("unit")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing unit".into()))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;
    match action {
        "start" => proxy
            .service_start(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        "stop" => proxy
            .service_stop(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        "restart" => proxy
            .service_restart(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        "enable" => proxy
            .service_enable(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        "disable" => proxy
            .service_disable(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        "reload" => proxy
            .service_reload(unit)
            .await
            .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?,
        other => {
            return Err((
                RpcErrorCode::InvalidParams,
                format!(
                    "unknown action: {other} (expected start/stop/restart/enable/disable/reload)"
                ),
            ))
        }
    }
    Ok(json!({ "accepted": true, "action": action, "unit": unit }))
}

/// 重载 systemd 管理器配置（rootd DaemonReload）。
///
/// 无参数。rootd 未安装时返回降级错误。
async fn daemon_reload(d: &mut Daemon) -> RpcResult {
    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .daemon_reload()
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({ "accepted": true }))
}

/// 查看系统日志（rootd JournalQuery）。
///
/// 参数：{ "filter": { "unit": "nginx", "priority": "err" } }
/// rootd 未安装时返回降级错误。
async fn system_log_view(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let filter = params
        .get("filter")
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_else(|| "{}".to_string());

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — system journal unavailable".into(),
    ))?;

    let result = proxy
        .journal_query(&filter)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({ "result": result }))
}

/// 读取内核参数（rootd SysctlGet，§23.4）。
///
/// 参数：{ "key": "kernel.hostname" }；返回 rootd 的 value 裸字符串。
/// rootd 未安装时返回降级错误。
async fn sysctl_get(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let key = params
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing key".into()))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    let value = proxy
        .sysctl_get(key)
        .await
        .map_err(|e| map_rootd_error("com.agentshell.sysctl.get", e))?;
    Ok(Value::String(value))
}

/// 特权链路错误映射：polkit 拒绝/不可用映射为专用认证错误码，其余保持
/// `BackendError`（CLI 侧据码区分退出码 2 与 1）。
fn map_rootd_error(action_id: &str, e: zbus::Error) -> (RpcErrorCode, String) {
    if is_auth_failed(&e) {
        (
            RpcErrorCode::AuthenticationRequired,
            format!("authentication required: {action_id}"),
        )
    } else {
        (RpcErrorCode::BackendError, format!("rootd: {e}"))
    }
}

/// 判断 zbus 错误是否为 D-Bus 方法错误且错误名为 AuthFailed。
///
/// rootd 的 polkit 拒绝（`check_polkit`）以 `fdo::Error::AuthFailed` 返回，
/// 经 zbus 序列化为名为 `org.freedesktop.DBus.Error.AuthFailed` 的方法错误；
/// 按错误名匹配而非 `to_string()` 子串，避免消息文本恰好含该词时的误判。
fn is_auth_failed(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _) if name.as_str() == "org.freedesktop.DBus.Error.AuthFailed")
}

/// 设置内核参数（rootd SysctlSet，§23.4）。
///
/// 参数：{ "key": "net.ipv4.ip_forward", "value": "1" }，value 支持
/// string/number/bool。rootd 未安装时返回降级错误。
async fn sysctl_set(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let key = params
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing key".into()))?;
    let value = params
        .get("value")
        .ok_or((RpcErrorCode::InvalidParams, "missing value".into()))?;
    let zv = json_to_zvariant(value).ok_or((
        RpcErrorCode::InvalidParams,
        "value must be string/number/bool".into(),
    ))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .sysctl_set(key, zv)
        .await
        .map_err(|e| map_rootd_error("com.agentshell.sysctl.set", e))?;
    Ok(json!({ "accepted": true, "key": key }))
}

/// serde_json `value` → `zvariant::Value`（仅 string/number/bool；其余 None）。
fn json_to_zvariant(value: &Value) -> Option<zbus::zvariant::Value<'_>> {
    match value {
        Value::String(s) => Some(zbus::zvariant::Value::Str(zbus::zvariant::Str::from(
            s.as_str(),
        ))),
        Value::Bool(b) => Some(zbus::zvariant::Value::Bool(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(zbus::zvariant::Value::I64(i))
            } else if let Some(u) = n.as_u64() {
                Some(zbus::zvariant::Value::U64(u))
            } else {
                n.as_f64().map(zbus::zvariant::Value::F64)
            }
        }
        _ => None,
    }
}

/// 设置系统主机名（rootd HostnameSet，§23.4）。
///
/// 参数：{ "hostname": "workstation-01" }
/// 主机名校验在 rootd `validate_hostname` 完成——daemon 纯路由，
/// 不重复校验（rootd 是唯一的权威边界）。rootd 未安装时返回降级错误。
async fn hostname_set(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let hostname = params
        .get("hostname")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing hostname".into()))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .hostname_set(hostname)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({ "accepted": true, "hostname": hostname }))
}

/// 杀进程（rootd ProcessKill，§23.4）。
///
/// 参数：{ "pid": 1234, "signal": 15 }
/// pid/signal 的语义校验在 rootd `process_kill` 完成——daemon 纯路由，
/// 不重复校验（rootd 是唯一的权威边界）。此处仅做表示层窄化：JSON 取值为
/// i64，而 D-Bus 签名为 i32，超范围必须拒绝而非静默截断（`2³²+1234` 截断
/// 成 `1234` 会绕过 rootd 校验并对无关进程发信号）。rootd 未安装时返回降级错误。
async fn process_kill(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let pid = params
        .get("pid")
        .and_then(|v| v.as_i64())
        .ok_or((RpcErrorCode::InvalidParams, "missing pid".into()))?;
    let signal = params
        .get("signal")
        .and_then(|v| v.as_i64())
        .ok_or((RpcErrorCode::InvalidParams, "missing signal".into()))?;
    // 表示层窄化（i64 JSON → i32 D-Bus）：超范围拒绝，与 rootd `i32::try_from`
    // 语义一致，防 `pid > i32::MAX` / 回绕值绕过 rootd 校验。
    let pid = i32::try_from(pid)
        .map_err(|_| (RpcErrorCode::InvalidParams, "pid out of i32 range".into()))?;
    let signal = i32::try_from(signal).map_err(|_| {
        (
            RpcErrorCode::InvalidParams,
            "signal out of i32 range".into(),
        )
    })?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .process_kill(pid, signal)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({ "accepted": true, "pid": pid, "signal": signal }))
}

// ───────────────────────── mount / unmount（§23.4） ─────────────────────────

/// 挂载文件系统（rootd Mount）。
///
/// 参数：{ "device": "/dev/sda1", "target": "/mnt/data", "fstype": "ext4",
///         "options": ["rw", "noatime"] }
/// rootd 未安装时返回降级错误。
async fn mount(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let device = params
        .get("device")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing device".into()))?;
    let target = params
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing target".into()))?;
    let fstype = params
        .get("fstype")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing fstype".into()))?;
    let options: Vec<String> = params
        .get("options")
        .map(parse_mount_options)
        .transpose()?
        .unwrap_or_default();

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .mount(device, target, fstype, options.clone())
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({
        "accepted": true,
        "device": device,
        "target": target,
        "fstype": fstype,
        "options": options,
    }))
}

/// 卸载文件系统（rootd Unmount）。
///
/// 参数：{ "target": "/mnt/data" }
/// rootd 未安装时返回降级错误。
async fn unmount(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let target = params
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing target".into()))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;

    proxy
        .unmount(target)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    Ok(json!({ "accepted": true, "target": target }))
}

/// 解析 `options` 参数：必须是字符串数组，逐项取 `&str`。
fn parse_mount_options(v: &Value) -> Result<Vec<String>, (RpcErrorCode, String)> {
    let arr = v.as_array().ok_or((
        RpcErrorCode::InvalidParams,
        "options must be an array".into(),
    ))?;
    arr.iter()
        .map(|e| {
            e.as_str().map(str::to_owned).ok_or((
                RpcErrorCode::InvalidParams,
                "option must be a string".into(),
            ))
        })
        .collect()
}

/// 查询 job 状态（rootd JobStatus）。
///
/// 参数：{ "job_id": "job-3" }。返回 rootd 的 JSON
/// `{found, method, progress, done, success, exit_code, stderr}`；
/// 未知 job 时 rootd 返回 `{"found": false}`（job 可能已被 drain 淘汰）。
/// rootd 未安装 → `BackendUnavailable` 降级错误。
async fn job_status(d: &mut Daemon, req: &Request) -> RpcResult {
    let params = params_of(req)?;
    let job_id = params
        .get("job_id")
        .and_then(|v| v.as_str())
        .ok_or((RpcErrorCode::InvalidParams, "missing job_id".into()))?;

    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — job status unavailable".into(),
    ))?;

    let result = proxy
        .job_status(job_id)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    let parsed: Value = serde_json::from_str(&result).map_err(|e| {
        (
            RpcErrorCode::BackendError,
            format!("rootd JobStatus parse: {e}"),
        )
    })?;
    Ok(parsed)
}

// ───────────────────────── pkg（rootd 特权链路，§23.4） ─────────────────────────

/// 提取 `packages` 参数：必须存在且为字符串数组。
fn packages_param(req: &Request) -> Result<Vec<String>, (RpcErrorCode, String)> {
    let params = params_of(req)?;
    params
        .get("packages")
        .map(parse_packages)
        .transpose()?
        .ok_or((RpcErrorCode::InvalidParams, "missing packages".into()))
}

/// 解析 `packages` 数组：逐项必须是字符串。
fn parse_packages(v: &Value) -> Result<Vec<String>, (RpcErrorCode, String)> {
    let arr = v.as_array().ok_or((
        RpcErrorCode::InvalidParams,
        "packages must be an array".into(),
    ))?;
    arr.iter()
        .map(|e| {
            e.as_str().map(str::to_owned).ok_or((
                RpcErrorCode::InvalidParams,
                "package must be a string".into(),
            ))
        })
        .collect()
}

/// 解析 rootd 返回的 job JSON（`{job_id, pm}`）并原样上抛。
fn parse_package_result(result: &str) -> RpcResult {
    serde_json::from_str::<Value>(result).map_err(|e| {
        (
            RpcErrorCode::BackendError,
            format!("rootd package parse: {e}"),
        )
    })
}

/// 安装系统软件包（rootd PackageInstall，§23.4）。
///
/// 参数：{ "packages": ["nginx", "curl"] }。包名合法性由 rootd 校验
/// （CLI/daemon 不重复校验）。返回 rootd 的 `{job_id, pm}`。
async fn package_install(d: &mut Daemon, req: &Request) -> RpcResult {
    let packages = packages_param(req)?;
    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;
    let result = proxy
        .package_install(packages)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    parse_package_result(&result)
}

/// 移除系统软件包（rootd PackageRemove，§23.4）。
async fn package_remove(d: &mut Daemon, req: &Request) -> RpcResult {
    let packages = packages_param(req)?;
    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;
    let result = proxy
        .package_remove(packages)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    parse_package_result(&result)
}

/// 升级系统软件包（rootd PackageUpdate，§23.4；空数组 = 全部升级）。
async fn package_update(d: &mut Daemon, req: &Request) -> RpcResult {
    let packages = packages_param(req)?;
    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;
    let result = proxy
        .package_update(packages)
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    parse_package_result(&result)
}

/// 刷新包元数据缓存（rootd PackageRefresh，§23.4；无参数）。
async fn package_refresh(d: &mut Daemon) -> RpcResult {
    let proxy = (d.rootd_connect)().await.ok_or((
        RpcErrorCode::BackendUnavailable,
        "rootd not installed — privileged operation unavailable".into(),
    ))?;
    let result = proxy
        .package_refresh()
        .await
        .map_err(|e| (RpcErrorCode::BackendError, format!("rootd: {e}")))?;
    parse_package_result(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDaemon;
    use agent_shell_a11y::{A11yOps, AtspiRole, AtspiState, ElementNode};
    use agent_shell_core::security::{AgentShellConfig, SecurityManager};
    use agent_shell_rpc::method;
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::time::Duration;

    fn req(method_name: &str, params: Option<Value>) -> Request {
        match params {
            Some(p) => Request::new(42, method_name, p),
            None => Request::without_params(42, method_name),
        }
    }

    /// 离线 rootd 连接器：恒返回 `None`，确定性覆盖「rootd 缺席 → 降级」路径。
    /// 使 degrade 断言在 rootd 常驻主机（GNOME/DDE）上同样真实执行，而非依赖
    /// 环境检测早退（早退会让 `cargo test` 静默空转、伪造 CI 绿）。
    fn offline_rootd_connector() -> crate::rootd_client::RootdConnector {
        || Box::pin(std::future::ready(None))
    }

    /// 测试基座：走生产装配，状态目录落一次性沙箱（见 [`crate::test_support`]）
    /// ——单测不得向宿主状态目录写审计记录。需要具名 caller 或自定义审计路径的
    /// 测试在基座返回值上显式覆盖。
    async fn test_daemon() -> TestDaemon {
        TestDaemon::start(Duration::from_secs(1)).await
    }

    /// 门禁审计必须落在单测沙箱内：宿主状态目录出现本用例的 caller 标记即隔离失效。
    ///
    /// 标记（唯一 caller id）只用在本用例内，宿主文件里出现它必然是本次判定写进去的
    /// ——跑单测污染被测主机的正是这条路径。
    #[tokio::test]
    async fn audit_stays_out_of_host_state_dir() {
        const PROBE_CALLER: &str = "audit-isolation-probe";
        let host_audit = agent_shell_core::audit::state_dir().join("audit.jsonl");
        let mut d = test_daemon().await;
        d.caller_id = PROBE_CALLER.into();

        let _ = dispatch(&mut d, &req(method::EVENTS_UNSUBSCRIBE, None)).await;

        let sandbox = d.sandbox().audit_text();
        assert!(
            sandbox.contains(PROBE_CALLER),
            "沙箱内应有本次判定的审计记录：{sandbox:?}"
        );
        let host = crate::test_support::audit_text_at(&host_audit);
        assert!(
            !host.contains(PROBE_CALLER),
            "单测不得向宿主状态目录写审计记录：{}",
            host_audit.display()
        );
    }

    fn win(native_id: &str, title: &str, app_id: &str) -> WindowInfo {
        use agent_shell_core::types::{DesktopEnvironment, Rect, WindowId, WindowType};
        WindowInfo {
            id: WindowId {
                native_id: native_id.into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: title.into(),
            app_id: app_id.into(),
            pid: Some(1000),
            geometry: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            frame_geometry: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            states: vec![],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        }
    }

    #[test]
    fn window_entry_json_projects_nine_legacy_and_four_new_fields() {
        use agent_shell_core::types::{
            DesktopEnvironment, Rect, WindowId, WindowState, WindowType,
        };
        let w = WindowInfo {
            id: WindowId {
                native_id: "{e6f8-4a2c}".into(),
                de_type: DesktopEnvironment::KDE,
            },
            title: "Editor".into(),
            app_id: "org.kde.kate".into(),
            pid: Some(4242),
            geometry: Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600,
            },
            frame_geometry: Rect::default(),
            states: vec![WindowState::Maximized, WindowState::FullScreen],
            workspace_id: Some(agent_shell_core::types::WorkspaceId {
                native_id: "1".into(),
                de_type: DesktopEnvironment::KDE,
            }),
            monitor_id: None,
            stacking_order: 3,
            desktop_file: None,
            window_type: WindowType::Dialog,
            icon_geometry: None,
            keep_above: true,
        };
        let v = window_entry_json(&w, &WindowListProjection::ALL);

        // 既有 9 字段保持原样。
        assert_eq!(v["native_id"], "{e6f8-4a2c}");
        assert_eq!(v["title"], "Editor");
        assert_eq!(v["app_id"], "org.kde.kate");
        assert_eq!(v["pid"], 4242);
        assert_eq!(v["x"], 10);
        assert_eq!(v["y"], 20);
        assert_eq!(v["width"], 800);
        assert_eq!(v["height"], 600);
        assert_eq!(v["workspace"], "1");

        // 新增 4 字段：值形状与 `windows info` 一致（states/window_type PascalCase）。
        assert_eq!(v["stacking_order"], 3);
        assert_eq!(v["states"], json!(["Maximized", "FullScreen"]));
        assert_eq!(v["window_type"], "Dialog");
        assert_eq!(v["keep_above"], true);
    }

    #[test]
    fn window_entry_json_nulls_fields_outside_projection() {
        use agent_shell_core::types::{
            DesktopEnvironment, Rect, WindowId, WindowState, WindowType,
        };
        let w = WindowInfo {
            id: WindowId {
                native_id: "7".into(),
                de_type: DesktopEnvironment::DDE,
            },
            title: "Terminal".into(),
            app_id: "deepin-terminal".into(),
            pid: Some(4242),
            geometry: Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600,
            },
            frame_geometry: Rect::default(),
            states: vec![WindowState::Minimized],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 3,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: true,
        };
        let v = window_entry_json(&w, &WindowListProjection::NONE);

        assert_eq!(v["native_id"], "7");
        assert_eq!(v["pid"], 4242);
        assert_eq!(v["states"], json!(["Minimized"]));
        assert_eq!(v["workspace"], Value::Null);
        for key in [
            "x",
            "y",
            "width",
            "height",
            "stacking_order",
            "window_type",
            "keep_above",
        ] {
            assert_eq!(v[key], Value::Null, "{key} must be null when not projected");
        }
    }

    /// C-010/C-035：协议未给出 PID 时列表项输出 null，不得伪造 0；给定 PID 原样保留。
    #[test]
    fn window_entry_json_emits_null_pid_when_protocol_omits_it() {
        use agent_shell_core::types::{
            DesktopEnvironment, Rect, WindowId, WindowState, WindowType,
        };
        let base = WindowInfo {
            id: WindowId {
                native_id: "11".into(),
                de_type: DesktopEnvironment::DDE,
            },
            title: "Files".into(),
            app_id: "deepin-files".into(),
            pid: None,
            geometry: Rect::default(),
            frame_geometry: Rect::default(),
            states: vec![WindowState::Normal],
            workspace_id: None,
            monitor_id: None,
            stacking_order: 0,
            desktop_file: None,
            window_type: WindowType::Normal,
            icon_geometry: None,
            keep_above: false,
        };

        let absent = window_entry_json(&base, &WindowListProjection::NONE);
        assert_eq!(absent["pid"], Value::Null);

        let mut with_pid = base;
        with_pid.pid = Some(4242);
        let present = window_entry_json(&with_pid, &WindowListProjection::NONE);
        assert_eq!(present["pid"], 4242);
    }

    #[test]
    fn workspace_entry_json_projects_flat_id_and_active() {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId};
        let w = WorkspaceInfo {
            id: WorkspaceId {
                native_id: "1".into(),
                de_type: DesktopEnvironment::KDE,
            },
            name: "桌面 1".into(),
            number: 1,
            is_active: true,
            monitor_ids: vec![],
            window_ids: vec![],
        };
        let v = workspace_entry_json(&w);
        assert_eq!(v["id"], "1");
        assert_eq!(v["name"], "桌面 1");
        assert_eq!(v["number"], 1);
        assert_eq!(v["is_active"], true);
        // monitor_ids/window_ids 不随列表暴露——列表只承载定位/显示所需字段。
        assert!(v.get("monitor_ids").is_none());
        assert!(v.get("window_ids").is_none());
    }

    #[test]
    fn filter_matches_covers_four_modes_and_app_id() {
        let wins = vec![
            win("a", "Untitled Document — Kate", "kate"),
            win("b", "终端 — Konsole", "konsole"),
            win("c", "Browser", "firefox"),
        ];
        let m = |mode, pattern| TitleMatcher::new(mode, pattern);

        // 无 filter：全部命中。
        for w in &wins {
            assert!(filter_matches(w, None));
        }

        // app_id 命中独立于标题（regex 模式亦作用于 app_id）。
        assert!(filter_matches(
            &wins[2],
            Some(&m(TitleMatchMode::Regex, "firefox"))
        ));

        // substring（历史默认）。
        assert!(filter_matches(
            &wins[1],
            Some(&m(TitleMatchMode::Substring, "Kons"))
        ));
        // exact：标题必须完全相等。
        assert!(filter_matches(
            &wins[1],
            Some(&m(TitleMatchMode::Exact, "终端 — Konsole"))
        ));
        assert!(!filter_matches(
            &wins[1],
            Some(&m(TitleMatchMode::Exact, "终端"))
        ));
        // regex。
        assert!(filter_matches(
            &wins[0],
            Some(&m(TitleMatchMode::Regex, "^Unt.*Kate$"))
        ));
        assert!(!filter_matches(
            &wins[0],
            Some(&m(TitleMatchMode::Regex, "^\\d+$"))
        ));
        // glob。
        assert!(filter_matches(
            &wins[0],
            Some(&m(TitleMatchMode::Glob, "*Document*"))
        ));
        assert!(!filter_matches(
            &wins[0],
            Some(&m(TitleMatchMode::Glob, "*.pdf"))
        ));
        // app_id 匹配语义：Substring/Exact 保持精确比对（历史兼容），
        // Glob/Regex 将 pattern 作用于 app_id——空标题窗口（如 plasma 面板）
        // 仍可经 app_id glob/regex 命中。
        let panel = win("p", "", "plasmashell");
        assert!(filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Glob, "plasma*"))
        ));
        assert!(!filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Glob, "konsole*"))
        ));
        assert!(filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Regex, "^plasma.*shell$"))
        ));
        // substring：app_id 仍精确比对，不因标题子串语义放宽。
        assert!(!filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Substring, "sma"))
        ));
        assert!(filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Substring, "plasmashell"))
        ));
        // exact：app_id 须全等，前缀不命中。
        assert!(!filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Exact, "plasma"))
        ));
        assert!(filter_matches(
            &panel,
            Some(&m(TitleMatchMode::Exact, "plasmashell"))
        ));
        // 非法 regex 视为不匹配（不 panic）。
        assert!(!filter_matches(
            &wins[0],
            Some(&m(TitleMatchMode::Regex, "([ bad"))
        ));
    }

    #[tokio::test]
    async fn windows_list_invalid_match_returns_invalid_params() {
        // 非法 `match` 值在 daemon 参数解析层失败，未触达 list_windows，
        // 故 headless 下也稳定可测（不依赖合成器）。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::WINDOWS_LIST,
                Some(json!({ "filter": "x", "match": "bogus" })),
            ),
        )
        .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::InvalidParams as i32);
        assert!(err.message.contains("params.match"), "{}", err.message);
    }

    #[tokio::test]
    async fn windows_list_valid_match_is_not_rejected_as_invalid() {
        // 合法 `match` 值通过解析；无合成器时走到 BackendUnavailable，
        // 有合成器时正常返回列表——两者都不得是 InvalidParams。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::WINDOWS_LIST,
                Some(json!({ "filter": "x", "match": "regex" })),
            ),
        )
        .await;
        if let Some(err) = resp.error {
            assert_ne!(
                err.code,
                RpcErrorCode::InvalidParams as i32,
                "{}",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req("bogus.method", None)).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::MethodNotFound as i32);
        // 兜底码必须落在应用自定义段（1000+）：规范保留段（-32768..-32000）
        // 的码在调用方分派表外。
        assert!(
            err.code >= 1000,
            "unknown method must use an app-segment code, got {}",
            err.code
        );
        assert!(err.message.contains("bogus.method"));
    }

    #[tokio::test]
    async fn every_placeholder_method_reports_not_implemented() {
        // 兜底分支是 L0/L1 占位方法的唯一入口（L3 占位走门禁短路，覆盖不到）。
        // 遍历全表逐条 dispatch：条目误删/方法名笔误会退化成 MethodNotFound 而非
        // 占位回执，且回执的 service 必须与表值一致（表是唯一真值源）。
        //
        // 用例集合取自表本身，故条目删除会静默缩小覆盖——条目数在此钉住：表是
        // 占位方法的唯一登记处，后端接线（删条目）须同步本行。
        assert_eq!(PLACEHOLDER_SERVICES.len(), 14);
        let mut d = test_daemon().await;
        for &(method_name, service) in PLACEHOLDER_SERVICES {
            let resp = dispatch(
                &mut d,
                &req(method_name, Some(json!({ "key": "k", "value": "v" }))),
            )
            .await;
            let v = resp
                .result
                .unwrap_or_else(|| panic!("{method_name}: 占位回执不得为错误"));
            assert_eq!(v["status"], "not_implemented", "{method_name}");
            assert_eq!(v["service"], service, "{method_name}");
        }
    }

    #[tokio::test]
    async fn placeholder_above_confirm_level_reports_not_implemented() {
        // secret.set/get 是未实现占位（§21.32），但级别表登记 L3 → 默认策略判
        // Confirm。占位没有可授权的执行路径：回执必须是 not_implemented——
        // `ConfirmationRequired` 会被读成「确认后可用」。
        let mut d = test_daemon().await;
        for (method_name, service) in [
            (method::SECRET_SET, "secret.set"),
            (method::SECRET_GET, "secret.get"),
        ] {
            let params = Some(json!({ "key": "db-credentials", "value": "user:pass" }));
            let resp = dispatch(&mut d, &req(method_name, params)).await;
            let v = resp.result.expect("占位回执不得为错误");
            assert_eq!(v["status"], "not_implemented");
            assert_eq!(v["service"], service);
        }
    }

    #[tokio::test]
    async fn daemon_status_omits_windows_cached_when_cold() {
        // 窗口缓存是 TTL 短缓存；冷缓存（从未 windows.list）时 `windows_cached`
        // 必须省略而非输出恒 0——0 会把「无缓存」误读为「0 个窗口」。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::DAEMON_STATUS, None)).await;
        let v = resp.result.expect("ok");
        assert_eq!(v.get("running"), Some(&serde_json::json!(true)));
        assert_eq!(v.get("subscribers"), Some(&serde_json::json!(0)));
        assert!(
            v.get("windows_cached").is_none(),
            "cold cache must omit windows_cached, got: {v}"
        );
    }

    #[tokio::test]
    async fn doctor_always_responds_even_without_compositor() {
        // daemon 契约：装配失败不 panic，doctor 逐项如实报告。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::DOCTOR, None)).await;
        let v = resp.result.expect("ok");
        let r: DoctorResult = serde_json::from_value(v).expect("DoctorResult");
        assert!(!r.lines.is_empty());
        assert!(r.lines[0].starts_with("✓ DE 检测"));
    }

    #[tokio::test]
    async fn extension_status_reports_structured_truth() {
        // extension.status 是只读状态查询（不依赖合成器/不写文件），任何
        // 会话（含 CI 无 GNOME）都应返回结构化真值；未安装时 note 非空。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::EXTENSION_STATUS, None)).await;
        let v = resp.result.expect("ok");
        let s: ExtensionStatus = serde_json::from_value(v).expect("ExtensionStatus");
        assert_eq!(s.id, "agent-shell-bridge@tsic.top");
        if !s.installed {
            assert!(
                s.note.is_some(),
                "not installed must carry an actionable note"
            );
            assert!(s.note.unwrap().contains("extension install"));
        }
    }

    #[tokio::test]
    async fn extension_enable_uninstalled_returns_status_not_error() {
        // 🟡 QA gap #2：enable 未安装时须返回结构化状态（installed:false），
        // 而非 BackendError——CLI 据此与 status 对齐 exit 2（「未就绪」）。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::EXTENSION_ENABLE, None)).await;
        let v = resp
            .result
            .expect("enable on uninstalled must return a status, not an error");
        let s: ExtensionStatus = serde_json::from_value(v).expect("ExtensionStatus");
        assert_eq!(s.id, "agent-shell-bridge@tsic.top");
        assert!(
            !s.installed,
            "uninstalled extension must report installed:false"
        );
    }

    #[test]
    fn extension_install_channel_failure_is_backend_unavailable() {
        use agent_shell_compositor_mutter::install::EnableFailure;
        let mut status = ExtensionStatus {
            id: String::new(),
            installed: true,
            enabled: false,
            dir: None,
            note: None,
        };
        let (code, message) = extension_install_failure(
            &mut status,
            Some(EnableFailure::ChannelUnavailable(
                "gnome-extensions did not respond within 800ms".into(),
            )),
        )
        .expect_err("an unanswered shell channel must not look like a successful install");
        assert_eq!(code, RpcErrorCode::BackendUnavailable);
        assert!(message.contains("channel unavailable"), "{message}");
        assert!(message.contains("restart the GNOME session"), "{message}");
        assert!(
            message.contains("agent-shell extension enable"),
            "{message}"
        );
    }

    #[test]
    fn extension_install_other_failure_keeps_structured_status() {
        use agent_shell_compositor_mutter::install::EnableFailure;
        let mut status = ExtensionStatus {
            id: "agent-shell-bridge@tsic.top".into(),
            installed: true,
            enabled: false,
            dir: None,
            note: None,
        };
        let value = extension_install_failure(
            &mut status,
            Some(EnableFailure::Other("dconf write failed".into())),
        )
        .expect("non-channel failures keep the installed status");
        let status: ExtensionStatus = serde_json::from_value(value).expect("ExtensionStatus");
        assert!(status.installed);
        assert!(!status.enabled);
        let note = status.note.expect("actionable note");
        assert!(note.contains("dconf write failed"), "{note}");
        assert!(note.contains("agent-shell extension enable"), "{note}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn enabled_but_unregistered_extension__reports_session_not_loaded() {
        use agent_shell_compositor_mutter::install::EnableProbe;
        let line = extension_doctor_status(
            true,
            &EnableProbe::Enabled,
            &Err("org.gnome.Shell.AgentShell is not registered".into()),
        );
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("installed and enabled"), "{line}");
        assert!(line.contains("not loaded in this GNOME session"), "{line}");
        assert!(line.contains("log out and back in"), "{line}");
        assert!(!line.contains("extension install"), "{line}");
        assert!(!line.contains("install & enable"), "{line}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn enabled_and_registered_extension__reports_ready() {
        use agent_shell_compositor_mutter::install::EnableProbe;
        let line = extension_doctor_status(true, &EnableProbe::Enabled, &Ok(()));
        assert!(line.starts_with('✓'), "{line}");
        assert!(line.contains("registered"), "{line}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn enabled_state_unreachable_and_unregistered__keeps_both_reasons() {
        use agent_shell_compositor_mutter::install::EnableProbe;
        let line = extension_doctor_status(
            true,
            &EnableProbe::Unreachable("dconf read timed out".into()),
            &Err("session bus connect failed".into()),
        );
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("dconf read timed out"), "{line}");
        assert!(line.contains("session bus connect failed"), "{line}");
        assert!(line.contains("restart the GNOME session"), "{line}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn missing_extension__reports_install_action() {
        use agent_shell_compositor_mutter::install::EnableProbe;
        let line = extension_doctor_status(false, &EnableProbe::Disabled, &Err("unused".into()));
        assert!(line.starts_with('✗'), "{line}");
        assert!(line.contains("not installed"), "{line}");
        assert!(line.contains("agent-shell extension install"), "{line}");
    }

    #[tokio::test]
    async fn info_reports_capabilities_from_compositor_truth() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::INFO, None)).await;
        let v = resp.result.expect("ok");
        let r: InfoResult = serde_json::from_value(v).expect("InfoResult");

        // 后端身份与健康报告共用装配真值；无合成器时两者同为「本会话不可用」。
        assert_eq!(r.backend.as_deref(), Some(d.compositor_report()));

        // 能力位表固定 9 行且名称顺序稳定（不得硬编码）。
        let names: Vec<&str> = r.capabilities.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "window_management",
                "workspace_management",
                "monitor_layout",
                "window_events",
                "workspace_events",
                "native_input",
                "native_capture",
                "virtual_desktops",
                "effects_control"
            ]
        );

        // 逐字段等于合成器能力真值；native_capture 例外——capture 组件
        // 独立于 compositor（纯 X11 会话仍可截图）。懒启动能力标 Lazy。
        let caps = d.compositor_capabilities();
        let lazy = d.lazy_capabilities();
        for (name, status) in &r.capabilities {
            let enabled = match name.as_str() {
                "window_management" => caps.window_management,
                "workspace_management" => caps.workspace_management,
                "monitor_layout" => caps.monitor_layout,
                "window_events" => caps.window_events,
                "workspace_events" => caps.workspace_events,
                "native_input" => caps.native_input,
                "native_capture" => d.capture.is_some(),
                "virtual_desktops" => caps.virtual_desktops,
                "effects_control" => caps.effects_control,
                other => panic!("unknown capability row: {other}"),
            };
            assert_eq!(
                *status,
                capability_status(lazy, name, enabled),
                "capability row {name}"
            );
        }
        // 无合成器（CI/headless）不得硬编码 window_management:true。
        if !d.has_compositor() {
            let wm = r
                .capabilities
                .iter()
                .find(|(n, _)| n == "window_management")
                .map(|(_, status)| *status)
                .expect("window_management row");
            assert_eq!(
                wm,
                CapabilityStatus::Disabled,
                "headless must report window_management disabled"
            );
        }
    }
    #[test]
    fn capability_status_maps_lazy_names_to_lazy() {
        // 懒启动能力仅在未启用时标 Lazy；已启用按布尔真值标 Enabled。
        let lazy = &["window_events", "workspace_events"];
        assert_eq!(
            capability_status(lazy, "window_events", false),
            CapabilityStatus::Lazy
        );
        assert_eq!(
            capability_status(lazy, "workspace_events", false),
            CapabilityStatus::Lazy
        );
        // 同名懒能力已启用（T3b 落地后）→ Enabled，而非 Lazy。
        assert_eq!(
            capability_status(lazy, "window_events", true),
            CapabilityStatus::Enabled
        );
        assert_eq!(
            capability_status(lazy, "window_management", false),
            CapabilityStatus::Disabled
        );
        assert_eq!(
            capability_status(&[], "window_events", true),
            CapabilityStatus::Enabled
        );
        assert_eq!(
            capability_status(&[], "native_input", false),
            CapabilityStatus::Disabled
        );
    }

    #[tokio::test]
    async fn missing_params_is_invalid_params_not_panic() {
        let mut d = test_daemon().await;
        for m in [method::WINDOW_INFO, method::WINDOW_OP] {
            let resp = dispatch(&mut d, &req(m, None)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32,
                "{m}"
            );
        }
    }

    #[tokio::test]
    async fn input_bad_payload_is_invalid_params() {
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({ "kind": "key", "payload": {} })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }

    struct FakeBrightness {
        states: Vec<agent_shell_core::services::BrightnessState>,
        set_calls: Mutex<Vec<u8>>,
    }

    #[async_trait]
    impl agent_shell_power::BrightnessOps for FakeBrightness {
        async fn get(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::services::BrightnessState>>
        {
            Ok(self.states.clone())
        }

        async fn set(&self, value: u8) -> agent_shell_core::error::Result<()> {
            self.set_calls.lock().push(value);
            Ok(())
        }
    }

    #[tokio::test]
    async fn brightness_set_rejects_invalid_params_before_backend() {
        // 参数校验先于后端判定：越界/类型错误/缺省恒 InvalidParams，
        // 与亮度后端是否可达无关（headless 亦确定性可测）。
        let mut d = test_daemon().await;
        for params in [
            Some(json!({"value": 101})),
            Some(json!({"value": "50"})),
            Some(json!({})),
            None,
        ] {
            let resp = dispatch(&mut d, &req(method::BRIGHTNESS_SET, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn brightness_get_returns_states_from_backend() {
        // 注入 fake 亮度后端：查询直达后端并投影为 JSON 数组，证明
        // brightness.get 已从占位回执接线到真实组件。
        let mut d = test_daemon().await;
        d.brightness = Some(std::sync::Arc::new(FakeBrightness {
            states: vec![agent_shell_core::services::BrightnessState {
                monitor: "default".into(),
                brightness: 42,
                max_brightness: 100,
                adaptive: false,
            }],
            set_calls: Mutex::new(Vec::new()),
        }));
        let resp = dispatch(&mut d, &req(method::BRIGHTNESS_GET, None)).await;
        let arr = resp.result.expect("ok").as_array().cloned().expect("array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["brightness"], 42);
        assert_eq!(arr[0]["monitor"], "default");
    }

    #[tokio::test]
    async fn brightness_set_dispatches_value_to_backend() {
        // 合法 0-100 值放行后直达后端 set：fake 记录调用值，证明
        // brightness.set 已从占位回执接线到真实组件。
        let mut d = test_daemon().await;
        let inner = std::sync::Arc::new(FakeBrightness {
            states: Vec::new(),
            set_calls: Mutex::new(Vec::new()),
        });
        d.brightness =
            Some(std::sync::Arc::clone(&inner)
                as std::sync::Arc<dyn agent_shell_power::BrightnessOps>);
        let resp = dispatch(
            &mut d,
            &req(method::BRIGHTNESS_SET, Some(json!({"value": 50}))),
        )
        .await;
        assert!(resp.result.is_some(), "expected ok, got {:?}", resp.error);
        assert_eq!(*inner.set_calls.lock(), vec![50]);
    }

    #[tokio::test]
    async fn input_send_surfaces_assembly_error_reason() {
        // 装配失败（如 portal 缺 ConnectToEIS）时 input=None，input_send 必须
        // 透出 state 保存的首选后端探测根因，并给出可执行恢复动作，而非笼统
        // "input unavailable"。
        let mut d = test_daemon().await;
        const REASON: &str =
            "portal backend does not support EIS: RemoteDesktop.ConnectToEIS missing";
        d.install_acceptance_input_unavailable(Some(REASON));
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({ "kind": "key", "payload": { "combo": "ctrl+c" } })),
            ),
        )
        .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::BackendUnavailable as i32);
        assert!(err.message.starts_with(REASON), "{}", err.message);
        assert!(
            err.message
                .contains("systemctl --user restart agent-shell-daemon"),
            "recovery action missing: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn doctor_input_line_surfaces_assembly_error_reason() {
        // input=None 时 doctor 输入后端行透出 state 保存的探测根因
        // （含 ConnectToEIS missing），而非笼统「不可用」；并给出恢复动作。
        let mut d = test_daemon().await;
        d.install_acceptance_input_unavailable(Some(
            "portal backend does not support EIS: RemoteDesktop.ConnectToEIS missing",
        ));
        let resp = dispatch(&mut d, &req(method::DOCTOR, None)).await;
        let r: DoctorResult =
            serde_json::from_value(resp.result.expect("doctor ok")).expect("DoctorResult");
        let line = r
            .lines
            .iter()
            .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
            .expect("input row");
        assert!(line.starts_with("✗ 输入后端"), "got: {line}");
        assert!(line.contains("ConnectToEIS missing"), "got: {line}");
        assert!(
            r.lines.iter().any(|line| {
                line.starts_with("    恢复：")
                    && line.contains("systemctl --user restart agent-shell-daemon")
            }),
            "doctor must carry the recovery action: {:?}",
            r.lines
        );
    }

    #[tokio::test]
    async fn doctor_input_line_falls_back_to_generic_without_reason() {
        // 无探测根因（纯 TTY：libei 前置探测被跳过，detect_with_reason 返回
        // None）回退友好文案，而非透出裸英文内部消息。该状态生产可达。
        let mut d = test_daemon().await;
        d.install_acceptance_input_unavailable(None);
        let line = input_doctor_line(&d).await;
        assert!(line.contains("不可用（TTY 或无注入后端）"), "got: {line}");
        assert!(!line.contains("恢复："), "TTY 缺能力不附恢复动作: {line}");
    }

    /// 仅返回 Pending 的输入候选：选中项仍待授权，没有任何后端完成注入。
    struct PendingOnlyInputService;

    #[async_trait]
    impl agent_shell_input::InputService for PendingOnlyInputService {
        fn name(&self) -> &'static str {
            "libei"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn health(&self) -> ComponentHealth {
            ComponentHealth::Degraded("portal RemoteDesktop 授权待确认（会话已保留）".into())
        }
        async fn pending_authorization(&self) -> bool {
            true
        }
        async fn ensure_ready(
            &self,
            _op: agent_shell_input::Op<'_>,
        ) -> std::result::Result<(), agent_shell_input::SetupFailure> {
            Err(agent_shell_input::SetupFailure::Pending(
                agent_shell_core::error::AgentShellError::Permission(
                    "portal RemoteDesktop 授权待确认".into(),
                ),
            ))
        }
        async fn send_key(
            &self,
            _combo: &agent_shell_core::types::KeyCombo,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn type_text(
            &self,
            _text: &str,
            _delay_ms: u32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, _x: i32, _y: i32) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_click(
            &self,
            _button: agent_shell_core::types::MouseButton,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn doctor_input_line_reports_pending_only_chain_unavailable() {
        let mut d = test_daemon().await;
        d.input = Some(
            agent_shell_input::InputComponentHandle::from_candidates(
                agent_shell_core::types::DesktopEnvironment::KDE,
                vec![Box::new(PendingOnlyInputService)],
            )
            .await
            .expect("pending-only chain"),
        );
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({ "kind": "key", "payload": { "combo": "a" } })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("pending authorization").code,
            RpcErrorCode::Denied as i32
        );

        let resp = dispatch(&mut d, &req(method::DOCTOR, None)).await;
        let report: DoctorResult =
            serde_json::from_value(resp.result.expect("doctor ok")).expect("DoctorResult");
        let line = report
            .lines
            .iter()
            .find(|line| !line.starts_with(' ') && line.contains("输入后端"))
            .expect("input row");
        assert!(line.starts_with("✗ 输入后端"), "got: {line}");
        assert!(
            line.contains("libei") && line.contains("授权待确认"),
            "got: {line}"
        );
        assert!(
            !report.healthy,
            "unavailable input must make the report unhealthy: {:?}",
            report.lines
        );
    }

    #[tokio::test]
    async fn doctor_compositor_line_surfaces_assembly_error_reason() {
        // 合成器装配失败时顶层行保持统一的值形状，根因与恢复动作放在
        // 紧随其后的明细行（C-034②：空槽必须可归因）。
        let mut d = test_daemon().await;
        d.install_acceptance_compositor_unavailable(Some("org.gnome.Shell.Eval unavailable"));
        let resp = dispatch(&mut d, &req(method::DOCTOR, None)).await;
        let r: DoctorResult =
            serde_json::from_value(resp.result.expect("doctor ok")).expect("DoctorResult");
        let row = r
            .lines
            .iter()
            .find(|line| !line.starts_with(' ') && line.contains("合成器"))
            .expect("compositor row");
        assert!(row.starts_with("✗ 合成器"), "got: {row}");
        assert!(
            !row.contains("org.gnome.Shell.Eval"),
            "root cause belongs to the detail line: {row}"
        );
        let detail = r
            .lines
            .iter()
            .find(|line| line.starts_with("    装配失败"))
            .expect("assembly failure detail line");
        assert!(
            detail.contains("org.gnome.Shell.Eval unavailable"),
            "got: {detail}"
        );
        assert!(
            detail.contains("systemctl --user restart agent-shell-daemon"),
            "recovery action missing: {detail}"
        );
    }

    #[tokio::test]
    async fn windows_list_surfaces_compositor_assembly_reason() {
        // 有根因的合成器空槽不得退化成通用文案（1002 语义不变，仅补根因与
        // 恢复动作）。
        let mut d = test_daemon().await;
        d.install_acceptance_compositor_unavailable(Some("org.gnome.Shell.Eval unavailable"));
        let resp = dispatch(&mut d, &req(method::WINDOWS_LIST, None)).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::BackendUnavailable as i32);
        assert!(
            err.message.contains("org.gnome.Shell.Eval unavailable"),
            "{}",
            err.message
        );
        assert!(
            err.message
                .contains("systemctl --user restart agent-shell-daemon"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn doctor_and_windows_list_share_admission_rejection_reason() {
        // C-031 / C-034：版本准入拒绝是装配前置错误；doctor 与命令路径共享
        // 同一合成器判定与拒绝原因，不得一为「不支持」一为协议/空成功。
        let reason = "DE not supported: DDE Wayland 版本不受支持或无法确认: \
                      VERSION_ID=20 不匹配 25（来源 /etc/os-release）";
        let mut d = test_daemon().await;
        d.install_acceptance_compositor_unavailable(Some(reason));
        let resp = dispatch(&mut d, &req(method::DOCTOR, None)).await;
        let r: DoctorResult =
            serde_json::from_value(resp.result.expect("doctor ok")).expect("DoctorResult");
        let detail = r
            .lines
            .iter()
            .find(|line| line.starts_with("    装配失败"))
            .expect("assembly failure detail line");
        assert!(
            detail.contains("DDE Wayland 版本不受支持或无法确认"),
            "got: {detail}"
        );
        assert!(detail.contains("VERSION_ID=20 不匹配 25"), "got: {detail}");
        assert!(
            detail.contains("systemctl --user restart agent-shell-daemon"),
            "recovery action missing: {detail}"
        );

        let resp = dispatch(&mut d, &req(method::WINDOWS_LIST, None)).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::BackendUnavailable as i32);
        assert!(
            err.message.contains("DDE Wayland 版本不受支持或无法确认"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("VERSION_ID=20 不匹配 25"),
            "{}",
            err.message
        );
        assert!(
            err.message
                .contains("systemctl --user restart agent-shell-daemon"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn screenshot_negative_area_rejected_gracefully() {
        // 审查项 #1 回归锚定：负坐标走 RPC error 而非 panic。
        // （无 DISPLAY 环境 → BackendUnavailable 先于裁剪；两条路径都必须是 error。）
        let mut d = test_daemon().await;
        let params = json!({
            "area": [-5, -3, 100, 100],
            "output_path": "/tmp/never-written.ppm",
        });
        let resp = dispatch(&mut d, &req(method::SCREENSHOT_CAPTURE, Some(params))).await;
        assert!(resp.error.is_some(), "must not succeed or panic without X");
    }

    #[tokio::test]
    async fn screenshot_backend_unavailable_audits_allow_result_false() {
        // 门禁 allow（screenshot.capture=L2 自动放行）但
        // handler 失败时，执行结果审计必须落 result=false，绝不能再出现
        // allow+result=true 的失真实记录。`d.capture = None` 在连接后确定性
        // 触发 BackendUnavailable，不依赖宿主是否可达 portal/X11 后端。
        let mut d = test_daemon().await;
        // 隔离 ambient config：独立审计路径 + 默认权限（`"*"` 自动放行 L2）。
        let audit_path = d.sandbox().state_dir().join("audit-screenshot.jsonl");
        let mut cfg = AgentShellConfig::default();
        cfg.security.audit_log_path = Some(audit_path.to_string_lossy().into_owned());
        d.security = SecurityManager::with_config(cfg);
        d.capture = None;

        let resp = dispatch(
            &mut d,
            &req(
                method::SCREENSHOT_CAPTURE,
                Some(json!({"output_path": "/tmp/tsi2659-never-written.ppm"})),
            ),
        )
        .await;
        assert!(resp.error.is_some(), "must fail without capture backend");

        let entries = d.security.audit.query("", "screenshot.capture", "", None);
        assert!(!entries.is_empty(), "audit must record the allow decision");
        let allow_entries: Vec<_> = entries.iter().filter(|e| e.decision == "allow").collect();
        assert_eq!(
            allow_entries.len(),
            2,
            "gate allow + execution outcome: {entries:?}"
        );
        assert!(
            allow_entries.iter().all(|e| !e.result),
            "backend-unavailable allow must have result=false: {entries:?}"
        );
    }

    #[tokio::test]
    async fn security_audit_filters_by_result() {
        // `security.audit` 新增 `result` 过滤键——同一 allow 操作
        // 现在双记录（门禁 false + 执行结果），按执行态区分只读已执行/未执行。
        let mut d = test_daemon().await;
        let audit_path = d.sandbox().state_dir().join("audit-result.jsonl");
        let mut cfg = AgentShellConfig::default();
        cfg.security.audit_log_path = Some(audit_path.to_string_lossy().into_owned());
        d.security = SecurityManager::with_config(cfg);
        d.security.audit.log("agent-a", "op.x", "allow", false);
        d.security.audit.log("agent-a", "op.x", "allow", true);
        d.security.audit.log("agent-b", "op.x", "deny", false);

        let executed = security_audit(
            &mut d,
            &req(method::SECURITY_AUDIT, Some(json!({ "result": true }))),
        )
        .await
        .expect("audit query must succeed");
        let entries = executed["entries"].as_array().expect("entries array");
        assert!(!entries.is_empty(), "must find executed entries");
        assert!(
            entries.iter().all(|e| e["result"].as_bool() == Some(true)),
            "result=true filter must return only executed: {entries:?}"
        );

        let failed = security_audit(
            &mut d,
            &req(method::SECURITY_AUDIT, Some(json!({ "result": false }))),
        )
        .await
        .expect("audit query must succeed");
        let entries = failed["entries"].as_array().expect("entries array");
        assert_eq!(
            entries.len(),
            2,
            "gate allow(false) + deny(false) both match result=false: {entries:?}"
        );
        assert!(entries.iter().all(|e| e["result"].as_bool() == Some(false)));
    }

    #[tokio::test]
    async fn security_status_reports_operation_decision_without_side_effects() {
        // 判定查询与门禁同源：同一张级别表 + 同一个纯判定函数；查询本身不写审计。
        let mut d = test_daemon().await;

        let plain = security_status(&mut d, &req(method::SECURITY_STATUS, None))
            .await
            .expect("status without operation");
        assert!(
            plain.get("check").is_none(),
            "无 operation 时不返回 check：{plain}"
        );

        // 显式 null 与键缺失同义：MCP 投射层把「未提供」物化为 null。
        let absent = security_status(
            &mut d,
            &req(method::SECURITY_STATUS, Some(json!({"operation": null}))),
        )
        .await
        .expect("status with explicit null operation");
        assert_eq!(absent, plain, "显式 null 与键缺失必须返回同一份策略真值");

        // 默认配置（默认确认级别 L3 → 未白名单调用方自动放行 L0..L2）。
        let allowed = security_status(
            &mut d,
            &req(
                method::SECURITY_STATUS,
                Some(json!({"operation": "windows.list"})),
            ),
        )
        .await
        .expect("allow check");
        assert_eq!(allowed["check"]["decision"], "allow");
        assert_eq!(allowed["check"]["level"], "L0");
        assert_eq!(allowed["check"]["operation"], "windows.list");

        let confirm = security_status(
            &mut d,
            &req(
                method::SECURITY_STATUS,
                Some(json!({"operation": "mount.mount"})),
            ),
        )
        .await
        .expect("confirm check");
        assert_eq!(confirm["check"]["decision"], "confirm");
        assert_eq!(confirm["check"]["level"], "L4");
        assert_eq!(confirm["check"]["confirm_mode"], "always");

        // 黑名单优先于级别判定 → deny。
        d.security
            .write_config()
            .permissions
            .deny
            .insert("screenshot.*".into(), true);
        let denied = security_status(
            &mut d,
            &req(
                method::SECURITY_STATUS,
                Some(json!({"operation": "screenshot.capture"})),
            ),
        )
        .await
        .expect("deny check");
        assert_eq!(denied["check"]["decision"], "deny");
        assert!(
            denied["check"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("denied by policy")),
            "deny must carry the policy reason: {denied}"
        );

        // windows.op 的细分操作名按同一张表判定。
        let focus = security_status(
            &mut d,
            &req(
                method::SECURITY_STATUS,
                Some(json!({"operation": "windows.focus"})),
            ),
        )
        .await
        .expect("window op check");
        assert_eq!(focus["check"]["level"], "L1");

        // 未登记操作名与坏类型 → 非法参数（不对未知操作给猜测性判定）。
        let err = security_status(
            &mut d,
            &req(method::SECURITY_STATUS, Some(json!({"operation": "nope"}))),
        )
        .await
        .expect_err("unknown operation");
        assert_eq!(err.0, RpcErrorCode::InvalidParams);
        let err = security_status(
            &mut d,
            &req(method::SECURITY_STATUS, Some(json!({"operation": 3}))),
        )
        .await
        .expect_err("non-string operation");
        assert_eq!(err.0, RpcErrorCode::InvalidParams);

        // 纯查询不产生审计记录：查询前后条数不变，且不含被查操作名。
        let before = d.security.audit.read_all().len();
        let _ = security_status(
            &mut d,
            &req(
                method::SECURITY_STATUS,
                Some(json!({"operation": "windows.list"})),
            ),
        )
        .await
        .expect("status check");
        let entries = d.security.audit.read_all();
        assert_eq!(
            entries.len(),
            before,
            "status check must not append audit entries"
        );
        let audit = serde_json::to_string(&entries).unwrap_or_default();
        assert!(
            !audit.contains("windows.list") && !audit.contains("mount.mount"),
            "status check must not write audit entries: {audit}"
        );
    }

    #[tokio::test]
    async fn windows_list_rejects_non_string_workspace() {
        // 工作区过滤入参在参数解析层校验：headless（无合成器）也先报 InvalidParams。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(method::WINDOWS_LIST, Some(json!({"workspace": 3}))),
        )
        .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::InvalidParams as i32);
        assert!(err.message.contains("params.workspace"), "{}", err.message);
    }

    #[test]
    fn workspace_matches_filters_by_native_id() {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId};
        let mut w = win("0x1", "Term", "konsole");
        assert!(workspace_matches(&w, None), "无过滤时全部命中");
        assert!(
            !workspace_matches(&w, Some("1")),
            "无工作区归属的窗口在给定过滤时不得命中"
        );
        w.workspace_id = Some(WorkspaceId {
            native_id: "1".into(),
            de_type: DesktopEnvironment::KDE,
        });
        assert!(workspace_matches(&w, Some("1")));
        assert!(!workspace_matches(&w, Some("2")));
    }

    #[tokio::test]
    async fn a11y_query_non_string_role_name_is_invalid_params() {
        // 类型校验先于后端可用性判定，
        // headless（无 AT-SPI bus）环境也须返回 InvalidParams。
        let mut d = test_daemon().await;
        for params in [json!({"role": 123}), json!({"name": true})] {
            let resp = dispatch(&mut d, &req(method::A11Y_QUERY, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn a11y_query_null_is_treated_as_absent() {
        // `null` 与缺省等价：单条件仍有效，绝不可判 InvalidParams。
        // 有 AT-SPI bus 时返回结果（含 count），headless 时退化
        // BackendUnavailable——两条路径都证明 null 未触发类型/缺参误拒。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::A11Y_QUERY,
                Some(json!({"role": "pushButton", "name": null})),
            ),
        )
        .await;
        match resp.error {
            Some(err) => {
                assert_ne!(
                    err.code,
                    RpcErrorCode::InvalidParams as i32,
                    "null must not be InvalidParams"
                );
                // headless → BackendUnavailable；AT-SPI 探测成功但定位阶段
                // bus 掉线 → BackendError。两条后端路径都证明 null 未误拒。
            }
            None => {
                let v = resp.result.expect("query ok");
                assert!(v.get("count").is_some(), "result must carry count: {v}");
            }
        }
    }

    #[tokio::test]
    async fn a11y_query_all_flag_bypasses_empty_filter_gate() {
        // `all=true` 是通配查询，不应命中 "requires role and/or
        // name" 的 InvalidParams gate；headless 环境应进入 locator 路径并
        // 返回 BackendUnavailable（非 InvalidParams）。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::A11Y_QUERY, Some(json!({"all": true})))).await;
        match resp.error {
            Some(err) => assert_ne!(
                err.code,
                RpcErrorCode::InvalidParams as i32,
                "all=true must bypass the empty-filter gate"
            ),
            None => {
                let v = resp.result.expect("query ok");
                assert!(v.get("count").is_some(), "result must carry count: {v}");
            }
        }
    }

    #[tokio::test]
    async fn a11y_query_non_bool_all_is_invalid_params() {
        // `all` 非 bool 是类型错误，独立校验分支先行于 gate/后端判定。
        let mut d = test_daemon().await;
        for params in [json!({"all": "yes"}), json!({"all": 1})] {
            let resp = dispatch(&mut d, &req(method::A11Y_QUERY, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn a11y_query_all_with_role_name_is_not_invalid_params() {
        // all=true 不再覆盖 role/name——同时提供时仍是合法请求，
        // headless 环境应进入 locator 路径返回 BackendUnavailable（非
        // InvalidParams）；role/name 过滤由 locator 层单测锚定。
        let mut d = test_daemon().await;
        for params in [
            json!({"all": true, "role": "pushButton"}),
            json!({"all": true, "name": "OK"}),
        ] {
            let resp = dispatch(&mut d, &req(method::A11Y_QUERY, Some(params))).await;
            match resp.error {
                Some(err) => assert_ne!(
                    err.code,
                    RpcErrorCode::InvalidParams as i32,
                    "all=true with role/name must not be InvalidParams"
                ),
                None => {
                    let v = resp.result.expect("query ok");
                    assert!(v.get("count").is_some(), "result must carry count: {v}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a11y_action_non_string_path_is_invalid_params() {
        // 参数校验先于后端可用性判定：headless（无 AT-SPI bus）环境也须
        // 返回 InvalidParams，与 a11y.query 的类型校验约定一致。
        let mut d = test_daemon().await;
        for params in [json!({"path": 42}), json!({"path": null}), json!({})] {
            let resp = dispatch(&mut d, &req(method::A11Y_ACTION, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32,
                "bad path payload must be InvalidParams"
            );
        }
    }

    #[tokio::test]
    async fn a11y_action_empty_path_is_invalid_params() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::A11Y_ACTION, Some(json!({"path": ""})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32,
            "empty path must be InvalidParams"
        );
    }

    #[tokio::test]
    async fn a11y_action_valid_path_passes_validation() {
        // 合法 path 通过校验后进入后端判定：headless 无 a11y 组件 →
        // BackendUnavailable；a11y 可达但树查询失败 → BackendError/NotFound。
        // 关键断言：合法载荷绝不可判 InvalidParams（校验未误拒）。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::A11Y_ACTION,
                Some(json!({"path": "/org/a11y/atspi/accessible/42"})),
            ),
        )
        .await;
        match resp.error {
            Some(err) => assert_ne!(
                err.code,
                RpcErrorCode::InvalidParams as i32,
                "valid path must not be InvalidParams"
            ),
            None => {
                let v = resp.result.expect("action ok");
                assert_eq!(v.get("ok").and_then(|v| v.as_bool()), Some(true));
            }
        }
    }

    /// 假 a11y 组件：断言 `a11y.action` 的「定位 → 动作」成功派发链路
    /// （建议项 4），无需真实 AT-SPI bus。
    struct FakeA11y {
        clicked: Mutex<Vec<(String, String)>>, // (bus_name, path)
    }

    #[async_trait]
    impl A11yOps for FakeA11y {
        async fn locate(
            &self,
            _target: &SemanticTarget,
        ) -> agent_shell_core::error::Result<Vec<ElementNode>> {
            Ok(vec![])
        }

        async fn locate_by_path(
            &self,
            bus: Option<&str>,
            path: &str,
        ) -> agent_shell_core::error::Result<ElementNode> {
            Ok(ElementNode {
                bus_name: bus.unwrap_or(":1.test").to_string(),
                path: path.to_string(),
                name: "probe-button".into(),
                role: AtspiRole {
                    code: 43,
                    name: "push button".into(),
                },
                states: AtspiState(0),
            })
        }

        async fn click(
            &self,
            element: &ElementNode,
            _pointer: &dyn agent_shell_a11y::PointerInput,
        ) -> agent_shell_core::error::Result<()> {
            self.clicked
                .lock()
                .push((element.bus_name.clone(), element.path.clone()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn a11y_action_requires_confirmation_when_whitelist_below_l1() {
        // a11y.action 是副作用接口（Action.DoAction），L1；`"*"` 白名单只有
        // L0 时必须确认——证明 A11Y_ACTION 已注册进 OPS 门禁表（阻塞项 2）。
        let mut d = test_daemon().await;
        d.security
            .write_config()
            .permissions
            .allow
            .insert("*".into(), vec![PermissionLevel::L0]);
        let resp = dispatch(
            &mut d,
            &req(method::A11Y_ACTION, Some(json!({"path": "/p"}))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn a11y_action_dispatches_locate_then_click() {
        // 建议项 4：注入 fake a11y 组件，断言定位 → 动作成功派发（而非仅在
        // headless 下断言「非 InvalidParams」）。
        let mut d = test_daemon().await;
        let fake = std::sync::Arc::new(FakeA11y {
            clicked: Mutex::new(Vec::new()),
        });
        d.a11y = Some(fake.clone() as std::sync::Arc<dyn A11yOps>);
        let resp = dispatch(
            &mut d,
            &req(
                method::A11Y_ACTION,
                Some(json!({"path": "/btn", "bus": ":1.test"})),
            ),
        )
        .await;
        let v = resp.result.expect("action ok");
        assert_eq!(v.get("ok").and_then(|v| v.as_bool()), Some(true));
        let clicks = fake.clicked.lock();
        assert_eq!(
            clicks.as_slice(),
            &[(":1.test".to_string(), "/btn".to_string())],
            "click must be dispatched with (bus, path) tuple"
        );
    }

    /// 不回话的 a11y 组件：`locate` 进入后登记一次，然后永不返回。
    struct HangingA11y {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl A11yOps for HangingA11y {
        async fn locate(
            &self,
            _target: &SemanticTarget,
        ) -> agent_shell_core::error::Result<Vec<ElementNode>> {
            if let Some(tx) = self.entered.lock().take() {
                let _ = tx.send(());
            }
            std::future::pending::<()>().await;
            Ok(vec![])
        }

        async fn locate_by_path(
            &self,
            _bus: Option<&str>,
            _path: &str,
        ) -> agent_shell_core::error::Result<ElementNode> {
            Err(AgentShellError::NotImplemented("hanging a11y".into()))
        }

        async fn click(
            &self,
            _element: &ElementNode,
            _pointer: &dyn agent_shell_a11y::PointerInput,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a11y_query_fails_within_budget_when_a_node_never_answers() {
        // 不回话节点必须在自身命令预算内以错误回包：CLI 5s 放弃后 daemon 的
        // 查询 future 继续执行是本缺陷的现场。
        let mut d = test_daemon().await;
        d.a11y_query_budget = Duration::from_millis(60);
        let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel();
        d.a11y = Some(std::sync::Arc::new(HangingA11y {
            entered: Mutex::new(Some(entered_tx)),
        }) as std::sync::Arc<dyn A11yOps>);
        let started = std::time::Instant::now();
        let resp = dispatch(
            &mut d,
            &req(method::A11Y_QUERY, Some(json!({"role": "pushButton"}))),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            matches!(entered_rx.try_recv(), Ok(())),
            "the hanging traversal must actually run"
        );
        let err = resp
            .error
            .expect("a hung traversal must be an error response");
        assert_eq!(err.code, RpcErrorCode::BackendError as i32);
        assert!(
            err.message.contains("did not complete within"),
            "budget error must name the budget: {}",
            err.message
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "query must fail on its own budget, not the caller's 5s: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn events_subscribe_returns_subscriber_id() {
        let (daemon, _sandbox) = test_daemon().await.into_parts();
        let mut d = daemon.with_compositor_none();
        let resp = dispatch(&mut d, &req(method::EVENTS_SUBSCRIBE, None)).await;
        let v = resp.result.expect("subscribe ok");
        let id = v.get("subscriber_id").and_then(|v| v.as_str()).expect("id");
        Uuid::parse_str(id).expect("valid uuid");
        assert_eq!(d.subscriptions.len(), 1);
        assert_eq!(d.hub.subscriber_count(), 1);
    }

    #[tokio::test]
    async fn events_subscribe_unknown_filter_is_invalid_params() {
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(method::EVENTS_SUBSCRIBE, Some(json!({"filter": "bogus"}))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }

    #[test]
    fn parse_event_filter_accepts_event_enum_names() {
        // 事件枚举名与类别名均可；枚举名只命中该事件（单点掩码），
        // 不退化为所属类别的整类过滤。
        let f = parse_event_filter(&req(
            method::EVENTS_SUBSCRIBE,
            Some(json!({"filter": "WindowOpened,WorkspaceChanged"})),
        ))
        .expect("event enum names accepted");

        let now = std::time::Instant::now();
        let opened = event::DesktopEvent::WindowOpened {
            info: win("1", "t", "a"),
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        };
        let focused = event::DesktopEvent::WindowFocused {
            info: win("1", "t", "a"),
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        };
        let workspace_changed = event::DesktopEvent::WorkspaceChanged {
            info: agent_shell_core::types::WorkspaceInfo {
                id: agent_shell_core::types::WorkspaceId {
                    native_id: "1".into(),
                    de_type: agent_shell_core::types::DesktopEnvironment::KDE,
                },
                name: "1".into(),
                number: 1,
                is_active: true,
                monitor_ids: vec![],
                window_ids: vec![],
            },
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        };
        assert!(f.matches(&opened));
        assert!(
            !f.matches(&focused),
            "WindowOpened filter must not match WindowFocused"
        );
        assert!(f.matches(&workspace_changed));

        // 已废弃旧名（WindowAdded）与乱码均拒绝，错误文案列出可用值
        let (code, msg) = parse_event_filter(&req(
            method::EVENTS_SUBSCRIBE,
            Some(json!({"filter": "WindowAdded"})),
        ))
        .unwrap_err();
        assert_eq!(code, RpcErrorCode::InvalidParams);
        assert!(
            msg.contains("WindowOpened"),
            "error must list valid values, got: {msg}"
        );
    }

    #[tokio::test]
    async fn events_unsubscribe_invalid_id_is_invalid_params() {
        let mut d = test_daemon().await;
        for params in [json!({}), json!({"subscriber_id": "not-a-uuid"})] {
            let resp = dispatch(&mut d, &req(method::EVENTS_UNSUBSCRIBE, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn events_unsubscribe_is_idempotent() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::EVENTS_UNSUBSCRIBE, None)).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
        // 有效但未知的 uuid：幂等成功。
        let uuid = Uuid::new_v4().to_string();
        let resp = dispatch(
            &mut d,
            &req(
                method::EVENTS_UNSUBSCRIBE,
                Some(json!({"subscriber_id": uuid})),
            ),
        )
        .await;
        let v = resp.result.expect("unsubscribe ok");
        assert_eq!(v.get("unsubscribed").and_then(|v| v.as_bool()), Some(true));
    }

    #[tokio::test]
    async fn events_replay_returns_ring_contents() {
        // events --replay 数据源：push 一个真实 DesktopEvent 后 count=1。
        let mut d = test_daemon().await;
        d.ring.push(event::DesktopEvent::WindowClosed {
            id: test_window_id(),
            source: event::EventSource::KWinWayland,
            occurred_at: std::time::Instant::now(),
        });
        let resp = dispatch(&mut d, &req(method::EVENTS_REPLAY, None)).await;
        let v = resp.result.expect("replay ok");
        let count = v.get("count").and_then(|v| v.as_u64()).expect("count");
        assert_eq!(count, 1);
        let events = v.get("events").and_then(|v| v.as_array()).expect("events");
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn events_replay_honors_filter() {
        // 阻塞 3 回归锚定：`filter` 参数必须被 events_replay 应用，
        // 未匹配类别（含 Noop）被过滤。
        let mut d = test_daemon().await;
        d.ring.push(event::DesktopEvent::WindowClosed {
            id: test_window_id(),
            source: event::EventSource::KWinWayland,
            occurred_at: std::time::Instant::now(),
        });
        d.ring.push(event::DesktopEvent::Noop);

        let resp = dispatch(
            &mut d,
            &req(method::EVENTS_REPLAY, Some(json!({"filter": "window"}))),
        )
        .await;
        let v = resp.result.expect("replay ok");
        assert_eq!(v.get("count").and_then(|v| v.as_u64()), Some(1));

        let resp = dispatch(
            &mut d,
            &req(method::EVENTS_REPLAY, Some(json!({"filter": "input"}))),
        )
        .await;
        let v = resp.result.expect("replay ok");
        assert_eq!(v.get("count").and_then(|v| v.as_u64()), Some(0));
    }

    #[tokio::test]
    async fn events_replay_filters_by_event_enum_name() {
        // 枚举名必须落到单点：同一批窗口事件里，只回放 WindowOpened，
        // 不退化为整个 window 类别（WindowClosed/WindowFocused 不得出现）。
        let mut d = test_daemon().await;
        let now = std::time::Instant::now();
        d.ring.push(event::DesktopEvent::WindowOpened {
            info: win("1", "t", "a"),
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        });
        d.ring.push(event::DesktopEvent::WindowClosed {
            id: test_window_id(),
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        });
        d.ring.push(event::DesktopEvent::WindowFocused {
            info: win("1", "t", "a"),
            source: event::EventSource::KWinWayland,
            occurred_at: now,
        });

        let resp = dispatch(
            &mut d,
            &req(
                method::EVENTS_REPLAY,
                Some(json!({"filter": "WindowOpened"})),
            ),
        )
        .await;
        let v = resp.result.expect("replay ok");
        assert_eq!(v.get("count").and_then(|v| v.as_u64()), Some(1));
        let events = v.get("events").and_then(|v| v.as_array()).expect("events");
        assert!(
            events[0].get("WindowOpened").is_some(),
            "only WindowOpened may be replayed, got {events:?}"
        );
    }

    fn test_window_id() -> agent_shell_core::types::WindowId {
        agent_shell_core::types::WindowId {
            native_id: "test-1".into(),
            de_type: agent_shell_core::types::DesktopEnvironment::KDE,
        }
    }

    #[tokio::test]
    async fn deny_short_circuits_before_handler() {
        let mut d = test_daemon().await;
        d.security
            .write_config()
            .permissions
            .deny
            .insert("input.send".into(), true);
        let resp = dispatch(&mut d, &req(method::INPUT_SEND, Some(json!({})))).await;
        assert_eq!(resp.error.expect("error").code, RpcErrorCode::Denied as i32);
    }

    #[tokio::test]
    async fn above_level_without_whitelist_returns_confirmation_required() {
        // 默认配置：`"*"` 无白名单 → service.control（L3）需确认。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::SERVICE_CONTROL, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn daemon_reload_default_config_returns_confirmation_required() {
        // daemon.reload（L3）与 service.control 同级：默认配置需确认，
        // 在 handler 之前短路——不触碰 rootd。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::DAEMON_RELOAD, None)).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn service_control_extended_actions_reach_rootd_degrade() {
        // L4 放行后进入 handler：enable/disable/reload 经参数提取到达 rootd
        // 连接。注入离线 rootd 连接器 → BackendUnavailable 降级，证明扩展
        // 动作的前置链路（参数解析 + 门禁放行）完整；rootd Ok 分支需实机。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        for action in ["enable", "disable", "reload"] {
            let resp = dispatch(
                &mut d,
                &req(
                    method::SERVICE_CONTROL,
                    Some(json!({ "action": action, "unit": "nginx.service" })),
                ),
            )
            .await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::BackendUnavailable as i32,
                "action {action}"
            );
        }
    }

    #[tokio::test]
    async fn daemon_reload_reaches_rootd_degrade() {
        // L4 放行后进入 handler：daemon.reload 无参数直达 rootd 连接。
        // 注入离线 rootd 连接器 → BackendUnavailable 降级。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(&mut d, &req(method::DAEMON_RELOAD, None)).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }

    #[tokio::test]
    async fn process_kill_default_config_returns_confirmation_required() {
        // process.kill（L3）与 service.control 同级：默认配置需确认，
        // 在 handler 之前短路——不触碰 rootd。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::PROCESS_KILL,
                Some(json!({ "pid": 1234, "signal": 15 })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn process_kill_gate_pass_reaches_handler() {
        // L4 白名单放行后进入 handler：缺失 pid 必须报 InvalidParams
        //（证明门禁放行且 handler 已执行，而非 Denied 短路）。
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        for params in [json!({}), json!({ "signal": 15 }), json!({ "pid": 1234 })] {
            let resp = dispatch(&mut d, &req(method::PROCESS_KILL, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn process_kill_rejects_pid_out_of_i32_range() {
        // L4 放行后进入 handler：`pid > i32::MAX` 与回绕值（2³²+1234 → 1234）
        // 必须在 daemon 侧拒绝，否则 rootd 只见截断后的合法正数、对无关进程发信号。
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let wrap = (1i64 << 32) + 1234;
        for params in [
            json!({ "pid": (i32::MAX as i64) + 1, "signal": 15 }),
            json!({ "pid": wrap, "signal": 15 }),
            json!({ "pid": 1234, "signal": (i32::MAX as i64) + 1 }),
            json!({ "pid": 1234, "signal": wrap }),
        ] {
            let resp = dispatch(&mut d, &req(method::PROCESS_KILL, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn allow_passes_gate_and_reaches_handler() {
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        // gate 已过、handler 已执行：bad payload 返回 InvalidParams（而非 Denied）。
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({ "kind": "key", "payload": {} })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }

    #[tokio::test]
    async fn screenshot_capture_requires_confirmation_when_whitelist_below_l2() {
        // F1：截图含屏幕内容，L2；`"*"` 白名单只有 L1 时必须确认（L0 只读
        // 不会触发确认，故该断言同时证明截图不再是 L0 只读映射）。
        let mut d = test_daemon().await;
        d.security
            .write_config()
            .permissions
            .allow
            .insert("*".into(), vec![PermissionLevel::L1]);
        let resp = dispatch(&mut d, &req(method::SCREENSHOT_CAPTURE, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn window_restore_op_is_gated_above_whitelist_level() {
        // 漏配 operation_for 的 op 会绕过权限 gate 直达后端；L0 白名单下
        // 仍返回确认态，证明 windows.restore 与 minimize 同级受管。
        let mut d = test_daemon().await;
        d.security
            .write_config()
            .permissions
            .allow
            .insert("*".into(), vec![PermissionLevel::L0]);
        let resp = dispatch(
            &mut d,
            &req(
                method::WINDOW_OP,
                Some(json!({ "op": "restore", "target": "{uuid}" })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn grant_revoked_for_named_agent() {
        // F2：具名 caller 不可自我提权——grant/revoke 必须经 `"*"`。
        let mut d = test_daemon().await;
        d.caller_id = "agent-x".into();
        let resp = dispatch(
            &mut d,
            &req(
                method::SECURITY_GRANT,
                Some(json!({"agent_id": "agent-x", "level": "L4"})),
            ),
        )
        .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::Denied as i32);
        assert!(!d
            .security
            .read_config()
            .permissions
            .allow
            .contains_key("agent-x"));
    }

    #[tokio::test]
    async fn management_deny_is_audited() {
        // 具名 caller 越权调用 security.grant/revoke 被拒后，
        // 审计必须至少 1 行 deny（此前管理面拒绝完全无痕）。
        let mut d = test_daemon().await;
        d.caller_id = "agent-x".into();
        let audit_path = d.sandbox().state_dir().join("audit-management.jsonl");
        let mut cfg = AgentShellConfig::default();
        cfg.security.audit_log_path = Some(audit_path.to_string_lossy().into_owned());
        d.security = SecurityManager::with_config(cfg);
        for m in [method::SECURITY_GRANT, method::SECURITY_REVOKE] {
            let resp = dispatch(
                &mut d,
                &req(m, Some(json!({"agent_id": "agent-x", "level": "L4"}))),
            )
            .await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::Denied as i32,
                "{m}"
            );
        }
        let denies = d.security.audit.query("", "", "deny", None);
        assert!(!denies.is_empty(), "audit must record deny entries");
        assert!(denies.iter().all(|e| e.agent_id == "agent-x" && !e.result));
    }

    #[tokio::test]
    async fn grant_allowed_for_local_caller() {
        // F2 反例：`"*"`（本地 CLI/MCP，未注入 agent id）通过门禁、可达 handler。
        // 非法 level 由 handler 报 InvalidParams——合法 grant 会写盘污染真实配置，
        // 故用 InvalidParams 断言门禁放行；成功 grant 路径由 core security 测试覆盖。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::SECURITY_GRANT,
                Some(json!({"agent_id": "agent-x", "level": "INVALID"})),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }
    #[tokio::test]
    async fn hostname_set_default_config_returns_confirmation_required() {
        // hostname.set（L3）与 service.control/process.kill 同级：
        // 默认配置需确认，在 handler 之前短路——不触碰 rootd。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::HOSTNAME_SET,
                Some(json!({ "hostname": "workstation-01" })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn job_status_missing_job_id_is_invalid_params() {
        // headless 环境：job_id 缺省先于 rootd 可用性判定报 InvalidParams。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::JOB_STATUS, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }

    #[tokio::test]
    async fn mount_requires_confirmation_without_whitelist() {
        // 默认配置无白名单 → mount（L4）需确认，且在 handler 之前短路
        // （rootd 未安装时不会走到 BackendUnavailable）。
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::MOUNT, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn hostname_set_gate_pass_reaches_handler() {
        // L4 白名单放行后进入 handler：缺失/非字符串 hostname 必须报
        // InvalidParams（证明门禁放行且 handler 已执行，而非 Denied 短路）。
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        for params in [
            json!({}),
            json!({ "hostname": 123 }),
            json!({ "name": "workstation-01" }),
        ] {
            let resp = dispatch(&mut d, &req(method::HOSTNAME_SET, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn mount_validates_params_after_gate_passes() {
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(&mut d, &req(method::MOUNT, Some(json!({})))).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::InvalidParams as i32);
        assert_eq!(err.message, "missing device");
    }

    #[tokio::test]
    async fn hostname_set_valid_params_reaches_rootd_degrade() {
        // L4 放行后进入 handler：合法 hostname 通过参数提取，到达 rootd
        // 连接。注入离线 rootd 连接器 → BackendUnavailable 降级，证明成功
        // 路径的前置链路（参数解析 + 门禁放行）完整；rootd Ok 分支需实机。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(
            &mut d,
            &req(
                method::HOSTNAME_SET,
                Some(json!({ "hostname": "workstation-01" })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }

    #[tokio::test]
    async fn unmount_validates_target_after_gate_passes() {
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(&mut d, &req(method::UNMOUNT, Some(json!({})))).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::InvalidParams as i32);
        assert_eq!(err.message, "missing target");
    }

    #[test]
    fn mount_options_rejects_non_array_and_non_string() {
        assert_eq!(
            parse_mount_options(&json!("rw")).unwrap_err().0,
            RpcErrorCode::InvalidParams
        );
        assert_eq!(
            parse_mount_options(&json!([1, 2])).unwrap_err().0,
            RpcErrorCode::InvalidParams
        );
        assert_eq!(
            parse_mount_options(&json!(["rw", "noatime"])).unwrap(),
            vec!["rw".to_string(), "noatime".to_string()]
        );
    }

    #[tokio::test]
    async fn job_status_requires_params() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::JOB_STATUS, None)).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }
    #[tokio::test]
    async fn package_install_default_config_returns_confirmation_required() {
        // package.install（L3）与 service.control/process.kill 同级：
        // 默认配置需确认，在 handler 之前短路——不触碰 rootd。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::PACKAGE_INSTALL,
                Some(json!({ "packages": ["nginx"] })),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }

    #[tokio::test]
    async fn package_install_bad_params_after_gate_pass_is_invalid_params() {
        // L4 白名单放行后进入 handler：缺失/非数组/非字符串元素必须报
        // InvalidParams（证明门禁放行且 handler 已执行，而非 Denied 短路）。
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        for params in [
            json!({}),
            json!({ "packages": 5 }),
            json!({ "packages": [1] }),
            json!({ "packages": ["ok", 2] }),
        ] {
            let resp = dispatch(&mut d, &req(method::PACKAGE_INSTALL, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn package_refresh_gate_pass_reaches_rootd_degrade() {
        // L4 放行后进入 handler：无参数，到达 rootd 连接。注入离线 rootd
        // 连接器 → BackendUnavailable 降级，证明成功路径前置链路（门禁
        // 放行 + handler 执行）完整；rootd Ok 分支需实机。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(&mut d, &req(method::PACKAGE_REFRESH, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }

    #[test]
    fn json_to_zvariant_maps_scalars() {
        assert!(matches!(
            json_to_zvariant(&json!("hello")),
            Some(zbus::zvariant::Value::Str(_))
        ));
        assert!(matches!(
            json_to_zvariant(&json!(true)),
            Some(zbus::zvariant::Value::Bool(true))
        ));
        assert!(matches!(
            json_to_zvariant(&json!(u64::MAX)),
            Some(zbus::zvariant::Value::U64(u)) if u == u64::MAX
        ));
        assert!(matches!(
            json_to_zvariant(&json!(1.5)),
            Some(zbus::zvariant::Value::F64(f)) if (f - 1.5).abs() < f64::EPSILON
        ));
    }
    #[test]
    fn json_to_zvariant_rejects_non_scalars() {
        assert!(json_to_zvariant(&json!(null)).is_none());
        assert!(json_to_zvariant(&json!([1, 2])).is_none());
        assert!(json_to_zvariant(&json!({"a": 1})).is_none());
    }
    #[test]
    fn auth_failed_maps_to_authentication_required() {
        let name =
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.AuthFailed").unwrap();
        let msg = zbus::Message::method_call("/org/agentshell/Rootd", "SysctlGet")
            .unwrap()
            .build(&())
            .unwrap();
        let (code, message) = map_rootd_error(
            "com.agentshell.sysctl.get",
            zbus::Error::MethodError(name, Some("polkit denied".into()), msg),
        );
        assert_eq!(code, RpcErrorCode::AuthenticationRequired);
        assert_eq!(
            message,
            "authentication required: com.agentshell.sysctl.get"
        );
    }
    #[test]
    fn non_auth_error_stays_backend_error() {
        let (code, message) = map_rootd_error(
            "com.agentshell.sysctl.get",
            zbus::Error::Failure("boom".into()),
        );
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(message.starts_with("rootd: "), "{message}");
    }
    #[tokio::test]
    async fn sysctl_get_missing_key_returns_invalid_params() {
        let mut d = test_daemon().await;
        let resp = dispatch(&mut d, &req(method::SYSCTL_GET, Some(json!({})))).await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }
    #[tokio::test]
    async fn sysctl_get_valid_key_without_rootd_returns_backend_unavailable() {
        // 合法 key 到达 rootd 连接：注入离线 rootd 连接器 →
        // BackendUnavailable 降级，证明无 rootd 时的降级路径在所有主机
        // 确定性可测（rootd 常驻主机不再误入非降级路径）。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        let resp = dispatch(
            &mut d,
            &req(method::SYSCTL_GET, Some(json!({"key": "kernel.hostname"}))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }
    #[tokio::test]
    async fn sysctl_set_above_level_requires_confirmation() {
        // SYSCTL_SET 是 L3；默认 `"*"` 无白名单 → 确认而非直达 handler。
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(
                method::SYSCTL_SET,
                Some(json!({"key": "net.ipv4.ip_forward", "value": "1"})),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::ConfirmationRequired as i32
        );
    }
    #[tokio::test]
    async fn sysctl_set_missing_value_returns_invalid_params() {
        // 授权 L4 绕过 gate → 到达 handler，缺 value 由 handler 报 InvalidParams。
        let mut d = test_daemon().await;
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(
            &mut d,
            &req(
                method::SYSCTL_SET,
                Some(json!({"key": "net.ipv4.ip_forward"})),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }
    #[tokio::test]
    async fn sysctl_set_valid_params_without_rootd_returns_backend_unavailable() {
        // L4 放行后进入 handler：合法 key/value 到达 rootd 连接。注入离线
        // rootd 连接器 → BackendUnavailable 降级，证明无 rootd 时的降级
        // 路径在所有主机确定性可测（rootd 常驻主机不再误入非降级路径）。
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);
        let resp = dispatch(
            &mut d,
            &req(
                method::SYSCTL_SET,
                Some(json!({"key": "net.ipv4.ip_forward", "value": "1"})),
            ),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }

    // ── 扩展系统服务（§21.27–§21.34）：fake 后端证明 stub 已接线到真实组件 ──

    use agent_shell_core::services::{
        DefaultAppResolution, FlatpakApp, KeyboardLayout, KeyboardLayouts, ShortcutBinding,
        SystemdTimer, TouchpadDevice, TouchpadStatus,
    };
    use agent_shell_core::types::KeyCombo;

    struct FakeMime {
        desktop_id: Option<String>,
        source: &'static str,
        last_mime: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl agent_shell_mime::MimeOps for FakeMime {
        async fn default_app(
            &self,
            mime: &str,
        ) -> agent_shell_core::error::Result<DefaultAppResolution> {
            self.last_mime.lock().push(mime.to_string());
            Ok(DefaultAppResolution {
                target: mime.to_string(),
                desktop_id: self.desktop_id.clone(),
                source: self.source.to_string(),
            })
        }

        async fn default_browser(&self) -> agent_shell_core::error::Result<DefaultAppResolution> {
            Ok(DefaultAppResolution {
                target: "web-browser".into(),
                desktop_id: self.desktop_id.clone(),
                source: self.source.to_string(),
            })
        }
    }

    struct FakeBluetooth {
        devices: Vec<AgentBtDevice>,
    }

    use agent_shell_core::services::BtDevice as AgentBtDevice;

    #[async_trait]
    impl agent_shell_bluetooth::BluetoothOps for FakeBluetooth {
        async fn list_devices(&self) -> agent_shell_core::error::Result<Vec<AgentBtDevice>> {
            Ok(self.devices.clone())
        }
    }

    struct FakeSoftware {
        apps: Vec<FlatpakApp>,
    }

    #[async_trait]
    impl agent_shell_software::SoftwareOps for FakeSoftware {
        async fn list_flatpaks(&self) -> agent_shell_core::error::Result<Vec<FlatpakApp>> {
            Ok(self.apps.clone())
        }
    }

    struct FakePeripherals {
        touchpad: TouchpadStatus,
        layouts: KeyboardLayouts,
    }

    #[async_trait]
    impl agent_shell_peripherals::PeripheralsOps for FakePeripherals {
        async fn touchpad_status(&self) -> agent_shell_core::error::Result<TouchpadStatus> {
            Ok(self.touchpad.clone())
        }

        async fn keyboard_layouts(&self) -> agent_shell_core::error::Result<KeyboardLayouts> {
            Ok(self.layouts.clone())
        }
    }

    struct FakeShortcut {
        calls: Mutex<Vec<(KeyCombo, String)>>,
        binding: ShortcutBinding,
    }

    #[async_trait]
    impl agent_shell_shortcut::ShortcutOps for FakeShortcut {
        async fn bind(
            &self,
            combo: &KeyCombo,
            action: &str,
        ) -> agent_shell_core::error::Result<ShortcutBinding> {
            self.calls.lock().push((combo.clone(), action.to_string()));
            Ok(self.binding.clone())
        }
    }

    struct FakeSystemd {
        timers: Vec<SystemdTimer>,
    }

    #[async_trait]
    impl agent_shell_core::component::DesktopComponent for FakeSystemd {
        fn name(&self) -> &'static str {
            "fake-systemd"
        }

        fn component_type(&self) -> agent_shell_core::component::ComponentType {
            agent_shell_core::component::ComponentType::InitSystem
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn health(&self) -> agent_shell_core::component::ComponentHealth {
            agent_shell_core::component::ComponentHealth::Healthy
        }
    }

    #[async_trait]
    impl SystemComponent for FakeSystemd {
        async fn daemon_reload(&self) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn list_units(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::services::SystemdUnit>> {
            Ok(Vec::new())
        }
        async fn list_timers(&self) -> agent_shell_core::error::Result<Vec<SystemdTimer>> {
            Ok(self.timers.clone())
        }
        async fn start_unit(&self, _name: &str) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn stop_unit(&self, _name: &str) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn enable_unit(&self, _name: &str) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn disable_unit(&self, _name: &str) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn unit_status(
            &self,
            _name: &str,
        ) -> agent_shell_core::error::Result<agent_shell_core::types::UnitStatus> {
            Ok(agent_shell_core::types::UnitStatus::Unknown)
        }
    }

    fn fake_mime(desktop_id: Option<&str>) -> std::sync::Arc<dyn agent_shell_mime::MimeOps> {
        std::sync::Arc::new(FakeMime {
            desktop_id: desktop_id.map(str::to_string),
            source: "fake",
            last_mime: Mutex::new(Vec::new()),
        })
    }

    fn sample_timer(name: &str) -> SystemdTimer {
        SystemdTimer {
            name: name.into(),
            next_elapse_real: Some("2026-09-28T00:00:00Z".into()),
            last_trigger_real: Some("2026-09-26T03:32:30Z".into()),
            unit_path: Some(format!("/usr/lib/systemd/system/{name}")),
            next_elapse_monotonic: Some(7_000),
            last_trigger_monotonic: Some(9_000),
            running: true,
        }
    }

    #[tokio::test]
    async fn mime_get_queries_backend_with_trimmed_type() {
        let mut d = test_daemon().await;
        let inner = std::sync::Arc::new(FakeMime {
            desktop_id: Some("firefox.desktop".into()),
            source: "fake",
            last_mime: Mutex::new(Vec::new()),
        });
        d.mime =
            Some(std::sync::Arc::clone(&inner) as std::sync::Arc<dyn agent_shell_mime::MimeOps>);
        let resp = dispatch(
            &mut d,
            &req(method::MIME_GET, Some(json!({"mime": "  text/html "}))),
        )
        .await;
        let value = resp.result.expect("ok");
        assert_eq!(value["default_app"], "firefox.desktop");
        assert_eq!(value["mime"], "text/html");
        assert_eq!(value["source"], "fake");
        // 空白已裁剪后再查后端，避免 `xdg-mime query default "  text/html "` 空手而归。
        assert_eq!(*inner.last_mime.lock(), vec!["text/html".to_string()]);
    }

    #[tokio::test]
    async fn mime_get_rejects_missing_type_before_backend_lookup() {
        let mut d = test_daemon().await;
        d.mime = Some(fake_mime(Some("firefox.desktop")));
        for params in [Some(json!({})), Some(json!({"mime": "   "})), None] {
            let resp = dispatch(&mut d, &req(method::MIME_GET, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn mime_default_browser_reports_unconfigured_as_null() {
        // 未配置默认浏览器不是错误：明示 null + 来源，CLI 退出码保持 0。
        let mut d = test_daemon().await;
        d.mime = Some(fake_mime(None));
        let resp = dispatch(&mut d, &req(method::MIME_DEFAULT_BROWSER, None)).await;
        let value = resp.result.expect("ok");
        assert!(value["default_browser"].is_null());
        assert_eq!(value["source"], "fake");
    }

    #[tokio::test]
    async fn mime_backend_absent_reports_backend_unavailable() {
        let mut d = test_daemon().await;
        d.mime = None;
        let resp = dispatch(
            &mut d,
            &req(method::MIME_GET, Some(json!({"mime": "text/html"}))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::BackendUnavailable as i32
        );
    }

    #[tokio::test]
    async fn bluetooth_list_projects_devices() {
        let mut d = test_daemon().await;
        d.bluetooth = Some(std::sync::Arc::new(FakeBluetooth {
            devices: vec![AgentBtDevice {
                address: "AA:BB:CC:DD:EE:FF".into(),
                name: "Headset".into(),
                paired: true,
                connected: false,
                trusted: true,
                rssi: Some(-42),
                uuids: vec!["0000110b-0000-1000-8000-00805f9b34fb".into()],
            }],
        }));
        let resp = dispatch(&mut d, &req(method::BLUETOOTH_LIST, None)).await;
        let arr = resp.result.expect("ok");
        assert_eq!(arr[0]["address"], "AA:BB:CC:DD:EE:FF");
        assert_eq!(arr[0]["rssi"], -42);
        assert_eq!(arr[0]["connected"], false);
    }

    #[tokio::test]
    async fn flatpak_list_projects_apps() {
        let mut d = test_daemon().await;
        d.software = Some(std::sync::Arc::new(FakeSoftware {
            apps: vec![FlatpakApp {
                app_id: "org.mozilla.firefox".into(),
                name: "Firefox".into(),
                origin: "flathub".into(),
                version: "129.0".into(),
                branch: "stable".into(),
                installation: "system".into(),
            }],
        }));
        let resp = dispatch(&mut d, &req(method::FLATPAK_LIST, None)).await;
        let arr = resp.result.expect("ok");
        assert_eq!(arr[0]["app_id"], "org.mozilla.firefox");
        assert_eq!(arr[0]["origin"], "flathub");
    }

    #[tokio::test]
    async fn touchpad_status_projects_devices_and_effective_values() {
        let mut d = test_daemon().await;
        d.peripherals = Some(std::sync::Arc::new(FakePeripherals {
            touchpad: TouchpadStatus {
                source: "fake".into(),
                enabled: Some(true),
                natural_scroll: Some(false),
                tap_to_click: Some(true),
                devices: vec![TouchpadDevice {
                    sysname: Some("event7".into()),
                    name: "ELAN touchpad".into(),
                    enabled: true,
                    natural_scroll: Some(false),
                    tap_to_click: Some(true),
                }],
            },
            layouts: KeyboardLayouts {
                source: "fake".into(),
                active_index: Some(0),
                layouts: vec![KeyboardLayout {
                    index: 0,
                    layout: "us".into(),
                    variant: None,
                    display_name: None,
                }],
            },
        }));
        let resp = dispatch(&mut d, &req(method::TOUCHPAD_STATUS, None)).await;
        let value = resp.result.expect("ok");
        assert_eq!(value["source"], "fake");
        assert_eq!(value["enabled"], true);
        assert_eq!(value["devices"][0]["sysname"], "event7");

        let resp = dispatch(&mut d, &req(method::KBD_LAYOUT_LIST, None)).await;
        let value = resp.result.expect("ok");
        assert_eq!(value["active_index"], 0);
        assert_eq!(value["layouts"][0]["layout"], "us");
    }

    #[tokio::test]
    async fn shortcut_bind_parses_combo_and_forwards_action() {
        let mut d = test_daemon().await;
        let inner = std::sync::Arc::new(FakeShortcut {
            calls: Mutex::new(Vec::new()),
            binding: ShortcutBinding {
                backend: "fake".into(),
                component: Some("agent-shell-test.desktop".into()),
                combo: "meta+t".into(),
                action: "notify-send hi".into(),
            },
        });
        d.shortcut =
            Some(std::sync::Arc::clone(&inner)
                as std::sync::Arc<dyn agent_shell_shortcut::ShortcutOps>);
        let resp = dispatch(
            &mut d,
            &req(
                method::SHORTCUT_BIND,
                Some(json!({"combo": "meta+t", "action": "notify-send hi"})),
            ),
        )
        .await;
        let value = resp.result.expect("ok");
        assert_eq!(value["backend"], "fake");
        assert_eq!(value["combo"], "meta+t");
        let calls = inner.calls.lock().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "notify-send hi");
        // 组合键按 CLI 同语法解析成 core KeyCombo（单键 + meta）。
        assert_eq!(calls[0].0.keys.len(), 1);
        assert!(calls[0].0.modifiers.meta && !calls[0].0.modifiers.ctrl);
    }

    #[tokio::test]
    async fn shortcut_bind_rejects_bad_params_before_backend() {
        let mut d = test_daemon().await;
        d.shortcut = Some(std::sync::Arc::new(FakeShortcut {
            calls: Mutex::new(Vec::new()),
            binding: ShortcutBinding {
                backend: "fake".into(),
                component: None,
                combo: String::new(),
                action: String::new(),
            },
        }));
        for params in [
            json!({"combo": "meta+t"}),
            json!({"combo": "meta+t", "action": "  "}),
            json!({"combo": "notakey", "action": "x"}),
            json!({"combo": "ctrl+k ctrl+c", "action": "x"}),
            json!({"combo": "meta+t", "action": "touch a\nexec-once = evil"}),
        ] {
            let resp = dispatch(&mut d, &req(method::SHORTCUT_BIND, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn timer_list_and_next_read_from_systemd_component() {
        let mut d = test_daemon().await;
        d.systemd = Some(std::sync::Arc::new(FakeSystemd {
            timers: vec![sample_timer("backup.timer"), sample_timer("fstrim.timer")],
        }));
        let resp = dispatch(&mut d, &req(method::TIMER_LIST, None)).await;
        let arr = resp.result.expect("ok");
        assert_eq!(arr.as_array().expect("array").len(), 2);
        assert_eq!(arr[0]["name"], "backup.timer");
        assert_eq!(arr[0]["next_elapse_real"], "2026-09-28T00:00:00Z");
        assert_eq!(arr[0]["running"], true);

        let resp = dispatch(
            &mut d,
            &req(method::TIMER_NEXT, Some(json!({"name": "fstrim.timer"}))),
        )
        .await;
        assert_eq!(
            resp.result.expect("ok")["unit_path"],
            "/usr/lib/systemd/system/fstrim.timer"
        );

        let resp = dispatch(
            &mut d,
            &req(method::TIMER_NEXT, Some(json!({"name": "missing.timer"}))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::NotFound as i32
        );
    }

    #[tokio::test]
    async fn timer_list_without_systemd_reports_backend_unavailable() {
        let mut d = test_daemon().await;
        d.systemd = None;
        let resp = dispatch(&mut d, &req(method::TIMER_LIST, None)).await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, RpcErrorCode::BackendUnavailable as i32);
        assert!(
            err.message.contains("systemd"),
            "error must name the missing component: {}",
            err.message
        );
    }

    // ── 参数表 / 纯映射（脱离后端的分派契约） ──

    fn op_pair(op: Option<Operation>) -> Option<(&'static str, PermissionLevel)> {
        op.map(|op| (op.name(), op.level()))
    }

    #[test]
    fn operation_tables_cover_window_kinds_and_management_boundary() {
        // 统一门禁与判定查询同表：任一侧漏登记都会让操作绕过级别或查询失败。
        assert_eq!(
            op_pair(operation_for(method::INPUT_SEND, &None)),
            Some(("input.send", PermissionLevel::L1))
        );
        assert_eq!(
            op_pair(operation_for(method::MOUNT, &None)),
            Some(("mount.mount", PermissionLevel::L4))
        );
        // `windows.op` 的级别随 op 细分：close 是 L2，其余写操作 L1。
        for (kind, level) in [
            ("close", PermissionLevel::L2),
            ("focus", PermissionLevel::L1),
            ("move", PermissionLevel::L1),
            ("resize", PermissionLevel::L1),
            ("minimize", PermissionLevel::L1),
            ("restore", PermissionLevel::L1),
        ] {
            let params = Some(json!({ "op": kind }));
            let op = operation_for(method::WINDOW_OP, &params).expect(kind);
            assert_eq!(op.name(), format!("windows.{kind}"), "windows.op {kind}");
            assert_eq!(op.level(), level, "windows.op {kind}");
        }
        // 缺 op / 非字符串 / 未登记 op：不猜级别，交给 handler 报 InvalidParams。
        for params in [
            Some(json!({})),
            Some(json!({ "op": 3 })),
            Some(json!({ "op": "bogus" })),
        ] {
            assert!(
                operation_for(method::WINDOW_OP, &params).is_none(),
                "{params:?}"
            );
        }
        // 管理面豁免普通门禁；未知方法不产生操作。
        assert!(operation_for(method::SECURITY_GRANT, &None).is_none());
        assert!(operation_for("bogus.method", &None).is_none());

        assert!(security_operation_for(method::SECURITY_GRANT));
        assert!(security_operation_for(method::SECURITY_REVOKE));
        assert!(!security_operation_for(method::SECURITY_STATUS));
        assert!(!security_operation_for(method::INPUT_SEND));

        assert!(check_management_permission("*").is_none());
        let refusal = check_management_permission("agent-x").expect("named caller refused");
        assert!(refusal.contains("agent-x"), "{refusal}");
        assert!(refusal.contains("AGENT_SHELL_AGENT_ID"), "{refusal}");

        // 表内方法名唯一：重复键会让 find 永远命中第一条、后一条静默失效。
        let names: Vec<&str> = operation_levels().iter().map(|(m, _)| *m).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            names.len(),
            "duplicate method in operation table"
        );
    }

    #[test]
    fn operation_entry_resolves_registered_and_window_suboperations() {
        assert_eq!(
            op_pair(operation_entry("windows.close")),
            Some(("windows.close", PermissionLevel::L2))
        );
        assert_eq!(
            op_pair(operation_entry("windows.focus")),
            Some(("windows.focus", PermissionLevel::L1))
        );
        assert!(
            operation_entry("windows.bogus").is_none(),
            "unregistered sub-operation must not guess a level"
        );
        assert_eq!(
            op_pair(operation_entry(method::BRIGHTNESS_SET)),
            Some((method::BRIGHTNESS_SET, PermissionLevel::L1))
        );
        assert!(operation_entry("bogus.operation").is_none());
    }

    #[test]
    fn placeholder_table_matches_service_lookup_and_payload() {
        for &(name, service) in PLACEHOLDER_SERVICES {
            assert_eq!(placeholder_service(name), Some(service), "{name}");
            let payload = not_implemented_payload(service);
            assert_eq!(payload["status"], "not_implemented");
            assert_eq!(payload["service"], service);
        }
        assert_eq!(placeholder_service("bogus.method"), None);
        assert_eq!(
            placeholder_service(method::DAEMON_PING),
            None,
            "implemented methods must not be placeholders"
        );
    }

    #[test]
    fn required_str_trims_and_rejects_bad_input() {
        let params = json!({ "mime": "  text/html  " });
        assert_eq!(required_str(&params, "mime").unwrap(), "text/html");
        for (params, key) in [
            (json!({}), "mime"),
            (json!({ "mime": "   " }), "mime"),
            (json!({ "mime": 3 }), "mime"),
            (json!({ "mime": null }), "mime"),
        ] {
            let (code, msg) = required_str(&params, key).unwrap_err();
            assert_eq!(code, RpcErrorCode::InvalidParams, "{params}");
            assert!(msg.contains(key), "{msg}");
        }
    }

    #[test]
    fn error_mappers_split_unavailable_and_backend_failure() {
        for mapper in [service_error, brightness_error] {
            let (code, msg) = mapper(AgentShellError::BackendUnavailable("missing".into()));
            assert_eq!(code, RpcErrorCode::BackendUnavailable);
            assert_eq!(msg, "missing");
            let (code, msg) = mapper(AgentShellError::Input("boom".into()));
            assert_eq!(code, RpcErrorCode::BackendError);
            assert!(msg.contains("boom"), "{msg}");
        }
    }

    #[test]
    fn daemon_ping_payload_names_daemon_and_pid() {
        let payload = daemon_ping_payload();
        assert_eq!(payload["service"], "agent-shell-daemon");
        assert_eq!(payload["pid"], std::process::id());
    }

    #[test]
    fn parse_packages_and_package_result_report_shape() {
        assert_eq!(
            parse_packages(&json!(["nginx", "curl"])).unwrap(),
            vec!["nginx".to_string(), "curl".to_string()]
        );
        for bad in [json!("nginx"), json!([1]), json!(["ok", 2])] {
            let (code, _) = parse_packages(&bad).unwrap_err();
            assert_eq!(code, RpcErrorCode::InvalidParams, "{bad}");
        }
        let parsed = parse_package_result(r#"{"job_id":"job-1","pm":"pacman"}"#)
            .expect("valid rootd payload");
        assert_eq!(parsed["job_id"], "job-1");
        assert_eq!(parsed["pm"], "pacman");
        let (code, msg) = parse_package_result("not json").unwrap_err();
        assert_eq!(code, RpcErrorCode::BackendError);
        assert!(msg.contains("parse"), "{msg}");
    }

    // ── IME / 会话 / 可选后端空槽 ──

    #[tokio::test]
    async fn ime_engine_commands_round_trip_and_validate() {
        let mut d = test_daemon().await;
        let list = dispatch(&mut d, &req(method::IME_ENGINE_LIST, None))
            .await
            .result
            .expect("engine list");
        let engines = list["engines"].as_array().expect("engines array");
        assert!(engines.iter().any(|e| e == "libpinyin"), "{list}");

        let current = dispatch(&mut d, &req(method::IME_ENGINE_CURRENT, None))
            .await
            .result
            .expect("current engine");
        assert!(current["engine"].is_null(), "fresh session has no engine");

        let set = dispatch(
            &mut d,
            &req(
                method::IME_ENGINE_SET,
                Some(json!({ "engine": "libpinyin" })),
            ),
        )
        .await
        .result
        .expect("set engine");
        assert_eq!(set["set"], "libpinyin");
        let current = dispatch(&mut d, &req(method::IME_ENGINE_CURRENT, None))
            .await
            .result
            .expect("current engine");
        assert_eq!(current["engine"], "libpinyin");

        for params in [None, Some(json!({})), Some(json!({ "engine": 3 }))] {
            let resp = dispatch(&mut d, &req(method::IME_ENGINE_SET, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn ime_type_marks_ascii_verified_and_non_ascii_unverified() {
        let mut d = test_daemon().await;
        let ascii = dispatch(
            &mut d,
            &req(method::IME_TYPE, Some(json!({ "text": "hello" }))),
        )
        .await
        .result
        .expect("ascii type");
        assert_eq!(ascii["committed"], "hello");
        assert_eq!(ascii["verified"], true);

        let cjk = dispatch(
            &mut d,
            &req(method::IME_TYPE, Some(json!({ "text": "你好" }))),
        )
        .await
        .result
        .expect("non-ascii type");
        assert_eq!(cjk["committed"], "你好");
        assert_eq!(cjk["verified"], false);

        for params in [None, Some(json!({})), Some(json!({ "text": 3 }))] {
            let resp = dispatch(&mut d, &req(method::IME_TYPE, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn daemon_sessions_lists_persisted_portal_sessions() {
        use agent_shell_capture::TokenStore;
        let mut d = test_daemon().await;
        let empty = dispatch(&mut d, &req(method::DAEMON_SESSIONS, None))
            .await
            .result
            .expect("sessions");
        assert_eq!(empty["sessions"].as_array().expect("array").len(), 0);

        d.portal_sessions
            .save_restore_token(Some("restore-token-probe".into()));
        let listed = dispatch(&mut d, &req(method::DAEMON_SESSIONS, None))
            .await
            .result
            .expect("sessions");
        let sessions = listed["sessions"].as_array().expect("array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["kind"], "screencast");
        assert_eq!(sessions[0]["restore_token"], "restore-token-probe");
    }

    #[tokio::test]
    async fn daemon_status_reports_engine_and_subscriber_count() {
        let mut d = test_daemon().await;
        d.ime_session.set_engine("wubi");
        let status = dispatch(&mut d, &req(method::DAEMON_STATUS, None))
            .await
            .result
            .expect("status");
        assert_eq!(status["ime_engine"], "wubi");
        assert_eq!(status["subscribers"], 0);

        let _ = dispatch(&mut d, &req(method::EVENTS_SUBSCRIBE, None)).await;
        let status = dispatch(&mut d, &req(method::DAEMON_STATUS, None))
            .await
            .result
            .expect("status");
        assert_eq!(status["subscribers"], 1);
    }

    #[tokio::test]
    async fn optional_service_backends_absent_report_backend_unavailable() {
        let mut d = test_daemon().await;
        d.mime = None;
        d.bluetooth = None;
        d.software = None;
        d.peripherals = None;
        d.shortcut = None;
        d.systemd = None;
        d.brightness = None;
        for (method_name, params) in [
            (method::MIME_DEFAULT_BROWSER, None),
            (method::BLUETOOTH_LIST, None),
            (method::FLATPAK_LIST, None),
            (method::TOUCHPAD_STATUS, None),
            (method::KBD_LAYOUT_LIST, None),
            (
                method::SHORTCUT_BIND,
                Some(json!({ "combo": "meta+t", "action": "notify-send hi" })),
            ),
            (method::TIMER_LIST, None),
            (method::TIMER_NEXT, Some(json!({ "name": "backup.timer" }))),
            (method::BRIGHTNESS_GET, None),
            (method::BRIGHTNESS_SET, Some(json!({ "value": 10 }))),
        ] {
            let resp = dispatch(&mut d, &req(method_name, params)).await;
            let err = resp.error.expect("missing backend must fail");
            assert_eq!(
                err.code,
                RpcErrorCode::BackendUnavailable as i32,
                "{method_name}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn security_audit_without_params_returns_entry_array() {
        let mut d = test_daemon().await;
        let v = dispatch(&mut d, &req(method::SECURITY_AUDIT, None))
            .await
            .result
            .expect("audit");
        assert!(v["entries"].is_array());
    }

    // ── rootd 降级：参数校验与离线连接器 ──

    #[tokio::test]
    async fn rootd_handlers_validate_params_before_connecting() {
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);

        for (method_name, params) in [
            (
                method::SERVICE_CONTROL,
                Some(json!({ "unit": "nginx.service" })),
            ),
            (method::SERVICE_CONTROL, Some(json!({ "action": "start" }))),
            (method::SYSTEM_LOG_VIEW, None),
            (method::JOB_STATUS, Some(json!({}))),
            (
                method::MOUNT,
                Some(json!({ "target": "/mnt", "fstype": "ext4" })),
            ),
            (
                method::MOUNT,
                Some(json!({ "device": "/dev/sda1", "fstype": "ext4" })),
            ),
            (
                method::MOUNT,
                Some(json!({ "device": "/dev/sda1", "target": "/mnt" })),
            ),
            (
                method::MOUNT,
                Some(
                    json!({ "device": "/dev/sda1", "target": "/mnt", "fstype": "ext4", "options": "rw" }),
                ),
            ),
            (method::UNMOUNT, Some(json!({}))),
            (method::PACKAGE_REMOVE, Some(json!({ "packages": [1] }))),
            (method::PACKAGE_UPDATE, Some(json!({ "packages": "all" }))),
        ] {
            let resp = dispatch(&mut d, &req(method_name, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32,
                "{method_name}"
            );
        }
    }

    #[tokio::test]
    async fn rootd_handlers_degrade_to_backend_unavailable_when_offline() {
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        d.caller_id = "trusted".into();
        d.security
            .write_config()
            .permissions
            .allow
            .insert("trusted".into(), vec![PermissionLevel::L4]);

        for (method_name, params) in [
            (
                method::SERVICE_CONTROL,
                Some(json!({ "action": "start", "unit": "nginx.service" })),
            ),
            (
                method::SYSTEM_LOG_VIEW,
                Some(json!({ "filter": { "unit": "nginx" } })),
            ),
            (method::JOB_STATUS, Some(json!({ "job_id": "job-3" }))),
            (
                method::MOUNT,
                Some(json!({
                    "device": "/dev/sda1",
                    "target": "/mnt",
                    "fstype": "ext4",
                    "options": ["rw", "noatime"],
                })),
            ),
            (method::UNMOUNT, Some(json!({ "target": "/mnt" }))),
            (
                method::PACKAGE_REMOVE,
                Some(json!({ "packages": ["nginx"] })),
            ),
            (
                method::PACKAGE_UPDATE,
                Some(json!({ "packages": ["nginx"] })),
            ),
            (method::PACKAGE_UPDATE, Some(json!({ "packages": [] }))),
        ] {
            let resp = dispatch(&mut d, &req(method_name, params)).await;
            let err = resp.error.expect("offline rootd must degrade");
            assert_eq!(
                err.code,
                RpcErrorCode::BackendUnavailable as i32,
                "{method_name}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn rootd_hello_offline_reports_not_installed() {
        let mut d = test_daemon().await;
        d.rootd_connect = offline_rootd_connector();
        let v = dispatch(&mut d, &req(method::ROOTD_HELLO, None))
            .await
            .result
            .expect("hello result");
        assert_eq!(v["rootd_installed"], false);
        assert!(v["error"]
            .as_str()
            .is_some_and(|e| e.contains("not installed")));
    }

    #[tokio::test]
    async fn windows_list_rejects_empty_workspace_and_accepts_null() {
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(method::WINDOWS_LIST, Some(json!({ "workspace": "" }))),
        )
        .await;
        assert_eq!(
            resp.error.expect("empty workspace").code,
            RpcErrorCode::InvalidParams as i32
        );
        // 显式 null 与缺键同义：不按非法字符串拒绝（后端可用性另行判定）。
        let resp = dispatch(
            &mut d,
            &req(method::WINDOWS_LIST, Some(json!({ "workspace": null }))),
        )
        .await;
        if let Some(err) = resp.error {
            assert_ne!(err.code, RpcErrorCode::InvalidParams as i32, "{err:?}");
        }
    }

    #[tokio::test]
    async fn window_op_malformed_params_are_invalid_not_denied() {
        let mut d = test_daemon().await;
        for params in [
            None,
            Some(json!({})),
            Some(json!({ "op": "bogus", "target": "w-1" })),
            Some(json!({ "op": "focus" })),
        ] {
            let label = format!("{params:?}");
            let resp = dispatch(&mut d, &req(method::WINDOW_OP, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32,
                "{label}"
            );
        }
    }

    // ── 输入执行：fake 注入链证明四类操作直达 dispatcher ──

    struct FakeInputService {
        calls: std::sync::Arc<Mutex<Vec<String>>>,
        delay: Duration,
    }

    #[async_trait]
    impl agent_shell_input::InputService for FakeInputService {
        fn name(&self) -> &'static str {
            "fake-input"
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn send_key(
            &self,
            combo: &agent_shell_core::types::KeyCombo,
        ) -> agent_shell_core::error::Result<()> {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.calls.lock().push(format!("key:{}", combo.keys.len()));
            Ok(())
        }
        async fn type_text(
            &self,
            text: &str,
            _delay_ms: u32,
        ) -> agent_shell_core::error::Result<()> {
            self.calls.lock().push(format!("text:{text}"));
            Ok(())
        }
        async fn mouse_move(&self, x: i32, y: i32) -> agent_shell_core::error::Result<()> {
            self.calls.lock().push(format!("move:{x},{y}"));
            Ok(())
        }
        async fn mouse_click(
            &self,
            button: agent_shell_core::types::MouseButton,
        ) -> agent_shell_core::error::Result<()> {
            self.calls.lock().push(format!("click:{button:?}"));
            Ok(())
        }
        async fn mouse_scroll(&self, dx: i32, dy: i32) -> agent_shell_core::error::Result<()> {
            self.calls.lock().push(format!("scroll:{dx},{dy}"));
            Ok(())
        }
    }

    /// GNOME 候选链夹具：ydotool 不参与绝对定位，uinput 以单候选完成点击。
    struct GnomeReceiptBackend {
        name: &'static str,
        eligible: bool,
        calls: std::sync::Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl agent_shell_input::InputService for GnomeReceiptBackend {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn gnome_absolute_pointer_eligible(&self) -> bool {
            self.eligible
        }
        async fn send_key(
            &self,
            _combo: &agent_shell_core::types::KeyCombo,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn type_text(
            &self,
            _text: &str,
            _delay_ms: u32,
        ) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
        async fn mouse_move(&self, x: i32, y: i32) -> agent_shell_core::error::Result<()> {
            self.calls
                .lock()
                .push(format!("{}:move:{x},{y}", self.name));
            Ok(())
        }
        async fn mouse_click(
            &self,
            button: agent_shell_core::types::MouseButton,
        ) -> agent_shell_core::error::Result<()> {
            self.calls
                .lock()
                .push(format!("{}:click:{button:?}", self.name));
            Ok(())
        }
        async fn mouse_click_at(
            &self,
            x: i32,
            y: i32,
            button: agent_shell_core::types::MouseButton,
        ) -> agent_shell_core::error::Result<()> {
            self.calls
                .lock()
                .push(format!("{}:click_at:{x},{y}:{button:?}", self.name));
            Ok(())
        }
        async fn mouse_scroll(&self, _dx: i32, _dy: i32) -> agent_shell_core::error::Result<()> {
            Ok(())
        }
    }

    async fn fake_input_handle(
        calls: std::sync::Arc<Mutex<Vec<String>>>,
        delay: Duration,
    ) -> agent_shell_input::InputComponentHandle {
        agent_shell_input::InputComponentHandle::from_candidates(
            agent_shell_core::types::DesktopEnvironment::KDE,
            vec![Box::new(FakeInputService { calls, delay })],
        )
        .await
        .expect("fake input chain")
    }

    #[tokio::test]
    async fn input_send_executes_key_type_click_and_scroll_on_backend() {
        let mut d = test_daemon().await;
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        d.input = Some(fake_input_handle(std::sync::Arc::clone(&calls), Duration::ZERO).await);

        for (payload, expected) in [
            (
                json!({ "kind": "key", "payload": { "combo": "ctrl+c" } }),
                "key:1",
            ),
            (
                json!({ "kind": "type_text", "payload": { "text": "hello" } }),
                "text:hello",
            ),
            (
                json!({ "kind": "click", "payload": { "button": "right", "at": [10, 20] } }),
                "move:10,20",
            ),
            (
                json!({ "kind": "scroll", "payload": { "dx": 3, "dy": -4 } }),
                "scroll:3,-4",
            ),
        ] {
            let resp = dispatch(&mut d, &req(method::INPUT_SEND, Some(payload))).await;
            let v = resp
                .result
                .unwrap_or_else(|| panic!("input ok: {:?}", resp.error));
            assert_eq!(v["backend"], "fake-input");
            assert!(
                calls.lock().iter().any(|call| call == expected),
                "expected {expected}, got {:?}",
                calls.lock()
            );
        }
        // click --at 的 move 必须先于 click（两条注入各一次）。
        let calls = calls.lock().clone();
        let move_at = calls.iter().position(|c| c == "move:10,20").expect("move");
        let click_at = calls
            .iter()
            .position(|c| c.starts_with("click:"))
            .expect("click");
        assert!(move_at < click_at, "{calls:?}");
    }

    #[tokio::test]
    async fn input_send_receipt_names_gnome_absolute_backend_without_changing_plain_routing() {
        let mut d = test_daemon().await;
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        d.input = Some(
            agent_shell_input::InputComponentHandle::from_candidates(
                agent_shell_core::types::DesktopEnvironment::GNOME,
                vec![
                    Box::new(GnomeReceiptBackend {
                        name: "ydotool",
                        eligible: false,
                        calls: std::sync::Arc::clone(&calls),
                    }),
                    Box::new(GnomeReceiptBackend {
                        name: "uinput",
                        eligible: true,
                        calls: std::sync::Arc::clone(&calls),
                    }),
                ],
            )
            .await
            .expect("GNOME receipt chain"),
        );

        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({
                    "kind": "click",
                    "payload": { "button": "left", "at": [800, 420] }
                })),
            ),
        )
        .await;
        let v = resp
            .result
            .unwrap_or_else(|| panic!("input.send ok: {:?}", resp.error));
        assert_eq!(v["backend"], "uinput");
        assert_eq!(
            calls.lock().as_slice(),
            ["uinput:click_at:800,420:Left"],
            "ydotool must be excluded from GNOME absolute clicks"
        );

        calls.lock().clear();
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({
                    "kind": "click",
                    "payload": { "button": "left", "at": null }
                })),
            ),
        )
        .await;
        let v = resp.result.expect("plain click ok");
        assert_eq!(
            v["backend"], "ydotool",
            "plain click keeps using the original active candidate"
        );
        assert_eq!(calls.lock().as_slice(), ["ydotool:click:Left"]);
    }

    #[tokio::test]
    async fn input_send_reports_budget_timeout_with_backend_name() {
        let mut d = test_daemon().await;
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        d.input = Some(
            fake_input_handle(std::sync::Arc::clone(&calls), Duration::from_millis(200)).await,
        );
        d.input_budget = Duration::from_millis(1);
        let resp = dispatch(
            &mut d,
            &req(
                method::INPUT_SEND,
                Some(json!({ "kind": "key", "payload": { "combo": "ctrl+c" } })),
            ),
        )
        .await;
        let err = resp.error.expect("timeout must fail");
        assert_eq!(err.code, RpcErrorCode::BackendError as i32);
        assert!(
            err.message.contains("did not complete within"),
            "{}",
            err.message
        );
        assert!(err.message.contains("fake-input"), "{}", err.message);
    }

    #[tokio::test]
    async fn a11y_status_returns_structured_probe_line() {
        let mut d = test_daemon().await;
        let v = dispatch(&mut d, &req(method::A11Y_STATUS, None))
            .await
            .result
            .expect("a11y status");
        let available = v["available"].as_bool().expect("available bool");
        let detail = v["detail"].as_str().expect("detail string");
        assert_eq!(available, detail.starts_with('✓'));
        assert!(
            detail.starts_with('✓') || detail.starts_with('⚠'),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn a11y_query_without_backend_reports_backend_unavailable() {
        let mut d = test_daemon().await;
        d.a11y = None;
        for params in [json!({ "role": "push button" }), json!({ "all": true })] {
            let resp = dispatch(&mut d, &req(method::A11Y_QUERY, Some(params))).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::BackendUnavailable as i32
            );
        }
    }

    #[tokio::test]
    async fn a11y_query_empty_filter_without_all_is_invalid_params() {
        let mut d = test_daemon().await;
        for params in [
            Some(json!({})),
            Some(json!({ "role": null, "name": null })),
            Some(json!({ "all": false })),
        ] {
            let resp = dispatch(&mut d, &req(method::A11Y_QUERY, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32
            );
        }
    }

    #[tokio::test]
    async fn a11y_action_rejects_non_string_bus() {
        let mut d = test_daemon().await;
        let resp = dispatch(
            &mut d,
            &req(method::A11Y_ACTION, Some(json!({ "path": "/p", "bus": 3 }))),
        )
        .await;
        assert_eq!(
            resp.error.expect("error").code,
            RpcErrorCode::InvalidParams as i32
        );
    }

    #[tokio::test]
    async fn security_grant_and_revoke_validate_required_params() {
        let mut d = test_daemon().await;
        for (method_name, params) in [
            (method::SECURITY_GRANT, Some(json!({}))),
            (method::SECURITY_GRANT, Some(json!({ "agent_id": "a" }))),
            (method::SECURITY_REVOKE, Some(json!({}))),
            (method::SECURITY_REVOKE, None),
        ] {
            let resp = dispatch(&mut d, &req(method_name, params)).await;
            assert_eq!(
                resp.error.expect("error").code,
                RpcErrorCode::InvalidParams as i32,
                "{method_name}"
            );
        }
    }

    #[test]
    fn parse_event_filter_absent_null_and_blank_mean_all() {
        let event = event::DesktopEvent::WindowClosed {
            id: test_window_id(),
            source: event::EventSource::KWinWayland,
            occurred_at: std::time::Instant::now(),
        };
        for request in [
            req(method::EVENTS_REPLAY, None),
            req(method::EVENTS_REPLAY, Some(json!({}))),
            req(method::EVENTS_REPLAY, Some(json!({ "filter": null }))),
            req(method::EVENTS_REPLAY, Some(json!({ "filter": "  " }))),
        ] {
            let filter = parse_event_filter(&request).expect("all filter");
            assert!(filter.matches(&event), "{request:?}");
        }
    }

    // ── 合成器在槽：doctor / windows / workspaces 的成功路径 ──

    struct InlineCompositor {
        windows: std::sync::Mutex<Vec<WindowInfo>>,
        workspaces: Vec<WorkspaceInfo>,
        operations: Mutex<Vec<String>>,
    }

    impl InlineCompositor {
        fn new() -> Self {
            use agent_shell_core::types::{DesktopEnvironment, WorkspaceId};
            let mut w = win("w-1", "Editor — Kate", "kate");
            w.workspace_id = Some(WorkspaceId {
                native_id: "1".into(),
                de_type: DesktopEnvironment::KDE,
            });
            Self {
                windows: std::sync::Mutex::new(vec![w, win("w-2", "Terminal", "konsole")]),
                workspaces: vec![
                    WorkspaceInfo {
                        id: WorkspaceId {
                            native_id: "1".into(),
                            de_type: DesktopEnvironment::KDE,
                        },
                        name: "桌面 1".into(),
                        number: 1,
                        is_active: true,
                        monitor_ids: vec![],
                        window_ids: vec![],
                    },
                    WorkspaceInfo {
                        id: WorkspaceId {
                            native_id: "2".into(),
                            de_type: DesktopEnvironment::KDE,
                        },
                        name: "桌面 2".into(),
                        number: 2,
                        is_active: false,
                        monitor_ids: vec![],
                        window_ids: vec![],
                    },
                ],
                operations: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, value: String) {
            self.operations.lock().push(value);
        }
    }

    #[async_trait]
    impl agent_shell_core::component::DesktopComponent for InlineCompositor {
        fn name(&self) -> &'static str {
            "inline-compositor"
        }
        fn component_type(&self) -> agent_shell_core::component::ComponentType {
            agent_shell_core::component::ComponentType::Compositor
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn health(&self) -> ComponentHealth {
            ComponentHealth::Healthy
        }
    }

    #[async_trait]
    impl agent_shell_core::component::CompositorComponent for InlineCompositor {
        fn capabilities(&self) -> agent_shell_core::component::BackendCapabilities {
            agent_shell_core::component::BackendCapabilities {
                window_management: true,
                workspace_management: true,
                window_events: true,
                ..Default::default()
            }
        }

        async fn list_windows(&self) -> agent_shell_core::error::Result<Vec<WindowInfo>> {
            Ok(self.windows.lock().unwrap().clone())
        }

        async fn get_active_window(&self) -> agent_shell_core::error::Result<Option<WindowInfo>> {
            Ok(self.windows.lock().unwrap().first().cloned())
        }
        async fn focus_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("focus:{}", id.native_id));
            Ok(())
        }
        async fn move_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            x: i32,
            y: i32,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("move:{}:{x},{y}", id.native_id));
            Ok(())
        }
        async fn resize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
            w: i32,
            h: i32,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("resize:{}:{w}x{h}", id.native_id));
            Ok(())
        }
        async fn minimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("minimize:{}", id.native_id));
            Ok(())
        }
        async fn unminimize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("restore:{}", id.native_id));
            Ok(())
        }
        async fn maximize_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("maximize:{}", id.native_id));
            Ok(())
        }
        async fn close_window(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("close:{}", id.native_id));
            Ok(())
        }
        async fn set_window_geometry(
            &self,
            id: &agent_shell_core::types::WindowId,
            geo: agent_shell_core::types::Rect,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!(
                "geometry:{}:{}x{}",
                id.native_id, geo.width, geo.height
            ));
            Ok(())
        }
        async fn get_window_info(
            &self,
            id: &agent_shell_core::types::WindowId,
        ) -> agent_shell_core::error::Result<WindowInfo> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.id.native_id == id.native_id)
                .cloned()
                .ok_or_else(|| AgentShellError::WindowNotFound(id.native_id.clone()))
        }
        async fn list_workspaces(&self) -> agent_shell_core::error::Result<Vec<WorkspaceInfo>> {
            Ok(self.workspaces.clone())
        }
        async fn activate_workspace(
            &self,
            id: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("workspace:{}", id.native_id));
            Ok(())
        }
        async fn move_window_to_workspace(
            &self,
            wid: &agent_shell_core::types::WindowId,
            ws: &agent_shell_core::types::WorkspaceId,
        ) -> agent_shell_core::error::Result<()> {
            self.record(format!("move-workspace:{}:{}", wid.native_id, ws.native_id));
            Ok(())
        }
        async fn list_monitors(
            &self,
        ) -> agent_shell_core::error::Result<Vec<agent_shell_core::types::MonitorInfo>> {
            Ok(Vec::new())
        }
        async fn subscribe(
            &self,
        ) -> agent_shell_core::error::Result<Box<dyn agent_shell_core::event::EventStream>>
        {
            Err(AgentShellError::NotImplemented("no stream".into()))
        }
    }

    #[tokio::test]
    async fn compositor_backed_dispatch_paths_cover_doctor_windows_and_workspaces() {
        let mut d = test_daemon().await;
        let compositor = std::sync::Arc::new(InlineCompositor::new());
        d.install_acceptance_compositor(
            compositor.clone(),
            agent_shell_core::types::DesktopEnvironment::KDE,
            event::EventSource::KWinWayland,
        );

        // doctor / info 走就绪分支。
        let doctor = dispatch(&mut d, &req(method::DOCTOR, None))
            .await
            .result
            .expect("doctor");
        let lines = doctor["lines"].as_array().expect("lines");
        assert!(
            lines.iter().any(|line| line.as_str().is_some_and(|l| {
                l.starts_with("✓ 合成器") && l.contains("inline-compositor")
            })),
            "doctor must report the assembled backend: {lines:?}"
        );
        let info = dispatch(&mut d, &req(method::INFO, None))
            .await
            .result
            .expect("info");
        assert_eq!(info["backend"], "inline-compositor");
        assert_eq!(info["capabilities"][0][0], "window_management");

        // windows.list：过滤 + 工作区过滤都作用于真实缓存。
        let listed = dispatch(
            &mut d,
            &req(
                method::WINDOWS_LIST,
                Some(json!({ "filter": "Editor", "match": "substring" })),
            ),
        )
        .await
        .result
        .expect("windows list");
        let windows = listed["windows"].as_array().expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["native_id"], "w-1");
        assert_eq!(windows[0]["workspace"], "1");
        let listed = dispatch(
            &mut d,
            &req(method::WINDOWS_LIST, Some(json!({ "workspace": "2" }))),
        )
        .await
        .result
        .expect("workspace filter");
        assert_eq!(listed["windows"].as_array().expect("windows").len(), 0);

        // window.info / windows.op。
        let info = dispatch(
            &mut d,
            &req(method::WINDOW_INFO, Some(json!({ "target": "w-2" }))),
        )
        .await
        .result
        .expect("window info");
        assert_eq!(info["title"], "Terminal");
        let missing = dispatch(
            &mut d,
            &req(method::WINDOW_INFO, Some(json!({ "target": "missing" }))),
        )
        .await;
        assert_eq!(
            missing.error.expect("missing window").code,
            RpcErrorCode::NotFound as i32
        );
        let op = dispatch(
            &mut d,
            &req(
                method::WINDOW_OP,
                Some(json!({ "op": "focus", "target": "w-1" })),
            ),
        )
        .await;
        let v = op.result.expect("window op");
        assert_eq!(v["ok"], true);
        assert!(compositor
            .operations
            .lock()
            .iter()
            .any(|op| op == "focus:w-1"));
        let missing = dispatch(
            &mut d,
            &req(
                method::WINDOW_OP,
                Some(json!({ "op": "close", "target": "missing" })),
            ),
        )
        .await;
        assert_eq!(
            missing.error.expect("missing window").code,
            RpcErrorCode::NotFound as i32
        );

        // workspaces.list / workspace.switch。
        let list = dispatch(&mut d, &req(method::WORKSPACES_LIST, None))
            .await
            .result
            .expect("workspaces");
        assert_eq!(list["workspaces"].as_array().expect("workspaces").len(), 2);
        let switched = dispatch(
            &mut d,
            &req(method::WORKSPACE_SWITCH, Some(json!({ "id": "2" }))),
        )
        .await
        .result
        .expect("switch");
        assert_eq!(switched["ok"], true);
        assert!(compositor
            .operations
            .lock()
            .iter()
            .any(|op| op == "workspace:2"));
        let missing = dispatch(
            &mut d,
            &req(method::WORKSPACE_SWITCH, Some(json!({ "id": "9" }))),
        )
        .await;
        assert_eq!(
            missing.error.expect("missing workspace").code,
            RpcErrorCode::NotFound as i32
        );
    }

    #[tokio::test]
    async fn screenshot_capture_validates_wait_bounds_before_backend() {
        let mut d = test_daemon().await;
        for wait_ms in [
            agent_shell_rpc::MIN_CAPTURE_WAIT_MS - 1,
            agent_shell_rpc::MAX_CAPTURE_WAIT_MS + 1,
        ] {
            let resp = dispatch(
                &mut d,
                &req(
                    method::SCREENSHOT_CAPTURE,
                    Some(json!({
                        "output_path": "/tmp/never-written.ppm",
                        "wait_ms": wait_ms,
                    })),
                ),
            )
            .await;
            let err = resp.error.expect("out-of-range wait must fail");
            assert_eq!(err.code, RpcErrorCode::InvalidParams as i32);
            assert!(err.message.contains("wait_ms"), "{}", err.message);
        }
    }

    struct PathFailingA11y {
        click_error: Option<AgentShellError>,
    }

    fn error_clone(error: &AgentShellError) -> AgentShellError {
        match error {
            AgentShellError::WindowNotFound(m) => AgentShellError::WindowNotFound(m.clone()),
            AgentShellError::BackendUnavailable(m) => {
                AgentShellError::BackendUnavailable(m.clone())
            }
            AgentShellError::Permission(m) => AgentShellError::Permission(m.clone()),
            other => AgentShellError::Input(other.to_string()),
        }
    }

    #[async_trait]
    impl A11yOps for PathFailingA11y {
        async fn locate(
            &self,
            _target: &SemanticTarget,
        ) -> agent_shell_core::error::Result<Vec<ElementNode>> {
            Ok(Vec::new())
        }

        async fn locate_by_path(
            &self,
            _bus: Option<&str>,
            path: &str,
        ) -> agent_shell_core::error::Result<ElementNode> {
            if path.contains("missing") {
                return Err(AgentShellError::WindowNotFound("no such element".into()));
            }
            Ok(ElementNode {
                bus_name: ":1.test".into(),
                path: path.into(),
                name: "button".into(),
                role: AtspiRole {
                    code: 43,
                    name: "push button".into(),
                },
                states: AtspiState(0),
            })
        }

        async fn click(
            &self,
            _element: &ElementNode,
            _pointer: &dyn agent_shell_a11y::PointerInput,
        ) -> agent_shell_core::error::Result<()> {
            match &self.click_error {
                Some(error) => Err(error_clone(error)),
                None => Ok(()),
            }
        }
    }

    #[tokio::test]
    async fn a11y_action_maps_locate_and_click_errors() {
        let mut d = test_daemon().await;
        d.a11y = Some(std::sync::Arc::new(PathFailingA11y {
            click_error: Some(AgentShellError::Permission("denied".into())),
        }));
        let resp = dispatch(
            &mut d,
            &req(method::A11Y_ACTION, Some(json!({ "path": "/missing" }))),
        )
        .await;
        let err = resp.error.expect("locate failure");
        assert_eq!(err.code, RpcErrorCode::NotFound as i32);
        assert!(err.message.contains("no such element"), "{}", err.message);

        let resp = dispatch(
            &mut d,
            &req(method::A11Y_ACTION, Some(json!({ "path": "/button" }))),
        )
        .await;
        let err = resp.error.expect("click failure");
        assert_eq!(err.code, RpcErrorCode::Denied as i32);
        assert!(err.message.contains("denied"), "{}", err.message);
    }

    #[test]
    fn extension_doctor_status_distinguishes_registration_and_enablement() {
        use agent_shell_compositor_mutter::install::EnableProbe;
        // 已注册但未 user-enabled：下次会话不会加载。
        let line = extension_doctor_status(true, &EnableProbe::Disabled, &Ok(()));
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("not user-enabled"), "{line}");
        assert!(line.contains("extension enable"), "{line}");
        // 已注册且可读启用位为 enabled：就绪。
        let line = extension_doctor_status(true, &EnableProbe::Enabled, &Ok(()));
        assert!(line.starts_with('✓'), "{line}");
        // 已注册但启用位不可读：注册事实成立，按已启用渲染（不与未启用混淆）。
        let line = extension_doctor_status(
            true,
            &EnableProbe::Unreachable("dconf timeout".into()),
            &Ok(()),
        );
        assert!(line.starts_with('✓'), "{line}");
        assert!(line.contains("installed, enabled, registered"), "{line}");
        // 未注册且未启用：只给 enable 指引，不误报会话装载问题。
        let line =
            extension_doctor_status(true, &EnableProbe::Disabled, &Err("not registered".into()));
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("installed but not enabled"), "{line}");
        assert!(!line.contains("not loaded in this GNOME session"), "{line}");
    }
}
