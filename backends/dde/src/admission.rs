//! DDE Wayland 版本准入（C-031 / ADR-002）。
//!
//! M-2 用户域服务直接读取主机 `/etc/os-release`：仅 `ID=deepin` 且
//! `VERSION_ID=25` 的 DDE Wayland 会话准入 Treeland。其余（字段不匹配、
//! 缺失、格式无效、文件不可读）在装配前以「DDE Wayland 版本不受支持或
//! 无法确认」拒绝并说明版本准入原因，不得改报协议探测失败。

use std::path::{Path, PathBuf};

use agent_shell_core::error::{AgentShellError, Result};

/// 主机发行信息文件路径（C-031）。
pub const OS_RELEASE_PATH: &str = "/etc/os-release";
/// 受控测试/验收覆盖路径的环境变量；未设置时始终读主机 `/etc/os-release`。
pub const OS_RELEASE_PATH_ENV: &str = "AGENT_SHELL_OS_RELEASE_PATH";
/// 版本准入拒绝的固定前缀（C-031）。
pub const REJECTION_MESSAGE: &str = "DDE Wayland 版本不受支持或无法确认";

/// 版本准入结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// `ID=deepin` 且 `VERSION_ID=25`。
    Admitted,
    /// 拒绝及版本准入原因。
    Rejected(String),
}

/// 读取到的发行事实与准入结论（doctor 展示字段来源）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionReport {
    /// 实际读取的发行信息文件。
    pub source: String,
    /// 解析到的 `ID` 字段。
    pub id: Option<String>,
    /// 解析到的 `VERSION_ID` 字段。
    pub version_id: Option<String>,
    /// 准入结论。
    pub admission: Admission,
}

impl AdmissionReport {
    /// 未准入时返回带固定文案与原因的错误（`UnsupportedDE`，装配前拒绝）。
    pub fn ensure_admitted(&self) -> Result<()> {
        match &self.admission {
            Admission::Admitted => Ok(()),
            Admission::Rejected(reason) => Err(AgentShellError::UnsupportedDE(format!(
                "{REJECTION_MESSAGE}: {reason}（来源 {}）",
                self.source
            ))),
        }
    }

    /// 是否准入 Treeland。
    pub fn is_admitted(&self) -> bool {
        matches!(self.admission, Admission::Admitted)
    }

    /// doctor 行：展示读到的字段与来源，拒绝时附原因。
    pub fn doctor_line(&self) -> String {
        let icon = if self.is_admitted() { "✓" } else { "✗" };
        let detail = match &self.admission {
            Admission::Admitted => String::new(),
            Admission::Rejected(reason) => format!(" — 拒绝: {reason}"),
        };
        format!(
            "{icon} DDE Wayland 版本准入 : ID={} VERSION_ID={}（来源 {}）{detail}",
            self.id.as_deref().unwrap_or("<缺失>"),
            self.version_id.as_deref().unwrap_or("<缺失>"),
            self.source,
        )
    }
}

/// 读取主机 `/etc/os-release` 并判定准入（受控覆盖路径见 [`OS_RELEASE_PATH_ENV`]）。
pub fn assess_host() -> AdmissionReport {
    assess_file(&resolve_path())
}

/// 解析指定路径的发行信息文件并判定准入。
pub fn assess_file(path: &Path) -> AdmissionReport {
    let source = path.display().to_string();
    match std::fs::read_to_string(path) {
        Ok(text) => assess_text(&source, &text),
        Err(e) => AdmissionReport {
            source: source.clone(),
            id: None,
            version_id: None,
            admission: Admission::Rejected(format!("无法读取 {source}: {e}")),
        },
    }
}

/// 以给定文本作为发行信息判定准入（受控事实注入点）。
pub fn assess_text(source: &str, text: &str) -> AdmissionReport {
    match parse_os_release(text) {
        ParseOutcome::Fields { id, version_id } => {
            let admission = decide(id.clone(), version_id.clone());
            AdmissionReport {
                source: source.to_string(),
                id,
                version_id,
                admission,
            }
        }
        ParseOutcome::Invalid(reason) => AdmissionReport {
            source: source.to_string(),
            id: None,
            version_id: None,
            admission: Admission::Rejected(format!("格式无效: {reason}")),
        },
    }
}

fn resolve_path() -> PathBuf {
    std::env::var_os(OS_RELEASE_PATH_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(OS_RELEASE_PATH))
}

enum ParseOutcome {
    Fields {
        id: Option<String>,
        version_id: Option<String>,
    },
    Invalid(String),
}

fn parse_os_release(text: &str) -> ParseOutcome {
    let mut id = None;
    let mut version_id = None;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return ParseOutcome::Invalid(format!("第 {} 行缺少 '=': {line:?}", index + 1));
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return ParseOutcome::Invalid(format!("第 {} 行字段名无效: {key:?}", index + 1));
        }
        let Some(value) = parse_value(value.trim()) else {
            return ParseOutcome::Invalid(format!("第 {} 行值格式无效", index + 1));
        };
        match key {
            "ID" => id = Some(value),
            "VERSION_ID" => version_id = Some(value),
            _ => {}
        }
    }
    ParseOutcome::Fields { id, version_id }
}

fn parse_value(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('"') {
        let inner = rest.strip_suffix('"')?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                out.push(chars.next()?);
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        return rest.strip_suffix('\'').map(str::to_string);
    }
    if raw.contains('"') || raw.contains('\'') {
        return None;
    }
    Some(raw.to_string())
}

fn decide(id: Option<String>, version_id: Option<String>) -> Admission {
    let Some(id) = id else {
        return Admission::Rejected("缺少 ID 字段".into());
    };
    if id != "deepin" {
        return Admission::Rejected(format!("ID={id} 不匹配 deepin"));
    }
    let Some(version_id) = version_id else {
        return Admission::Rejected("缺少 VERSION_ID 字段".into());
    };
    if version_id != "25" {
        return Admission::Rejected(format!("VERSION_ID={version_id} 不匹配 25"));
    }
    Admission::Admitted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_deepin_25_is_admitted() {
        let admitted = assess_text(
            OS_RELEASE_PATH,
            "NAME=\"Deepin\"\nID=deepin\nVERSION_ID=\"25\"\n",
        );
        assert!(admitted.is_admitted(), "{admitted:?}");
        assert_eq!(admitted.id.as_deref(), Some("deepin"));
        assert_eq!(admitted.version_id.as_deref(), Some("25"));
        assert!(admitted.ensure_admitted().is_ok());
        let line = admitted.doctor_line();
        assert!(line.starts_with('✓'), "{line}");
        assert!(line.contains("ID=deepin"), "{line}");
        assert!(line.contains("VERSION_ID=25"), "{line}");
        assert!(line.contains(OS_RELEASE_PATH), "{line}");
    }

    #[test]
    fn mismatched_versions_and_ids_are_rejected_with_reason() {
        for (text, needle) in [
            ("ID=deepin\nVERSION_ID=20\n", "VERSION_ID=20"),
            ("ID=other\nVERSION_ID=25\n", "ID=other"),
            ("VERSION_ID=25\n", "缺少 ID"),
            ("ID=deepin\n", "缺少 VERSION_ID"),
        ] {
            let report = assess_text(OS_RELEASE_PATH, text);
            assert!(!report.is_admitted(), "{text:?} must be rejected");
            let err = report
                .ensure_admitted()
                .expect_err("rejection must be an error");
            let msg = err.to_string();
            assert!(msg.contains(REJECTION_MESSAGE), "{msg}");
            assert!(msg.contains(needle), "{msg} must name {needle}");
            assert!(report.doctor_line().starts_with('✗'));
        }
    }

    #[test]
    fn invalid_format_is_rejected_not_treated_as_protocol_failure() {
        for text in [
            "ID=deepin\nVERSION_ID\n",
            "ID=deepin\nVERSION_ID=\"25\n",
            "=25\n",
            "ID=deepin\nVERSION_ID=\n",
        ] {
            let report = assess_text(OS_RELEASE_PATH, text);
            assert!(!report.is_admitted(), "{text:?} must be rejected");
            let msg = report
                .ensure_admitted()
                .expect_err("invalid format must be an error")
                .to_string();
            assert!(msg.contains(REJECTION_MESSAGE), "{msg}");
            assert!(matches!(report.admission, Admission::Rejected(_)));
        }
    }

    #[test]
    fn unreadable_file_is_rejected_with_source() {
        let missing = Path::new("/definitely/not/a/real/os-release");
        let report = assess_file(missing);
        assert!(!report.is_admitted());
        let msg = report
            .ensure_admitted()
            .expect_err("unreadable must be rejected")
            .to_string();
        assert!(msg.contains(REJECTION_MESSAGE), "{msg}");
        assert!(msg.contains("/definitely/not/a/real/os-release"), "{msg}");
    }

    #[test]
    fn quoted_and_commented_values_parse_like_systemd() {
        let report = assess_text(
            OS_RELEASE_PATH,
            "# comment\nID='deepin'\nVERSION_ID=\"25\"\nPRETTY_NAME=\"Deepin 25\"\n",
        );
        assert!(report.is_admitted(), "{report:?}");
    }
}
