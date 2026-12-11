//! agent-shell CLI 入口（设计文档 §17.2 命令面 + §22.2 D1 架构）。
//!
//! CLI 是**瞬态无状态 JSON-RPC 客户端**：不直连任何系统服务（D-Bus/
//! Wayland/X11/portal/AT-SPI），所有操作经 daemon 执行。组件编排、
//! 持久化连接与状态缓存全部在 daemon（`agent-shell-daemon`）。

mod cli;
mod client;
mod format;
mod repl;

#[cfg(test)]
mod test_support;

use agent_shell_rpc::{method, CapabilityStatus, RpcErrorCode, WindowOpKind, MOUNT_POLKIT_ACTION};
use clap::Parser;
use cli::{Cli, Command, ExtensionCommand, OutputFormat};
use client::{CallError, DaemonClient};
use serde_json::{json, Value};
use std::path::PathBuf;

fn main() {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let code = match Cli::try_parse_from(argv.clone()) {
        Ok(args) => tokio::runtime::Runtime::new()
            .expect("tokio runtime")
            .block_on(run(args)),
        Err(e) => {
            let code = e.exit_code();
            let _ = e.print();
            if let Some(hint) = cli::at_syntax_hint(&argv, &e) {
                eprintln!("\nhint: {hint}");
            }
            code
        }
    };
    std::process::exit(code);
}

async fn run(args: Cli) -> i32 {
    match dispatch(args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

type CmdResult = Result<i32, String>;

async fn dispatch(args: Cli) -> CmdResult {
    // CLI 无状态：每条命令建一次连接（显式端点直连 / 自动拉起 daemon，§22.2 激活策略）。
    let socket = socket_endpoint(args.socket);
    match args.command {
        Some(command) => dispatch_command(command, args.output_format, args.retry, socket).await,
        None => repl::run_repl(args.output_format, args.retry, socket).await,
    }
}

/// 显式端点归一化：空白值视为未设置（判据在 `agent_shell_rpc::endpoint`，与 MCP
/// 入口同源），否则 `AGENT_SHELL_SOCKET=` 或纯空格会变成空的相对路径端点。
/// 非空值保持原样（不 trim，避免悄悄改写用户给的路径）。
fn socket_endpoint(socket: Option<PathBuf>) -> Option<PathBuf> {
    socket.filter(|path| !agent_shell_rpc::endpoint::is_blank(path))
}

/// 本地可判定的参数校验（无 I/O、无 daemon 依赖），在 daemon 连接之前执行。
///
/// 目前仅 `screenshot --area` 需要：负坐标经 clap `allow_negative_numbers`
/// 放行解析后必须在此拦下，否则无效输入也会拉起 daemon（
/// `connect_with_retries`），daemon 不可用/启动失败时用户拿到连接错误
/// 而非领域报错，修复目标在该路径失效。
fn prevalidate_command(command: &Command) -> CmdResult {
    if let Command::Screenshot(cmd) = command {
        if let Some(area) = &cmd.area {
            validate_area([area[0], area[1], area[2], area[3]])?;
        }
    }
    Ok(0)
}

/// 分派具体子命令（REPL 与单次执行共用）。
async fn dispatch_command(
    command: Command,
    out: OutputFormat,
    retry: u32,
    socket: Option<PathBuf>,
) -> CmdResult {
    prevalidate_command(&command)?;
    let mut c = DaemonClient::connect_with_retries(retry, socket.as_deref()).await?;
    c.set_call_timeout(command_call_timeout(&command));
    match command {
        Command::Doctor => doctor(out, &mut c).await,
        Command::Info => info(out, &mut c).await,
        Command::Windows(cmd) => windows(out, &mut c, cmd).await,
        Command::Workspaces(cmd) => workspaces(out, &mut c, cmd).await,
        Command::Input(cmd) => input(out, &mut c, cmd).await,
        Command::Screenshot(cmd) => screenshot(&mut c, cmd).await,
        Command::A11y(cmd) => a11y(&mut c, cmd).await,
        Command::Events(cmd) => events(&mut c, cmd).await,
        Command::Daemon(cmd) => daemon_cmd(&mut c, cmd).await,
        Command::Security(cmd) => security_cmd(&mut c, cmd).await,
        Command::Ime(cmd) => ime(&mut c, cmd).await,
        Command::Brightness(cmd) => brightness(&mut c, cmd).await,
        Command::File(cmd) => file_cmd(&mut c, cmd).await,
        Command::Mime(cmd) => mime_cmd(&mut c, cmd).await,
        Command::Bluetooth(cmd) => bluetooth(&mut c, cmd).await,
        Command::Software(cmd) => software(&mut c, cmd).await,
        Command::Touchpad(cmd) => touchpad(&mut c, cmd).await,
        Command::Kbd(cmd) => kbd(&mut c, cmd).await,
        Command::Secret(cmd) => secret(&mut c, cmd).await,
        Command::Shortcut(cmd) => shortcut(&mut c, cmd).await,
        Command::Timer(cmd) => timer(&mut c, cmd).await,
        Command::Extension(cmd) => extension(out, &mut c, cmd).await,
        Command::Service(cmd) => service_cmd(&mut c, cmd).await,
        Command::Fs(cmd) => fs_cmd(&mut c, cmd).await,
        Command::Log(cmd) => log_cmd(&mut c, cmd).await,
        Command::Hostname(cmd) => hostname_cmd(&mut c, cmd).await,
        Command::Kill { pid, signal } => kill_cmd(&mut c, pid, signal).await,
        Command::Job(cmd) => job_cmd(&mut c, cmd).await,
        Command::Pkg(cmd) => pkg_cmd(&mut c, cmd).await,
        Command::Sysctl(cmd) => sysctl_cmd(&mut c, cmd).await,
    }
}

/// C-154 的单命令预算：默认 5s；rootd 特权链路（含 pkg/job 的作业链）按
/// C-144 的分层超时显式放宽，避免把合法的长操作误报为无响应。等待类
/// 命令的 15s 是其轮询循环预算，单次 `windows.list` 仍须在 5s 内返回。
///
/// 截图的交互确认等待由 `--wait` 决定，RPC 预算随等待预算一起放宽，仍低于
/// C-154 允许的可配置等待类预算。
fn command_call_timeout(command: &Command) -> std::time::Duration {
    match command {
        Command::Screenshot(cmd) => {
            let wait_ms = cmd.wait.saturating_mul(1000).clamp(
                agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                agent_shell_rpc::MAX_CAPTURE_WAIT_MS,
            );
            std::time::Duration::from_millis(wait_ms) + SCREENSHOT_RPC_MARGIN
        }
        Command::Extension(_) => EXTENSION_RPC_TIMEOUT,
        Command::Log(_) => LOG_QUERY_TIMEOUT,
        Command::Service(_)
        | Command::Fs(_)
        | Command::Hostname(_)
        | Command::Job(_)
        | Command::Kill { .. }
        | Command::Pkg(_)
        | Command::Sysctl(_) => ROOTD_COMMAND_TIMEOUT,
        _ => client::DEFAULT_COMMAND_TIMEOUT,
    }
}

/// 截图命令的 RPC 余量：覆盖静默方法调用的 1s 与进程/RPC 往返；
/// 默认 `--wait 3` 时整条命令仍是 5s 预算。
const SCREENSHOT_RPC_MARGIN: std::time::Duration = std::time::Duration::from_secs(2);

/// `extension.*` 的单命令预算：daemon 端到端预算（4s）加返回余量（500ms）
/// 仍在 C-154 的 5s 默认内；不得整体放宽其它命令的默认预算。
const EXTENSION_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// ───────────────────────── doctor / info ─────────────────────────

async fn doctor(out: OutputFormat, c: &mut DaemonClient) -> CmdResult {
    let report = c.doctor().await?;
    println!("{}", render_doctor(out, &report));
    Ok(if report.healthy { 0 } else { 2 })
}

async fn info(out: OutputFormat, c: &mut DaemonClient) -> CmdResult {
    let r = c.info().await?;
    println!("{}", render_info(out, &r));
    Ok(0)
}

/// `doctor` 输出渲染：JSON 走结构化序列化，table 走逐行诊断文本。
fn render_doctor(out: OutputFormat, report: &agent_shell_rpc::DoctorResult) -> String {
    match out {
        OutputFormat::Json => {
            serde_json::to_string_pretty(report).expect("DoctorResult serializable")
        }
        OutputFormat::Table => report.lines.join("\n"),
    }
}

/// `info` 输出渲染：JSON 走结构化序列化（含 backend），table 走检测摘要 + 能力位表。
fn render_info(out: OutputFormat, r: &agent_shell_rpc::InfoResult) -> String {
    match out {
        OutputFormat::Json => serde_json::to_string_pretty(r).expect("InfoResult serializable"),
        OutputFormat::Table => {
            let mut s = String::new();
            s.push_str(&r.detection);
            s.push_str("\nbackend           : ");
            s.push_str(backend_display(&r.backend));
            for (name, status) in &r.capabilities {
                s.push_str(&format!("\n{name:<24} {}", render_capability(status)));
            }
            s
        }
    }
}

/// 旧 daemon 未带结构化后端字段：CLI 只标明未上报，不推断具体后端。
fn backend_display(backend: &Option<String>) -> &str {
    backend.as_deref().unwrap_or("not reported by daemon")
}

/// 能力三态 → 终端标记。`Lazy`：首次订阅才建立，非永久不可用
/// （对应合成器 `lazy_capabilities` 声明的 `window_events`/`workspace_events`）。
fn render_capability(status: &CapabilityStatus) -> &'static str {
    match status {
        CapabilityStatus::Enabled => "✓",
        CapabilityStatus::Disabled => "✗",
        CapabilityStatus::Lazy => "⚠ (lazy)",
    }
}

// ───────────────────────── extension（GNOME Shell 扩展） ─────────────────────────

/// `extension` 子命令：status/install/enable/uninstall 均返回统一
/// [`agent_shell_rpc::ExtensionStatus`]。`status` 与 `enable` 在未就绪
/// （未安装/未启用）时退出码 2（脚本可据此判定「未就绪」），与 doctor 的
/// healthy 语义一致；`install`/`uninstall` 成功即 exit 0。
async fn extension(out: OutputFormat, c: &mut DaemonClient, cmd: ExtensionCommand) -> CmdResult {
    use ExtensionCommand as E;
    let (status, check_ready) = match cmd {
        E::Status => (c.extension_status().await?, true),
        E::Install => (c.extension_install().await?, false),
        E::Enable => (c.extension_enable().await?, true),
        E::Uninstall => (c.extension_uninstall().await?, false),
    };
    println!("{}", render_extension_status(out, &status));
    Ok(if check_ready && !(status.installed && status.enabled) {
        2
    } else {
        0
    })
}

/// `extension` 输出渲染：JSON 走结构化序列化，table 走逐行字段文本。
fn render_extension_status(out: OutputFormat, s: &agent_shell_rpc::ExtensionStatus) -> String {
    match out {
        OutputFormat::Json => {
            serde_json::to_string_pretty(s).expect("ExtensionStatus serializable")
        }
        OutputFormat::Table => {
            let mut lines = vec![
                format!("id               : {}", s.id),
                format!("installed        : {}", s.installed),
                format!("enabled          : {}", s.enabled),
            ];
            if let Some(d) = &s.dir {
                lines.push(format!("dir              : {d}"));
            }
            if let Some(n) = &s.note {
                lines.push(format!("hint             : {n}"));
            }
            lines.join("\n")
        }
    }
}

// ───────────────────────── windows / workspaces ─────────────────────────

async fn windows(out: OutputFormat, c: &mut DaemonClient, cmd: cli::WindowsCommand) -> CmdResult {
    use cli::WindowsCommand as W;
    match cmd {
        W::List { filter, match_mode } => {
            let (wins, from_cache) = c
                .windows_list(filter, match_mode.map(cli::MatchMode::as_str))
                .await?;
            emit_windows_json_or_table(out, &wins);
            eprintln!("# from_cache={from_cache}");
            Ok(0)
        }
        W::Info { target } => {
            let wins = c.windows_list(None, None).await?.0;
            let w = cli::resolve_target_entry(&target, &wins)?;
            if out == OutputFormat::Json {
                let v = c.window_info(&w.native_id).await?;
                println!("{}", serde_json::to_string_pretty(&v).expect("json"));
            } else {
                println!(
                    "id={} title={:?} app={} pid={}",
                    w.native_id, w.title, w.app_id, w.pid
                );
            }
            Ok(0)
        }
        W::Focus { target } => window_op(c, out, target, WindowOpKind::Focus, [0; 4]).await,
        W::Move { target, x, y } => {
            window_op(c, out, target, WindowOpKind::Move, [x, y, 0, 0]).await
        }
        W::Resize {
            target,
            width,
            height,
        } => window_op(c, out, target, WindowOpKind::Resize, [0, 0, width, height]).await,
        W::Minimize { target } => window_op(c, out, target, WindowOpKind::Minimize, [0; 4]).await,
        W::Restore { target } => window_op(c, out, target, WindowOpKind::Restore, [0; 4]).await,
        W::Close { target } => window_op(c, out, target, WindowOpKind::Close, [0; 4]).await,
        W::Wait {
            app_id,
            match_mode,
            timeout,
            timeout_ms,
        } => {
            let timeout_ms = timeout.or(timeout_ms).unwrap_or(15_000);
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            loop {
                let (wins, _) = c
                    .windows_list(Some(app_id.clone()), match_mode.map(cli::MatchMode::as_str))
                    .await?;
                if let Some(w) = wins.first() {
                    emit_windows_json_or_table(out, std::slice::from_ref(w));
                    return Ok(0);
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(format!(
                        "window '{app_id}' did not appear within {timeout_ms}ms"
                    ));
                }
                tokio::time::sleep(remaining.min(std::time::Duration::from_millis(200))).await;
            }
        }
    }
}

/// 定位目标并经 RPC 执行窗口写操作。ID 空间一致性由架构保证——
/// 列表与操作均走 daemon 的同一 KWin 通道，无 X11/KWin 混用可能。
async fn window_op(
    c: &mut DaemonClient,
    _out: OutputFormat,
    target: String,
    op: WindowOpKind,
    geo: [i32; 4],
) -> CmdResult {
    let wins = c.windows_list(None, None).await?.0;
    let w = cli::resolve_target_entry(&target, &wins)?;
    c.window_op(op, &w.native_id.clone(), geo).await?;
    Ok(0)
}

fn emit_windows_json_or_table(out: OutputFormat, wins: &[agent_shell_rpc::WindowEntry]) {
    match out {
        OutputFormat::Json => {
            println!("{}", format::windows_entries_json(wins));
        }
        OutputFormat::Table => print!("{}", format::windows_entries_table(wins)),
    }
}

async fn workspaces(
    out: OutputFormat,
    c: &mut DaemonClient,
    cmd: cli::WorkspacesCommand,
) -> CmdResult {
    match cmd {
        cli::WorkspacesCommand::List => {
            let ws = c.workspaces_list().await?;
            match out {
                OutputFormat::Json => println!("{}", format::workspaces_entries_json(&ws)),
                OutputFormat::Table => print!("{}", format::workspaces_entries_table(&ws)),
            }
        }
        cli::WorkspacesCommand::Switch { id } => c.workspace_switch(&id).await?,
    }
    Ok(0)
}

// ───────────────────────── input ─────────────────────────

/// 输入注入：成功时打印实际生效的后端名（原生协议 / libei / ydotool / …）。
///
/// 只报告"哪个通道完成注入"：注入失败走 RPC 错误路径（非 0 退出码 + 错误行），
/// 因而 stdout 有输出即代表注入已被某后端接受——`rc=0 且无任何输出` 不再可能
/// 与"静默 no-op"混淆。
async fn input(out: OutputFormat, c: &mut DaemonClient, cmd: cli::InputCommand) -> CmdResult {
    use agent_shell_rpc::InputKind::*;
    let backend = match cmd {
        cli::InputCommand::Key { combo } => {
            cli::parse_key_combo(&combo)?; // 语法校验在 CLI（快速失败）
            c.input(Key, json!({ "combo": combo })).await?
        }
        cli::InputCommand::Type { text } => c.input(TypeText, json!({ "text": text })).await?,
        cli::InputCommand::Click { button, at } => {
            let at_v = at.as_deref().map(cli::parse_xy_json).transpose()?;
            c.input(Click, json!({ "button": button, "at": at_v }))
                .await?
        }
        cli::InputCommand::Scroll { dx, dy } => {
            c.input(Scroll, json!({ "dx": dx, "dy": dy })).await?
        }
    };
    match out {
        OutputFormat::Json => println!("{}", json!({ "ok": true, "backend": backend })),
        OutputFormat::Table => println!("injected via {backend}"),
    }
    Ok(0)
}

// ───────────────────────── screenshot ─────────────────────────

/// `--area` 非负校验：负坐标在 clap 层已放行解析（`allow_negative_numbers`），
/// 此处给领域内报错——否则用户只会看到 `unexpected argument '-5'`。
fn validate_area(area: [i32; 4]) -> Result<[i32; 4], String> {
    let [x, y, w, h] = area;
    if x < 0 || y < 0 || w < 0 || h < 0 {
        return Err(format!(
            "area coordinates must be non-negative, got X={x} Y={y} W={w} H={h}"
        ));
    }
    Ok(area)
}

async fn screenshot(c: &mut DaemonClient, cmd: cli::ScreenshotCommand) -> CmdResult {
    // --area 接线：X,Y,W,H 直传 daemon 裁剪。非负已在 `dispatch_command`
    // 连接前预校验，此处仅做 Vec → 数组形状转换。
    let area = cmd.area.map(|v| [v[0], v[1], v[2], v[3]]);
    let wait_ms = cmd.wait.saturating_mul(1000).clamp(
        agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
        agent_shell_rpc::MAX_CAPTURE_WAIT_MS,
    );
    let r = c.screenshot(cmd.window, area, &cmd.output, wait_ms).await?;
    println!("saved {} ({}x{})", r.path, r.width, r.height);
    Ok(0)
}

// ───────────────────────── a11y ─────────────────────────

async fn a11y(c: &mut DaemonClient, cmd: cli::A11yCommand) -> CmdResult {
    match cmd {
        cli::A11yCommand::Status => {
            let r = c.a11y_status().await?;
            println!("{}", r.detail);
            Ok(if r.available { 0 } else { 2 })
        }
        cli::A11yCommand::Query {
            role,
            name,
            all,
            fail_on_empty,
        } => {
            let r = c.a11y_query(role, name, all).await?;
            println!("{}", serde_json::to_string_pretty(&r).expect("json"));
            Ok(a11y_query_exit_code(r.count, fail_on_empty))
        }
        cli::A11yCommand::Click { path, bus } | cli::A11yCommand::Action { path, bus } => {
            c.a11y_action(bus.as_deref(), &path).await?;
            println!("action dispatched: {path}");
            Ok(0)
        }
    }
}

/// `a11y query` 的退出码决策：零命中不再是错误——RPC 成功即 exit 0，
/// 空结果照常打印；仅当调用方显式传入 `--fail-on-empty` 时才把零命中
/// 视为失败（exit 2）。这样脚本可通过退出码区分「无匹配」与「命令出错」
/// （后者走 `run()` 的 `Err` 路径，exit 1）。
fn a11y_query_exit_code(count: usize, fail_on_empty: bool) -> i32 {
    if count > 0 {
        0
    } else if fail_on_empty {
        2
    } else {
        0
    }
}

// ───────────────────────── events ─────────────────────────

async fn events(c: &mut DaemonClient, cmd: cli::EventsCommand) -> CmdResult {
    use cli::EventsCommand as E;
    match cmd {
        E::Subscribe { filter } => {
            c.subscribe(filter).await?;
        }
        E::Unsubscribe { id } => {
            c.call(method::EVENTS_UNSUBSCRIBE, json!({ "subscriber_id": id }))
                .await?;
        }
        E::Replay { filter } => {
            let params = filter
                .map(|f| json!({ "filter": f }))
                .unwrap_or(Value::Null);
            let r = c.call(method::EVENTS_REPLAY, params).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── daemon ─────────────────────────

async fn daemon_cmd(c: &mut DaemonClient, cmd: cli::DaemonCommand) -> CmdResult {
    match cmd {
        cli::DaemonCommand::Status => {
            let r = c.call0(method::DAEMON_STATUS).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::DaemonCommand::Sessions => {
            let r = c.call0(method::DAEMON_SESSIONS).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── security ─────────────────────────

/// `security.*` 策略面 RPC 透传（§22.7 D6）。
///
/// daemon 侧 status/audit 只读、免普通级别 gate；grant/revoke 是提权原语，
/// 按 caller_id 门禁（仅 `"*"` 本地调用方放行，见 daemon `dispatch.rs`
/// `check_management_permission`）。CLI 子进程未注入 `AGENT_SHELL_AGENT_ID`
/// 时即以 `"*"` 运行，具备管理面权限。
///
/// 方法名与参数形状由纯函数 [`security_request`] 产出，测试锚定其契约。
async fn security_cmd(c: &mut DaemonClient, cmd: cli::SecurityCommand) -> CmdResult {
    let (method_name, params) = security_request(&cmd);
    let r = if params.is_null() {
        c.call0(method_name).await?
    } else {
        c.call(method_name, params).await?
    };
    println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
    Ok(0)
}

/// `security.*` 分派表：子命令 → (RPC 方法名, 参数)。独立纯函数，
/// 供测试锚定方法名与参数形状；audit 省略键约定由 `security_audit_params`
/// 保证（与 `a11y.query` 同源约定）。
fn security_request(cmd: &cli::SecurityCommand) -> (&'static str, Value) {
    match cmd {
        cli::SecurityCommand::Status => (method::SECURITY_STATUS, Value::Null),
        cli::SecurityCommand::Grant { agent_id, level } => (
            method::SECURITY_GRANT,
            json!({ "agent_id": agent_id, "level": level }),
        ),
        cli::SecurityCommand::Revoke { agent_id } => {
            (method::SECURITY_REVOKE, json!({ "agent_id": agent_id }))
        }
        cli::SecurityCommand::Audit {
            agent_id,
            op,
            decision,
            result,
        } => (
            method::SECURITY_AUDIT,
            security_audit_params(
                agent_id.as_deref(),
                op.as_deref(),
                decision.as_deref(),
                *result,
            ),
        ),
    }
}

/// `security.audit` 参数构造：`None` 过滤条件省略键，而非序列化为 JSON
/// `null`（与 `a11y.query` 同约定；daemon 空串 / 缺键 = 不限制该维度）。
fn security_audit_params(
    agent_id: Option<&str>,
    op: Option<&str>,
    decision: Option<&str>,
    result: Option<bool>,
) -> Value {
    let mut params = serde_json::Map::new();
    if let Some(v) = agent_id {
        params.insert("agent_id".into(), json!(v));
    }
    if let Some(v) = op {
        params.insert("op".into(), json!(v));
    }
    if let Some(v) = decision {
        params.insert("decision".into(), json!(v));
    }
    if let Some(v) = result {
        params.insert("result".into(), json!(v));
    }
    Value::Object(params)
}

// ───────────────────────── ime ─────────────────────────

async fn ime(c: &mut DaemonClient, cmd: cli::ImeCommand) -> CmdResult {
    match cmd {
        cli::ImeCommand::Engine(cli::ImeEngineCommand::List) => {
            let r = c.call0(method::IME_ENGINE_LIST).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::ImeCommand::Engine(cli::ImeEngineCommand::Set { engine }) => {
            c.call(method::IME_ENGINE_SET, json!({ "engine": engine }))
                .await?;
        }
        cli::ImeCommand::Engine(cli::ImeEngineCommand::Current) => {
            let r = c.call0(method::IME_ENGINE_CURRENT).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::ImeCommand::Type { text } => {
            let r = c.call(method::IME_TYPE, json!({ "text": text })).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── brightness ─────────────────────────

async fn brightness(c: &mut DaemonClient, cmd: cli::BrightnessCommand) -> CmdResult {
    match cmd.value {
        Some(v) => {
            let r = c
                .call_rpc(method::BRIGHTNESS_SET, json!({ "value": v }))
                .await;
            match r {
                Ok(_) => Ok(0),
                Err(e) => brightness_rpc_error(e),
            }
        }
        None => {
            let r = c.call_rpc(method::BRIGHTNESS_GET, Value::Null).await;
            match r {
                Ok(v) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    Ok(0)
                }
                Err(e) => brightness_rpc_error(e),
            }
        }
    }
}

/// brightness RPC 错误 → `CmdResult`：无后端（1002 BackendUnavailable）→
/// exit 2；其余（含 1005 BackendError 执行/写失败）保留 `rpc error N: …`
/// 形态交 `run` 统一打印（exit 1）。与 daemon 侧 `brightness_error` 的
/// BackendUnavailable/BackendError 区分对齐。
fn brightness_rpc_error(e: CallError) -> CmdResult {
    match &e {
        CallError::Rpc { code, message } if *code == RpcErrorCode::BackendUnavailable as i32 => {
            eprintln!("error: {message}");
            Ok(2)
        }
        other => Err(other.to_string()),
    }
}

// ───────────────────────── file ─────────────────────────

async fn file_cmd(c: &mut DaemonClient, cmd: cli::FileCommand) -> CmdResult {
    match cmd {
        cli::FileCommand::Pick => {
            let r = c.call0(method::FILE_PICK).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        // 写侧同样回显 daemon 载荷：未接线时回执 status=not_implemented，
        // 静默 rc=0 会被消费方读成「已生效」（§21.35 占位回执以状态字段判定）。
        cli::FileCommand::Trash { path } => {
            let r = c.call(method::FILE_TRASH, json!({ "path": path })).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::FileCommand::OpenDirectory { path } => {
            let r = c
                .call(method::FILE_OPEN_DIR, json!({ "path": path }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── mime ─────────────────────────

async fn mime_cmd(c: &mut DaemonClient, cmd: cli::MimeCommand) -> CmdResult {
    match cmd {
        cli::MimeCommand::Get { mime } => {
            let r = c.call(method::MIME_GET, json!({ "mime": mime })).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        // 写侧回显回执：未接线时 status=not_implemented，退出码零不得作为成功判据。
        cli::MimeCommand::Set { mime, app } => {
            let r = c
                .call(method::MIME_SET, json!({ "mime": mime, "app": app }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::MimeCommand::DefaultBrowser => {
            let r = c.call0(method::MIME_DEFAULT_BROWSER).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── bluetooth ─────────────────────────

async fn bluetooth(c: &mut DaemonClient, cmd: cli::BluetoothCommand) -> CmdResult {
    match cmd {
        cli::BluetoothCommand::Scan => {
            let r = c.call0(method::BLUETOOTH_SCAN).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        // 写侧回显回执：未接线时 status=not_implemented，退出码零不得作为成功判据。
        cli::BluetoothCommand::Connect { address } => {
            let r = c
                .call(method::BLUETOOTH_CONNECT, json!({ "address": address }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::BluetoothCommand::Disconnect { address } => {
            let r = c
                .call(method::BLUETOOTH_DISCONNECT, json!({ "address": address }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::BluetoothCommand::List => {
            let r = c.call0(method::BLUETOOTH_LIST).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── software ─────────────────────────

async fn software(c: &mut DaemonClient, cmd: cli::SoftwareCommand) -> CmdResult {
    match cmd {
        cli::SoftwareCommand::Flatpak(cli::FlatpakCommand::List) => {
            let r = c.call0(method::FLATPAK_LIST).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::SoftwareCommand::Flatpak(cli::FlatpakCommand::Install { app_id }) => {
            let r = c
                .call(method::FLATPAK_INSTALL, json!({ "app_id": app_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::SoftwareCommand::Updates => {
            let r = c.call0(method::SOFTWARE_UPDATES).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── touchpad ─────────────────────────

async fn touchpad(c: &mut DaemonClient, cmd: cli::TouchpadCommand) -> CmdResult {
    // 写侧同样回显 daemon 载荷：未接线时回执 status=not_implemented，
    // 静默 rc=0 会被消费方读成「已生效」（§21.35 占位回执以状态字段判定）。
    match cmd {
        cli::TouchpadCommand::Status => {
            let r = c.call0(method::TOUCHPAD_STATUS).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::TouchpadCommand::On => {
            let r = c
                .call(method::TOUCHPAD_SET, json!({ "enabled": true }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::TouchpadCommand::Off => {
            let r = c
                .call(method::TOUCHPAD_SET, json!({ "enabled": false }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::TouchpadCommand::NaturalScroll { state } => {
            let enabled = match state.as_str() {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                _ => {
                    return Err(format!(
                        "invalid natural-scroll state: {state} (expected on/off)"
                    ))
                }
            };
            let r = c
                .call(method::TOUCHPAD_SET, json!({ "natural_scroll": enabled }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── kbd ─────────────────────────

async fn kbd(c: &mut DaemonClient, cmd: cli::KbdCommand) -> CmdResult {
    match cmd {
        cli::KbdCommand::Layout(cli::KbdLayoutCommand::List) => {
            let r = c.call0(method::KBD_LAYOUT_LIST).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        // 写侧回显回执：未接线时 status=not_implemented，退出码零不得作为成功判据。
        cli::KbdCommand::Layout(cli::KbdLayoutCommand::Set { layout }) => {
            let r = c
                .call(method::KBD_LAYOUT_SET, json!({ "layout": layout }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── secret ─────────────────────────

async fn secret(c: &mut DaemonClient, cmd: cli::SecretCommand) -> CmdResult {
    // 写/读都回显 daemon 载荷：secret 后端未实现时回执 `status=not_implemented`
    // （§21.32 待接线），静默 rc=0 会被读成「已写入」。
    let r = match cmd {
        cli::SecretCommand::Set { key, value } => {
            c.call(method::SECRET_SET, json!({ "key": key, "value": value }))
                .await?
        }
        cli::SecretCommand::Get { key } => {
            c.call(method::SECRET_GET, json!({ "key": key })).await?
        }
    };
    println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
    Ok(0)
}

// ───────────────────────── shortcut ─────────────────────────

async fn shortcut(c: &mut DaemonClient, cmd: cli::ShortcutCommand) -> CmdResult {
    match cmd {
        cli::ShortcutCommand::Bind { combo, action } => {
            let r = c
                .call(
                    method::SHORTCUT_BIND,
                    json!({ "combo": combo, "action": action }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::ShortcutCommand::Trigger { combo } => {
            let r = c
                .call(method::SHORTCUT_TRIGGER, json!({ "combo": combo }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── timer ─────────────────────────

async fn timer(c: &mut DaemonClient, cmd: cli::TimerCommand) -> CmdResult {
    match cmd {
        cli::TimerCommand::List => {
            let r = c.call0(method::TIMER_LIST).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        cli::TimerCommand::Next { name } => {
            let r = c.call(method::TIMER_NEXT, json!({ "name": name })).await?;
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
    }
    Ok(0)
}

// ───────────────────────── service / log（rootd 特权链路，§23.4） ─────────────────────────

/// `service.control` 扩展动作（enable/disable/reload）共用的错误映射：
/// rootd 未安装/校验失败/系统调用失败 → 干净 stderr + exit 1，polkit 拒绝 →
/// exit 2；其余错误保留 `rpc error N: …` 原始形态，由 `run` 统一打印。
async fn service_extended(c: &mut DaemonClient, action: &str, unit: &str) -> CmdResult {
    match c
        .call(
            method::SERVICE_CONTROL,
            json!({ "action": action, "unit": unit }),
        )
        .await
    {
        Ok(_) => {
            println!("service {action} {unit}: accepted");
            Ok(0)
        }
        Err(e) => match process_rootd_error(&e) {
            Some((code, msg)) => {
                eprintln!("error: {msg}");
                Ok(code)
            }
            None => Err(e),
        },
    }
}

async fn service_cmd(c: &mut DaemonClient, cmd: cli::ServiceCommand) -> CmdResult {
    match cmd {
        cli::ServiceCommand::Start { unit } => {
            let _ = c
                .call(
                    method::SERVICE_CONTROL,
                    json!({ "action": "start", "unit": unit }),
                )
                .await?;
            println!("service start {unit}: accepted");
            Ok(0)
        }
        cli::ServiceCommand::Stop { unit } => {
            let _ = c
                .call(
                    method::SERVICE_CONTROL,
                    json!({ "action": "stop", "unit": unit }),
                )
                .await?;
            println!("service stop {unit}: accepted");
            Ok(0)
        }
        cli::ServiceCommand::Restart { unit } => {
            let _ = c
                .call(
                    method::SERVICE_CONTROL,
                    json!({ "action": "restart", "unit": unit }),
                )
                .await?;
            println!("service restart {unit}: accepted");
            Ok(0)
        }
        cli::ServiceCommand::Enable { unit } => service_extended(c, "enable", &unit).await,
        cli::ServiceCommand::Disable { unit } => service_extended(c, "disable", &unit).await,
        cli::ServiceCommand::Reload { unit } => service_extended(c, "reload", &unit).await,
        cli::ServiceCommand::DaemonReload => match c.call0(method::DAEMON_RELOAD).await {
            Ok(_) => {
                println!("daemon-reload: accepted");
                Ok(0)
            }
            Err(e) => match process_rootd_error(&e) {
                Some((code, msg)) => {
                    eprintln!("error: {msg}");
                    Ok(code)
                }
                None => Err(e),
            },
        },
    }
}

/// `kill` 命令（rootd ProcessKill，§23.4）。
///
/// 错误分两类处理：
/// - rootd 直传的校验/系统调用错误（BackendError 1005）与 rootd 未安装
///   （BackendUnavailable 1002）——映射为 issue 错误表要求的干净信息；
/// - 其余错误（权限 gate ConfirmationRequired、daemon 连接失败等）保留
///   `rpc error N: …` 原始形态，由 `run` 统一 `error: {e}` 打印。
async fn kill_cmd(c: &mut DaemonClient, pid: i32, signal: i32) -> CmdResult {
    match c
        .call(
            method::PROCESS_KILL,
            json!({ "pid": pid, "signal": signal }),
        )
        .await
    {
        Ok(_) => {
            println!("kill {pid} (signal {signal}): accepted");
            Ok(0)
        }
        Err(e) => match process_rootd_error(&e) {
            Some((code, msg)) => {
                eprintln!("error: {msg}");
                Ok(code)
            }
            None => Err(e),
        },
    }
}

/// `pkg` 命令组（rootd PackageInstall/Remove/Update/Refresh，§23.4）。
///
/// rootd 返回 `{job_id, pm}`（pm = 检测到的包管理器类型）。无 `--wait`
/// 时打印排队信息即退出；`--wait` 时复用 [`wait_for_job`] 轮询至完成。
/// 错误分两类：rootd 直传错误走 [`process_rootd_error`] 干净映射，
/// 其余（权限 gate、daemon 连接失败等）保留原始 RPC 错误形态。
async fn pkg_cmd(c: &mut DaemonClient, cmd: cli::PkgCommand) -> CmdResult {
    let (m, packages, wait) = match cmd {
        cli::PkgCommand::Install { packages, wait } => (method::PACKAGE_INSTALL, packages, wait),
        cli::PkgCommand::Remove { packages, wait } => (method::PACKAGE_REMOVE, packages, wait),
        cli::PkgCommand::Update { packages, wait } => (method::PACKAGE_UPDATE, packages, wait),
        cli::PkgCommand::Refresh { wait } => (method::PACKAGE_REFRESH, Vec::new(), wait),
    };
    pkg_cmd_impl(c, m, packages, wait).await
}

/// `pkg_cmd` 的公共实现：调用 → 取 job_id/pm → 按需等待。
async fn pkg_cmd_impl(
    c: &mut DaemonClient,
    m: &str,
    packages: Vec<String>,
    wait: bool,
) -> CmdResult {
    let params = if m == method::PACKAGE_REFRESH {
        json!({})
    } else {
        json!({ "packages": packages })
    };
    let v = match c.call(m, params).await {
        Ok(v) => v,
        Err(e) => {
            return match process_rootd_error(&e) {
                Some((code, msg)) => {
                    eprintln!("error: {msg}");
                    Ok(code)
                }
                None => Err(e),
            }
        }
    };
    let job_id = v
        .get("job_id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("malformed response (missing job_id): {v}"))?;
    let pm = v.get("pm").and_then(Value::as_str).unwrap_or("unknown");
    if !wait {
        println!("job {job_id} queued (pm: {pm})");
        return Ok(0);
    }
    match wait_for_job(c, job_id).await {
        Ok(true) => {
            println!("job {job_id} completed successfully");
            Ok(0)
        }
        Ok(false) => {
            let st = c
                .job_status(job_id)
                .await
                .unwrap_or_else(|_| serde_json::json!({}));
            eprintln!("{}", pkg_failed_job_line(&st));
            Ok(1)
        }
        Err(e) if e.contains("did not finish within") => {
            eprintln!("error: job timed out");
            Ok(1)
        }
        Err(e) => Err(e),
    }
}

/// 构造 `--wait` 失败时的 job 摘要行。
fn pkg_failed_job_line(v: &Value) -> String {
    let code = v
        .get("exit_code")
        .and_then(Value::as_i64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".into());
    let stderr = v.get("stderr").and_then(Value::as_str).unwrap_or("");
    format!("error: job failed (exit {code}): {stderr}")
}

/// `log` 查询的 CLI 侧超时（秒）：作为最外层兜底，防止 daemon 本身无响应
/// 时 CLI 进程永久挂起。必须严格大于 daemon→rootd 的 zbus `method_timeout`
/// （`daemon/src/rootd_client.rs`，90s）——rootd `JOURNAL_QUERY_TIMEOUT` 60s
/// 最先触发，其次 daemon zbus 90s 错误会先传播回 CLI，本常量仅覆盖 daemon
/// 进程自身卡死的罕见情况，不会抢在 daemon 的超时错误之前误报。
const LOG_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(91);

/// rootd 特权链路调用预算：严格大于 daemon→rootd 的 90s method timeout，
/// 让内层错误先返回（C-144）；普通命令仍用 5s 默认预算。
const ROOTD_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(91);

/// `log` 查询 CLI 侧超时后的用户可读错误信息。
fn log_query_timeout_error() -> String {
    format!(
        "call to daemon timed out after {}s (daemon may be unresponsive)",
        LOG_QUERY_TIMEOUT.as_secs()
    )
}

async fn log_cmd(c: &mut DaemonClient, cmd: cli::LogCommand) -> CmdResult {
    // --filter 是 clap 捕获的字符串，必须解析为 JSON 对象后再嵌入 RPC 参数。
    // 若直接传字符串，daemon 会二次序列化——rootd journal_query 收到
    // `"{\"unit\":\"sshd\"}"` 字符串字面量而非对象，`is_object()` 拒绝。
    let filter = parse_log_filter(&cmd.filter)?;
    let r = tokio::time::timeout(
        LOG_QUERY_TIMEOUT,
        c.call(method::SYSTEM_LOG_VIEW, json!({ "filter": filter })),
    )
    .await
    .map_err(|_| log_query_timeout_error())??;
    // system_log_view 的错误由 RPC error 层处理（call() 已返回 Err）。
    println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
    Ok(0)
}

/// 文件系统挂载/卸载（rootd Mount/Unmount，§23.4）。
async fn fs_cmd(c: &mut DaemonClient, cmd: cli::FsCommand) -> CmdResult {
    match cmd {
        cli::FsCommand::Mount {
            device,
            target,
            fstype,
            options,
        } => {
            let r = c
                .call_rpc(
                    method::MOUNT,
                    json!({
                        "device": device,
                        "target": target,
                        "fstype": fstype,
                        "options": options.unwrap_or_default(),
                    }),
                )
                .await;
            match r {
                Ok(_) => {
                    println!("mount {device} → {target} (fstype {fstype}): accepted");
                    Ok(0)
                }
                Err(e) => fs_rpc_error(e),
            }
        }
        cli::FsCommand::Unmount { target } => {
            let r = c
                .call_rpc(method::UNMOUNT, json!({ "target": target }))
                .await;
            match r {
                Ok(_) => {
                    println!("unmount {target}: accepted");
                    Ok(0)
                }
                Err(e) => fs_rpc_error(e),
            }
        }
    }
}

/// fs 命令 RPC 错误 → `CmdResult`：polkit 拒绝映射为 exit 2 与固定
/// stderr，其余沿用统一 `rpc error {code}: {message}` + exit 1。
fn fs_rpc_error(e: CallError) -> CmdResult {
    match &e {
        CallError::Rpc { code, message } if is_auth_required(*code, message) => {
            eprintln!("error: authentication required: {}", MOUNT_POLKIT_ACTION);
            Ok(2)
        }
        _ => Err(e.to_string()),
    }
}

/// 判定 RPC 错误是否为 mount/unmount 的授权拒绝。
///
/// daemon 把 rootd 的 polkit 拒绝、polkit 基础设施故障与挂载失败都折叠为
/// 1005，仅消息可区分：`polkit denied action:` 是明确拒绝，`polkit check:` /
/// `polkit proxy:` 是 polkitd 不可达等授权协商故障，均归入授权拒绝；其余
/// 1005（挂载失败、相对路径拒绝等）仍为普通后端错误。1004/1006 按语义直接
/// 视为授权拒绝。
fn is_auth_required(code: i32, message: &str) -> bool {
    matches!(code, 1004 | 1006)
        || (code == 1005
            && (message.contains(&format!("polkit denied action: {MOUNT_POLKIT_ACTION}"))
                || message.contains("polkit check:")
                || message.contains("polkit proxy:")))
}

// ───────────────────────── job（rootd 特权链路，§23.4） ─────────────────────────

/// `wait_for_job` / `job_cmd` 的 job 状态来源抽象——生产走
/// `DaemonClient.call(method::JOB_STATUS)`，测试以脚本化 mock 驱动各分支。
trait JobStatusSource {
    async fn job_status(&mut self, job_id: &str) -> Result<Value, String>;
}

impl JobStatusSource for DaemonClient {
    async fn job_status(&mut self, job_id: &str) -> Result<Value, String> {
        self.call(method::JOB_STATUS, json!({ "job_id": job_id }))
            .await
    }
}

/// `job status` 查询：输出 rootd 返回的完整 JSON（found/method/progress/
/// done/success/exit_code/stderr）。RPC 成功即退出码 0（无论 found 真假）。
async fn job_cmd(c: &mut DaemonClient, cmd: cli::JobCommand) -> CmdResult {
    let cli::JobCommand::Status { job_id } = cmd;
    let out = job_status_outcome(c.job_status(&job_id).await)?;
    println!("{out}");
    Ok(0)
}

/// `job status` 的展示与退出码决策：RPC 成功 → pretty JSON（退出 0，
/// 无论 found 真假）；RPC 失败 → 错误上抛（`run()` 打印并退出 1）。
fn job_status_outcome(rpc: Result<Value, String>) -> Result<String, String> {
    rpc.map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
}

/// `job status` 轮询的超时（秒）。
const JOB_POLL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// `job status` 轮询间隔（毫秒）。
const JOB_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 轮询 `job.status` 直到 `done=true`，返回 `success`。
///
/// 供 `pkg --wait` 复用。超时 300s 返回错误。
pub async fn wait_for_job(client: &mut DaemonClient, job_id: &str) -> Result<bool, String> {
    wait_for_job_impl(client, job_id, JOB_POLL_TIMEOUT, JOB_POLL_INTERVAL).await
}

/// 轮询实现（间隔/超时可注入，供测试驱动）。
///
/// `found=false` 只可能是「从未成功观测到」或「观测到后被 rootd drain」。
/// 两种情况下本函数都无法给出确定的 `success` 值：rootd 已保留完成
/// job 的最终快照缓存（见 `rootd` `job_drain_done`），正常轮询到
/// `done=true` 时才返回成功；此处落在缓存兜底之外的 drain 窗口，只能
/// 诚实报错，绝不猜测一个布尔值（会把成功 job 误报为失败）。
async fn wait_for_job_impl<S: JobStatusSource>(
    src: &mut S,
    job_id: &str,
    timeout: std::time::Duration,
    interval: std::time::Duration,
) -> Result<bool, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let v = src.job_status(job_id).await?;
        match v.get("found").and_then(Value::as_bool) {
            Some(true) => {
                if v.get("done").and_then(Value::as_bool) == Some(true) {
                    return job_success(&v);
                }
            }
            Some(false) => {
                return Err("job drained before completion result observed".into());
            }
            None => {
                return Err(format!(
                    "job.status returned malformed response (missing `found`): {v}"
                ))
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "job {job_id} did not finish within {}s",
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(interval).await;
    }
}

/// 从响应中取 `success` 布尔（缺省即 malformed 响应）。
fn job_success(v: &Value) -> Result<bool, String> {
    v.get("success")
        .and_then(Value::as_bool)
        .ok_or_else(|| "job.status response missing `success`".to_string())
}

/// 把 `--filter` 原始字符串解析为 JSON 对象（§23.4 JournalQuery 参数契约）。
fn parse_log_filter(raw: &str) -> Result<Value, String> {
    let v: Value =
        serde_json::from_str(raw).map_err(|e| format!("--filter must be a JSON object: {e}"))?;
    if !v.is_object() {
        return Err("--filter must be a JSON object".into());
    }
    Ok(v)
}

/// `hostname set` 命令（rootd HostnameSet，§23.4）。
///
/// 错误分两类处理：
/// - rootd 直传的校验/系统调用错误（BackendError 1005）与 rootd 未安装
///   （BackendUnavailable 1002）——映射为 issue 错误表要求的干净信息；
/// - 其余错误（权限 gate ConfirmationRequired、daemon 连接失败等）保留
///   `rpc error N: …` 原始形态，由 `run` 统一 `error: {e}` 打印。
async fn hostname_cmd(c: &mut DaemonClient, cmd: cli::HostnameCommand) -> CmdResult {
    let name = match cmd {
        cli::HostnameCommand::Set { name } => name,
    };
    match c
        .call(method::HOSTNAME_SET, json!({ "hostname": name }))
        .await
    {
        Ok(_) => {
            println!("hostname set {name}: accepted");
            Ok(0)
        }
        Err(e) => match process_rootd_error(&e) {
            Some((code, msg)) => {
                eprintln!("error: {msg}");
                Ok(code)
            }
            None => Err(e),
        },
    }
}

/// 把 rootd 链路的 daemon 层错误映射为 issue 错误表规定的 (退出码, stderr 信息)。
///
/// 传输形态（daemon → CLI）：
/// - `rpc error 1002: rootd not installed — privileged operation unavailable`
/// - `rpc error 1005: rootd: org.freedesktop.DBus.Error.Failed: <rootd detail>`
/// - `rpc error 1005: rootd: org.freedesktop.DBus.Error.AuthFailed: polkit denied action: com.agentshell.hostname.set`
///
/// 返回 `None` 表示非本链路错误，交通用 RPC 错误路径。
fn process_rootd_error(e: &str) -> Option<(i32, String)> {
    // 剥通用 RPC 错误前缀 `rpc error <code>: `；传输层错误无此前缀，原样保留。
    let body = e.split_once(": ").map(|(_, rest)| rest).unwrap_or(e);
    if body.contains("rootd not installed") {
        return Some((
            1,
            "rootd not installed — privileged operation unavailable".into(),
        ));
    }
    let zbus = body.strip_prefix("rootd: ")?;
    // 剥 zbus 方法错误名（`org.freedesktop.DBus.Error.*: `），只留 rootd 原文。
    let detail = zbus.split_once(": ").map(|(_, d)| d).unwrap_or(zbus);
    if let Some(action) = detail.strip_prefix("polkit denied action: ") {
        return Some((2, format!("authentication required: {action}")));
    }
    // hostnamectl 失败保留 `rootd: ` 前缀与 zbus 错误名（issue 错误表
    // `error: rootd: <zbus error>`）；校验类错误剥前缀后干净输出。
    if detail.starts_with("hostnamectl failed") {
        return Some((1, body.to_string()));
    }
    Some((1, detail.to_string()))
}

/// `sysctl set` 成功输出行（CLI 打印与回归单测共用）。
fn sysctl_set_accepted_line(key: &str, value: &str) -> String {
    format!("sysctl set {key}={value}: accepted")
}

/// `sysctl` 命令（rootd SysctlGet/Set，§23.4）。
///
/// daemon 侧已把 polkit 拒绝映射为专用认证错误码 1007，故 CLI 侧按码分派：
/// 1007 → exit 2；其余错误保留 `rpc error N: …` 形态交 `run` 统一打印（exit 1）。
async fn sysctl_cmd(c: &mut DaemonClient, cmd: cli::SysctlCommand) -> CmdResult {
    match cmd {
        cli::SysctlCommand::Get { key } => {
            let r = c.call_rpc(method::SYSCTL_GET, json!({ "key": key })).await;
            match r {
                Ok(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "sysctl.get: malformed response".to_string())?;
                    println!("{s}");
                    Ok(0)
                }
                Err(e) => sysctl_rpc_error(e),
            }
        }
        cli::SysctlCommand::Set { key, value } => {
            let r = c
                .call_rpc(method::SYSCTL_SET, json!({ "key": key, "value": value }))
                .await;
            match r {
                Ok(_) => {
                    println!("{}", sysctl_set_accepted_line(&key, &value));
                    Ok(0)
                }
                Err(e) => sysctl_rpc_error(e),
            }
        }
    }
}

/// sysctl RPC 错误 → `CmdResult`：认证要求（1007）→ exit 2；其余交
/// `process_rootd_error` 剥 RPC/rootd 前缀后打印（exit 1）；非本链路错误
/// 保留 `rpc error N: …` 形态交 `run` 统一打印（exit 1）。
fn sysctl_rpc_error(e: CallError) -> CmdResult {
    if let CallError::Rpc { code, message } = &e {
        if *code == RpcErrorCode::AuthenticationRequired as i32 {
            eprintln!("error: {message}");
            return Ok(2);
        }
    }
    match process_rootd_error(&e.to_string()) {
        Some((code, msg)) => {
            eprintln!("error: {msg}");
            Ok(code)
        }
        None => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        a11y_query_exit_code, brightness_rpc_error, command_call_timeout, dispatch,
        is_auth_required, job_status_outcome, log_query_timeout_error, parse_log_filter,
        pkg_failed_job_line, process_rootd_error, render_capability, render_doctor,
        render_extension_status, render_info, security_audit_params, security_request,
        socket_endpoint, sysctl_rpc_error, sysctl_set_accepted_line, validate_area,
        wait_for_job_impl, JobStatusSource, EXTENSION_RPC_TIMEOUT, LOG_QUERY_TIMEOUT,
    };
    use crate::client::CallError;
    use crate::test_support::{FakeDaemon, Reply};
    use crate::{CapabilityStatus, OutputFormat, RpcErrorCode};
    use agent_shell_rpc::{method, MOUNT_POLKIT_ACTION};
    use agent_shell_rpc::{DoctorResult, InfoResult};
    use clap::Parser;
    use serde_json::{json, Value};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::Duration;

    /// 测试窗口条目：命令面表格/JSON 渲染与目标解析都依赖它。
    fn window_entry() -> Value {
        json!({
            "native_id": "0x1",
            "title": "Editor",
            "app_id": "kate",
            "pid": 42,
            "x": 0,
            "y": 0,
            "width": 800,
            "height": 600,
            "workspace": "1",
            "stacking_order": 1,
            "states": ["Maximized"],
            "window_type": "Normal",
            "keep_above": false
        })
    }

    /// 各子命令默认需要的 daemon 应答；未列出的方法回空对象。
    fn default_reply(method_name: &str) -> Reply {
        match method_name {
            method::INFO => Reply::result(json!({
                "detection": "KDE (wayland)",
                "backend": "kwin-compositor",
                "capabilities": [["window_management", "enabled"]]
            })),
            method::WINDOWS_LIST => Reply::result(json!({
                "windows": [window_entry()],
                "from_cache": false
            })),
            method::WORKSPACES_LIST => Reply::result(json!({
                "workspaces": [
                    {"id": "1", "name": "Main", "number": 1, "is_active": true},
                    {"id": "2", "name": "Web", "number": 2, "is_active": false}
                ]
            })),
            method::INPUT_SEND => Reply::result(json!({"backend": "libei"})),
            method::SCREENSHOT_CAPTURE => Reply::result(json!({
                "width": 800, "height": 600, "path": "/tmp/shot.ppm"
            })),
            method::A11Y_STATUS => Reply::result(json!({
                "available": true, "detail": "Registry ready"
            })),
            method::A11Y_QUERY => Reply::result(json!({
                "count": 1,
                "elements": [{
                    "bus_name": "org.kde.kate",
                    "path": "/org/a11y/atspi/accessible/1",
                    "name": "Save",
                    "role": "push button",
                    "role_code": 43,
                    "states": 0
                }]
            })),
            method::EXTENSION_STATUS
            | method::EXTENSION_INSTALL
            | method::EXTENSION_ENABLE
            | method::EXTENSION_UNINSTALL => Reply::result(json!({
                "id": "agent-shell-bridge@tsic.top",
                "installed": true,
                "enabled": true,
                "dir": "/home/u/.local/share/gnome-shell/extensions/agent-shell-bridge@tsic.top",
                "note": null
            })),
            method::PACKAGE_INSTALL
            | method::PACKAGE_REMOVE
            | method::PACKAGE_UPDATE
            | method::PACKAGE_REFRESH => Reply::result(json!({"job_id": "job-1", "pm": "apt"})),
            method::JOB_STATUS => Reply::result(json!({
                "found": true,
                "method": "Install",
                "progress": 100,
                "done": true,
                "success": true,
                "exit_code": 0,
                "stderr": ""
            })),
            _ => Reply::result(json!({})),
        }
    }

    fn request_for(daemon: &FakeDaemon, method_name: &str) -> Value {
        daemon
            .requests()
            .into_iter()
            .find(|request| request["method"] == method_name)
            .unwrap_or_else(|| panic!("no request for {method_name}"))
    }

    /// 以显式 `--socket` 驱动 CLI 分派层（与单次执行同一条路径）。
    async fn run_with_daemon(daemon: &FakeDaemon, args: &[&str]) -> Result<i32, String> {
        let mut argv: Vec<std::ffi::OsString> = vec![
            "agent-shell".into(),
            "--socket".into(),
            daemon.path().into(),
        ];
        argv.extend(args.iter().map(std::ffi::OsString::from));
        let cli = crate::cli::Cli::try_parse_from(argv).expect("parse argv");
        dispatch(cli).await
    }

    /// doctor 的退出码必须由 daemon 的 healthy 决定（不健康 → exit 2）。
    #[tokio::test]
    async fn doctor_exit_code_reflects_health() {
        let healthy = FakeDaemon::start(|method_name, _request| match method_name {
            method::DOCTOR => Reply::result(json!({"lines": ["✓ ok"], "healthy": true})),
            other => default_reply(other),
        });
        assert_eq!(run_with_daemon(&healthy, &["doctor"]).await.unwrap(), 0);

        let unhealthy = FakeDaemon::start(|method_name, _request| match method_name {
            method::DOCTOR => Reply::result(json!({"lines": ["✗ broken"], "healthy": false})),
            other => default_reply(other),
        });
        assert_eq!(run_with_daemon(&unhealthy, &["doctor"]).await.unwrap(), 2);
    }

    /// info 与 windows list 的请求参数必须原样下传（表头渲染不改变参数）。
    #[tokio::test]
    async fn info_and_windows_list_forward_arguments() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(run_with_daemon(&daemon, &["info"]).await.unwrap(), 0);
        assert_eq!(
            run_with_daemon(
                &daemon,
                &["windows", "list", "--filter", "kate", "--match", "exact"]
            )
            .await
            .unwrap(),
            0
        );

        assert_eq!(daemon.methods(), vec!["info.show", "windows.list"]);
        let list = request_for(&daemon, method::WINDOWS_LIST);
        assert_eq!(list["params"]["filter"], "kate");
        assert_eq!(list["params"]["match"], "exact");
    }

    /// table 模式的 windows info 只查列表；json 模式再取单窗详情。
    #[tokio::test]
    async fn windows_info_table_and_json_paths() {
        let table = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&table, &["windows", "info", "0x1"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(table.methods(), vec!["windows.list"]);

        let json = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(
                &json,
                &["--output-format", "json", "windows", "info", "0x1"]
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(json.methods(), vec!["windows.list", "windows.info"]);
        assert_eq!(
            request_for(&json, method::WINDOW_INFO)["params"]["target"],
            "0x1"
        );
    }

    /// 窗口写操作：op 与几何字段按子命令语义分开传递。
    #[tokio::test]
    async fn window_write_operations_forward_op_and_geometry() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        let cases: Vec<(Vec<&str>, &str, [i64; 4])> = vec![
            (vec!["windows", "focus", "0x1"], "focus", [0, 0, 0, 0]),
            (
                vec!["windows", "move", "0x1", "10", "20"],
                "move",
                [10, 20, 0, 0],
            ),
            (
                vec!["windows", "resize", "0x1", "1024", "768"],
                "resize",
                [0, 0, 1024, 768],
            ),
            (vec!["windows", "minimize", "0x1"], "minimize", [0, 0, 0, 0]),
            (vec!["windows", "restore", "0x1"], "restore", [0, 0, 0, 0]),
            (vec!["windows", "close", "0x1"], "close", [0, 0, 0, 0]),
        ];
        for (args, op, geometry) in cases {
            assert_eq!(run_with_daemon(&daemon, &args).await.unwrap(), 0);
            let params = daemon.last_request()["params"].clone();
            assert_eq!(params["op"], op, "{args:?}");
            assert_eq!(params["target"], "0x1");
            assert_eq!(params["x"], geometry[0], "{args:?}");
            assert_eq!(params["y"], geometry[1], "{args:?}");
            assert_eq!(params["width"], geometry[2], "{args:?}");
            assert_eq!(params["height"], geometry[3], "{args:?}");
        }
    }

    /// windows wait：首个匹配立即返回；空列表按注入的 0ms 预算立即超时。
    #[tokio::test]
    async fn windows_wait_returns_first_match_and_times_out() {
        let matched = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&matched, &["windows", "wait", "kate"])
                .await
                .unwrap(),
            0
        );

        let empty = FakeDaemon::start(|method_name, _request| match method_name {
            method::WINDOWS_LIST => Reply::result(json!({"windows": [], "from_cache": false})),
            other => default_reply(other),
        });
        let err = run_with_daemon(&empty, &["windows", "wait", "kate", "--timeout-ms", "0"])
            .await
            .unwrap_err();
        assert!(err.contains("did not appear within 0ms"), "{err}");
    }

    /// 工作区列表与切换：切换目标作为 `id` 下传。
    #[tokio::test]
    async fn workspaces_list_and_switch_forward_target() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["workspaces", "list"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["workspaces", "switch", "2"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            daemon.methods(),
            vec!["workspaces.list", "workspaces.switch"]
        );
        assert_eq!(
            request_for(&daemon, method::WORKSPACE_SWITCH)["params"]["id"],
            "2"
        );
    }

    /// 输入注入：kind 与 payload 按子命令构造；非法组合键在连接前失败。
    #[tokio::test]
    async fn input_commands_forward_kind_and_payload() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        let cases: Vec<(Vec<&str>, &str, Value)> = vec![
            (
                vec!["input", "key", "ctrl+c"],
                "key",
                json!({"combo": "ctrl+c"}),
            ),
            (
                vec!["input", "type", "hello"],
                "type_text",
                json!({"text": "hello"}),
            ),
            (
                vec!["input", "click", "--button", "right", "--at", "100,200"],
                "click",
                json!({"button": "right", "at": [100, 200]}),
            ),
            (
                vec!["input", "scroll", "-2", "0"],
                "scroll",
                json!({"dx": -2, "dy": 0}),
            ),
        ];
        for (args, kind, payload) in cases {
            assert_eq!(run_with_daemon(&daemon, &args).await.unwrap(), 0);
            let params = daemon.last_request()["params"].clone();
            assert_eq!(params["kind"], kind, "{args:?}");
            assert_eq!(params["payload"], payload, "{args:?}");
        }

        let offline = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        let err = run_with_daemon(&offline, &["input", "key", "ctrl+nokey"])
            .await
            .unwrap_err();
        assert!(err.contains("unknown key name"), "{err}");
        assert!(
            offline.methods().is_empty(),
            "syntax validation must precede the daemon call"
        );
    }

    /// 截图：区域原样下传，`--wait` 秒数夹到协议上下限。
    #[tokio::test]
    async fn screenshot_clamps_wait_and_forwards_area() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(
                &daemon,
                &[
                    "screenshot",
                    "--area",
                    "0",
                    "0",
                    "100",
                    "100",
                    "--wait",
                    "0",
                    "--file",
                    "/tmp/x.ppm"
                ]
            )
            .await
            .unwrap(),
            0
        );
        let params = daemon.last_request()["params"].clone();
        assert_eq!(params["area"], json!([0, 0, 100, 100]));
        assert_eq!(params["output_path"], "/tmp/x.ppm");
        assert_eq!(params["wait_ms"], agent_shell_rpc::MIN_CAPTURE_WAIT_MS);

        assert_eq!(
            run_with_daemon(
                &daemon,
                &["screenshot", "--wait", "600", "--file", "/tmp/y.ppm"]
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            daemon.last_request()["params"]["wait_ms"],
            agent_shell_rpc::MAX_CAPTURE_WAIT_MS
        );
    }

    /// a11y：status 不可用 → 2；零命中 + `--fail-on-empty` → 2；动作携带 path/bus。
    #[tokio::test]
    async fn a11y_commands_apply_exit_codes_and_forward_selectors() {
        let unavailable = FakeDaemon::start(|method_name, _request| match method_name {
            method::A11Y_STATUS => Reply::result(json!({
                "available": false, "detail": "no AT-SPI bus"
            })),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&unavailable, &["a11y", "status"])
                .await
                .unwrap(),
            2
        );

        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["a11y", "status"]).await.unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["a11y", "query", "--role", "button"])
                .await
                .unwrap(),
            0
        );

        let empty = FakeDaemon::start(|method_name, _request| match method_name {
            method::A11Y_QUERY => Reply::result(json!({"count": 0, "elements": []})),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(
                &empty,
                &["a11y", "query", "--name", "missing", "--fail-on-empty"]
            )
            .await
            .unwrap(),
            2
        );

        assert_eq!(
            run_with_daemon(
                &daemon,
                &[
                    "a11y",
                    "click",
                    "/org/a11y/atspi/accessible/1",
                    "--bus",
                    "org.kde.kate"
                ]
            )
            .await
            .unwrap(),
            0
        );
        let action = request_for(&daemon, method::A11Y_ACTION);
        assert_eq!(action["params"]["path"], "/org/a11y/atspi/accessible/1");
        assert_eq!(action["params"]["bus"], "org.kde.kate");
    }

    /// 事件：subscribe 在响应后 EOF 正常结束；unsubscribe/replay 参数原样下传。
    #[tokio::test]
    async fn events_commands_forward_arguments() {
        let daemon = FakeDaemon::start(|method_name, _request| match method_name {
            method::EVENTS_SUBSCRIBE => Reply::ResultThenClose(json!({"subscriber_id": "s1"})),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&daemon, &["events", "subscribe", "--filter", "window"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["events", "unsubscribe", "--id", "s1"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["events", "replay", "--filter", "window"])
                .await
                .unwrap(),
            0
        );

        assert_eq!(
            request_for(&daemon, method::EVENTS_SUBSCRIBE)["params"]["filter"],
            "window"
        );
        assert_eq!(
            request_for(&daemon, method::EVENTS_UNSUBSCRIBE)["params"]["subscriber_id"],
            "s1"
        );
        assert_eq!(
            request_for(&daemon, method::EVENTS_REPLAY)["params"]["filter"],
            "window"
        );
    }

    /// daemon status/sessions 直接透传并输出 JSON。
    #[tokio::test]
    async fn daemon_status_and_sessions_forward_calls() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["daemon", "status"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["daemon", "sessions"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(daemon.methods(), vec!["daemon.status", "daemon.sessions"]);
    }

    /// security.*：status 无参；grant/revoke/audit 的参数形状固定。
    #[tokio::test]
    async fn security_commands_map_to_rpc_contract() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["security", "status"])
                .await
                .unwrap(),
            0
        );
        assert!(
            daemon.last_request().get("params").is_none(),
            "security status is a params-free call"
        );

        assert_eq!(
            run_with_daemon(&daemon, &["security", "grant", "agent-a", "L2"])
                .await
                .unwrap(),
            0
        );
        let grant = request_for(&daemon, method::SECURITY_GRANT);
        assert_eq!(grant["params"]["agent_id"], "agent-a");
        assert_eq!(grant["params"]["level"], "L2");

        assert_eq!(
            run_with_daemon(&daemon, &["security", "revoke", "agent-a"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::SECURITY_REVOKE)["params"]["agent_id"],
            "agent-a"
        );

        assert_eq!(
            run_with_daemon(
                &daemon,
                &[
                    "security",
                    "audit",
                    "--agent-id",
                    "agent-a",
                    "--op",
                    "screenshot.capture",
                    "--decision",
                    "allow",
                    "--result",
                    "true"
                ]
            )
            .await
            .unwrap(),
            0
        );
        let audit = request_for(&daemon, method::SECURITY_AUDIT);
        assert_eq!(audit["params"]["agent_id"], "agent-a");
        assert_eq!(audit["params"]["op"], "screenshot.capture");
        assert_eq!(audit["params"]["decision"], "allow");
        assert_eq!(audit["params"]["result"], true);
    }

    /// IME 四个入口的方法名与参数必须与 daemon 契约一致。
    #[tokio::test]
    async fn ime_commands_forward_arguments() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["ime", "engine", "list"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["ime", "engine", "set", "pinyin"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["ime", "engine", "current"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["ime", "type", "你好"])
                .await
                .unwrap(),
            0
        );

        assert_eq!(
            request_for(&daemon, method::IME_ENGINE_SET)["params"]["engine"],
            "pinyin"
        );
        assert_eq!(
            request_for(&daemon, method::IME_TYPE)["params"]["text"],
            "你好"
        );
        assert_eq!(
            daemon.methods(),
            vec![
                "ime.engine.list",
                "ime.engine.set",
                "ime.engine.current",
                "ime.type"
            ]
        );
    }

    /// 亮度：设置值原样下传；后端不可用 → 2，执行失败 → 错误上抛（exit 1）。
    #[tokio::test]
    async fn brightness_paths_and_error_mapping() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(run_with_daemon(&daemon, &["brightness"]).await.unwrap(), 0);
        assert_eq!(
            run_with_daemon(&daemon, &["brightness", "42"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::BRIGHTNESS_SET)["params"]["value"],
            42
        );

        let unavailable = FakeDaemon::start(|method_name, _request| match method_name {
            method::BRIGHTNESS_GET => Reply::error(
                RpcErrorCode::BackendUnavailable as i32,
                "no backlight device",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&unavailable, &["brightness"])
                .await
                .unwrap(),
            2
        );

        let failing = FakeDaemon::start(|method_name, _request| match method_name {
            method::BRIGHTNESS_SET => {
                Reply::error(RpcErrorCode::BackendError as i32, "write failed")
            }
            other => default_reply(other),
        });
        let err = run_with_daemon(&failing, &["brightness", "50"])
            .await
            .unwrap_err();
        assert_eq!(err, "rpc error 1005: write failed");
    }

    /// file/mime/bluetooth/software：命令透传的方法名与参数逐项核对。
    #[tokio::test]
    async fn file_mime_bluetooth_software_forward_arguments() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        for args in [
            vec!["file", "pick"],
            vec!["file", "trash", "/tmp/a"],
            vec!["file", "open-directory", "/tmp"],
            vec!["mime", "get", "text/plain"],
            vec!["mime", "set", "text/plain", "kate"],
            vec!["mime", "default-browser"],
            vec!["bluetooth", "scan"],
            vec!["bluetooth", "connect", "AA:BB:CC:DD:EE:FF"],
            vec!["bluetooth", "disconnect", "AA:BB:CC:DD:EE:FF"],
            vec!["bluetooth", "list"],
            vec!["software", "flatpak", "list"],
            vec!["software", "flatpak", "install", "org.mozilla.firefox"],
            vec!["software", "updates"],
        ] {
            assert_eq!(
                run_with_daemon(&daemon, &args).await.unwrap(),
                0,
                "{args:?}"
            );
        }

        assert_eq!(
            request_for(&daemon, method::FILE_TRASH)["params"]["path"],
            "/tmp/a"
        );
        assert_eq!(
            request_for(&daemon, method::FILE_OPEN_DIR)["params"]["path"],
            "/tmp"
        );
        assert_eq!(
            request_for(&daemon, method::MIME_GET)["params"]["mime"],
            "text/plain"
        );
        let set = request_for(&daemon, method::MIME_SET);
        assert_eq!(set["params"]["mime"], "text/plain");
        assert_eq!(set["params"]["app"], "kate");
        assert_eq!(
            request_for(&daemon, method::BLUETOOTH_CONNECT)["params"]["address"],
            "AA:BB:CC:DD:EE:FF"
        );
        assert_eq!(
            request_for(&daemon, method::FLATPAK_INSTALL)["params"]["app_id"],
            "org.mozilla.firefox"
        );
    }

    /// 触控板自然滚动：on/off 映射为布尔；未知取值在连接前报错。
    #[tokio::test]
    async fn touchpad_natural_scroll_maps_state_and_rejects_unknown() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["touchpad", "on"]).await.unwrap(),
            0
        );
        assert_eq!(daemon.last_request()["params"]["enabled"], true);
        assert_eq!(
            run_with_daemon(&daemon, &["touchpad", "off"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(daemon.last_request()["params"]["enabled"], false);
        assert_eq!(
            run_with_daemon(&daemon, &["touchpad", "natural-scroll", "on"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(daemon.last_request()["params"]["natural_scroll"], true);

        let offline = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        let err = run_with_daemon(&offline, &["touchpad", "natural-scroll", "sometimes"])
            .await
            .unwrap_err();
        assert!(err.contains("invalid natural-scroll state"), "{err}");
        assert!(offline.methods().is_empty());

        assert_eq!(
            run_with_daemon(&daemon, &["touchpad", "status"])
                .await
                .unwrap(),
            0
        );
    }

    /// kbd/secret/shortcut/timer：参数透传。
    #[tokio::test]
    async fn kbd_secret_shortcut_timer_forward_arguments() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        for args in [
            vec!["kbd", "layout", "list"],
            vec!["kbd", "layout", "set", "us"],
            vec!["secret", "set", "token", "s3cr3t"],
            vec!["secret", "get", "token"],
            vec!["shortcut", "bind", "ctrl+k", "launch"],
            vec!["shortcut", "trigger", "ctrl+k"],
            vec!["timer", "list"],
            vec!["timer", "next", "daily"],
        ] {
            assert_eq!(
                run_with_daemon(&daemon, &args).await.unwrap(),
                0,
                "{args:?}"
            );
        }

        assert_eq!(
            request_for(&daemon, method::KBD_LAYOUT_SET)["params"]["layout"],
            "us"
        );
        let secret = request_for(&daemon, method::SECRET_SET);
        assert_eq!(secret["params"]["key"], "token");
        assert_eq!(secret["params"]["value"], "s3cr3t");
        assert_eq!(
            request_for(&daemon, method::SHORTCUT_BIND)["params"]["combo"],
            "ctrl+k"
        );
        assert_eq!(
            request_for(&daemon, method::TIMER_NEXT)["params"]["name"],
            "daily"
        );
    }

    /// 扩展 readiness：status/enable 未就绪 → 2；install 成功即 0。
    #[tokio::test]
    async fn extension_readiness_controls_exit_code() {
        let ready = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        for args in [
            vec!["extension", "status"],
            vec!["extension", "install"],
            vec!["extension", "enable"],
            vec!["extension", "uninstall"],
        ] {
            assert_eq!(run_with_daemon(&ready, &args).await.unwrap(), 0, "{args:?}");
        }

        let not_ready = FakeDaemon::start(|method_name, _request| match method_name {
            method::EXTENSION_STATUS | method::EXTENSION_ENABLE => Reply::result(json!({
                "id": "agent-shell-bridge@tsic.top",
                "installed": true,
                "enabled": false,
                "dir": "/home/u/.local/share/gnome-shell/extensions/agent-shell-bridge@tsic.top",
                "note": "enable failed"
            })),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&not_ready, &["extension", "status"])
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            run_with_daemon(&not_ready, &["extension", "enable"])
                .await
                .unwrap(),
            2
        );
    }

    /// service：成功动作打印 accepted；rootd 链路错误按 exit 1/2 分派。
    #[tokio::test]
    async fn service_commands_and_rootd_error_mapping() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        for args in [
            vec!["service", "start", "sshd"],
            vec!["service", "stop", "sshd"],
            vec!["service", "restart", "sshd"],
            vec!["service", "enable", "sshd"],
            vec!["service", "disable", "sshd"],
            vec!["service", "reload", "sshd"],
            vec!["service", "daemon-reload"],
        ] {
            assert_eq!(
                run_with_daemon(&daemon, &args).await.unwrap(),
                0,
                "{args:?}"
            );
        }
        let start = request_for(&daemon, method::SERVICE_CONTROL);
        assert_eq!(start["params"]["action"], "start");
        assert_eq!(start["params"]["unit"], "sshd");

        let failing = FakeDaemon::start(|method_name, _request| match method_name {
            method::SERVICE_CONTROL => Reply::error(
                RpcErrorCode::BackendError as i32,
                "rootd: org.freedesktop.DBus.Error.Failed: Unit sshd.service not found",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&failing, &["service", "enable", "sshd"])
                .await
                .unwrap(),
            1
        );

        let denied = FakeDaemon::start(|method_name, _request| match method_name {
            method::SERVICE_CONTROL => Reply::error(
                RpcErrorCode::BackendError as i32,
                "rootd: org.freedesktop.DBus.Error.AuthFailed: \
                 polkit denied action: com.agentshell.service.control",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&denied, &["service", "enable", "sshd"])
                .await
                .unwrap(),
            2
        );

        let reload_failing = FakeDaemon::start(|method_name, _request| match method_name {
            method::DAEMON_RELOAD => Reply::error(
                RpcErrorCode::BackendUnavailable as i32,
                "rootd not installed — privileged operation unavailable",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&reload_failing, &["service", "daemon-reload"])
                .await
                .unwrap(),
            1
        );
    }

    /// kill：接受回执与 rootd 错误映射。
    #[tokio::test]
    async fn kill_reports_acceptance_and_maps_errors() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["kill", "123", "--signal", "9"])
                .await
                .unwrap(),
            0
        );
        let request = request_for(&daemon, method::PROCESS_KILL);
        assert_eq!(request["params"]["pid"], 123);
        assert_eq!(request["params"]["signal"], 9);

        let failing = FakeDaemon::start(|method_name, _request| match method_name {
            method::PROCESS_KILL => Reply::error(
                RpcErrorCode::BackendError as i32,
                "rootd: org.freedesktop.DBus.Error.Failed: no such process",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&failing, &["kill", "999"]).await.unwrap(),
            1
        );
    }

    /// pkg：排队、等待成功、等待失败与缺 job_id 的畸形响应。
    #[tokio::test]
    async fn pkg_queue_wait_and_failure_paths() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["pkg", "install", "vim"])
                .await
                .unwrap(),
            0
        );
        let install = request_for(&daemon, method::PACKAGE_INSTALL);
        assert_eq!(install["params"]["packages"], json!(["vim"]));
        assert_eq!(
            run_with_daemon(&daemon, &["pkg", "refresh"]).await.unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::PACKAGE_REFRESH)["params"],
            json!({})
        );
        assert_eq!(
            run_with_daemon(&daemon, &["pkg", "install", "vim", "--wait"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::JOB_STATUS)["params"]["job_id"],
            "job-1"
        );

        let failed = FakeDaemon::start(|method_name, _request| match method_name {
            method::JOB_STATUS => Reply::result(json!({
                "found": true,
                "done": true,
                "success": false,
                "exit_code": 100,
                "stderr": "boom"
            })),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&failed, &["pkg", "install", "vim", "--wait"])
                .await
                .unwrap(),
            1
        );

        let malformed = FakeDaemon::start(|method_name, _request| match method_name {
            method::PACKAGE_INSTALL => Reply::result(json!({"pm": "apt"})),
            other => default_reply(other),
        });
        let err = run_with_daemon(&malformed, &["pkg", "install", "vim"])
            .await
            .unwrap_err();
        assert!(err.contains("missing job_id"), "{err}");
    }

    /// log：`--filter` 必须是 JSON 对象；合法对象原样嵌入 RPC 参数。
    #[tokio::test]
    async fn log_rejects_non_object_filter_and_forwards_object() {
        let offline = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        let err = run_with_daemon(&offline, &["log", "--filter", "[1,2]"])
            .await
            .unwrap_err();
        assert!(err.contains("--filter must be a JSON object"), "{err}");
        assert!(offline.methods().is_empty());

        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(&daemon, &["log", "--filter", "{\"unit\":\"sshd\"}"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::SYSTEM_LOG_VIEW)["params"]["filter"],
            json!({"unit": "sshd"})
        );
    }

    /// fs：挂载参数形状与 polkit 拒绝映射（exit 2）。
    #[tokio::test]
    async fn fs_mount_unmount_and_auth_mapping() {
        let daemon = FakeDaemon::start(|method_name, _request| default_reply(method_name));
        assert_eq!(
            run_with_daemon(
                &daemon,
                &[
                    "fs",
                    "mount",
                    "/dev/sda1",
                    "/mnt",
                    "--fstype",
                    "ext4",
                    "--options",
                    "rw,noatime"
                ]
            )
            .await
            .unwrap(),
            0
        );
        let mount = request_for(&daemon, method::MOUNT);
        assert_eq!(mount["params"]["device"], "/dev/sda1");
        assert_eq!(mount["params"]["target"], "/mnt");
        assert_eq!(mount["params"]["fstype"], "ext4");
        assert_eq!(mount["params"]["options"], json!(["rw", "noatime"]));

        assert_eq!(
            run_with_daemon(&daemon, &["fs", "unmount", "/mnt"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::UNMOUNT)["params"]["target"],
            "/mnt"
        );

        let denied = FakeDaemon::start(|method_name, _request| match method_name {
            method::MOUNT => Reply::error(
                RpcErrorCode::BackendError as i32,
                format!("polkit denied action: {}", MOUNT_POLKIT_ACTION),
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(
                &denied,
                &["fs", "mount", "/dev/sda1", "/mnt", "--fstype", "ext4"]
            )
            .await
            .unwrap(),
            2
        );
    }

    /// hostname/sysctl/job：rootd 错误映射与成功路径。
    #[tokio::test]
    async fn hostname_sysctl_and_job_paths() {
        let daemon = FakeDaemon::start(|method_name, _request| match method_name {
            method::SYSCTL_GET => Reply::result(json!("myhost")),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&daemon, &["hostname", "set", "myhost"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::HOSTNAME_SET)["params"]["hostname"],
            "myhost"
        );
        assert_eq!(
            run_with_daemon(&daemon, &["sysctl", "get", "kernel.hostname"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_with_daemon(&daemon, &["sysctl", "set", "kernel.hostname", "box"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::SYSCTL_SET)["params"]["value"],
            "box"
        );
        assert_eq!(
            run_with_daemon(&daemon, &["job", "status", "job-1"])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            request_for(&daemon, method::JOB_STATUS)["params"]["job_id"],
            "job-1"
        );

        let auth_required = FakeDaemon::start(|method_name, _request| match method_name {
            method::SYSCTL_SET => Reply::error(
                RpcErrorCode::AuthenticationRequired as i32,
                "polkit denied action: com.agentshell.sysctl.set",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&auth_required, &["sysctl", "set", "a.b", "1"])
                .await
                .unwrap(),
            2
        );

        let rootd_failure = FakeDaemon::start(|method_name, _request| match method_name {
            method::HOSTNAME_SET => Reply::error(
                RpcErrorCode::BackendError as i32,
                "rootd: org.freedesktop.DBus.Error.Failed: hostnamectl failed: invalid name",
            ),
            other => default_reply(other),
        });
        assert_eq!(
            run_with_daemon(&rootd_failure, &["hostname", "set", "bad name"])
                .await
                .unwrap(),
            1
        );
    }

    /// 空白 `--socket`/`AGENT_SHELL_SOCKET` 视为未设置（与 `AGENT_SHELL_LOCK` 同一
    /// `trim()` 判据）；真实路径原样保留（含两侧空格的路径不 trim）。
    #[test]
    fn socket_endpoint_treats_blank_as_unset() {
        assert_eq!(socket_endpoint(None), None);
        assert_eq!(socket_endpoint(Some(PathBuf::from(""))), None);
        assert_eq!(socket_endpoint(Some(PathBuf::from("   "))), None);
        assert_eq!(socket_endpoint(Some(PathBuf::from("\t"))), None);
        assert_eq!(
            socket_endpoint(Some(PathBuf::from("/run/user/1000/agent-shell.sock"))),
            Some(PathBuf::from("/run/user/1000/agent-shell.sock"))
        );
        assert_eq!(
            socket_endpoint(Some(PathBuf::from(" /tmp/a.sock "))),
            Some(PathBuf::from(" /tmp/a.sock "))
        );
    }

    #[test]
    fn render_capability_maps_status_to_terminal_marker() {
        // info 能力位表终端标记：Lazy 用 ⚠ (lazy)（对应合成器懒启动能力）。
        assert_eq!(render_capability(&crate::CapabilityStatus::Enabled), "✓");
        assert_eq!(render_capability(&crate::CapabilityStatus::Disabled), "✗");
        assert_eq!(
            render_capability(&crate::CapabilityStatus::Lazy),
            "⚠ (lazy)"
        );
    }

    #[test]
    fn render_info_json_is_structured_and_keeps_capabilities() {
        // info --output-format json 应输出结构化对象，供 agent 自动化解析；
        // backend 与 daemon 上报值逐字一致，CLI 不得改写或替换成任何常量。
        let r = InfoResult {
            detection: "KDE (wayland)".into(),
            backend: Some("mutter-compositor".into()),
            capabilities: vec![
                ("window_management".into(), CapabilityStatus::Enabled),
                ("native_capture".into(), CapabilityStatus::Lazy),
            ],
        };
        let v: Value = serde_json::from_str(&render_info(OutputFormat::Json, &r))
            .expect("render_info json must parse");
        assert_eq!(v["backend"], r.backend.as_deref().unwrap_or_default());
        assert_eq!(v["detection"], "KDE (wayland)");
        assert_eq!(v["capabilities"][0][0], "window_management");
        assert_eq!(v["capabilities"][0][1], "enabled");
        assert_eq!(v["capabilities"][1][1], "lazy");
    }

    #[test]
    fn render_info_table_preserves_detection_and_markers() {
        // table 模式的 backend 行同样来自 daemon 上报值：输出与 daemon 报告的
        // 合成器一致，而非另一个写死的后端名。
        let r = InfoResult {
            detection: "KDE (wayland)".into(),
            backend: Some("mutter-compositor".into()),
            capabilities: vec![("window_management".into(), CapabilityStatus::Enabled)],
        };
        let out = render_info(OutputFormat::Table, &r);
        assert!(out.starts_with(&format!(
            "KDE (wayland)\nbackend           : {}",
            r.backend.as_deref().unwrap_or_default()
        )));
        assert!(out.contains("window_management"));
        assert!(out.contains("✓"));
    }

    #[test]
    fn render_info_marks_missing_backend_without_naming_one() {
        // 旧 daemon 无结构化后端字段：两种格式都只标明「未上报」，不得回填后端名。
        let r = InfoResult {
            detection: "legacy daemon".into(),
            backend: None,
            capabilities: Vec::new(),
        };
        let table = render_info(OutputFormat::Table, &r);
        assert!(table.contains("backend           : not reported by daemon"));
        let json: Value = serde_json::from_str(&render_info(OutputFormat::Json, &r))
            .expect("render_info json must parse");
        assert!(json["backend"].is_null());
    }

    #[test]
    fn render_doctor_json_is_structured() {
        // doctor --output-format json 应输出 {lines, healthy} 结构。
        let report = DoctorResult {
            lines: vec!["✓ DE 检测 : KDE".into()],
            healthy: true,
        };
        let v: Value = serde_json::from_str(&render_doctor(OutputFormat::Json, &report))
            .expect("render_doctor json must parse");
        assert_eq!(v["healthy"], true);
        assert_eq!(v["lines"][0], "✓ DE 检测 : KDE");
    }

    #[test]
    fn render_doctor_table_joins_lines() {
        let report = DoctorResult {
            lines: vec!["line-a".into(), "line-b".into()],
            healthy: false,
        };
        assert_eq!(
            render_doctor(OutputFormat::Table, &report),
            "line-a\nline-b"
        );
    }

    #[test]
    fn render_extension_status_table_shows_fields_and_hint() {
        // extension status --output-format table：字段行 + note（未安装时提示）。
        let s = agent_shell_rpc::ExtensionStatus {
            id: "agent-shell-bridge@tsic.top".into(),
            installed: false,
            enabled: false,
            dir: None,
            note: Some("not installed — run `agent-shell extension install`".into()),
        };
        let out = render_extension_status(OutputFormat::Table, &s);
        assert!(out.contains("installed        : false"));
        assert!(out.contains("hint             : not installed"));
        assert!(out.contains("agent-shell extension install"));
    }

    #[test]
    fn render_extension_status_json_is_structured() {
        let s = agent_shell_rpc::ExtensionStatus {
            id: "agent-shell-bridge@tsic.top".into(),
            installed: true,
            enabled: true,
            dir: Some(
                "/home/u/.local/share/gnome-shell/extensions/agent-shell-bridge@tsic.top".into(),
            ),
            note: None,
        };
        let v: Value = serde_json::from_str(&render_extension_status(OutputFormat::Json, &s))
            .expect("render_extension_status json must parse");
        assert_eq!(v["installed"], true);
        assert_eq!(v["enabled"], true);
    }

    #[test]
    fn process_rootd_error_maps_all_five_branches() {
        // rootd 未安装 → exit 1（降级）。
        assert_eq!(
            process_rootd_error(
                "rpc error 1002: rootd not installed — privileged operation unavailable"
            ),
            Some((
                1,
                "rootd not installed — privileged operation unavailable".into()
            ))
        );
        // polkit 拒绝 → exit 2 + 前缀改写为 authentication required。
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.AuthFailed: polkit denied action: com.agentshell.hostname.set"
            ),
            Some((
                2,
                "authentication required: com.agentshell.hostname.set".into()
            ))
        );
        // 校验失败 → exit 1，剥 zbus 错误名，保留 rootd 原文。
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.Failed: illegal character in hostname: \"work_station\""
            ),
            Some((1, "illegal character in hostname: \"work_station\"".into()))
        );
        // hostnamectl 失败 → exit 1，保留 `rootd: ` 前缀与 zbus 错误名。
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.Failed: hostnamectl failed: some stderr"
            ),
            Some((
                1,
                "rootd: org.freedesktop.DBus.Error.Failed: hostnamectl failed: some stderr".into()
            ))
        );
        // 非本链路错误（权限 gate 等）→ None，保留 RPC 原始形态。
        assert_eq!(
            process_rootd_error("rpc error 1006: hostname.set (always)"),
            None
        );

        // kill：pid/signal 校验 → 剥 zbus 错误名前缀，保留 rootd 原文（exit 1）。
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.Failed: pid must be a positive integer"
            ),
            Some((1, "pid must be a positive integer".into()))
        );
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.Failed: signal must be in range 1-31, got 99"
            ),
            Some((1, "signal must be in range 1-31, got 99".into()))
        );
        // kill polkit 拒绝 → authentication required（exit 2）。
        assert_eq!(
            process_rootd_error(
                "rpc error 1005: rootd: org.freedesktop.DBus.Error.AuthFailed: polkit denied action: com.agentshell.process.kill"
            ),
            Some((2, "authentication required: com.agentshell.process.kill".into()))
        );
        // 非本链路错误（权限 gate 等）→ None，保留 RPC 原始形态。
        assert_eq!(
            process_rootd_error("rpc error 1006: process.kill (Always)"),
            None
        );
    }

    /// 脚本化 job 状态源：按队列返回，耗尽后可选地循环返回同一响应。
    struct ScriptedSource {
        queue: VecDeque<Value>,
        endless: Option<Value>,
    }

    impl ScriptedSource {
        fn queue(responses: Vec<Value>) -> Self {
            Self {
                queue: responses.into(),
                endless: None,
            }
        }
        fn endless(v: Value) -> Self {
            Self {
                queue: VecDeque::new(),
                endless: Some(v),
            }
        }
    }

    impl JobStatusSource for ScriptedSource {
        async fn job_status(&mut self, _job_id: &str) -> Result<Value, String> {
            if let Some(v) = self.queue.pop_front() {
                return Ok(v);
            }
            if let Some(v) = &self.endless {
                return Ok(v.clone());
            }
            panic!("ScriptedSource exhausted");
        }
    }

    fn found(v: bool, done: bool, success: bool) -> Value {
        json!({ "found": v, "done": done, "success": success })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_job_done_returns_success() {
        let mut s = ScriptedSource::queue(vec![found(true, true, true)]);
        assert_eq!(
            wait_for_job_impl(
                &mut s,
                "j",
                Duration::from_secs(1),
                Duration::from_millis(1)
            )
            .await,
            Ok(true)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_job_done_returns_failure() {
        let mut s = ScriptedSource::queue(vec![found(true, true, false)]);
        assert_eq!(
            wait_for_job_impl(
                &mut s,
                "j",
                Duration::from_secs(1),
                Duration::from_millis(1)
            )
            .await,
            Ok(false)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_job_not_found_errors() {
        // 从未观测到 found=true 的 found=false：无法区分「真的不存在」
        // 与「已完成但最终结果未观测到」，统一诚实报错。
        let mut s = ScriptedSource::queue(vec![found(false, false, false)]);
        let e = wait_for_job_impl(
            &mut s,
            "j",
            Duration::from_secs(1),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert!(
            e.contains("job drained before completion result observed"),
            "{e}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_job_drained_before_done_errors() {
        // 真实模型：rootd 在 done=true 之前 success 恒 false；job 在
        // 两次轮询间完成并被 drain 后，下一次查询 found=false。此时
        // 不可猜测 success，必须报错而非误报成功/失败。
        let mut s =
            ScriptedSource::queue(vec![found(true, false, false), found(false, false, false)]);
        let e = wait_for_job_impl(
            &mut s,
            "j",
            Duration::from_secs(1),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert!(
            e.contains("job drained before completion result observed"),
            "{e}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_job_times_out() {
        let mut s = ScriptedSource::endless(found(true, false, false));
        let e = wait_for_job_impl(
            &mut s,
            "j",
            Duration::from_millis(5),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert!(e.contains("did not finish within"), "{e}");
    }

    #[test]
    fn job_cmd_outcome_found_true_exits_zero_equivalent() {
        let out = job_status_outcome(Ok(found(true, true, true))).expect("ok");
        assert!(out.contains("\"found\": true"), "{out}");
        assert!(out.contains("\"success\": true"), "{out}");
    }

    #[test]
    fn job_cmd_outcome_found_false_exits_zero_equivalent() {
        let out = job_status_outcome(Ok(found(false, false, false))).expect("ok");
        assert!(out.contains("\"found\": false"), "{out}");
    }

    #[test]
    fn job_cmd_outcome_rpc_error_propagates() {
        assert_eq!(job_status_outcome(Err("boom".into())), Err("boom".into()));
    }

    #[test]
    fn log_timeout_is_positive_and_explicit() {
        assert_eq!(LOG_QUERY_TIMEOUT.as_secs(), 91);
        let msg = log_query_timeout_error();
        assert!(msg.contains("timed out"), "{msg}");
        assert!(msg.contains("91"), "{msg}");
    }

    #[test]
    fn filter_object_parses() {
        let v = parse_log_filter(r#"{"unit":"sshd"}"#).expect("object filter");
        assert_eq!(v.get("unit").and_then(|u| u.as_str()), Some("sshd"));
    }

    #[test]
    fn filter_non_object_rejected() {
        assert!(parse_log_filter(r#""free text""#).is_err());
        assert!(parse_log_filter("not json").is_err());
    }

    #[test]
    fn auth_required_matches_confirmation_and_denied() {
        assert!(is_auth_required(1006, "mount.mount (Always)"));
        assert!(is_auth_required(1004, "operation denied"));
    }

    #[test]
    fn auth_required_matches_polkit_message_only() {
        let denied =
            "rootd: org.freedesktop.DBus.Error.AuthFailed: polkit denied action: com.agentshell.mount";
        assert!(is_auth_required(1005, denied));

        let mount_failure =
            "rootd: org.freedesktop.DBus.Error.Failed: mount failed: mount: /mnt: bad superblock";
        assert!(!is_auth_required(1005, mount_failure));
        assert!(!is_auth_required(1003, "not found"));
    }

    #[test]
    fn auth_required_matches_polkit_infra_failure() {
        // polkitd 不可达（CheckAuthorization 调用失败）→ 授权协商故障，exit 2。
        let check =
            "rootd: org.freedesktop.DBus.Error.AuthFailed: polkit check: org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.PolicyKit1 was not provided by any .service files";
        assert!(is_auth_required(1005, check));

        // polkit 代理构建失败 → 同样归入授权拒绝。
        let proxy = "rootd: org.freedesktop.DBus.Error.AuthFailed: polkit proxy: connection closed";
        assert!(is_auth_required(1005, proxy));
    }

    #[test]
    fn auth_required_rejects_non_auth_1005() {
        // 相对路径 / 非法 fstype 等 rootd 校验错误折叠进 1005，仍 exit 1。
        let rel_device =
            "rootd: org.freedesktop.DBus.Error.Failed: device must be an absolute path";
        assert!(!is_auth_required(1005, rel_device));

        let bad_fstype = "rootd: org.freedesktop.DBus.Error.Failed: invalid fstype: \"ex;t4\"";
        assert!(!is_auth_required(1005, bad_fstype));
    }

    #[test]
    fn pkg_failed_job_line_maps_exit_code_and_unknown() {
        // exit_code 存在 → 内联数值；缺省 → unknown。
        assert_eq!(
            pkg_failed_job_line(&json!({ "exit_code": 1, "stderr": "boom" })),
            "error: job failed (exit 1): boom"
        );
        assert_eq!(
            pkg_failed_job_line(&json!({})),
            "error: job failed (exit unknown): "
        );
    }

    /// `security.audit` 过滤条件与 `a11y.query` 同约定：`None` 条件省略键，
    /// 而非序列化为 JSON `null`（daemon 空串 / 缺键 = 不限制该维度）。
    #[test]
    fn security_audit_params_omits_none_keys() {
        let v = security_audit_params(Some("alice"), None, Some("deny"), None);
        let obj = v.as_object().expect("params must be object");
        assert_eq!(obj.get("agent_id").and_then(|v| v.as_str()), Some("alice"));
        assert_eq!(obj.get("decision").and_then(|v| v.as_str()), Some("deny"));
        assert!(!obj.contains_key("op"), "None op must be omitted");
        assert!(!obj.contains_key("result"), "None result must be omitted");

        let v = security_audit_params(None, Some("windows.list"), None, Some(true));
        let obj = v.as_object().expect("params must be object");
        assert_eq!(obj.get("op").and_then(|v| v.as_str()), Some("windows.list"));
        assert_eq!(obj.get("result").and_then(|v| v.as_bool()), Some(true));
        assert!(
            !obj.contains_key("agent_id"),
            "None agent_id must be omitted"
        );
        assert!(
            !obj.contains_key("decision"),
            "None decision must be omitted"
        );

        let v = security_audit_params(None, None, None, None);
        assert!(
            v.as_object().expect("params must be object").is_empty(),
            "all-None params must be empty object"
        );
    }

    /// `security.*` 分派锚定：方法名与参数形状必须与 daemon RPC 契约一致。
    /// status 走无参形态（`Value::Null`），grant/revoke/audit 各带精确键。
    #[test]
    fn security_request_matches_rpc_contract() {
        use crate::cli::SecurityCommand as S;

        let (m, p) = security_request(&S::Status);
        assert_eq!(m, "security.status");
        assert!(p.is_null(), "status params must be null");

        let (m, p) = security_request(&S::Grant {
            agent_id: "alice".into(),
            level: "L2".into(),
        });
        assert_eq!(m, "security.grant");
        assert_eq!(p, json!({ "agent_id": "alice", "level": "L2" }));

        let (m, p) = security_request(&S::Revoke {
            agent_id: "alice".into(),
        });
        assert_eq!(m, "security.revoke");
        assert_eq!(p, json!({ "agent_id": "alice" }));

        let (m, p) = security_request(&S::Audit {
            agent_id: Some("alice".into()),
            op: None,
            decision: Some("deny".into()),
            result: Some(false),
        });
        assert_eq!(m, "security.audit");
        assert_eq!(
            p,
            json!({ "agent_id": "alice", "decision": "deny", "result": false })
        );
    }

    #[test]
    fn sysctl_rpc_error_maps_auth_required_to_two() {
        let e = CallError::Rpc {
            code: RpcErrorCode::AuthenticationRequired as i32,
            message: "authentication required: com.agentshell.sysctl.get".into(),
        };
        assert_eq!(sysctl_rpc_error(e), Ok(2));
    }

    #[test]
    fn sysctl_set_accepted_line_includes_value() {
        assert_eq!(
            sysctl_set_accepted_line("net.ipv4.ip_forward", "1"),
            "sysctl set net.ipv4.ip_forward=1: accepted"
        );
    }

    #[test]
    fn sysctl_rpc_error_maps_rootd_backend_to_one() {
        let e = CallError::Rpc {
            code: RpcErrorCode::BackendError as i32,
            message: "rootd: boom".into(),
        };
        assert_eq!(sysctl_rpc_error(e), Ok(1));
    }

    #[test]
    fn brightness_rpc_error_maps_backend_unavailable_to_two() {
        let e = CallError::Rpc {
            code: RpcErrorCode::BackendUnavailable as i32,
            message: "brightnessctl not installed".into(),
        };
        assert_eq!(brightness_rpc_error(e), Ok(2));
    }

    #[test]
    fn brightness_rpc_error_maps_execution_failure_to_one() {
        let e = CallError::Rpc {
            code: RpcErrorCode::BackendError as i32,
            message: "brightnessctl set 50%: permission denied".into(),
        };
        assert_eq!(
            brightness_rpc_error(e),
            Err("rpc error 1005: brightnessctl set 50%: permission denied".into())
        );
    }

    #[test]
    fn brightness_rpc_error_maps_transport_error_to_one() {
        let e = CallError::Other("daemon write: broken pipe".into());
        assert_eq!(
            brightness_rpc_error(e),
            Err("daemon write: broken pipe".into())
        );
    }

    #[test]
    fn a11y_query_hit_exits_zero() {
        assert_eq!(a11y_query_exit_code(1, false), 0);
        assert_eq!(a11y_query_exit_code(1, true), 0);
    }

    #[test]
    fn a11y_query_zero_hit_exits_zero_by_default() {
        assert_eq!(a11y_query_exit_code(0, false), 0);
    }

    #[test]
    fn a11y_query_zero_hit_with_fail_on_empty_exits_two() {
        assert_eq!(a11y_query_exit_code(0, true), 2);
    }

    #[test]
    fn validate_area_accepts_non_negative() {
        assert_eq!(validate_area([0, 0, 100, 100]), Ok([0, 0, 100, 100]));
        assert_eq!(validate_area([5, 3, 1, 1]), Ok([5, 3, 1, 1]));
    }

    #[test]
    fn validate_area_rejects_any_negative_with_domain_message() {
        // X/Y/W/H 任一为负都必须是领域内报错，且错误串含具体坐标。
        for area in [
            [-5, 0, 100, 100],
            [0, -3, 100, 100],
            [0, 0, -100, 100],
            [0, 0, 100, -100],
        ] {
            let err = validate_area(area).unwrap_err();
            assert!(
                err.contains("area coordinates must be non-negative"),
                "{area:?}: {err}"
            );
            assert!(err.contains("X=") && err.contains("Y="), "{err}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn screenshot_negative_area_rejected_before_daemon_connection() {
        // CLI 入口回归锚定：`--area` 负坐标经 clap 放行解析后在
        // `dispatch_command` 连接 daemon 之前即返回领域报错——若校验晚于
        // `connect_with_retries`，此测试会在无 daemon 环境拿到连接错误而非
        // 领域报错。
        let cli = crate::cli::Cli::try_parse_from([
            "agent-shell",
            "screenshot",
            "--area",
            "-5",
            "-3",
            "100",
            "100",
        ])
        .expect("parse");
        let err = dispatch(cli).await.unwrap_err();
        assert!(
            err.contains("area coordinates must be non-negative"),
            "{err}"
        );
    }

    /// C-154：桌面命令走 5s 默认预算；rootd 长链路保留 C-144 的分层超时。
    #[test]
    fn command_budget_keeps_compositor_calls_at_five_seconds() {
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Info),
            Duration::from_secs(5)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Doctor),
            Duration::from_secs(5)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Screenshot(
                crate::cli::ScreenshotCommand {
                    window: None,
                    area: None,
                    output: "screenshot.ppm".into(),
                    wait: 3,
                }
            )),
            Duration::from_secs(5),
            "默认确认等待仍是 5s 命令预算"
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Screenshot(
                crate::cli::ScreenshotCommand {
                    window: None,
                    area: None,
                    output: "screenshot.ppm".into(),
                    wait: 15,
                }
            )),
            Duration::from_secs(17),
            "显式放宽的确认等待按等待类预算随命令预算一起放宽"
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Log(crate::cli::LogCommand {
                filter: "{}".into(),
            })),
            Duration::from_secs(91)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Service(
                crate::cli::ServiceCommand::Restart {
                    unit: "sshd".into()
                }
            )),
            Duration::from_secs(91)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Pkg(crate::cli::PkgCommand::Refresh {
                wait: false
            })),
            Duration::from_secs(91)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Pkg(crate::cli::PkgCommand::Install {
                packages: vec!["vim".into()],
                wait: true,
            })),
            Duration::from_secs(91)
        );
        assert_eq!(
            command_call_timeout(&crate::cli::Command::Job(crate::cli::JobCommand::Status {
                job_id: "job-1".into(),
            })),
            Duration::from_secs(91)
        );
    }

    /// 截图的确认结论必须先于 CLI 预算到达。
    ///
    /// daemon 的端到端预算必须严格小于同一次调用的 RPC 预算，且差额能容下
    /// daemon 在整段预算末尾为结论回传预留的余量；否则传输层会先把可区分的
    /// 授权未确认截断成裸传输错误。两侧共用同一组常量，任一侧漂移都会在这里
    /// 失败，而不是等到真机上跑出两种失败面。
    #[test]
    fn screenshot_command_budget_outlives_the_daemon_end_to_end_budget() {
        assert!(
            agent_shell_capture::CAPTURE_INTERACTIVE_MIN_WINDOW
                >= Duration::from_millis(agent_shell_rpc::MIN_CAPTURE_WAIT_MS),
            "the interactive fallback window must cover the smallest legal --wait"
        );
        for wait_s in [0u64, 1, 3, 5, 15, 60, 600] {
            let command = crate::cli::Command::Screenshot(crate::cli::ScreenshotCommand {
                window: None,
                area: None,
                output: "screenshot.png".into(),
                wait: wait_s,
            });
            let wait_ms = wait_s.saturating_mul(1_000).clamp(
                agent_shell_rpc::MIN_CAPTURE_WAIT_MS,
                agent_shell_rpc::MAX_CAPTURE_WAIT_MS,
            );
            let daemon =
                agent_shell_capture::end_to_end_budget(true, Duration::from_millis(wait_ms));
            let client = command_call_timeout(&command);
            assert!(
                client > daemon,
                "wait {wait_s}s: CLI budget {client:?} must exceed the daemon end-to-end budget \
                 {daemon:?}"
            );
            assert!(
                client >= daemon + agent_shell_capture::CAPTURE_RETURN_MARGIN,
                "wait {wait_s}s: CLI budget {client:?} must keep the daemon's return margin over \
                 {daemon:?}"
            );
        }
    }

    /// extension 的 daemon 结论必须先于 CLI 预算到达。
    ///
    /// 状态/启用/安装的 daemon 端到端预算须严格小于同一次调用的 RPC 预算，
    /// 且差额能容下结论回传余量；否则 shell 不答时传输层会先把可执行提示
    /// 截断成 `command budget exhausted`。同时确认没有放宽 C-154 的 5s 默认。
    #[test]
    fn extension_command_budget_outlives_the_daemon_end_to_end_budget() {
        use agent_shell_core::fallback::{EXTENSION_DAEMON_BUDGET, EXTENSION_RETURN_MARGIN};
        assert!(
            EXTENSION_RPC_TIMEOUT > EXTENSION_DAEMON_BUDGET + EXTENSION_RETURN_MARGIN,
            "CLI budget {EXTENSION_RPC_TIMEOUT:?} must keep the daemon return margin over \
             {EXTENSION_DAEMON_BUDGET:?}"
        );
        assert_eq!(
            EXTENSION_RPC_TIMEOUT,
            crate::client::DEFAULT_COMMAND_TIMEOUT,
            "extension must not widen the C-154 5s default"
        );
        for command in [
            crate::cli::ExtensionCommand::Status,
            crate::cli::ExtensionCommand::Install,
            crate::cli::ExtensionCommand::Enable,
            crate::cli::ExtensionCommand::Uninstall,
        ] {
            assert_eq!(
                command_call_timeout(&crate::cli::Command::Extension(command)),
                EXTENSION_RPC_TIMEOUT
            );
        }
    }
}
