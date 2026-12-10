//! GNOME Shell Extension 安装/启用/状态管理（§8.1「安装流程落盘后启用」）。
//!
//! `extension.js` 与 `metadata.json` 由本 crate 内嵌交付，本模块负责落盘到用户扩展
//! 目录（`$XDG_DATA_HOME` 优先，回退 `$HOME/.local/share`；打包形态另有系统级
//! `/usr/share/...`）、标记 user-enabled、查询与卸载。启用走 `gnome-extensions enable`
//! （缺失时 dconf 兜底）。纯路径/解析辅助为可单测纯函数；启用/状态查询经外部命令，
//! 仅在真实 GNOME 会话产生真值，CI 环境如实报 false。

use crate::error::EXTENSION_ID;
use crate::extension::{EXTENSION_JS, EXTENSION_METADATA};
use agent_shell_core::fallback::EXTENSION_COMMAND_TIMEOUT;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// GNOME Shell 系统级扩展根目录（打包部署形态，§20.2）。
const SYSTEM_EXTENSIONS_DIR: &str = "/usr/share/gnome-shell/extensions";

/// GNOME Shell user-enabled 列表所在的 dconf key。
const ENABLED_EXTENSIONS_KEY: &str = "/org/gnome/shell/enabled-extensions";

/// 用户数据根目录解析：`$XDG_DATA_HOME` 优先，回退 `$HOME/.local/share`。
/// 两者均缺失返回 `None`（无主目录的环境无法安装，如实报告）。
fn data_home(data_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(dh) = data_home.filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dh));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share"))
}

/// 用户扩展安装目录：`<data-home>/gnome-shell/extensions/<uuid>`。
pub fn extension_dir() -> Option<PathBuf> {
    data_home(
        std::env::var("XDG_DATA_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
    .map(|d| d.join("gnome-shell/extensions").join(EXTENSION_ID))
}

/// 候选扩展目录：用户目录优先，系统目录兜底（打包部署形态）。
///
/// `is_installed` 与 `installed_dir` 据此在两种部署模型下都如实报告；
/// `install` 恒写用户目录（无 root），系统目录由打包器部署。
pub fn install_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(user) = extension_dir() {
        dirs.push(user);
    }
    dirs.push(PathBuf::from(SYSTEM_EXTENSIONS_DIR).join(EXTENSION_ID));
    dirs
}

/// 扩展是否已安装（用户/系统目录任一「可被当前 GNOME 加载」即视为已安装）。
///
/// 判据 = 文件齐全 + `metadata.json.shell-version` 覆盖当前 shell 主版本
/// （GNOME 按 shell-version 白名单拒绝加载不匹配的扩展）。
pub fn is_installed() -> bool {
    install_dirs().iter().any(|d| is_installed_at(d))
}

/// 已安装扩展的落盘目录（用户优先，用于状态报告 `dir` 字段）。
///
/// 仅判文件齐全（与 [`is_installed`] 不同：不因 shell-version 不匹配而隐藏
/// 真实落盘位置——`dir` 如实报告，`installed` 另判可加载性）。
pub fn installed_dir() -> Option<PathBuf> {
    install_dirs().into_iter().find(|d| files_present_at(d))
}

/// 目录内扩展是否可被当前 GNOME 加载：文件齐全且 shell-version 覆盖当前版本。
fn is_installed_at(dir: &Path) -> bool {
    if !files_present_at(dir) {
        return false;
    }
    let Ok(content) = std::fs::read_to_string(dir.join("metadata.json")) else {
        return false;
    };
    let versions = metadata_shell_versions(&content).unwrap_or_default();
    // 无 shell-version 声明 → GNOME 拒绝加载。
    !versions.is_empty() && shell_version_covers(&versions, current_shell_major())
}

/// 文件是否齐全（`metadata.json` + `extension.js`），忽略 shell-version。
fn files_present_at(dir: &Path) -> bool {
    dir.join("metadata.json").is_file() && dir.join("extension.js").is_file()
}

/// 文件已落盘但 shell-version 不覆盖当前版本（GNOME 拒绝加载）——供状态提示
/// 区分「未安装」与「已落盘但版本不匹配」。
pub fn shell_version_mismatch() -> bool {
    let Some(major) = current_shell_major() else {
        return false; // 非 GNOME / 版本不可探测，无「不匹配」可言。
    };
    install_dirs().iter().any(|d| {
        files_present_at(d)
            && std::fs::read_to_string(d.join("metadata.json"))
                .ok()
                .and_then(|c| metadata_shell_versions(&c))
                .map(|v| !v.is_empty() && !shell_version_covers(&v, Some(major)))
                .unwrap_or(false)
    })
}

/// 解析 metadata.json 的 `shell-version` 数组（纯函数）。
fn metadata_shell_versions(content: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(content).ok()?;
    Some(
        v.get("shell-version")?
            .as_array()?
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect(),
    )
}

/// 判断 shell-version 列表是否覆盖给定主版本（纯函数）。
///
/// `current_major` 为 `None`（非 GNOME / 版本不可探测）时返回 `true`——
/// 无法校验即不误报「未安装」。
fn shell_version_covers(versions: &[String], current_major: Option<u32>) -> bool {
    let Some(major) = current_major else {
        return true;
    };
    versions
        .iter()
        .any(|v| v.split('.').next().and_then(|s| s.parse::<u32>().ok()) == Some(major))
}

/// 当前 GNOME Shell 主版本（major）：`GNOME_SHELL_VERSION` 环境变量优先
/// （GNOME 会话内由 shell 注入），回退 `gnome-shell --version`；两者均不可得
/// 返回 `None`（非 GNOME 会话）。
fn current_shell_major() -> Option<u32> {
    if let Ok(v) = std::env::var("GNOME_SHELL_VERSION") {
        if let Some(major) = parse_major(&v) {
            return Some(major);
        }
    }
    if let Ok(out) = run(Path::new("gnome-shell"), &["--version"]) {
        if let Some(ver) = out.split_whitespace().last() {
            if let Some(major) = parse_major(ver) {
                return Some(major);
            }
        }
    }
    None
}

/// 解析版本串主版本号：`"50.4"` → `50`；非数字返回 `None`。
fn parse_major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// 落盘 extension.js + metadata.json 到用户扩展目录（幂等：覆盖旧版本）。
pub fn install() -> Result<PathBuf, String> {
    let dir = extension_dir().ok_or_else(|| {
        "cannot resolve extension dir (XDG_DATA_HOME and HOME both unset)".to_string()
    })?;
    install_into(&dir)?;
    Ok(dir)
}

/// 写两个文件到指定目录（纯函数，测试注入 tempdir）。
fn install_into(dir: &Path) -> Result<(), String> {
    write_file(&dir.join("metadata.json"), EXTENSION_METADATA)?;
    write_file(&dir.join("extension.js"), EXTENSION_JS)
}

/// 原子写文件：先写 `.tmp` 再 rename（与 portal_sessions 同口径，避免半截文件）。
fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename to {}: {e}", path.display()))
}

/// 卸载：清启用标记（best-effort）+ 移除用户扩展目录（缺失视为成功——幂等）。
///
/// 系统级目录不在此移除（需 root，由打包器卸载时清理）。
pub fn uninstall() -> Result<(), String> {
    let dir = extension_dir().ok_or_else(|| {
        "cannot resolve extension dir (XDG_DATA_HOME and HOME both unset)".to_string()
    })?;
    // 清理 enabled-extensions：直接走 dconf 兜底（不依赖 gnome-extensions 识别
    // 扩展——GNOME 尚未加载/未识别时 `gnome-extensions disable` 会失败，残留
    // dconf 脏数据）。无 dconf 环境（非 GNOME）无此残留，失败可忽略。
    let _ = dconf_set_enabled(false);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// 启用失败的两类可区分结果：外部命令在预算内未应答时给出 shell/扩展
/// 通道不可用的结论；其余错误保留原文（未安装、dconf 写失败等）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableFailure {
    ChannelUnavailable(String),
    Other(String),
}

impl std::fmt::Display for EnableFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChannelUnavailable(reason) => write!(
                f,
                "GNOME Shell extension channel unavailable ({reason}); \
                 restart the GNOME session, then run `agent-shell extension enable`"
            ),
            Self::Other(reason) => f.write_str(reason),
        }
    }
}

impl EnableFailure {
    /// 安装路径的提示：通道不可用已含重启会话的下一步；其余失败补上启用命令。
    pub fn install_note(&self) -> String {
        match self {
            Self::ChannelUnavailable(_) => self.to_string(),
            Self::Other(reason) => {
                format!("{reason}; run `agent-shell extension enable` after installing")
            }
        }
    }
}

/// 启用（user-enabled 标记）：`gnome-extensions enable`，缺失时 dconf 兜底。
pub fn enable() -> Result<(), String> {
    enable_result().map_err(|failure| failure.to_string())
}

/// [`enable`] 的可区分结果版本：调用方据此把通道不可用与普通失败分开呈现。
pub fn enable_result() -> Result<(), EnableFailure> {
    if !is_installed() {
        return Err(EnableFailure::Other(format!(
            "extension {EXTENSION_ID} not installed; run `agent-shell extension install` first"
        )));
    }
    match which("gnome-extensions") {
        Some(program) => run_bounded(
            &program,
            &["enable", EXTENSION_ID],
            EXTENSION_COMMAND_TIMEOUT,
        )
        .map(|_| ())
        .map_err(|failure| match failure {
            CommandFailure::Timeout(reason) => EnableFailure::ChannelUnavailable(reason),
            CommandFailure::Failed(reason) => {
                EnableFailure::Other(format!("gnome-extensions enable failed: {reason}"))
            }
        }),
        None => dconf_set_enabled(true).map_err(EnableFailure::Other),
    }
}

/// 落盘后启用；安装已成功但启用失败时仍保留前者已生效的事实。
pub fn install_and_enable() -> Result<(), EnableFailure> {
    install().map_err(EnableFailure::Other)?;
    enable_result()
}

/// user-enabled 查询结果：`Unreachable` 表示命令预算内没有拿到 shell 侧答复，
/// 与「已安装但未启用」不是同一种状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableProbe {
    Enabled,
    Disabled,
    Unreachable(String),
}

/// 查询是否 user-enabled：dconf read 优先（headless 可用），gnome-extensions info 兜底。
///
/// 未安装即不可能「已启用」——先短路，避免 `installed=false, enabled=true`
/// 的矛盾状态（dconf 残留 enabled 条目而文件已卸载）。
pub fn probe_enabled() -> EnableProbe {
    if !is_installed() {
        return EnableProbe::Disabled;
    }
    probe_enabled_for_installed()
}

/// 调用方已确认安装时的启用探测，避免重复解析 shell 版本拖长状态查询。
pub fn probe_enabled_for_installed() -> EnableProbe {
    probe_enabled_with(
        which("dconf").as_deref(),
        which("gnome-extensions").as_deref(),
    )
}

fn probe_enabled_with(dconf: Option<&Path>, gnome_extensions: Option<&Path>) -> EnableProbe {
    let mut failures = Vec::new();
    if let Some(program) = dconf {
        match run_bounded(
            program,
            &["read", ENABLED_EXTENSIONS_KEY],
            EXTENSION_COMMAND_TIMEOUT,
        ) {
            Ok(out) => return enabled_probe(out.contains(&format!("'{EXTENSION_ID}'"))),
            // dconf 超时说明 shell 会话侧已挂起；再串一条同预算的 info 只会
            // 把状态查询拖长，直接给出不可达状态。
            Err(CommandFailure::Timeout(reason)) => {
                return EnableProbe::Unreachable(format!("dconf read: {reason}"))
            }
            Err(CommandFailure::Failed(reason)) => failures.push(format!("dconf read: {reason}")),
        }
    }
    if let Some(program) = gnome_extensions {
        match run_bounded(program, &["info", EXTENSION_ID], EXTENSION_COMMAND_TIMEOUT) {
            Ok(out) => {
                return enabled_probe(out.lines().any(|line| line.trim() == "State: ACTIVE"))
            }
            Err(failure) => failures.push(format!("gnome-extensions info: {failure}")),
        }
    }
    if failures.is_empty() {
        EnableProbe::Unreachable("neither dconf nor gnome-extensions is available".into())
    } else {
        EnableProbe::Unreachable(failures.join("; "))
    }
}

fn enabled_probe(enabled: bool) -> EnableProbe {
    if enabled {
        EnableProbe::Enabled
    } else {
        EnableProbe::Disabled
    }
}

/// 布尔视图：只有确认启用才是 `true`，不可达不被误报成启用。
pub fn is_enabled() -> bool {
    matches!(probe_enabled(), EnableProbe::Enabled)
}

/// 扩展不可用时的可执行恢复动作（按真实安装/启用状态分类）。
///
/// GNOME 47+ 的 `org.gnome.Shell.AgentShell` 未注册有三种不同原因：未安装、
/// 已安装未启用、已启用但当前会话未装载（会话开始后才启用，Shell 不会补载）。
/// 三者混成「install & enable」会让已经启用的用户执行无效动作，也不满足
/// 健康报告「给出具体原因」的要求（C-026 / AC-01）。
pub fn unavailable_recovery(is_installed: bool, enabled_state: &EnableProbe) -> String {
    if !is_installed {
        return format!(
            "the Shell Extension {EXTENSION_ID} is not installed; run \
             `agent-shell extension install`, then `agent-shell extension enable`"
        );
    }
    match enabled_state {
        EnableProbe::Enabled => format!(
            "the Shell Extension {EXTENSION_ID} is installed and enabled, but the current \
             GNOME session has not loaded it (org.gnome.Shell.AgentShell is not registered); \
             log out and back in to load it into a new session — enabling it after the \
             session started does not load it into that session"
        ),
        EnableProbe::Disabled => format!(
            "the Shell Extension {EXTENSION_ID} is installed but not enabled; run \
             `agent-shell extension enable`"
        ),
        EnableProbe::Unreachable(reason) => format!(
            "the Shell Extension {EXTENSION_ID} is installed; its enabled state is unknown \
             ({reason}); restart the GNOME session, then run `agent-shell extension enable`"
        ),
    }
}

/// dconf 兜底：成功读到现有 `enabled-extensions` 后才增删本扩展并写回。
///
/// 读失败或超时时绝不写回：`dconf` 服务激活可能慢于命令预算，把失败当成
/// 空列表会静默抹掉用户其它扩展的启用状态（写回只剩本扩展或 `[]`）。
fn dconf_set_enabled(enabled: bool) -> Result<(), String> {
    dconf_set_enabled_with(Path::new("dconf"), enabled)
}

fn dconf_set_enabled_with(dconf: &Path, enabled: bool) -> Result<(), String> {
    let raw = run(dconf, &["read", ENABLED_EXTENSIONS_KEY])
        .map_err(|e| format!("dconf read {ENABLED_EXTENSIONS_KEY} failed: {e}"))?;
    let mut list = if raw.trim().is_empty() {
        Vec::new()
    } else {
        parse_dconf_list(&raw).ok_or_else(|| {
            format!("dconf read {ENABLED_EXTENSIONS_KEY} returned unexpected value: {raw:?}")
        })?
    };
    list.retain(|u| u != EXTENSION_ID);
    if enabled {
        list.push(EXTENSION_ID.to_string());
    }
    let serialized = list
        .iter()
        .map(|u| format!("'{u}'"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        dconf,
        &["write", ENABLED_EXTENSIONS_KEY, &format!("[{serialized}]")],
    )
    .map(|_| ())
}

/// 解析 dconf read 输出的字符串数组：`['a@x', 'b@y']` → 元素列表。
/// 空数组/未设置（空串）返回空列表；非数组形态返回 `None`。
fn parse_dconf_list(raw: &str) -> Option<Vec<String>> {
    let raw = raw.trim();
    let inner = raw.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    inner
        .split(',')
        .map(|s| {
            s.trim()
                .strip_prefix('\'')?
                .strip_suffix('\'')
                .map(str::to_string)
        })
        .collect()
}

/// 外部命令的两类失败：超时（对端未应答）与其余（spawn/退出码/编码）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandFailure {
    Timeout(String),
    Failed(String),
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(reason) | Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// 按固定预算运行外部命令，返回去空白 stdout；超时先终止子进程再报告。
fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    run_bounded(program, args, EXTENSION_COMMAND_TIMEOUT).map_err(|failure| failure.to_string())
}

fn run_bounded(program: &Path, args: &[&str], budget: Duration) -> Result<String, CommandFailure> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CommandFailure::Failed(format!("spawn {}: {e}", program.display())))?;
    let stdout = child.stdout.take().map(drain_reader);
    let stderr = child.stderr.take().map(drain_reader);
    let deadline = Instant::now() + budget;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CommandFailure::Timeout(format!(
                        "{} did not respond within {}ms",
                        program.display(),
                        budget.as_millis()
                    )));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CommandFailure::Failed(format!(
                    "wait {}: {e}",
                    program.display()
                )));
            }
        }
    };
    let stdout = stdout.map(join_reader).unwrap_or_default();
    let stderr = stderr.map(join_reader).unwrap_or_default();
    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr).trim().to_string();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(CommandFailure::Failed(format!(
            "{} exited {status}{suffix}",
            program.display()
        )));
    }
    String::from_utf8(stdout)
        .map(|s| s.trim().to_string())
        .map_err(|e| CommandFailure::Failed(format!("{} non-utf8 output: {e}", program.display())))
}

fn drain_reader<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = pipe.read_to_end(&mut buffer);
        buffer
    })
}

fn join_reader(handle: thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle.join().unwrap_or_default()
}

/// `$PATH` 中是否存在可执行文件（`which` 的零依赖极简替代）。
fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn data_home_prefers_xdg_over_home() {
        assert_eq!(
            data_home(Some("/xdg/data"), Some("/home/u")),
            Some(PathBuf::from("/xdg/data"))
        );
    }

    #[test]
    fn data_home_falls_back_to_home_local_share() {
        assert_eq!(
            data_home(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/share"))
        );
    }

    #[test]
    fn data_home_none_when_both_unset() {
        assert_eq!(data_home(None, None), None);
        assert_eq!(data_home(Some(""), Some("")), None);
    }

    #[test]
    fn install_into_writes_both_files_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("agent-shell-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        install_into(&dir).expect("install into temp dir");
        assert!(files_present_at(&dir));
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("metadata.json")).unwrap())
                .expect("metadata.json is valid JSON");
        assert_eq!(meta["uuid"], EXTENSION_ID);
        assert!(std::fs::read_to_string(dir.join("extension.js"))
            .unwrap()
            .contains("org.gnome.Shell.AgentShell"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_has_required_shell_extension_fields() {
        let meta: Value = serde_json::from_str(EXTENSION_METADATA).expect("metadata parses");
        assert_eq!(meta["uuid"], EXTENSION_ID);
        assert_eq!(meta["name"], "agent-shell-bridge");
        let versions = meta["shell-version"]
            .as_array()
            .expect("shell-version array");
        assert!(!versions.is_empty(), "shell-version must be non-empty");
        // 白名单按 GNOME 大版本逐个列出：当前受支持的最大版本必须在内，
        // 否则 shell 拒绝加载（验收主场景 GNOME 51）。
        assert!(
            versions.iter().any(|v| v == "51"),
            "shell-version must include GNOME 51"
        );
    }

    #[test]
    fn shell_version_covers_current_major() {
        let versions = vec!["45".to_string(), "49".to_string(), "50".to_string()];
        assert!(shell_version_covers(&versions, Some(50)));
        assert!(shell_version_covers(&versions, Some(45)));
        assert!(shell_version_covers(&versions, None)); // 版本不可探测 → 不误报。
        assert!(!shell_version_covers(&versions, Some(51)));
        assert!(!shell_version_covers(&versions, Some(46))); // 缺 46。
    }

    #[test]
    fn metadata_shell_versions_parses_array() {
        assert_eq!(
            metadata_shell_versions(r#"{"shell-version":["45","50"]}"#),
            Some(vec!["45".to_string(), "50".to_string()])
        );
        assert_eq!(
            metadata_shell_versions(r#"{"shell-version":[]}"#),
            Some(Vec::new())
        );
        assert_eq!(metadata_shell_versions(r#"{}"#), None);
        assert_eq!(metadata_shell_versions("not json"), None);
    }

    #[test]
    fn parse_major_extracts_leading_number() {
        assert_eq!(parse_major("50.4"), Some(50));
        assert_eq!(parse_major("50"), Some(50));
        assert_eq!(parse_major("abc"), None);
        assert_eq!(parse_major(""), None);
    }

    #[test]
    fn extension_js_is_non_empty_esm() {
        // GNOME 45+ ESM 入口：默认导出 Extension 子类（非 init() 返回对象）。
        assert!(EXTENSION_JS.contains("export default class"));
        assert!(EXTENSION_JS.contains("org.gnome.Shell.AgentShell"));
    }

    #[test]
    fn parse_dconf_list_roundtrips_quoted_elements() {
        assert_eq!(
            parse_dconf_list("['a@x', 'b@y']"),
            Some(vec!["a@x".to_string(), "b@y".to_string()])
        );
        assert_eq!(parse_dconf_list("[]"), Some(Vec::new()));
        assert_eq!(parse_dconf_list(""), None);
        assert_eq!(parse_dconf_list("not-a-list"), None);
    }

    #[test]
    fn bounded_run_reports_timeout_after_killing_child() {
        let started = Instant::now();
        let failure = run_bounded(Path::new("sleep"), &["30"], Duration::from_millis(100))
            .expect_err("a sleeping command must not be reported as success");
        assert!(
            matches!(&failure, CommandFailure::Timeout(reason)
                if reason.contains("did not respond within 100ms")),
            "{failure:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must be enforced instead of waiting for the child: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bounded_run_returns_trimmed_stdout() {
        let out = run_bounded(
            Path::new("sh"),
            &["-c", "printf '  ok  '"],
            Duration::from_secs(2),
        )
        .expect("fast command must succeed");
        assert_eq!(out, "ok");
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        // 先写临时文件再 rename：避免其他线程 fork 时继承写句柄，
        // 让随后 spawn 命中 ETXTBSY（Text file busy）。
        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, body).expect("write fake command");
        let mut permissions = std::fs::metadata(&tmp)
            .expect("fake command metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tmp, permissions).expect("mark fake command executable");
        std::fs::rename(&tmp, &path).expect("install fake command");
        path
    }

    #[cfg(unix)]
    #[test]
    fn enable_probe_stops_at_command_budget_instead_of_waiting_for_shell() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-probe-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("probe temp dir");
        let dconf = write_script(&dir, "dconf", "#!/bin/sh\nexec sleep 30\n");
        let started = Instant::now();
        let probe = probe_enabled_with(Some(&dconf), None);
        assert!(
            matches!(&probe, EnableProbe::Unreachable(reason)
                if reason.contains("dconf read") && reason.contains("did not respond")),
            "{probe:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "status probe must not wait for the shell-side D-Bus timeout: {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn enable_probe_reads_dconf_without_calling_shell_tool() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-probe-enabled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("probe temp dir");
        let dconf = write_script(
            &dir,
            "dconf",
            "#!/bin/sh\nprintf \"['agent-shell-bridge@tsic.top']\"\n",
        );
        assert_eq!(probe_enabled_with(Some(&dconf), None), EnableProbe::Enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(non_snake_case)]
    fn enabled_extension__diagnosed_as_not_loaded_in_current_session() {
        // 47+ 的典型首会话状态：dconf 已启用，但 Shell 启动后没有补载扩展，
        // 对象路径未注册。恢复动作必须是「新会话装载」，不能再让用户安装/启用。
        let recovery = unavailable_recovery(true, &EnableProbe::Enabled);
        assert!(
            recovery.contains("not loaded") && recovery.contains("org.gnome.Shell.AgentShell"),
            "{recovery}"
        );
        assert!(recovery.contains("log out and back in"), "{recovery}");
        assert!(!recovery.contains("install & enable"), "{recovery}");
        assert!(!recovery.contains("extension install"), "{recovery}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn disabled_extension__requests_enable_without_install() {
        let recovery = unavailable_recovery(true, &EnableProbe::Disabled);
        assert!(recovery.contains("not enabled"), "{recovery}");
        assert!(
            recovery.contains("agent-shell extension enable"),
            "{recovery}"
        );
        assert!(!recovery.contains("extension install"), "{recovery}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn missing_extension__requests_install_then_enable() {
        let recovery = unavailable_recovery(false, &EnableProbe::Disabled);
        assert!(recovery.contains("not installed"), "{recovery}");
        assert!(
            recovery.contains("agent-shell extension install"),
            "{recovery}"
        );
        assert!(
            recovery.contains("agent-shell extension enable"),
            "{recovery}"
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn unreachable_enable_probe__keeps_reason_and_session_restart() {
        let recovery = unavailable_recovery(
            true,
            &EnableProbe::Unreachable("dconf read: did not respond".into()),
        );
        assert!(
            recovery.contains("dconf read: did not respond"),
            "{recovery}"
        );
        assert!(recovery.contains("restart the GNOME session"), "{recovery}");
    }

    #[test]
    fn channel_failure_note_names_restart_and_next_command() {
        let failure = EnableFailure::ChannelUnavailable(
            "gnome-extensions did not respond within 800ms".into(),
        );
        let note = failure.install_note();
        assert!(note.contains("channel unavailable"), "{note}");
        assert!(note.contains("restart the GNOME session"), "{note}");
        assert!(note.contains("agent-shell extension enable"), "{note}");
    }

    #[cfg(unix)]
    #[test]
    fn dconf_fallback_does_not_write_after_read_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-dconf-read-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dconf test dir");
        let dconf = write_script(
            &dir,
            "dconf",
            "#!/bin/sh\nif [ \"$1\" = read ]; then exec /bin/sleep 30; fi\n\
             printf '%s' \"$*\" > \"$0.args\"\n",
        );
        let started = Instant::now();
        let error = dconf_set_enabled_with(&dconf, true)
            .expect_err("a timed-out read must not be treated as an empty list");
        assert!(error.contains("dconf read"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "read must stop at its budget: {:?}",
            started.elapsed()
        );
        assert!(
            !dir.join("dconf.args").exists(),
            "write must not run after the read failed: user extension state would be lost"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dconf_fallback_writes_empty_list_after_successful_empty_read() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-dconf-empty-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dconf test dir");
        let dconf = write_script(
            &dir,
            "dconf",
            "#!/bin/sh\nif [ \"$1\" = read ]; then exit 0; fi\n\
             printf '%s' \"$*\" > \"$0.args\"\n",
        );
        dconf_set_enabled_with(&dconf, false).expect("empty read is a successful read");
        let args = std::fs::read_to_string(dir.join("dconf.args")).expect("write invocation");
        assert!(
            args.contains("write /org/gnome/shell/enabled-extensions []"),
            "successful empty read must write an empty list: {args}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_file_reports_parent_create_failure() {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-ext-writefail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        // 父路径是一个普通文件：create_dir_all 必须报错而非 panic。
        std::fs::write(dir.join("blocked"), "x").expect("blocker");
        let err =
            write_file(&dir.join("blocked/child.js"), "content").expect_err("parent is a file");
        assert!(err.contains("create dir"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn install_into_overwrites_without_leaving_tmp_files() {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-ext-overwrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        install_into(&dir).expect("first install");
        // 旧版本内容必须被覆盖（幂等安装）。
        std::fs::write(dir.join("extension.js"), "stale").expect("stale content");
        install_into(&dir).expect("overwrite install");
        assert_eq!(
            std::fs::read_to_string(dir.join("extension.js")).unwrap(),
            EXTENSION_JS
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("metadata.json")).unwrap(),
            EXTENSION_METADATA
        );
        assert!(!dir.join("extension.tmp").exists());
        assert!(!dir.join("metadata.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_enable_failure_displays_raw_reason_and_install_note() {
        let failure = EnableFailure::Other("dconf write failed".into());
        assert_eq!(failure.to_string(), "dconf write failed");
        let note = failure.install_note();
        assert!(note.contains("dconf write failed"), "{note}");
        assert!(note.contains("agent-shell extension enable"), "{note}");
    }

    #[cfg(unix)]
    #[test]
    fn is_installed_at_requires_both_files_and_covering_versions() {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-ext-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");

        // 版本白名单必须覆盖当前 shell 主版本（当前不可探测时任意非空即覆盖）。
        let versions = current_shell_major()
            .map(|m| vec![m.to_string()])
            .unwrap_or_else(|| vec!["50".to_string()]);
        let meta = serde_json::json!({"shell-version": versions}).to_string();
        std::fs::write(dir.join("metadata.json"), &meta).expect("metadata");
        assert!(!is_installed_at(&dir), "extension.js missing");
        std::fs::write(dir.join("extension.js"), "js").expect("extension");
        assert!(is_installed_at(&dir), "covering shell-version loads");

        std::fs::write(dir.join("metadata.json"), r#"{"shell-version":[]}"#).expect("metadata");
        assert!(!is_installed_at(&dir), "empty whitelist is rejected");
        std::fs::write(dir.join("metadata.json"), "not json").expect("metadata");
        assert!(!is_installed_at(&dir), "unreadable metadata rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn ext_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        write_script(dir, name, body)
    }

    #[cfg(unix)]
    #[test]
    fn probe_enabled_falls_back_to_gnome_extensions_after_dconf_failure() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-probe-fallback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let dconf = ext_script(&dir, "dconf", "#!/bin/sh\necho 'dconf boom' >&2\nexit 1\n");
        let gnome_extensions = ext_script(
            &dir,
            "gnome-extensions",
            "#!/bin/sh\nprintf 'State: ACTIVE\\n'\n",
        );
        assert_eq!(
            probe_enabled_with(Some(&dconf), Some(&gnome_extensions)),
            EnableProbe::Enabled
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn probe_enabled_reports_disabled_from_gnome_extensions() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-probe-disabled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let dconf = ext_script(&dir, "dconf", "#!/bin/sh\nexit 1\n");
        let gnome_extensions = ext_script(
            &dir,
            "gnome-extensions",
            "#!/bin/sh\nprintf 'State: DISABLED\\n'\n",
        );
        assert_eq!(
            probe_enabled_with(Some(&dconf), Some(&gnome_extensions)),
            EnableProbe::Disabled
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn probe_enabled_joins_all_failures_when_no_channel_answers() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shell-ext-probe-failures-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let dconf = ext_script(&dir, "dconf", "#!/bin/sh\nexit 1\n");
        let gnome_extensions = ext_script(&dir, "gnome-extensions", "#!/bin/sh\nexit 1\n");
        match probe_enabled_with(Some(&dconf), Some(&gnome_extensions)) {
            EnableProbe::Unreachable(reason) => {
                assert!(reason.contains("dconf read"), "{reason}");
                assert!(reason.contains("gnome-extensions info"), "{reason}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            probe_enabled_with(None, None),
            EnableProbe::Unreachable("neither dconf nor gnome-extensions is available".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dconf_set_enabled_preserves_other_extensions_and_removes_target() {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-ext-dconf-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let dconf = ext_script(
            &dir,
            "dconf",
            "#!/bin/sh\nif [ \"$1\" = read ]; then printf \"['other@x', 'agent-shell-bridge@tsic.top']\\n\"; exit 0; fi\nprintf '%s\\n' \"$*\" >> \"$0.args\"\n",
        );
        dconf_set_enabled_with(&dconf, true).expect("enable keeps others");
        dconf_set_enabled_with(&dconf, true).expect("enable is idempotent");
        dconf_set_enabled_with(&dconf, false).expect("disable removes target");

        let args = std::fs::read_to_string(dir.join("dconf.args")).expect("write invocations");
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(
            lines[0],
            "write /org/gnome/shell/enabled-extensions ['other@x', 'agent-shell-bridge@tsic.top']"
        );
        assert_eq!(
            lines[1],
            "write /org/gnome/shell/enabled-extensions ['other@x', 'agent-shell-bridge@tsic.top']"
        );
        assert_eq!(
            lines[2],
            "write /org/gnome/shell/enabled-extensions ['other@x']"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dconf_set_enabled_rejects_unexpected_read_value() {
        let dir =
            std::env::temp_dir().join(format!("agent-shell-ext-dconf-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let dconf = ext_script(&dir, "dconf", "#!/bin/sh\nprintf 'not-a-list\\n'\n");
        let err = dconf_set_enabled_with(&dconf, true).expect_err("unexpected value");
        assert!(err.contains("unexpected value"), "{err}");
        assert!(!dir.join("dconf.args").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_run_reports_stderr_detail_and_non_utf8_output() {
        let dir = std::env::temp_dir().join(format!("agent-shell-ext-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let failing = ext_script(&dir, "fail", "#!/bin/sh\necho 'boom-line' >&2\nexit 3\n");
        let failure = run_bounded(&failing, &[], Duration::from_secs(2))
            .expect_err("exit 3")
            .to_string();
        assert!(
            failure.contains("exited") && failure.contains("3"),
            "{failure}"
        );
        assert!(failure.contains("boom-line"), "{failure}");

        let binary = ext_script(&dir, "bin", "#!/bin/sh\nprintf '\\377\\376\\n'\n");
        let failure = run_bounded(&binary, &[], Duration::from_secs(2))
            .expect_err("non-utf8")
            .to_string();
        assert!(failure.contains("non-utf8 output"), "{failure}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn which_looks_up_path_entries() {
        // `sh` 在 PATH 上必然存在；无此名称则如实返回 None。
        assert!(which("sh").is_some());
        assert!(which("agent-shell-definitely-not-a-real-binary").is_none());
    }
}
