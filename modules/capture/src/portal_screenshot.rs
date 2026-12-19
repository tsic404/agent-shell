//! portal Screenshot 单帧捕获（设计文档 §13.3）。
//!
//! `org.freedesktop.portal.Screenshot.Screenshot` 返回 Request 对象；
//! 必须等 `Response` 信号取回结果字典中的 `uri`，再解析为本地路径。
//! 超时/重试：非交互 screenshot 3s / 最多 2 次；交互（弹授权窗）单次，方法
//! 调用另有固定上限（超时后二次弹窗无意义），返回后的确认等待由调用方预算
//! 承担——GNOME 的确认框会让方法调用本身阻塞到用户点击。

use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_shell_core::error::{dbus_error, AgentShellError, Result};
use ordered_stream::OrderedStreamExt as _;
use zbus::zvariant::{self, ObjectPath};

use crate::portal_common::{
    close_portal_request, drain_response_with_timeout, portal_proxy, prepare_response_stream,
    sender_part, string_field, uri_to_path, wait_for_response, PORTAL_RETRY_BACKOFF,
    PORTAL_SERVICE,
};

/// screenshot 通道默认超时（非交互 doctor/probe 路径）。
///
/// 必须低于 C-154 的 5s 命令预算；方法调用本身也受此值约束，因为 KDE 的
/// 授权弹窗会让 `Screenshot` 调用直接等待用户输入。
pub const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(3);
/// screenshot 交互（弹授权窗）的**方法调用**上限：GNOME/KDE 的确认框会让
/// 这次调用本身阻塞到用户点击，固定上限保证无人值守时不会一直挂着；放弃
/// 方法调用不等于放弃确认，返回后的等待另由 [`ScreenshotBudget::deadline`]
/// 覆盖。
pub const SCREENSHOT_TIMEOUT_INTERACTIVE: Duration = Duration::from_secs(3);
/// screenshot 通道最大尝试次数（§19.3；含首次，共 2 次尝试）。
pub const SCREENSHOT_MAX_ATTEMPTS: u32 = 2;

/// xdg-desktop-portal 的权限库（impl portal 接口）。
///
/// 非交互 Screenshot 请求在门户前端会先查这张表：UNSET/ASK 时前端弹出
/// Access 权限对话框并持有该 Request 的互斥量，直到用户应答。静默探测和
/// 静默回退都不能触发这个对话框。
const PERMISSION_STORE_SERVICE: &str = "org.freedesktop.impl.portal.PermissionStore";
const PERMISSION_STORE_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const PERMISSION_STORE_INTERFACE: &str = "org.freedesktop.impl.portal.PermissionStore";
const SCREENSHOT_PERMISSION_TABLE: &str = "screenshot";
const SCREENSHOT_PERMISSION_ID: &str = "screenshot";
/// 身份解析与权限查询本身的上限：查不到就按「静默请求不安全」处理，不能把
/// 探测预算耗在另一个 D-Bus 服务上（C-154）。
const PERMISSION_LOOKUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 被放弃的 Screenshot Request 的收尾窗口。
///
/// 静默探测在 1s 预算到期时丢弃整个 `capture()` future，portal 仍可能在此后
/// 1–3 秒写出 PNG。守卫在这个窗口内等晚到的 `Response` 取 URI 并删源图；
/// 它在独立任务里计时，不延长任何一级预算。
const ABANDONED_REQUEST_GRACE: Duration = Duration::from_secs(3);
/// 收尾任务里 `Request.Close` 的单次上限；与分级预算不叠加。
const ABANDONED_REQUEST_CLOSE_BUDGET: Duration = Duration::from_millis(200);

/// 交互与否对应的 Screenshot 超时（§13.1 全链预算 / §19.3）。
pub fn screenshot_timeout(interactive: bool) -> Duration {
    if interactive {
        SCREENSHOT_TIMEOUT_INTERACTIVE
    } else {
        SCREENSHOT_TIMEOUT
    }
}

/// 交互与否对应的最大尝试次数：交互单次（超时/取消后重试只会二次弹窗），
/// 非交互保留 §19.3 的 2 次（覆盖 GetSession 就绪竞态等瞬态错误）。
pub fn screenshot_attempts(interactive: bool) -> u32 {
    if interactive {
        1
    } else {
        SCREENSHOT_MAX_ATTEMPTS
    }
}

/// 一次 portal Screenshot 尝试的预算。
///
/// 方法调用与 Response 等待分开计时：KDE 的授权弹窗会让方法调用本身阻塞，
/// 必须先以短预算判定并降级；GNOME 的确认对话框既可能阻塞方法调用、也可能
/// 在方法返回后才等用户点击，两种情况都由 `deadline` 覆盖返回后的等待。
/// 两者共用一个绝对截止，避免两级预算叠加把单次调用放大（C-154）。
#[derive(Clone, Copy, Debug)]
pub struct ScreenshotBudget {
    /// 方法调用的单次上限。
    pub call: Duration,
    /// 方法调用与 Response 等的整体截止。
    pub deadline: tokio::time::Instant,
    /// 允许的尝试次数；等待用户确认的路径只允许一次。
    pub attempts: u32,
}

impl ScreenshotBudget {
    /// 常规预算：方法调用与 Response 各用通道默认超时。
    pub fn standard(interactive: bool) -> Self {
        let timeout = screenshot_timeout(interactive);
        Self {
            call: timeout,
            deadline: tokio::time::Instant::now() + timeout,
            attempts: screenshot_attempts(interactive),
        }
    }
}

/// 一次 portal Response 的读取结果：`(response_code, results)` 或读取/拒绝错误。
type PortalResponse =
    Result<(u32, std::collections::HashMap<String, zvariant::OwnedValue>), AgentShellError>;

/// 单次 portal Screenshot 的去向。
#[derive(Debug)]
pub enum ScreenshotAttempt {
    /// 成功落盘。
    Captured(std::path::PathBuf),
    /// 门户已受理请求，但用户在预算内没有完成确认界面（如 GNOME 的截图确认框）。
    AwaitingConfirmation(AgentShellError),
    /// 后端不可用、被拒绝或方法调用失败。
    Unavailable(AgentShellError),
}

/// 生成 Screenshot 的 `handle_token`（pid + 序列号）。
fn screenshot_token(pid: u32, seq: u64) -> String {
    format!("agent_shell_screenshot_{pid}_{seq}")
}

/// 从持久计数器取下一个 token（跨 `capture()` 调用递增）。
///
/// 计数器必须是 `ScreenshotPortal` 字段（daemon 长生命周期内跨调用递增），
/// 而非 `capture()` 局部变量——否则连续两次 screenshot 首 token 恒为
/// `{pid}_0`，portal Request 路径仍可能冲突。
fn next_token(counter: &AtomicU64, pid: u32) -> String {
    let n = counter.fetch_add(1, Ordering::SeqCst);
    screenshot_token(pid, n)
}

/// 单个 Screenshot Request 的生命周期守卫。
///
/// `capture()` 被外层探测预算整体丢弃时，本地 future 里的信号订阅与 Request
/// 句柄一起消失；portal 未必随之中止，晚到的 `Response` 里仍带源图 URI。
/// 守卫持有预订阅的流，在 Drop 时派生一个有界收尾任务：先发
/// `org.freedesktop.portal.Request.Close`，再等晚到的成功 `Response`，
/// 取到 URI 即删除源图。晚到的图只用于清理，不会回流成本次捕获结果。
///
/// 成功返回（调用方接管产物）或明确拒绝（无产物）时 [`Self::disarm`]；
/// 确认超时保持武装，由守卫在 Drop 里收尾。重试路径也保持武装，每次尝试
/// 各自收尾。
struct ScreenshotRequestGuard {
    conn: zbus::Connection,
    request_path: ObjectPath<'static>,
    stream: Option<zbus::MessageStream>,
    armed: bool,
}

impl ScreenshotRequestGuard {
    fn new(
        conn: zbus::Connection,
        request_path: ObjectPath<'static>,
        stream: zbus::MessageStream,
    ) -> Self {
        Self {
            conn,
            request_path,
            stream: Some(stream),
            armed: true,
        }
    }

    fn stream_mut(&mut self) -> Option<&mut zbus::MessageStream> {
        self.stream.as_mut()
    }

    /// 后端未按 handle_token 返回路径：改收尾目标为实际路径。
    ///
    /// 该路径在调用返回后才可知，预订阅流对不上任何 Response；收尾退化为
    /// 有界 `Request.Close`。非常规后端才会走到这里。
    fn retarget(&mut self, path: &str) {
        match ObjectPath::try_from(path.to_owned()) {
            Ok(path) => self.request_path = path,
            Err(e) => tracing::warn!("Screenshot cleanup path {path}: {e}"),
        }
        self.stream = None;
    }

    /// 调用方已接管产物或确认无产物：不再收尾。
    fn disarm(&mut self) {
        self.armed = false;
        self.stream = None;
    }
}

impl Drop for ScreenshotRequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::debug!("no tokio runtime for portal Screenshot cleanup; skipping");
            return;
        };
        let conn = self.conn.clone();
        let request_path = self.request_path.clone();
        let stream = self.stream.take();
        handle.spawn(async move {
            let _ = tokio::time::timeout(
                ABANDONED_REQUEST_CLOSE_BUDGET,
                close_portal_request(&conn, request_path.as_str()),
            )
            .await;
            let Some(mut stream) = stream else {
                return;
            };
            // Close 的等待期间流仍在缓冲：先 Close 再消费不会丢已到达的信号。
            let deadline = tokio::time::Instant::now() + ABANDONED_REQUEST_GRACE;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let msg = match tokio::time::timeout(remaining, stream.next()).await {
                    Ok(Some(Ok(msg))) => msg,
                    Ok(Some(Err(e))) => {
                        tracing::debug!("late portal Screenshot Response read failed: {e}");
                        break;
                    }
                    Ok(None) | Err(_) => break,
                };
                let body = msg.body();
                let parsed: std::result::Result<
                    (u32, std::collections::HashMap<String, zvariant::OwnedValue>),
                    _,
                > = body.deserialize();
                let Ok((code, results)) = parsed else {
                    continue;
                };
                // Response 是请求终态：只可能有一条。
                if code == 0 {
                    if let Some(path) = string_field(&results, "uri").and_then(uri_to_path) {
                        if let Err(e) = std::fs::remove_file(&path) {
                            if e.kind() != std::io::ErrorKind::NotFound {
                                tracing::warn!(
                                    "late portal Screenshot cleanup failed {}: {e}",
                                    path.display()
                                );
                            }
                        }
                    }
                }
                break;
            }
        });
    }
}

/// 把成功 Response 的结果字典转成捕获去向，并解除守卫的收尾职责。
///
/// Response 是请求终态，成功路径不会再晚到第二条：调用方接管产物，守卫
/// 不再 `Request.Close`，也不删除门户落盘文件。
fn finish_screenshot_response(
    request: &mut ScreenshotRequestGuard,
    results: &std::collections::HashMap<String, zvariant::OwnedValue>,
) -> ScreenshotAttempt {
    request.disarm();
    let Some(uri) = string_field(results, "uri") else {
        return ScreenshotAttempt::Unavailable(AgentShellError::Capture(
            "portal Screenshot: no uri in response".into(),
        ));
    };
    match uri_to_path(uri) {
        Some(path) => ScreenshotAttempt::Captured(path),
        None => ScreenshotAttempt::Unavailable(AgentShellError::Capture(format!(
            "portal Screenshot: bad uri {uri:?}"
        ))),
    }
}

/// 复现 xdg-desktop-portal 宿主身份解析得到的调用方 app ID。
///
/// 门户前端对未沙盒宿主用 `sd_pid_get_user_unit` 取进程的 systemd 用户
/// 单元，只解析 `app-<app_id>-<rand>.scope/.slice` 与 `app-<app_id>...service`，
/// 再用门户进程自己的 GIO 环境查找并加载 `.desktop` 条目
/// （xdp-app-info-host.c）。权限库按这个键查表，不能固定查空串。
///
/// 只有能证明门户会得到同一身份时才返回 `Some`：无法确认 cgroup 结构、
/// 单元名或桌面条目（含 GIO 会拒绝的条目）时返回 `None`，调用方不得借用
/// 空身份或其它身份的授权。
#[cfg(test)]
fn portal_app_id_for_user_unit(unit: &str, env: Option<&PortalHostEnvironment>) -> Option<String> {
    let cancel = ScanCancel::new();
    portal_app_id_for_user_unit_with_cancel(unit, env, &cancel)
}

fn portal_app_id_for_user_unit_with_cancel(
    unit: &str,
    env: Option<&PortalHostEnvironment>,
    cancel: &ScanCancel,
) -> Option<String> {
    if !unit.starts_with("app-") {
        // systemd 用户单元存在但不是 app 单元：门户按空串建权限键。
        return Some(String::new());
    }
    let app_id = app_id_from_unit(unit)?;
    let env = env?;
    portal_desktop_entry_accepts_with_cancel(&app_id, env, cancel).then_some(app_id)
}

#[cfg(test)]
fn host_portal_app_id_from_cgroup(cgroup: &str, env: &PortalHostEnvironment) -> Option<String> {
    portal_app_id_for_user_unit(&systemd_user_unit(cgroup)?, Some(env))
}

/// 从 /proc/self/cgroup 还原 `sd_pid_get_user_unit` 可见的用户单元名。
///
/// 与 systemd `cg_path_get_user_unit` 对齐：跳过合法 slice，要求在
/// `user@<uid>.service` 或 `session-*.scope` 之后取第一个单元名。不在
/// 用户管理器/会话下的 systemd 层级在 sd-login 里返回 `-ENXIO`，门户据此
/// 得到空身份，故返回 `Some("")`；无法确认路径结构或单元名是否合法时返回
/// `None`，避免猜一个与门户不同的身份。
fn systemd_user_unit(cgroup: &str) -> Option<String> {
    let path = systemd_hierarchy_path(cgroup)?;
    let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut idx = 0;
    while idx < components.len() {
        let component = components[idx];
        if component.ends_with(".slice") || cg_unescape(component).ends_with(".slice") {
            if !valid_slice_unit(component) {
                return None;
            }
            idx += 1;
        } else {
            break;
        }
    }
    let manager = *components.get(idx)?;
    if is_user_manager_unit(manager) || is_session_scope(manager) {
        idx += 1;
        while idx < components.len() {
            let component = components[idx];
            if component.ends_with(".slice") || cg_unescape(component).ends_with(".slice") {
                if !valid_slice_unit(component) {
                    return None;
                }
                idx += 1;
            } else {
                break;
            }
        }
        // 路径止于用户管理器：sd_pid_get_user_unit 返回 -ENXIO，门户按空身份处理。
        let Some(unit) = components.get(idx) else {
            return Some(String::new());
        };
        let unescaped = cg_unescape(unit);
        if !valid_unit_name(unescaped) {
            return None;
        }
        return Some(unescaped.to_owned());
    }
    // systemd 层级但不在用户管理器/会话下：sd_pid_get_user_unit 返回 -ENXIO。
    let unescaped_manager = cg_unescape(manager);
    // 带 `user@`/`capsule@` 前缀却未通过 systemd 严格校验的路径：真实
    // `skip_user_manager` 返回 NULL，不能把其后的 `app-*` 单元当作调用方身份，
    // 也不借用空身份。
    if unescaped_manager.starts_with("user@") || unescaped_manager.starts_with("capsule@") {
        return None;
    }
    if valid_unit_name(unescaped_manager) {
        return Some(String::new());
    }
    None
}

fn systemd_hierarchy_path(cgroup: &str) -> Option<&str> {
    let mut legacy = None;
    for line in cgroup.lines() {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next()?;
        let controllers = fields.next()?;
        let path = fields.next()?;
        if hierarchy == "0" && controllers.is_empty() {
            return Some(path);
        }
        if controllers.split(',').any(|c| c == "name=systemd") {
            legacy = Some(path);
        }
    }
    legacy
}

/// systemd `cg_unescape`：cgroup 路径名若以 `_` 开头，去掉一个前导下划线。
fn cg_unescape(component: &str) -> &str {
    component.strip_prefix('_').unwrap_or(component)
}

fn is_user_manager_unit(unit: &str) -> bool {
    if let Some(uid) = unit
        .strip_prefix("user@")
        .and_then(|u| u.strip_suffix(".service"))
    {
        return parse_systemd_uid(uid);
    }
    unit.strip_prefix("capsule@")
        .and_then(|u| u.strip_suffix(".service"))
        .is_some_and(capsule_name_is_valid)
}

/// systemd `parse_uid` + `uid_is_valid`：只接受十进制规范 UID，拒绝前导零、
/// 正负号/空白前缀、`0xFFFF` 与 `0xFFFFFFFF`。
fn parse_systemd_uid(raw: &str) -> bool {
    if raw.is_empty()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.starts_with('0') && raw != "0")
    {
        return false;
    }
    raw.parse::<u32>()
        .is_ok_and(|uid| uid != 0xFFFF && uid != u32::MAX)
}

/// systemd `capsule_name_is_valid`：`filename_is_valid` + `c-` 前缀满足
/// `valid_user_group_name` 严格模式（长度受 utmp 字段约束）。
fn capsule_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 29
        && !name.contains('/')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_session_scope(unit: &str) -> bool {
    unit.strip_prefix("session-")
        .and_then(|u| u.strip_suffix(".scope"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// 按 xdp-app-info-host.c 的两条正则从 `app-*` 单元解析 app ID。
fn app_id_from_unit(unit: &str) -> Option<String> {
    let rest = unit.strip_prefix("app-")?;
    let captured = with_optional_launcher(rest, capture_scope_or_slice)
        .or_else(|| with_optional_launcher(rest, capture_service))?;
    let app_id = c_unescape(&captured)?;
    if app_id.is_empty() {
        return None;
    }
    Some(app_id)
}

fn with_optional_launcher(rest: &str, parse: fn(&str) -> Option<String>) -> Option<String> {
    let alnum_run = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if alnum_run > 0 && rest.as_bytes().get(alnum_run) == Some(&b'-') {
        if let Some(found) = parse(&rest[alnum_run + 1..]) {
            return Some(found);
        }
    }
    parse(rest)
}

fn capture_scope_or_slice(body: &str) -> Option<String> {
    let core = body
        .strip_suffix(".scope")
        .or_else(|| body.strip_suffix(".slice"))?;
    for (idx, _) in core.match_indices('-') {
        if idx == 0 {
            continue;
        }
        let tail = &core[idx + 1..];
        if tail.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Some(core[..idx].to_owned());
        }
    }
    None
}

fn capture_service(body: &str) -> Option<String> {
    let core = body.strip_suffix(".service")?;
    for split in core
        .char_indices()
        .skip(1)
        .map(|(idx, _)| idx)
        .chain(std::iter::once(core.len()))
    {
        let tail = &core[split..];
        if tail.is_empty()
            || tail == "-autostart"
            || tail
                .strip_prefix('@')
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Some(core[..split].to_owned());
        }
    }
    None
}

/// systemd `cunescape` 的保守子集：`\xHH` 与常见单字符转义。
fn c_unescape(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let esc = chars.next()?;
        match esc {
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            's' => out.push(' '),
            '\\' | '"' | '\'' => out.push(esc),
            'x' => {
                let hi = chars.next()?;
                let lo = chars.next()?;
                let value = (hi.to_digit(16)? << 4) | lo.to_digit(16)?;
                if value > 0x7f {
                    return None;
                }
                out.push(char::from_u32(value)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// 门户进程的环境视图：GIO 在门户进程内查找 `.desktop` 条目时使用的
/// applications 目录顺序与 `PATH`。
///
/// 门户回到宿主身份时用 `g_desktop_app_info_new` 在*它自己*的
/// `XDG_DATA_HOME` / `XDG_DATA_DIRS` / `PATH` 里解析 app ID；本进程环境可以
/// 被覆盖，两者可能不同。拿不到门户环境时调用方按身份不可确认处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PortalHostEnvironment {
    /// 按 GIO 优先级排列的 `applications` 目录（用户数据目录在前，随后是
    /// 每个系统数据目录）。配置目录不参与 `.desktop` 查找。
    data_dirs: Vec<PathBuf>,
    /// 门户进程的 `PATH`；`None` 表示未设置（GLib 退回 `/bin:/usr/bin:.`）。
    path: Option<String>,
}

impl PortalHostEnvironment {
    fn from_environ_bytes(raw: &[u8]) -> Option<Self> {
        let mut vars: Vec<(&[u8], &[u8])> = Vec::new();
        for entry in raw.split(|b| *b == 0) {
            if entry.is_empty() {
                continue;
            }
            let Some(eq) = entry.iter().position(|b| *b == b'=') else {
                continue;
            };
            let key = &entry[..eq];
            // glibc `getenv` 返回第一次出现的值，保持同样语义。
            if vars.iter().any(|(existing, _)| *existing == key) {
                continue;
            }
            vars.push((key, &entry[eq + 1..]));
        }
        let env = |key: &str| -> Option<Option<String>> {
            match vars.iter().find(|(k, _)| *k == key.as_bytes()) {
                None => Some(None),
                Some((_, value)) => std::str::from_utf8(value).ok().map(|v| Some(v.to_owned())),
            }
        };
        let home = env("HOME")?.filter(|v| !v.is_empty());
        let data_home = env("XDG_DATA_HOME")?.filter(|v| !v.is_empty());
        let data_dirs = env("XDG_DATA_DIRS")?.filter(|v| !v.is_empty());
        // GLib 只把未设置的 PATH 当默认值；显式空串按空搜索路径处理。
        let path = env("PATH")?;

        let user_data = match data_home {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(home?).join(".local/share"),
        };
        if !user_data.is_absolute() {
            return None;
        }
        let system_data: Vec<PathBuf> = match data_dirs {
            Some(dirs) => {
                let mut out = Vec::new();
                for part in dirs.split(':') {
                    if part.is_empty() {
                        return None;
                    }
                    let dir = PathBuf::from(part);
                    if !dir.is_absolute() {
                        return None;
                    }
                    out.push(dir);
                }
                out
            }
            // GLib `g_get_system_data_dirs()` 的默认集合。
            None => vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ],
        };
        let mut data_dirs = Vec::with_capacity(system_data.len() + 1);
        data_dirs.push(user_data.join("applications"));
        for dir in system_data {
            data_dirs.push(dir.join("applications"));
        }
        Some(Self { data_dirs, path })
    }

    #[cfg(test)]
    pub(crate) fn for_test(data_dirs: Vec<PathBuf>, path: Option<&str>) -> Self {
        Self {
            data_dirs,
            path: path.map(str::to_owned),
        }
    }
}

fn read_portal_host_environment(pid: u32) -> Option<PortalHostEnvironment> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    PortalHostEnvironment::from_environ_bytes(&raw)
}

/// systemd 合法单元后缀（systemd `unit_type_from_string` 的集合）。
const UNIT_SUFFIXES: &[&str] = &[
    "service",
    "socket",
    "target",
    "device",
    "mount",
    "automount",
    "swap",
    "timer",
    "path",
    "slice",
    "scope",
];

/// systemd `unit_name_is_valid(PLAIN|INSTANCE)` 的保守复刻。
fn valid_unit_name(name: &str) -> bool {
    if name.is_empty() || name.len() >= 256 || name.starts_with('.') {
        return false;
    }
    let Some((prefix, suffix)) = name.rsplit_once('.') else {
        return false;
    };
    if prefix.is_empty() || !UNIT_SUFFIXES.contains(&suffix) {
        return false;
    }
    let mut instance_at = None;
    for (idx, ch) in prefix.char_indices() {
        if ch == '@' {
            if instance_at.is_some() {
                return false;
            }
            instance_at = Some(idx);
        } else if !(ch.is_ascii_alphanumeric() || matches!(ch, ':' | '-' | '_' | '.' | '\\')) {
            return false;
        }
    }
    if instance_at == Some(0) {
        return false;
    }
    // 模板单元（`foo@.service`）既不是 PLAIN 也不是 INSTANCE。
    if instance_at.is_some_and(|idx| idx + 1 == prefix.len()) {
        return false;
    }
    true
}

fn valid_slice_unit(component: &str) -> bool {
    let unescaped = cg_unescape(component);
    // systemd `valid_slice_name` 只接受 PLAIN 单元（不允许 `@` 实例）。
    unescaped.ends_with(".slice") && !unescaped.contains('@') && valid_unit_name(unescaped)
}

enum DesktopLookup {
    Absent,
    Found(PathBuf),
    Uncertain,
}

/// 阻塞身份解析/目录扫描的取消标记。
///
/// 外层 500ms 超时或调用方 future 被丢弃时由 [`ScanCancelGuard`] 置位；后台
/// blocking 任务在目录/条目边界检查它，避免超时后继续累积扫描。
struct ScanCancel {
    cancelled: AtomicBool,
}

impl ScanCancel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
        })
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

struct ScanCancelGuard(Arc<ScanCancel>);

impl Drop for ScanCancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// 同时在途的身份/桌面阻塞扫描上限（单飞）。
///
/// `spawn_blocking` 任务一旦进入不受 [`ScanCancel`] 中断的阻塞系统调用，
/// 丢弃 `JoinHandle` 也不会中止它；若每个超时请求都继续提交一份扫描，慢
/// 挂载上的 `read_dir`/`metadata`/`read` 会持续占用共享阻塞线程池。每项阻塞
/// 的宿主身份解析工作（`/proc` 读取、门户环境读取、桌面目录扫描）都先取得
/// 配额，并把配额移入 blocking 闭包：只有操作真正返回后配额才释放，忙时
/// 直接跳过静默检查，不向阻塞池排队。
const MAX_IN_FLIGHT_IDENTITY_SCANS: usize = 1;
static IN_FLIGHT_IDENTITY_SCANS: AtomicUsize = AtomicUsize::new(0);

struct IdentityScanSlot;

impl Drop for IdentityScanSlot {
    fn drop(&mut self) {
        IN_FLIGHT_IDENTITY_SCANS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire_identity_scan_slot() -> Option<IdentityScanSlot> {
    let mut current = IN_FLIGHT_IDENTITY_SCANS.load(Ordering::SeqCst);
    loop {
        if current >= MAX_IN_FLIGHT_IDENTITY_SCANS {
            return None;
        }
        match IN_FLIGHT_IDENTITY_SCANS.compare_exchange_weak(
            current,
            current + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return Some(IdentityScanSlot),
            Err(actual) => current = actual,
        }
    }
}

/// 在取得配额后运行一段 blocking 身份解析工作；无配额或任务未完成时返回 `None`。
async fn spawn_blocking_identity_scan<T, F>(label: &'static str, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let Some(slot) = try_acquire_identity_scan_slot() else {
        tracing::debug!(
            "portal identity scan slot is busy; skipping {label} instead of queueing blocking work"
        );
        return None;
    };
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        work()
    })
    .await
    .ok()
}

/// 单测用的受控慢目录钩子：只对指定目录生效，避免干扰并行测试。
#[cfg(test)]
pub(crate) mod scan_delay {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    static TARGETS: Mutex<Vec<(PathBuf, Duration)>> = Mutex::new(Vec::new());

    pub(crate) struct DelayGuard {
        path: PathBuf,
    }

    impl Drop for DelayGuard {
        fn drop(&mut self) {
            TARGETS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(path, _)| path != &self.path);
        }
    }

    pub(crate) fn delay_scan_of(path: impl Into<PathBuf>, delay: Duration) -> DelayGuard {
        let path = path.into();
        TARGETS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((path.clone(), delay));
        DelayGuard { path }
    }

    pub(crate) fn delay_for(path: &Path) -> Option<Duration> {
        TARGETS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(target, _)| target == path)
            .map(|(_, delay)| *delay)
    }
}

/// 单测用的阻塞读钩子与宿主身份扫描测试串行化。
///
/// [`hold_scan_of`] 会无视 [`ScanCancel`] 把第一个进入该目录的扫描卡在
/// condvar 上直到 [`GateGuard::release`]，用于模拟无法被取消中断的阻塞系统
/// 调用。宿主身份测试共用进程级的单飞配额，故全部取独占锁串行运行，避免并行
/// 测试互相占用配额。
#[cfg(test)]
pub(crate) mod scan_gate {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tokio::sync::{OwnedRwLockWriteGuard, RwLock};

    fn host_scan_test_lock() -> Arc<RwLock<()>> {
        static LOCK: OnceLock<Arc<RwLock<()>>> = OnceLock::new();
        Arc::clone(LOCK.get_or_init(|| Arc::new(RwLock::new(()))))
    }

    pub(crate) async fn host_scan_test_exclusive() -> OwnedRwLockWriteGuard<()> {
        host_scan_test_lock().write_owned().await
    }

    struct GateState {
        entered: AtomicUsize,
        exited: AtomicUsize,
        released: AtomicBool,
        lock: Mutex<()>,
        condvar: Condvar,
    }

    impl GateState {
        fn block(&self) {
            let mut released = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.entered.fetch_add(1, Ordering::SeqCst);
            while !self.released.load(Ordering::SeqCst) {
                released = self
                    .condvar
                    .wait(released)
                    .unwrap_or_else(|e| e.into_inner());
            }
            self.exited.fetch_add(1, Ordering::SeqCst);
        }
    }

    static GATES: Mutex<Vec<(PathBuf, Arc<GateState>)>> = Mutex::new(Vec::new());

    pub(crate) struct GateGuard {
        path: PathBuf,
        state: Arc<GateState>,
    }

    pub(crate) fn hold_scan_of(path: impl Into<PathBuf>) -> GateGuard {
        let path = path.into();
        let state = Arc::new(GateState {
            entered: AtomicUsize::new(0),
            exited: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            lock: Mutex::new(()),
            condvar: Condvar::new(),
        });
        GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((path.clone(), Arc::clone(&state)));
        GateGuard { path, state }
    }

    pub(crate) fn block_if_gated(path: &Path) {
        let state = GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(target, _)| target == path)
            .map(|(_, state)| Arc::clone(state));
        if let Some(state) = state {
            state.block();
        }
    }

    impl GateGuard {
        pub(crate) fn entered(&self) -> usize {
            self.state.entered.load(Ordering::SeqCst)
        }

        pub(crate) fn exited(&self) -> usize {
            self.state.exited.load(Ordering::SeqCst)
        }

        pub(crate) fn release(&self) {
            let _released = self.state.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.state.released.store(true, Ordering::SeqCst);
            self.state.condvar.notify_all();
        }

        pub(crate) async fn wait_until_entered(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while self.entered() == 0 {
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            true
        }

        pub(crate) async fn wait_until_exited(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while self.exited() == 0 {
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            true
        }
    }

    impl Drop for GateGuard {
        fn drop(&mut self) {
            GATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(path, _)| path != &self.path);
            self.release();
        }
    }
}

#[cfg(test)]
pub(crate) async fn wait_for_identity_scan_idle(timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if IN_FLIGHT_IDENTITY_SCANS.load(Ordering::SeqCst) == 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// 门户在宿主桌面目录里能否确认 `app_id.desktop`。
///
/// 按 GIO `g_desktop_app_info_new` 的目录顺序逐个目录查：命中隐藏条目时
/// GIO 直接返回 NULL，不会再向低优先级目录查找。本地实现只会采信严格可
/// 加载且非隐藏的条目；同目录重复 ID、条目校验失败或目录不可读一律按
/// 不确定处理，宁可跳过静默请求，也不猜门户会落到哪个条目。
#[cfg(test)]
fn portal_desktop_entry_accepts(app_id: &str, env: &PortalHostEnvironment) -> bool {
    let cancel = ScanCancel::new();
    portal_desktop_entry_accepts_with_cancel(app_id, env, &cancel)
}

fn portal_desktop_entry_accepts_with_cancel(
    app_id: &str,
    env: &PortalHostEnvironment,
    cancel: &ScanCancel,
) -> bool {
    if app_id.is_empty()
        || app_id.contains('/')
        || app_id.contains('\0')
        || app_id == "."
        || app_id == ".."
    {
        return false;
    }
    let desktop_id = format!("{app_id}.desktop");
    for dir in &env.data_dirs {
        if cancel.is_cancelled() {
            return false;
        }
        match find_desktop_entry(dir, "", &desktop_id, 0, cancel) {
            DesktopLookup::Absent => continue,
            DesktopLookup::Uncertain => return false,
            DesktopLookup::Found(path) => return desktop_file_loads_visible(&path, env),
        }
    }
    false
}

/// 在单个 `applications` 目录里按 GIO `get_apps_from_dir` 的菜单规范前缀
/// 映射查找 desktop ID：`a/b/foo.desktop` 的 ID 是 `a-b-foo.desktop`。
fn find_desktop_entry(
    dir: &Path,
    prefix: &str,
    target: &str,
    depth: usize,
    cancel: &ScanCancel,
) -> DesktopLookup {
    if cancel.is_cancelled() || depth > 32 {
        return DesktopLookup::Uncertain;
    }
    #[cfg(test)]
    if let Some(delay) = scan_delay::delay_for(dir) {
        let deadline = std::time::Instant::now() + delay;
        while std::time::Instant::now() < deadline {
            if cancel.is_cancelled() {
                return DesktopLookup::Uncertain;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
        }
        if cancel.is_cancelled() {
            return DesktopLookup::Uncertain;
        }
    }
    #[cfg(test)]
    scan_gate::block_if_gated(dir);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DesktopLookup::Absent,
        Err(_) => return DesktopLookup::Uncertain,
    };
    let mut found = None;
    for entry in entries {
        if cancel.is_cancelled() {
            return DesktopLookup::Uncertain;
        }
        let Ok(entry) = entry else {
            return DesktopLookup::Uncertain;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            // 非 UTF-8 路径拼不出 UTF-8 的 desktop ID，不可能是目标条目。
            continue;
        };
        let path = entry.path();
        if name_str.ends_with(".desktop") {
            if format!("{prefix}{name_str}") == target {
                if found.is_some() {
                    return DesktopLookup::Uncertain;
                }
                found = Some(path);
            }
            continue;
        }
        // 只有目录名作为前缀段仍可能拼出目标桌面 ID 时才递归；无关子目录
        // （常见于庞大的 applications 目录）直接跳过，不触碰其 inode/挂载。
        let child_prefix = format!("{prefix}{name_str}-");
        if !target.starts_with(&child_prefix) {
            continue;
        }
        // GIO 仅对目录（含符号链接指向的目录）递归，并把目录名作为前缀段。
        let is_dir = std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir());
        if !is_dir {
            continue;
        }
        match find_desktop_entry(&path, &child_prefix, target, depth + 1, cancel) {
            DesktopLookup::Absent => {}
            DesktopLookup::Uncertain => return DesktopLookup::Uncertain,
            DesktopLookup::Found(child) => {
                if found.is_some() {
                    return DesktopLookup::Uncertain;
                }
                found = Some(child);
            }
        }
    }
    match found {
        Some(path) => DesktopLookup::Found(path),
        None => DesktopLookup::Absent,
    }
}

/// 只有能证明 GIO 的 `g_desktop_app_info_new` 会加载、且 `Hidden` 不为真时
/// 才返回 true。
///
/// 逐项对应 GLib：GKeyFile 行语法、首组 `Desktop Entry`、`Type=Application`、
/// `TryExec`/`Exec` 程序存在、`Hidden` 非真。任何不确定写法（重复键、
/// 反斜杠转义、引号、注释字符、不可读条目等）都返回 false，调用方跳过
/// 静默请求，绝不据此借用错误身份或空身份的授权。
fn desktop_file_loads_visible(path: &Path, env: &PortalHostEnvironment) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    if bytes.contains(&0) {
        return false;
    }
    let Ok(content) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let mut first_group: Option<&str> = None;
    let mut current_group: Option<&str> = None;
    let mut desktop_groups = 0u8;
    let mut in_desktop = false;
    let mut seen_keys = HashSet::new();
    let mut entry_type: Option<&str> = None;
    let mut name: Option<&str> = None;
    let mut exec: Option<&str> = None;
    let mut try_exec: Option<&str> = None;
    for segment in content.split_inclusive('\n') {
        let (raw_line, newline_terminated) = match segment.strip_suffix('\n') {
            Some(line) => (line, true),
            None => (segment, false),
        };
        // GLib 只在换行符前剥离 `\r`；EOF 处的裸 `\r` 会让组行解析失败。
        let line = if newline_terminated {
            raw_line.strip_suffix('\r').unwrap_or(raw_line)
        } else {
            raw_line
        };
        if line.contains('\r') {
            return false;
        }
        let line = line.trim_start_matches(gkey_ascii_space);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let trimmed = line.trim_end_matches([' ', '\t']);
            let Some(inner) = trimmed.strip_prefix('[').and_then(|l| l.strip_suffix(']')) else {
                return false;
            };
            if inner.is_empty()
                || inner.contains('[')
                || inner.contains(']')
                || inner.chars().any(char::is_control)
            {
                return false;
            }
            if first_group.is_none() {
                first_group = Some(inner);
            }
            in_desktop = inner == "Desktop Entry";
            if in_desktop {
                desktop_groups += 1;
                if desktop_groups > 1 {
                    // GIO 合并重复组；这里按不确定处理。
                    return false;
                }
            }
            current_group = Some(inner);
            seen_keys.clear();
            continue;
        }
        if current_group.is_none() {
            return false;
        }
        let Some(eq) = line.find('=') else {
            return false;
        };
        if eq == 0 {
            return false;
        }
        let key = line[..eq].trim_end_matches(gkey_ascii_space);
        if !gkeyfile_key_valid(key) {
            return false;
        }
        let value = line[eq + 1..].trim_start_matches(gkey_ascii_space);
        if !in_desktop {
            continue;
        }
        if !seen_keys.insert(key) {
            return false;
        }
        match key {
            "Type" => {
                if value.contains('\\') {
                    return false;
                }
                entry_type = Some(value);
            }
            "Name" => {
                if value.contains('\\') {
                    return false;
                }
                name = Some(value);
            }
            "Encoding" if first_group == Some("Desktop Entry") => {
                if !value.eq_ignore_ascii_case("UTF-8") {
                    return false;
                }
            }
            "Hidden" => {
                // GIO 仅把大小写不敏感的 `true` 当隐藏；其它取值（含拼写异常）
                // 一律按不确定处理，不冒「本地看似可见、门户却隐藏」的风险。
                if !value.eq_ignore_ascii_case("false") {
                    return false;
                }
            }
            "Exec" => {
                if value.contains('\\') {
                    return false;
                }
                exec = Some(value);
            }
            "TryExec" => {
                if value.contains('\\') {
                    return false;
                }
                try_exec = Some(value);
            }
            "Path" if value.contains('\\') => return false,
            _ => {}
        }
    }
    if first_group != Some("Desktop Entry") || entry_type != Some("Application") {
        return false;
    }
    if name.is_none_or(str::is_empty) {
        return false;
    }
    if let Some(try_exec) = try_exec.filter(|v| !v.is_empty()) {
        if !simple_program_spec(try_exec) || !portal_program_exists(try_exec, env) {
            return false;
        }
    }
    if let Some(exec) = exec.filter(|v| !v.is_empty()) {
        if !shell_spec_safe(exec) {
            return false;
        }
        let Some(program) = exec.split_ascii_whitespace().next() else {
            return false;
        };
        if !portal_program_exists(program, env) {
            return false;
        }
    }
    true
}

/// GLib `g_ascii_isspace` 的字符集：空格、`\t`、`\n`、`\r`、`\x0c`。
///
/// 显式列出集合，避免把 U+000B（vertical tab）误当空白：GKeyFile 用
/// `g_ascii_isspace` 会把 `\x0b[Desktop Entry]` 当作解析错误。
fn gkey_ascii_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

/// GKeyFile 键名语法（允许 `Name[zh_CN]` 这类 locale 后缀）。
///
/// 对齐 GLib `g_key_file_is_key_name`：扫描到 `[` 时检查其前一个字符，
/// `Name [en]` 会让 GKeyFile 拒绝整份文件，本地不得确认该条目。
fn gkeyfile_key_valid(key: &str) -> bool {
    if key.is_empty() || key.starts_with(' ') || key.ends_with(' ') {
        return false;
    }
    if key.chars().any(char::is_control) {
        return false;
    }
    match key.find('[') {
        Some(idx) => {
            let base = &key[..idx];
            let Some(locale) = key[idx + 1..].strip_suffix(']') else {
                return false;
            };
            if base.is_empty() || base.ends_with(' ') || base.contains(']') {
                return false;
            }
            if locale.is_empty()
                || !locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
            {
                return false;
            }
            true
        }
        None => !key.contains(']'),
    }
}

/// `Exec` 只接受不含引号、反斜杠、注释字符或控制字符的简单形式。
///
/// `g_shell_parse_argv` 对这类字符串的切分就是空白分词且必定成功；带引号/
/// 转义时不再复刻 GLib 词法，按不确定处理（跳过静默请求）。
fn shell_spec_safe(exec: &str) -> bool {
    if exec
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\' | '#'))
    {
        return false;
    }
    exec.split_ascii_whitespace()
        .next()
        .is_some_and(|word| !word.is_empty())
}

/// `TryExec` 被 GIO 直接当作程序名/路径查找，不接受空白、引号或转义。
fn simple_program_spec(program: &str) -> bool {
    !program.is_empty()
        && !program
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '\\'))
}

fn portal_program_exists(program: &str, env: &PortalHostEnvironment) -> bool {
    if program.is_empty() || program.chars().any(char::is_control) {
        return false;
    }
    if program.contains('/') {
        let path = Path::new(program);
        return path.is_absolute() && is_executable(path);
    }
    // GLib 在未设置 PATH 时使用 `/bin:/usr/bin:.`；相对/空 PATH 项取决于
    // 门户进程的 cwd，无法证明时跳过（只按绝对目录判定）。
    let path_env = env.path.as_deref().unwrap_or("/bin:/usr/bin:.");
    path_env
        .split(':')
        .filter(|dir| dir.starts_with('/'))
        .any(|dir| is_executable(&Path::new(dir).join(program)))
}

fn is_executable(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // SAFETY: `c_path` is a valid NUL-terminated path; `access(2)` has no
    // additional memory-safety preconditions.
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}
/// portal Screenshot 组件：单帧 PNG 落盘路径获取。
pub struct ScreenshotPortal {
    conn: zbus::Connection,
    /// Screenshot 方法调用的单调序列号，跨 `capture()` 调用递增——保证
    /// handle_token 在 daemon 长生命周期内唯一。
    token_seq: AtomicU64,
    /// 调用方身份来源：生产走 `/proc/self/cgroup` 与门户进程环境，测试可注入。
    caller_identity: CallerIdentity,
}

/// 调用方 app ID 的解析方式。
#[derive(Clone)]
enum CallerIdentity {
    /// 按 xdg-desktop-portal 宿主规则解析当前进程。
    Host,
    /// 测试注入的固定身份；`None` 表示无法确认。
    #[cfg(any(test, debug_assertions))]
    Fixed(Option<String>),
    /// 测试用：以给定 cgroup 与门户环境复现宿主解析路径。
    #[cfg(test)]
    HostFixture {
        cgroup: String,
        env: PortalHostEnvironment,
    },
}

impl ScreenshotPortal {
    /// 连接 session bus（不探测 portal 存在性——`available()` 懒探测）。
    pub async fn new() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus: {e}")))?;
        Ok(Self::with_connection(conn))
    }

    /// session bus 连接（供装配层复用同一连接）。
    pub fn with_connection(conn: zbus::Connection) -> Self {
        Self {
            conn,
            token_seq: AtomicU64::new(0),
            caller_identity: CallerIdentity::Host,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_app_id(conn: zbus::Connection, app_id: Option<&str>) -> Self {
        Self {
            conn,
            token_seq: AtomicU64::new(0),
            caller_identity: CallerIdentity::Fixed(app_id.map(str::to_owned)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_host_identity(
        conn: zbus::Connection,
        cgroup: &str,
        env: PortalHostEnvironment,
    ) -> Self {
        Self {
            conn,
            token_seq: AtomicU64::new(0),
            caller_identity: CallerIdentity::HostFixture {
                cgroup: cgroup.to_owned(),
                env,
            },
        }
    }

    /// 验收夹具：固定调用方身份，绕过宿主 cgroup 解析（仅 debug 构建）。
    ///
    /// 生产路径始终按 `/proc/self/cgroup` 与门户进程环境解析；CI 容器的
    /// cgroup 无法稳定复现桌面会话身份，需要验证「已授权静默探测」分支的
    /// 验收用例可据此注入与权限库条目一致的身份。
    #[cfg(debug_assertions)]
    pub(crate) fn set_acceptance_caller_app_id(&mut self, app_id: Option<&str>) {
        self.caller_identity = CallerIdentity::Fixed(app_id.map(str::to_owned));
    }

    /// portal 服务是否在 bus 上（NameHasOwner 探测）。
    pub async fn available(&self) -> bool {
        use zbus::fdo::DBusProxy;
        match DBusProxy::new(&self.conn).await {
            Ok(dbus) => dbus
                .name_has_owner(PORTAL_SERVICE.try_into().unwrap())
                .await
                .unwrap_or(false),
            Err(_) => false,
        }
    }

    /// 静默（`interactive=false`）Screenshot 请求是否可以安全发出。
    ///
    /// 门户前端对非交互请求先查权限库：`yes` 才直接落到后端；`no` 静默拒绝；
    /// `ask`/未设置时弹出 Access 权限对话框并持有该 Request 的互斥量，直到
    /// 用户应答。探测/静默回退若发出这种请求，会留下无人应答的模态框，且任一
    /// 会话总线对端断开时前端主循环会阻塞在该互斥量上，后续交互截图全部超时。
    ///
    /// - 调用方身份可确认且对应 `yes`：可安全静默请求。
    /// - 其他已存状态（no/ask/未设置）或回复/查询失败：不静默请求。
    /// - 调用方身份无法确认：不借用空身份授权，不静默请求。
    /// - 权限库服务不在场（含 `ServiceUnknown` / `NameHasNoOwner`）：不能
    ///   证明前端不会弹确认框，同样按未确认能力处理。
    pub async fn silent_request_safe(&self) -> bool {
        let cancel = ScanCancel::new();
        let _cancel_guard = ScanCancelGuard(Arc::clone(&cancel));
        match tokio::time::timeout(
            PERMISSION_LOOKUP_TIMEOUT,
            self.silent_request_safe_inner(&cancel),
        )
        .await
        {
            Ok(allowed) => allowed,
            Err(_) => {
                cancel.cancel();
                tracing::debug!(
                    "permission store lookup exceeded {}ms; not requesting silent screenshot",
                    PERMISSION_LOOKUP_TIMEOUT.as_millis()
                );
                false
            }
        }
    }

    async fn silent_request_safe_inner(&self, cancel: &Arc<ScanCancel>) -> bool {
        let Some(app_id) = self.resolve_caller_app_id(cancel).await else {
            tracing::debug!(
                "portal caller app id cannot be confirmed; not requesting silent screenshot"
            );
            return false;
        };
        let body = (
            SCREENSHOT_PERMISSION_TABLE,
            SCREENSHOT_PERMISSION_ID,
            app_id.as_str(),
        );
        let lookup = self.conn.call_method(
            Some(PERMISSION_STORE_SERVICE),
            PERMISSION_STORE_PATH,
            Some(PERMISSION_STORE_INTERFACE),
            "GetPermission",
            &body,
        );
        let reply = match lookup.await {
            Ok(reply) => reply,
            Err(e) => {
                tracing::debug!(
                    "permission store lookup failed; not requesting silent screenshot: {e}"
                );
                return false;
            }
        };
        let permissions: std::result::Result<Vec<String>, _> = reply.body().deserialize();
        match permissions {
            Ok(permissions) => permissions.as_slice() == ["yes"],
            Err(e) => {
                tracing::debug!(
                    "permission store reply unreadable; not requesting silent screenshot: {e}"
                );
                false
            }
        }
    }

    async fn resolve_caller_app_id(&self, cancel: &Arc<ScanCancel>) -> Option<String> {
        match &self.caller_identity {
            #[cfg(any(test, debug_assertions))]
            CallerIdentity::Fixed(app_id) => app_id.clone(),
            CallerIdentity::Host => {
                let read_cancel = Arc::clone(cancel);
                let cgroup = spawn_blocking_identity_scan("cgroup read", move || {
                    if read_cancel.is_cancelled() {
                        return None;
                    }
                    std::fs::read_to_string("/proc/self/cgroup").ok()
                })
                .await??;
                let unit = systemd_user_unit(&cgroup)?;
                if !unit.starts_with("app-") {
                    return Some(String::new());
                }
                let env = self.portal_host_environment(cancel).await?;
                let scan_cancel = Arc::clone(cancel);
                spawn_blocking_identity_scan("desktop scan", move || {
                    portal_app_id_for_user_unit_with_cancel(&unit, Some(&env), &scan_cancel)
                })
                .await?
            }
            #[cfg(test)]
            CallerIdentity::HostFixture { cgroup, env } => {
                let cgroup = cgroup.clone();
                let env = env.clone();
                let scan_cancel = Arc::clone(cancel);
                spawn_blocking_identity_scan("desktop scan", move || {
                    let unit = systemd_user_unit(&cgroup)?;
                    portal_app_id_for_user_unit_with_cancel(&unit, Some(&env), &scan_cancel)
                })
                .await?
            }
        }
    }

    /// 门户进程（`org.freedesktop.portal.Desktop` 的持有者）自己的环境。
    ///
    /// GIO 在门户进程内按它自己的 `XDG_DATA_HOME` / `XDG_DATA_DIRS` / `PATH`
    /// 查找 `.desktop` 条目；用本进程的环境可能看到门户看不到（或看不到而
    /// 门户看得到）的条目。无法确认门户进程时返回 `None`。
    async fn portal_host_environment(
        &self,
        cancel: &Arc<ScanCancel>,
    ) -> Option<PortalHostEnvironment> {
        use zbus::fdo::DBusProxy;
        let dbus = DBusProxy::new(&self.conn).await.ok()?;
        let owner = dbus
            .get_name_owner(PORTAL_SERVICE.try_into().ok()?)
            .await
            .ok()?;
        let pid = dbus
            .get_connection_unix_process_id(owner.into())
            .await
            .ok()?;
        if pid == 0 {
            return None;
        }
        let env_cancel = Arc::clone(cancel);
        spawn_blocking_identity_scan("portal environment read", move || {
            if env_cancel.is_cancelled() {
                return None;
            }
            read_portal_host_environment(pid)
        })
        .await?
    }

    /// 截取屏幕，返回 PNG 本地路径。
    ///
    /// `interactive: true` 时允许 portal 弹授权窗；false 时仅当已有
    /// 持久化授权（或后端免弹窗配置）才成功。
    pub async fn capture(&self, interactive: bool) -> Result<std::path::PathBuf> {
        match self
            .capture_with_budget(interactive, ScreenshotBudget::standard(interactive))
            .await
        {
            ScreenshotAttempt::Captured(path) => Ok(path),
            ScreenshotAttempt::AwaitingConfirmation(e) | ScreenshotAttempt::Unavailable(e) => {
                Err(e)
            }
        }
    }

    /// 在显式预算内截屏，区分「等待用户确认」与「后端不可用」。
    ///
    /// 等待确认的失败不能直接当作后端不可用去降级：门户界面已经弹出，
    /// 再发起下一级只会叠加一个无人应答的界面。
    pub async fn capture_with_budget(
        &self,
        interactive: bool,
        budget: ScreenshotBudget,
    ) -> ScreenshotAttempt {
        // 整级绝对截止：proxy 建立、Response 订阅、方法调用与 Response 等待
        // 共用 `budget.deadline`。任一段变慢都不能借用后续确认的预算，单次
        // 方法调用另有 `budget.call` 固定上限（C-154）。
        let level_budget = budget
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let remaining = || {
            budget
                .deadline
                .saturating_duration_since(tokio::time::Instant::now())
        };

        let proxy = match tokio::time::timeout(
            remaining(),
            portal_proxy(&self.conn, "org.freedesktop.portal.Screenshot"),
        )
        .await
        {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(e)) => {
                return ScreenshotAttempt::Unavailable(AgentShellError::DBus(format!(
                    "Screenshot portal proxy: {e}"
                )))
            }
            Err(_) => {
                return ScreenshotAttempt::Unavailable(AgentShellError::Timeout(format!(
                    "portal Screenshot proxy did not answer within the {}ms level budget",
                    level_budget.as_millis()
                )))
            }
        };
        let sender = match sender_part(&self.conn) {
            Some(sender) => sender,
            None => {
                return ScreenshotAttempt::Unavailable(AgentShellError::DBus(
                    "no unique name on session bus".into(),
                ))
            }
        };

        // §19.3：非交互最多 2 次尝试；交互单次（超时/取消后重试只会二次弹窗）。
        // 每次生成新 token（pid 进程内不变，重试复用同一
        // token 会致 portal Request 路径冲突）；关键：先在 handle_token 预算的
        // 路径上订阅 Response 信号，再发 Screenshot 调用——否则 portal 对无授权
        // `interactive=false` 请求的即时取消（code=1）可能在订阅建立前就到达，
        // 被 `wait_for_response` 遗漏而误判为超时（debug 下订阅延迟
        // 放大该竞态）。
        let timeout = budget.call;
        let attempts = budget.attempts;
        let mut last_err = None;
        for attempt in 0..attempts {
            let token = next_token(&self.token_seq, std::process::id());
            let request_path = ObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/{sender}/{token}"
            ))
            .map_err(|e| AgentShellError::DBus(format!("request path: {e}")));
            let request_path = match request_path {
                Ok(path) => path,
                Err(e) => return ScreenshotAttempt::Unavailable(e),
            };
            // 先订阅再发请求（避免竞态）。流建立失败（瞬时 AddMatch 竞态）按
            // 可重试 attempt 失败处理，而非 `?` 整体中断——与下方 proxy.call
            // 瞬态分支同口径，保留 §19.3 的第二次尝试。
            let setup_budget = remaining();
            if setup_budget.is_zero() {
                return ScreenshotAttempt::Unavailable(AgentShellError::Timeout(format!(
                    "portal Screenshot level budget exhausted before attempt {}",
                    attempt + 1
                )));
            }
            let stream = match tokio::time::timeout(
                setup_budget,
                prepare_response_stream(&self.conn, &request_path),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::warn!(
                        attempt,
                        "portal Screenshot response stream setup failed: {e}"
                    );
                    last_err = Some(e);
                    if attempt + 1 < attempts {
                        let backoff = PORTAL_RETRY_BACKOFF.min(remaining());
                        if !backoff.is_zero() {
                            tokio::time::sleep(backoff).await;
                        }
                    }
                    continue;
                }
                Err(_) => {
                    return ScreenshotAttempt::Unavailable(AgentShellError::Timeout(format!(
                        "portal Screenshot response subscription exceeded the {}ms level budget",
                        level_budget.as_millis()
                    )))
                }
            };
            // 从这里起 Request 已可能被 portal 接受：守卫持有预订阅流，任何
            // 非成功/非拒绝的离开路径都由它在 Drop 里收尾（含外层 1s 预算
            // 直接丢弃本 future 的情况）。
            let mut request =
                ScreenshotRequestGuard::new(self.conn.clone(), request_path.clone(), stream);

            let mut options = std::collections::HashMap::<&str, zvariant::Value>::new();
            options.insert("handle_token", zvariant::Value::from(token.as_str()));
            options.insert("interactive", zvariant::Value::from(interactive));
            let body = ("", options);

            // 方法调用与同一条 Request 的 Response 竞速：GNOME 的确认框会让方法
            // 调用阻塞到用户点击，而 Response 在点击时即到达；不竞速就会白等
            // 方法上限（与默认 `--wait` 相等时还会把已确认的结果错判成未确认）。
            // 方法调用失败仍按原口径分类：AccessDenied 归一到 Permission（用户
            // 拒绝/无活跃会话），与 Timeout 同为语义明确错误，不重试；其余瞬态
            // 错误（GetSession 就绪竞态）短退避后进入下一尝试。
            let call_budget = timeout.min(remaining());
            if call_budget.is_zero() {
                return ScreenshotAttempt::Unavailable(AgentShellError::Timeout(format!(
                    "portal Screenshot method call budget exhausted before attempt {}",
                    attempt + 1
                )));
            }
            let mut returned: Option<zvariant::OwnedObjectPath> = None;
            let mut method_timeout: Option<AgentShellError> = None;
            let mut early_response: Option<PortalResponse> = None;
            // 竞速的 future 持有预订阅流的可变借用，作用域到本块结束即释放。
            // 方法分支优先：两者同时就绪（方法上限到点而 Response 已缓冲）时
            // 先走方法分支，Response 仍由随后的流读取取用，不会丢。
            let level_remaining = remaining();
            let method_result = {
                let method = tokio::time::timeout(
                    call_budget,
                    proxy.call::<_, _, zvariant::OwnedObjectPath>("Screenshot", &body),
                );
                tokio::pin!(method);
                let wait_response = async {
                    match request.stream_mut() {
                        Some(stream) => {
                            drain_response_with_timeout(stream, level_remaining, "Screenshot").await
                        }
                        None => std::future::pending::<Result<_, AgentShellError>>().await,
                    }
                };
                tokio::pin!(wait_response);
                tokio::select! {
                    biased;
                    res = &mut method => Some(res),
                    res = &mut wait_response => {
                        early_response = Some(res);
                        None
                    }
                }
            };
            if let Some(res) = method_result {
                match res {
                    Ok(Ok(p)) => returned = Some(p),
                    Ok(Err(e)) => {
                        let e = dbus_error(format!("Screenshot call: {e}"));
                        if matches!(
                            e,
                            AgentShellError::Permission(_) | AgentShellError::Timeout(_)
                        ) {
                            return ScreenshotAttempt::Unavailable(e);
                        }
                        tracing::warn!(attempt, "portal Screenshot call failed: {e}");
                        last_err = Some(e);
                        if attempt + 1 < attempts {
                            let backoff = PORTAL_RETRY_BACKOFF.min(remaining());
                            if !backoff.is_zero() {
                                tokio::time::sleep(backoff).await;
                            }
                        }
                        continue;
                    }
                    Err(_) => {
                        let e = AgentShellError::Timeout(format!(
                            "portal Screenshot method did not return within {}ms \
                             (authorization dialog may be waiting for input)",
                            call_budget.as_millis()
                        ));
                        tracing::warn!(attempt, "{e}");
                        method_timeout = Some(e);
                    }
                }
            }

            // 方法调用已返回，或交互级已放弃方法而请求仍在：剩余预算属于
            // 门户确认界面。Response 在方法返回前到达时直接取用；方法上限
            // 到期而 Response 未到则继续在同一条 Request 上等到整级截止
            // （确认界面没人点击才算未确认）。放弃后另发一条请求也不行：
            // portal 对同一调用方串行化，第二条会排在同一个确认界面之后，
            // 永远等不到 Response。
            let response_budget = remaining();
            let result = match early_response {
                Some(Ok(r)) => Ok(r),
                Some(Err(e)) if !matches!(e, AgentShellError::Timeout(_)) => Err(e),
                Some(Err(e)) if response_budget.is_zero() => Err(e),
                _ => match returned.as_ref() {
                    Some(returned) if returned.as_str() != request_path.as_str() => {
                        tracing::warn!(
                            "Screenshot path mismatch: expected {}, got {}",
                            request_path,
                            returned
                        );
                        request.retarget(returned.as_str());
                        wait_for_response(&self.conn, returned, response_budget).await
                    }
                    _ => match request.stream_mut() {
                        Some(stream) => {
                            drain_response_with_timeout(stream, response_budget, "Screenshot").await
                        }
                        None => wait_for_response(&self.conn, &request_path, response_budget).await,
                    },
                },
            };
            // 方法调用挂住且确认预算内没有 Response：原因是确认界面无人应答，
            // 保留方法未返回的诊断文案（而不是「等 Response 超时」的次生描述）。
            let result = match result {
                Err(AgentShellError::Timeout(_)) => match method_timeout {
                    Some(e) => Err(e),
                    None => result,
                },
                other => other,
            };

            match result {
                Ok((_, results)) => {
                    return finish_screenshot_response(&mut request, &results);
                }
                // 用户拒绝/取消不重试——语义明确，重试只会再次弹窗。
                Err(e @ AgentShellError::Permission(_)) => {
                    // 明确拒绝/取消不产出文件，无需晚响应收尾。
                    request.disarm();
                    return ScreenshotAttempt::Unavailable(e);
                }
                // Request 已建立却等不到 Response：确认界面没人点击，不是
                // 后端不可用。保留为独立去向，由调用方决定报错文案。
                Err(e @ AgentShellError::Timeout(_)) => {
                    return ScreenshotAttempt::AwaitingConfirmation(e);
                }
                Err(e) => {
                    tracing::warn!(attempt, "portal Screenshot attempt failed: {e}");
                    last_err = Some(e);
                    if attempt + 1 < attempts {
                        let backoff = Duration::from_millis(1500).min(remaining());
                        if !backoff.is_zero() {
                            tokio::time::sleep(backoff).await;
                        }
                    }
                }
            }
        }
        ScreenshotAttempt::Unavailable(
            last_err.unwrap_or_else(|| AgentShellError::Capture("portal Screenshot failed".into())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 重试 token 必须不同：`seq` 递增 → 不同 token，不同 pid 也隔离。
    /// 若 token 仅由 pid 派生（进程内不变），重试会复用同一 token 致
    /// portal Request 路径冲突。
    #[test]
    fn screenshot_token_is_unique_per_sequence() {
        let pid = std::process::id();
        assert_ne!(screenshot_token(pid, 0), screenshot_token(pid, 1));
        assert_ne!(screenshot_token(pid, 0), screenshot_token(pid, 2));
        // 不同 pid 也隔离（跨进程）。
        assert_ne!(
            screenshot_token(pid, 0),
            screenshot_token(pid.wrapping_add(1), 0)
        );
    }

    /// 持久计数器跨调用递增：同一个计数器（`ScreenshotPortal` 字段）连续两次
    /// 取号得到不同 token——若计数器是 `capture()` 局部变量（每次重置为 0），
    /// 两次「首 token」都会是 `{pid}_0`。
    #[test]
    fn next_token_persists_counter_across_calls() {
        let counter = AtomicU64::new(0);
        let pid = std::process::id();
        let first = next_token(&counter, pid);
        let second = next_token(&counter, pid);
        assert_ne!(first, second);
        assert_eq!(first, screenshot_token(pid, 0));
        assert_eq!(second, screenshot_token(pid, 1));
    }

    /// 交互与非交互的尝试次数分离：交互单次（超时/取消后重试只会二次弹窗）；
    /// 非交互保留默认重试。两者超时都必须低于 5s 命令预算。
    #[test]
    fn screenshot_timeout_and_attempts_split_by_interactive() {
        assert_eq!(screenshot_timeout(false), SCREENSHOT_TIMEOUT);
        assert_eq!(screenshot_timeout(true), SCREENSHOT_TIMEOUT_INTERACTIVE);
        assert_eq!(screenshot_attempts(false), SCREENSHOT_MAX_ATTEMPTS);
        assert_eq!(screenshot_attempts(true), 1);
        assert!(SCREENSHOT_TIMEOUT < Duration::from_secs(5));
        assert!(SCREENSHOT_TIMEOUT_INTERACTIVE < Duration::from_secs(5));
    }

    use crate::test_support::{
        sample_png, serve_screenshot_portal, PrivateBus, ScreenshotMock, ShotBehavior,
    };

    fn test_budget(call: Duration, total: Duration, attempts: u32) -> ScreenshotBudget {
        ScreenshotBudget {
            call,
            deadline: tokio::time::Instant::now() + total,
            attempts,
        }
    }

    /// 非交互成功：Request 先订阅、Response 带 file URI，落盘路径内容与门户
    /// 产物逐字节一致。
    #[tokio::test]
    async fn capture_returns_portal_png_bytes() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 2),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Captured(path) => {
                assert_eq!(std::fs::read(&path).unwrap(), png);
                assert!(path.starts_with(dir.path()));
            }
            other => panic!("expected Captured, got {other:?}"),
        }
        assert_eq!(mock.calls(), 1);
        assert_eq!(mock.interactive_calls(), 0);
    }

    /// `capture()` 便捷入口把成功尝试转成 `Ok(path)`。
    #[tokio::test]
    async fn capture_convenience_wrapper_returns_path() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);
        let path = portal.capture(false).await.expect("capture succeeds");
        assert!(path.exists());
    }

    /// 瞬态方法错误按 §19 短退避重试，耗尽尝试次数后返回最后的 DBus 错误。
    #[tokio::test]
    async fn capture_retries_transient_method_error_then_surfaces_it() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Error);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 2),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::DBus(msg)) => {
                assert!(msg.contains("mock portal backend failure"), "{msg}")
            }
            other => panic!("expected Unavailable(DBus), got {other:?}"),
        }
        assert_eq!(mock.calls(), 2, "transient errors must use both attempts");
    }

    /// AccessDenied 归一到 Permission，语义明确不重试。
    #[tokio::test]
    async fn capture_permission_error_is_not_retried() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::AccessDenied);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 2),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::Permission(msg)) => {
                assert!(msg.contains("mock denied"), "{msg}")
            }
            other => panic!("expected Unavailable(Permission), got {other:?}"),
        }
        assert_eq!(mock.calls(), 1);
    }

    /// Response code=1（用户取消）归一到 Permission 且不重试，避免二次弹窗。
    #[tokio::test]
    async fn capture_cancel_response_is_permission_without_retry() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Cancel);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 2),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::Permission(msg)) => {
                assert!(msg.contains("response code 1"), "{msg}")
            }
            other => panic!("expected Unavailable(Permission), got {other:?}"),
        }
        assert_eq!(mock.calls(), 1);
    }

    /// 成功响应缺 `uri`：产物不可用，守卫已解除（不再 Close）。
    #[tokio::test]
    async fn capture_missing_uri_is_capture_error() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::NoUri);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 1),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::Capture(msg)) => {
                assert!(msg.contains("no uri in response"), "{msg}")
            }
            other => panic!("expected Unavailable(Capture), got {other:?}"),
        }
        assert_eq!(
            mock.request_closes(),
            0,
            "terminal Response disarms the guard"
        );
    }

    /// 非 file:// URI：报可读 Capture 错误，而非把 URL 当本地路径。
    #[tokio::test]
    async fn capture_bad_uri_is_capture_error() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::BadUri);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(1), Duration::from_secs(2), 1),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::Capture(msg)) => {
                assert!(msg.contains("bad uri"), "{msg}")
            }
            other => panic!("expected Unavailable(Capture), got {other:?}"),
        }
    }

    /// 方法调用在该级预算内不返回：两级都报「等待确认」，不把已建立的请求
    /// 当作后端不可用放弃（KDE 的 `interactive=false` 同样弹权限确认）。
    #[tokio::test]
    async fn method_hang_is_a_confirmation_wait_for_both_levels() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::Hang);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        for interactive in [true, false] {
            let attempt = portal
                .capture_with_budget(
                    interactive,
                    test_budget(Duration::from_millis(300), Duration::from_millis(300), 1),
                )
                .await;
            match attempt {
                ScreenshotAttempt::AwaitingConfirmation(AgentShellError::Timeout(msg)) => {
                    assert!(
                        msg.contains("did not return"),
                        "interactive={interactive}: {msg}"
                    )
                }
                other => panic!(
                    "interactive={interactive}: expected AwaitingConfirmation, got {other:?}"
                ),
            }
        }

        // 两次尝试的 Request 都在守卫 Drop 里被有界取消。
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(mock.request_closes(), 2);
    }

    /// 后端不按 handle_token 返回路径：重定向到实际 Request 路径后仍成功落盘。
    #[tokio::test]
    async fn response_path_mismatch_retargets_and_succeeds() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let png = sample_png();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), png.clone());
        mock.set_behavior(ShotBehavior::WrongPathSuccess);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_secs(2), Duration::from_secs(3), 1),
            )
            .await;
        match attempt {
            ScreenshotAttempt::Captured(path) => assert_eq!(std::fs::read(path).unwrap(), png),
            other => panic!("expected Captured after retarget, got {other:?}"),
        }
    }

    /// 预算内没有等到确认的 Request 在 Drop 里被有界关闭；关闭后才落盘的
    /// 门户 PNG 由守卫删除，不留残留产物。
    #[tokio::test]
    async fn abandoned_request_cleanup_removes_late_png() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        mock.set_behavior(ShotBehavior::HangWithLateFile);
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);

        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_millis(300), Duration::from_millis(300), 1),
            )
            .await;
        assert!(matches!(
            attempt,
            ScreenshotAttempt::AwaitingConfirmation(_)
        ));

        tokio::time::sleep(Duration::from_millis(250)).await;
        let late = mock.late_files();
        assert_eq!(late.len(), 1);
        assert!(
            !late[0].exists(),
            "late portal artifact must be removed by the guard"
        );
        assert_eq!(mock.request_closes(), 1);
    }

    /// 整级预算已过期：不发起方法调用，直接报带预算标签的 Timeout。
    #[tokio::test]
    async fn expired_level_budget_reports_timeout_before_calling_portal() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let _server = serve_screenshot_portal(&bus, mock.clone()).await;
        let portal = ScreenshotPortal::with_connection(bus.connect().await);
        let attempt = portal
            .capture_with_budget(
                false,
                ScreenshotBudget {
                    call: Duration::from_millis(10),
                    deadline: tokio::time::Instant::now() - Duration::from_millis(1),
                    attempts: 1,
                },
            )
            .await;
        match attempt {
            ScreenshotAttempt::Unavailable(AgentShellError::Timeout(msg)) => {
                assert!(msg.contains("budget"), "{msg}");
            }
            other => panic!("expected Unavailable(Timeout), got {other:?}"),
        }
        assert_eq!(mock.calls(), 0, "expired budget must not reach the portal");
    }

    /// 总线已断开：代理/订阅失败被包装成 Unavailable，不 panic 也不重试出产物。
    #[tokio::test]
    async fn capture_with_closed_bus_reports_unavailable() {
        let bus = PrivateBus::start();
        let conn = bus.connect().await;
        let portal = ScreenshotPortal::with_connection(conn);
        drop(bus);
        let attempt = portal
            .capture_with_budget(
                false,
                test_budget(Duration::from_millis(300), Duration::from_secs(1), 2),
            )
            .await;
        assert!(
            matches!(attempt, ScreenshotAttempt::Unavailable(_)),
            "expected Unavailable, got {attempt:?}"
        );
    }

    /// `ScreenshotBudget::standard` 按交互与否取超时与尝试次数。
    #[test]
    fn standard_budget_tracks_interactive_limits() {
        let plain = ScreenshotBudget::standard(false);
        assert_eq!(plain.call, SCREENSHOT_TIMEOUT);
        assert_eq!(plain.attempts, SCREENSHOT_MAX_ATTEMPTS);
        let interactive = ScreenshotBudget::standard(true);
        assert_eq!(interactive.call, SCREENSHOT_TIMEOUT_INTERACTIVE);
        assert_eq!(interactive.attempts, 1);
        assert!(interactive.deadline > tokio::time::Instant::now());
    }

    /// `available()` 以 bus 上的服务名占用为判据。
    #[tokio::test]
    async fn available_reflects_portal_owner_presence() {
        let bus = PrivateBus::start();
        let dir = tempfile::tempdir().unwrap();
        let mock = ScreenshotMock::new(dir.path().to_path_buf(), sample_png());
        let portal = ScreenshotPortal::with_connection(bus.connect().await);
        assert!(!portal.available().await, "no owner before the mock starts");
        let _server = serve_screenshot_portal(&bus, mock).await;
        assert!(portal.available().await, "mock claims the portal service");
    }

    const VALID_DESKTOP: &str = "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n";

    fn write_desktop(apps: &Path, filename: &str, body: &str) {
        let path = apps.join(filename);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn env_for(data_dirs: &[&Path], bin: &Path) -> PortalHostEnvironment {
        PortalHostEnvironment::for_test(
            data_dirs.iter().map(|dir| dir.to_path_buf()).collect(),
            Some(bin.to_str().expect("utf-8 test bin")),
        )
    }

    /// 按 xdp-app-info-host.c 的单元格式解析宿主 app ID（含启动器前缀、
    /// 转义连字符与 cgroup v1 systemd 层级）。
    #[test]
    fn host_app_id_follows_xdg_host_unit_parsing() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(&apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        let env = env_for(&[&apps], &bin);

        let scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4242.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(scope, &env).as_deref(),
            Some("org.kde.konsole")
        );

        let launcher = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.kde.konsole-9.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(launcher, &env).as_deref(),
            Some("org.kde.konsole")
        );

        let service = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole.service\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(service, &env).as_deref(),
            Some("org.kde.konsole")
        );

        let legacy = "12:name=systemd:/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-5.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(legacy, &env).as_deref(),
            Some("org.kde.konsole")
        );

        write_desktop(&apps, "org.kde.konsole-helper.desktop", VALID_DESKTOP);
        let escaped = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole\\x2dhelper-77.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(escaped, &env).as_deref(),
            Some("org.kde.konsole-helper")
        );
    }

    /// 只有确认在 systemd 用户管理器且单元不是 app 单元时才归为空身份；
    /// 无法判断或桌面条目不确定时返回 None，不能借用空身份授权。
    #[test]
    fn host_app_id_does_not_borrow_empty_identity_when_uncertain() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(&apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        let env = env_for(&[&apps], &bin);

        let non_app =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/agent-shell.service\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(non_app, &env).as_deref(),
            Some("")
        );

        let session = "0::/user.slice/user-1000.slice/session-3.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(session, &env).as_deref(),
            Some("")
        );

        // 不在用户管理器/会话下的 systemd 层级：sd_pid_get_user_unit 返回
        // -ENXIO，门户据此得到空身份。
        let system_service = "0::/system.slice/agent-shell.service\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(system_service, &env).as_deref(),
            Some("")
        );

        // 容器/未知 cgroup 结构与非法单元名：无法证明与门户一致。
        assert_eq!(host_portal_app_id_from_cgroup("0::/\n", &env), None);
        assert_eq!(host_portal_app_id_from_cgroup("not-a-cgroup", &env), None);
        let invalid_slice = "0::/user.slice/bad.slice/invalid$slice/user@1000.service/app.slice/app-org.kde.konsole-1.scope\n";
        assert_eq!(host_portal_app_id_from_cgroup(invalid_slice, &env), None);
        let invalid_unit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole$bad.scope\n";
        assert_eq!(host_portal_app_id_from_cgroup(invalid_unit, &env), None);

        let other_app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.example.other-1.scope\n";
        assert_eq!(host_portal_app_id_from_cgroup(other_app, &env), None);

        let missing = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.example.missing-1.scope\n";
        assert_eq!(host_portal_app_id_from_cgroup(missing, &env), None);
        write_desktop(
            &apps,
            "org.example.missing.desktop",
            "[Desktop Entry]\nType=Link\nName=Missing\n",
        );
        assert_eq!(host_portal_app_id_from_cgroup(missing, &env), None);
        write_desktop(
            &apps,
            "org.example.missing.desktop",
            "[Desktop Entry]\nType=Application\nName=Missing\nExec=/nonexistent/bin\n",
        );
        assert_eq!(host_portal_app_id_from_cgroup(missing, &env), None);
    }

    /// GIO 在门户进程里按 XDG 变量构造 desktop 查找目录；本进程覆盖不参与。
    #[test]
    fn portal_host_environment_follows_gio_xdg_rules() {
        let env = PortalHostEnvironment::from_environ_bytes(
            b"HOME=/home/u\0XDG_DATA_HOME=/data/home\0XDG_DATA_DIRS=/opt/a:/opt/b\0PATH=/opt/bin\0BAD=\xff\0",
        )
        .expect("valid env");
        assert_eq!(
            env.data_dirs,
            vec![
                PathBuf::from("/data/home/applications"),
                PathBuf::from("/opt/a/applications"),
                PathBuf::from("/opt/b/applications"),
            ]
        );
        assert_eq!(env.path.as_deref(), Some("/opt/bin"));

        let defaults =
            PortalHostEnvironment::from_environ_bytes(b"HOME=/home/u\0").expect("default env");
        assert_eq!(
            defaults.data_dirs,
            vec![
                PathBuf::from("/home/u/.local/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );
        assert_eq!(defaults.path, None);

        assert!(PortalHostEnvironment::from_environ_bytes(b"XDG_DATA_DIRS=/opt/a\0").is_none());
        assert!(PortalHostEnvironment::from_environ_bytes(
            b"HOME=/home/u\0XDG_DATA_HOME=relative\0"
        )
        .is_none());
        assert!(PortalHostEnvironment::from_environ_bytes(
            b"HOME=/home/u\0XDG_DATA_DIRS=/opt/a:relative\0"
        )
        .is_none());
        assert!(PortalHostEnvironment::from_environ_bytes(
            b"HOME=/home/u\0XDG_DATA_DIRS=/opt/a:\0"
        )
        .is_none());
        let empty_path = PortalHostEnvironment::from_environ_bytes(b"HOME=/home/u\0PATH=\0")
            .expect("empty PATH");
        assert_eq!(empty_path.path.as_deref(), Some(""));
    }

    /// 门户环境取自门户进程自己的 environ，而不是本进程被覆盖过的环境。
    #[test]
    fn portal_host_environment_reads_target_process_environ() {
        let tmp = tempfile::tempdir().unwrap();
        let data_home = tmp.path().join("xdg-data");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(
            &data_home.join("applications"),
            "org.kde.konsole.desktop",
            VALID_DESKTOP,
        );
        let sleep = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("sleep binary");
        let mut child = std::process::Command::new(sleep)
            .arg("5")
            .env_clear()
            .env("HOME", tmp.path().join("home"))
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_DATA_DIRS", "/opt/portal-only")
            .env("PATH", &bin)
            .spawn()
            .expect("spawn sleep");
        let started = std::time::Instant::now();
        let env = loop {
            if let Some(env) = read_portal_host_environment(child.id()) {
                // fork 与 exec 之间 /proc/<pid>/environ 仍可能是父进程环境；
                // 等到子进程自己的 XDG/PATH 生效再断言。
                if env.data_dirs.first() == Some(&data_home.join("applications"))
                    && env.path.as_deref() == bin.to_str()
                {
                    break env;
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("sleep exited before environ could be read: {status}");
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "could not read /proc/<pid>/environ"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let _ = child.kill();
        let _ = child.wait();

        let scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4242.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(scope, &env).as_deref(),
            Some("org.kde.konsole")
        );
        assert_eq!(
            env.data_dirs,
            vec![
                data_home.join("applications"),
                PathBuf::from("/opt/portal-only/applications"),
            ]
        );
    }

    /// GIO 会拒绝 `Hidden=true` 的桌面条目并退回空 app ID；此时不得采信旧
    /// app ID 的授权，按身份不可确认跳过静默请求。
    #[test]
    fn host_app_id_rejects_hidden_desktop_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        let env = env_for(&[&apps], &bin);
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-9.scope\n";

        for hidden in ["Hidden=true", "Hidden=True", "Hidden=TRUE", "Hidden=1"] {
            write_desktop(
                &apps,
                "org.kde.konsole.desktop",
                &format!("[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\n{hidden}\n"),
            );
            assert_eq!(
                host_portal_app_id_from_cgroup(cgroup, &env),
                None,
                "{hidden} must not confirm the app id"
            );
        }

        write_desktop(
            &apps,
            "org.kde.konsole.desktop",
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\nHidden=false\n",
        );
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.kde.konsole")
        );
    }

    /// 目录顺序按 GIO：用户目录的隐藏条目遮住系统目录的同名条目（GIO 在
    /// 第一个命中的目录上判 Hidden 后直接返回 NULL，不继续向下找）。
    #[test]
    fn host_app_id_respects_gio_directory_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let user_apps = tmp.path().join("user/applications");
        let system_apps = tmp.path().join("system/applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-9.scope\n";

        write_desktop(
            &user_apps,
            "org.kde.konsole.desktop",
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=true\nHidden=true\n",
        );
        write_desktop(&system_apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        let env = env_for(&[&user_apps, &system_apps], &bin);
        assert_eq!(host_portal_app_id_from_cgroup(cgroup, &env), None);

        std::fs::remove_file(user_apps.join("org.kde.konsole.desktop")).unwrap();
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.kde.konsole")
        );

        write_desktop(&user_apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.kde.konsole")
        );
    }

    /// 菜单规范前缀映射：`applications/kde/foo.desktop` 的 desktop ID 是
    /// `kde-foo.desktop`；同目录重名映射无法判定门户取哪条，按不确定处理。
    ///
    /// 门户从 `app-<launcher>-<id>-<rand>.scope` 解析时会把首段 alnum 当
    /// 启动器前缀，因此 `app-kde-foo-1.scope` 解析出的 app ID 是 `foo`，
    /// 不是 `kde-foo`；这里直接验证目录映射本身。
    #[test]
    fn host_app_id_follows_gio_nested_desktop_id_mapping() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(&apps, "kde/foo.desktop", VALID_DESKTOP);
        let env = env_for(&[&apps], &bin);
        assert!(portal_desktop_entry_accepts("kde-foo", &env));

        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-foo-1.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env),
            None,
            "the launcher-prefix regex resolves app-foo-1.scope to foo, which has no entry"
        );

        write_desktop(&apps, "kde-foo.desktop", VALID_DESKTOP);
        assert!(
            !portal_desktop_entry_accepts("kde-foo", &env),
            "duplicate desktop id mapping in one directory is not provable"
        );
    }

    /// 只有能确认门户也会加载的条目才确认身份：校验语法、Exec/TryExec 与
    /// 未知键写法（任一项本地比门户宽松都可能造成身份错配；引号/转义等
    /// 不复刻 GLib 词法的写法按不确定处理，宁可跳过静默请求）。
    #[test]
    fn host_app_id_rejects_entries_not_provably_loadable() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        let env = env_for(&[&apps], &bin);
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.example.app-1.scope\n";

        let rejected = [
            (
                "wrong first group",
                "[Other]\nType=Application\nName=App\nExec=true\n",
            ),
            (
                "non-application type",
                "[Desktop Entry]\nType=Link\nName=App\nExec=true\n",
            ),
            (
                "missing executable",
                "[Desktop Entry]\nType=Application\nName=App\nExec=missing-binary\n",
            ),
            (
                "unknown TryExec",
                "[Desktop Entry]\nType=Application\nName=App\nExec=true\nTryExec=missing-binary\n",
            ),
            (
                "quoted Exec",
                "[Desktop Entry]\nType=Application\nName=App\nExec=\"true\" arg\n",
            ),
            (
                "escaped Exec",
                "[Desktop Entry]\nType=Application\nName=App\nExec=tr\\x75e\n",
            ),
            (
                "duplicate key",
                "[Desktop Entry]\nType=Application\nName=App\nName=Other\nExec=true\n",
            ),
            (
                "missing Name",
                "[Desktop Entry]\nType=Application\nExec=true\n",
            ),
            (
                "missing separator",
                "[Desktop Entry]\nType=Application\nName=App Exec=true\nExec true\n",
            ),
            (
                "unterminated group",
                "[Desktop Entry\nType=Application\nName=App\nExec=true\n",
            ),
            (
                "bad Encoding",
                "[Desktop Entry]\nEncoding=Latin1\nType=Application\nName=App\nExec=true\n",
            ),
            (
                "invalid Path escape",
                "[Desktop Entry]\nType=Application\nName=App\nExec=true\nPath=/tmp\\\n",
            ),
        ];
        for (label, body) in rejected {
            write_desktop(&apps, "org.example.app.desktop", body);
            assert_eq!(
                host_portal_app_id_from_cgroup(cgroup, &env),
                None,
                "{label} must not confirm the app id"
            );
        }

        write_desktop(
            &apps,
            "org.example.app.desktop",
            "[Desktop Entry]\nType=Application\nName=App\nName[zh_CN]=应用\nExec=true --flag\n[Desktop Action Open]\nName=Open\nExec=true\n",
        );
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.example.app")
        );
    }

    /// GLib 的 `g_ascii_isspace` 不含 U+000B（vertical tab）：以 VT 开头的组行、
    /// 空白行或键名会被 GKeyFile 判为解析错误或读不到目标键，不能确认身份。
    #[test]
    fn host_app_id_rejects_gkeyfile_vertical_tab_whitespace() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        let env = env_for(&[&apps], &bin);
        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.example.app-1.scope\n";

        let rejected = [
            (
                "vertical tab before first group",
                "\x0b[Desktop Entry]\nType=Application\nName=App\nExec=true\n",
            ),
            (
                "vertical tab-only line",
                "\x0b\n[Desktop Entry]\nType=Application\nName=App\nExec=true\n",
            ),
            (
                "vertical tab before key",
                "[Desktop Entry]\n\x0bType=Application\nName=App\nExec=true\n",
            ),
            (
                "vertical tab before value",
                "[Desktop Entry]\nType=\x0bApplication\nName=App\nExec=true\n",
            ),
        ];
        for (label, body) in rejected {
            write_desktop(&apps, "org.example.app.desktop", body);
            assert_eq!(
                host_portal_app_id_from_cgroup(cgroup, &env),
                None,
                "{label} must not confirm the app id"
            );
        }

        // GLib 确实把 form feed/tab 当空白；正常条目仍能确认。
        write_desktop(
            &apps,
            "org.example.app.desktop",
            "\x0c[Desktop Entry]\n\tType=Application\nName=App\nExec=true\n",
        );
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.example.app")
        );
    }

    /// GLib `g_key_file_is_key_name` 在 `[` 处检查 base 末尾：`Name[en]` 是
    /// 合法本地化键，`Name [en]` 会被 GKeyFile 拒绝（整份条目不可加载）。
    #[test]
    fn host_app_id_rejects_space_before_locale_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        let env = env_for(&[&apps], &bin);
        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4242.scope\n";

        write_desktop(
            &apps,
            "org.kde.konsole.desktop",
            "[Desktop Entry]\nType=Application\nName=Konsole\nName[en]=Konsole\nExec=true\n",
        );
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.kde.konsole"),
            "a valid locale suffix must still confirm the entry"
        );

        write_desktop(
            &apps,
            "org.kde.konsole.desktop",
            "[Desktop Entry]\nType=Application\nName=Konsole\nName [en]=Konsole\nExec=true\n",
        );
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env),
            None,
            "GKeyFile rejects a space before the locale suffix"
        );
    }

    /// systemd `parse_uid`/`uid_is_valid` 拒绝前导零、正负号、空白以及
    /// `0xFFFF`/`0xFFFFFFFF`；这些非规范路径不会落到其后的 `app-*` 单元。
    #[test]
    fn host_app_id_rejects_noncanonical_systemd_user_manager_uids() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(&apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        let env = env_for(&[&apps], &bin);

        let rejected = [
            "user@01000.service",
            "user@00.service",
            "user@65535.service",
            "user@4294967295.service",
            "user@+1000.service",
            "user@-1000.service",
            "user@ 1000.service",
            "user@99999999999999999999.service",
        ];
        for manager in rejected {
            let cgroup = format!(
                "0::/user.slice/user-1000.slice/{manager}/app.slice/app-org.kde.konsole-4242.scope\n"
            );
            assert_eq!(
                host_portal_app_id_from_cgroup(&cgroup, &env),
                None,
                "{manager} must not confirm the app id"
            );
        }

        for manager in ["user@1000.service", "user@0.service", "user@65536.service"] {
            let cgroup = format!(
                "0::/user.slice/user-1000.slice/{manager}/app.slice/app-org.kde.konsole-4242.scope\n"
            );
            assert_eq!(
                host_portal_app_id_from_cgroup(&cgroup, &env).as_deref(),
                Some("org.kde.konsole"),
                "{manager} is a valid systemd user manager"
            );
        }
    }

    /// 递归只进入可能拼出目标 desktop ID 的子目录；无关子目录即使很慢也
    /// 不应被触碰。
    #[test]
    fn unrelated_desktop_subdirectories_are_not_scanned() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("applications");
        let bin = tmp.path().join("bin");
        write_executable(&bin, "true");
        write_desktop(&apps, "org.kde.konsole.desktop", VALID_DESKTOP);
        write_desktop(&apps.join("unrelated"), "other.desktop", VALID_DESKTOP);
        let env = env_for(&[&apps], &bin);
        let _delay = scan_delay::delay_scan_of(
            apps.join("unrelated"),
            std::time::Duration::from_millis(1200),
        );

        let started = std::time::Instant::now();
        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4242.scope\n";
        assert_eq!(
            host_portal_app_id_from_cgroup(cgroup, &env).as_deref(),
            Some("org.kde.konsole")
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(900),
            "unrelated desktop directories must not be traversed: {:?}",
            started.elapsed()
        );
    }
}
