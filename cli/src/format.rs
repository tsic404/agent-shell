//! 输出格式化：table / json 两种渲染（设计文档 §17.2 CLI）。

use agent_shell_rpc::{WindowEntry, WorkspaceEntry};
use serde_json::json;

/// `native_id` 列宽。KWin `{uuid}` 为 38 字符，此前 20 字符列宽会把 id 截断成
/// `{593a298c-…`，从表格复制的截断串无法命中 `windows focus`/`move`
/// （`window not found`）。放宽到 40 并停止截断 id：id 是复制粘贴的定位键，
/// 必须原样完整输出；title/app_id 仍截断（仅作对齐显示，不参与定位）。
const ID_COL_WIDTH: usize = 40;

/// PID 展示文本：协议未提供时为 `-`（JSON 输出仍为 `null`，C-010）。
pub fn pid_text(pid: Option<u32>) -> String {
    pid.map_or_else(|| "-".to_string(), |p| p.to_string())
}

/// 窗口列表 table 行（daemon 返回条目）。
pub fn windows_entries_table(wins: &[WindowEntry]) -> String {
    let mut out = format!(
        "{:<ID_COL_WIDTH$}  {:<20}  {:<17}  {}\n",
        "ID", "TITLE", "APP", "PID"
    );
    for w in wins {
        out.push_str(&format!(
            "{:<ID_COL_WIDTH$}  {:<20}  {:<17}  {}\n",
            w.native_id,
            truncate(&w.title, 20),
            truncate(&w.app_id, 17),
            pid_text(w.pid),
        ));
    }
    out
}

/// 窗口列表 JSON。
pub fn windows_entries_json(wins: &[WindowEntry]) -> String {
    let items: Vec<_> = wins
        .iter()
        .map(|w| {
            json!({
                "id": w.native_id,
                "title": w.title,
                "app_id": w.app_id,
                "pid": w.pid,
                "x": w.x,
                "y": w.y,
                "width": w.width,
                "height": w.height,
                "workspace": w.workspace,
                "stacking_order": w.stacking_order,
                "states": w.states,
                "window_type": w.window_type,
                "keep_above": w.keep_above,
            })
        })
        .collect();
    serde_json::to_string_pretty(&items).expect("WindowEntry is JSON-serializable")
}

/// 工作区列表 table 行（沿用历史 `number name active=…` 逐行格式，无表头）。
pub fn workspaces_entries_table(ws: &[WorkspaceEntry]) -> String {
    let mut out = String::new();
    for w in ws {
        out.push_str(&format!("{} {} active={}\n", w.number, w.name, w.is_active));
    }
    out
}

/// 工作区列表 JSON（结构化条目，供 agent/脚本解析与 `workspaces.switch` 定位）。
pub fn workspaces_entries_json(ws: &[WorkspaceEntry]) -> String {
    let items: Vec<_> = ws
        .iter()
        .map(|w| {
            json!({
                "id": w.id,
                "name": w.name,
                "number": w.number,
                "is_active": w.is_active,
            })
        })
        .collect();
    serde_json::to_string_pretty(&items).expect("WorkspaceEntry is JSON-serializable")
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(native: &str, title: &str) -> WindowEntry {
        WindowEntry {
            native_id: native.into(),
            title: title.into(),
            app_id: "org.kde.kate".into(),
            pid: Some(4242),
            x: None,
            y: None,
            width: None,
            height: None,
            workspace: None,
            stacking_order: Some(0),
            states: vec![],
            window_type: Some("Normal".into()),
            keep_above: Some(false),
        }
    }

    #[test]
    fn table_has_header_and_row() {
        let t = windows_entries_table(&[sample("abc-123", "Editor")]);
        assert!(t.starts_with("ID"));
        assert!(t.contains("abc-123"));
        assert!(t.contains("org.kde.kate"));
    }

    #[test]
    fn table_preserves_full_kwin_uuid_id() {
        // KWin `{uuid}` 为 38 字符：表格必须原样输出完整 id，否则复制粘贴无法命中。
        let uuid = "{593a298c-79e4-408d-9b5e-7a3c1d2e3f4a}";
        let t = windows_entries_table(&[sample(uuid, "Editor")]);
        assert!(
            t.contains(uuid),
            "table must emit full native_id, got:\n{t}"
        );
        assert!(
            !t.contains('…'),
            "native_id must not be ellipsized, got:\n{t}"
        );
    }

    #[test]
    fn json_roundtrip_carries_id_and_title() {
        let j = windows_entries_json(&[sample("abc-123", "Editor — main.rs")]);
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid json");
        assert_eq!(v[0]["id"], "abc-123");
        assert_eq!(v[0]["title"], "Editor — main.rs");
    }

    #[test]
    fn json_preserves_protocol_pid_and_emits_null_when_absent() {
        let mut absent = sample("11", "Files");
        absent.pid = None;
        let mut present = sample("12", "Editor");
        present.pid = Some(4242);
        let j = windows_entries_json(&[absent, present]);
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid json");
        assert_eq!(v[0]["pid"], serde_json::Value::Null);
        assert_eq!(v[1]["pid"], 4242);
    }

    #[test]
    fn json_includes_stacking_and_type_fields() {
        // 新增字段恒在 JSON 输出中（后向兼容：旧 daemon 时落默认值）。
        let j = windows_entries_json(&[sample("abc-123", "Editor")]);
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid json");
        assert_eq!(v[0]["stacking_order"], 0);
        assert_eq!(v[0]["states"], serde_json::json!([]));
        assert_eq!(v[0]["window_type"], "Normal");
        assert_eq!(v[0]["keep_above"], false);
    }

    #[test]
    fn json_emits_null_for_fields_without_source() {
        let mut w = sample("abc-123", "Editor");
        w.x = None;
        w.stacking_order = None;
        w.window_type = None;
        w.keep_above = None;
        let j = windows_entries_json(&[w]);
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid json");
        assert_eq!(v[0]["x"], serde_json::Value::Null);
        assert_eq!(v[0]["stacking_order"], serde_json::Value::Null);
        assert_eq!(v[0]["window_type"], serde_json::Value::Null);
        assert_eq!(v[0]["keep_above"], serde_json::Value::Null);
    }

    #[test]
    fn truncation_marks_overflow() {
        assert_eq!(truncate("short", 10), "short");
        let long = truncate("a-very-long-window-title", 10);
        assert!(long.ends_with('…'));
        assert!(long.chars().count() <= 10);
    }

    #[test]
    fn empty_list_renders_header_only() {
        assert_eq!(windows_entries_table(&[]).lines().count(), 1);
        assert_eq!(windows_entries_json(&[]), "[]");
    }

    fn ws_sample(id: &str, name: &str, number: u32, active: bool) -> WorkspaceEntry {
        WorkspaceEntry {
            id: id.into(),
            name: name.into(),
            number,
            is_active: active,
        }
    }

    #[test]
    fn workspaces_table_preserves_legacy_line_shape() {
        // 历史 table 输出逐行 `number name active=…`，脚本解析不应被改动破坏。
        let t = workspaces_entries_table(&[
            ws_sample("1", "桌面 1", 1, true),
            ws_sample("2", "桌面 2", 2, false),
        ]);
        assert_eq!(t, "1 桌面 1 active=true\n2 桌面 2 active=false\n");
    }

    #[test]
    fn workspaces_json_is_structured_not_preformatted() {
        // 回归：--output-format json 此前输出与 table 相同的预格式化行，此处
        // 必须产出可解析的结构化对象。
        let j = workspaces_entries_json(&[ws_sample("1", "桌面 1", 1, true)]);
        let v: serde_json::Value = serde_json::from_str(&j).expect("valid json");
        assert_eq!(v[0]["id"], "1");
        assert_eq!(v[0]["name"], "桌面 1");
        assert_eq!(v[0]["number"], 1);
        assert_eq!(v[0]["is_active"], true);
    }

    #[test]
    fn workspaces_empty_renders_empty_array() {
        assert_eq!(workspaces_entries_table(&[]), "");
        assert_eq!(workspaces_entries_json(&[]), "[]");
    }
}
