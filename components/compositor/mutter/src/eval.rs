//! org.gnome.Shell.Eval 路径（设计文档 §8.1 路径 A / §8.2，GNOME <47）。
//!
//! Eval 在 Shell 进程内执行 JS，返回 `(success: bool, result: s)`，result 是
//! `JSON.stringify(...)` 字符串（zbus 反序列化后即裸 JSON 文本）。限制：GNOME 41+
//! 默认禁用（unsafe-mode）、47+ 收紧为不可开启；本模块不改用户设置，探测失败由
//! 上层降级到 Extension。

use serde_json::Value;
use zbus::Connection;

use crate::error::{eval_disabled_hint, MutterError, Result, SHELL_PATH, SHELL_SERVICE};
use crate::version::GnomeVersion;

/// org.gnome.Shell 根接口 proxy（Eval + ShellVersion 属性）。
#[zbus::proxy(
    default_service = "org.gnome.Shell",
    default_path = "/org/gnome/Shell",
    interface = "org.gnome.Shell"
)]
trait Shell {
    fn eval(&self, script: &str) -> zbus::Result<(bool, String)>;
    #[zbus(property)]
    fn shell_version(&self) -> zbus::Result<String>;
}

/// Eval 返回的窗口 JSON 键 → core `WindowInfo` 归一化。
pub(crate) mod parse {
    use agent_shell_core::types::{
        DesktopEnvironment, Rect, WindowId, WindowInfo, WindowState, WindowType, WorkspaceId,
        WorkspaceInfo,
    };
    use serde_json::Value;

    /// 把 Eval/Extension 返回的单窗 JSON 归一化为 core `WindowInfo`。
    ///
    /// GNOME 侧字段：`id`(number|string) / `title` / `appId` / `pid` /
    /// `geometry{x,y,width,height}`（用户可见窗口边缘）/ `frameGeometry`(可选) /
    /// `workspace`(0 基序号，null=全部工作区可见) / `windowType`（契约
    /// 枚举名）/ `keepAbove` / `hasFocus` / `minimized` / `maximized`。
    /// 缺字段按默认值兜底（旧版载荷无后三字段）。
    pub(crate) fn window(v: &Value, stacking_order: u32) -> Option<WindowInfo> {
        let id = match v.get("id") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => return None,
        };
        let rect = |key: &str| {
            let g = v.get(key).cloned().unwrap_or(Value::Null);
            Rect {
                x: num(&g, "x"),
                y: num(&g, "y"),
                width: num(&g, "width"),
                height: num(&g, "height"),
            }
        };
        let mut states = Vec::new();
        if v.get("minimized").and_then(Value::as_bool).unwrap_or(false) {
            states.push(WindowState::Minimized);
        }
        if v.get("maximized").and_then(Value::as_bool).unwrap_or(false) {
            states.push(WindowState::Maximized);
        }
        if v.get("fullscreen")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            states.push(WindowState::FullScreen);
        }
        if states.is_empty() {
            states.push(WindowState::Normal);
        }
        let content = rect("geometry");
        let frame = rect("frameGeometry");
        // frameGeometry 缺失时退回内容几何——两者至少其一由脚本保证。
        let frame_geometry = if frame == Rect::default() && content != Rect::default() {
            content
        } else {
            frame
        };
        // 0 基工作区序号；null/缺字段 = 全部工作区可见或旧版载荷未携带。
        let workspace_id = v
            .get("workspace")
            .and_then(Value::as_i64)
            .map(|index| WorkspaceId {
                native_id: index.to_string(),
                de_type: DesktopEnvironment::GNOME,
            });
        Some(WindowInfo {
            id: WindowId {
                native_id: id,
                de_type: DesktopEnvironment::GNOME,
            },
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            app_id: v
                .get("appId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            pid: v.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
            geometry: content,
            frame_geometry,
            states,
            workspace_id,
            monitor_id: None,
            stacking_order,
            desktop_file: None,
            window_type: window_type(v.get("windowType")),
            icon_geometry: None,
            keep_above: v.get("keepAbove").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// 契约枚举名 → core `WindowType`。未知/缺失一律 `Unknown`。
    fn window_type(v: Option<&Value>) -> WindowType {
        match v.and_then(Value::as_str) {
            Some("Normal") => WindowType::Normal,
            Some("Dialog") => WindowType::Dialog,
            Some("Dock") => WindowType::Dock,
            Some("Desktop") => WindowType::Desktop,
            Some("DropdownMenu") => WindowType::DropdownMenu,
            Some("Tooltip") => WindowType::Tooltip,
            Some("Notification") => WindowType::Notification,
            Some("Splash") => WindowType::Splash,
            Some("Utility") => WindowType::Utility,
            _ => WindowType::Unknown,
        }
    }

    /// 把 Eval/Extension 返回的工作区 JSON 归一化为 core `WorkspaceInfo`。
    ///
    /// GNOME 侧字段：`id`(number|string，0 基原生序号) / `name` / `number`
    /// （从 1 开始）/ `isActive`。四字段任一缺失或类型不符即丢弃该条目：
    /// 契约判据是「字段齐全 + 取值正确」，补默认值只会把缺字段伪装成齐全。
    pub(crate) fn workspace(v: &Value) -> Option<WorkspaceInfo> {
        let id = match v.get("id") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => return None,
        };
        let number = u32::try_from(v.get("number").and_then(Value::as_u64)?).ok()?;
        if number == 0 {
            return None;
        }
        Some(WorkspaceInfo {
            id: WorkspaceId {
                native_id: id,
                de_type: DesktopEnvironment::GNOME,
            },
            name: v.get("name").and_then(Value::as_str)?.to_string(),
            number,
            is_active: v.get("isActive").and_then(Value::as_bool)?,
            monitor_ids: Vec::new(),
            window_ids: Vec::new(),
        })
    }

    fn num(g: &Value, key: &str) -> i32 {
        g.get(key).and_then(Value::as_i64).unwrap_or(0) as i32
    }
}

/// org.gnome.Shell.Eval 桥接（路径 A）。
///
/// 单一 proxy 复用一条 session bus 连接；JS 片段由本模块常量提供，
/// 不接受调用方注入任意 JS（Eval 本身即任意代码执行面，收敛入口）。
pub struct GnomeEvalBridge {
    conn: Connection,
    /// 构造期探测到的 GNOME 版本——Eval 禁用提示按版本分支（§8.4）。
    version: GnomeVersion,
}

impl GnomeEvalBridge {
    /// 建桥：复用既有 session bus 连接（与 DisplayConfig 共享）。
    ///
    /// `version` 用于 Eval 禁用提示的版本分支：47+ 已移除
    /// `developer-tools` key，提示改指向 Extension 安装路径。
    pub fn new(conn: Connection, version: GnomeVersion) -> Self {
        Self { conn, version }
    }

    /// 执行 JS 表达式并解析返回值：`(true, '"JSON"')` → `Value`。
    ///
    /// `success=false` 表示 Shell 内执行抛异常或 Eval 被禁用——两者都
    /// 报 [`MutterError::Eval`]，由上层降级链统一处理。
    pub async fn eval_js(&self, js: &str) -> Result<Value> {
        let shell = ShellProxy::new(&self.conn)
            .await
            .map_err(|e| MutterError::Eval(format!("{SHELL_SERVICE} unreachable: {e}")))?;
        let (success, result_json) = shell
            .eval(js)
            .await
            .map_err(|e| MutterError::Eval(format!("call failed at {SHELL_PATH}: {e}")))?;
        if !success {
            return Err(MutterError::Eval(format!(
                "shell-side failure: {}",
                eval_disabled_hint(&self.version)
            )));
        }
        serde_json::from_str(&result_json)
            .map_err(|e| MutterError::Eval(format!("invalid JSON from eval: {e}")))
    }

    /// 探测 Eval 可用性：发一个恒真表达式。
    ///
    /// 成功即通道可用；失败（服务拒绝 / success=false）返回 Err——
    /// doctor 与双路径选择据此降级到 Extension。**只读探测，无副作用**。
    pub async fn probe(&self) -> Result<()> {
        self.eval_js("1 + 1").await.map(|_| ())
    }

    /// 窗口列表 JS（§8.1 设计文档原文）。
    ///
    /// `Meta.Rectangle` 是 boxed struct，直接 `JSON.stringify` 得到 `{}`
    /// （几何退化为 0×0）——四边须显式取值。工作区/类型/置顶同理须显式读，
    /// 不能留给 Rust 侧默认值。几何取 `get_frame_rect`（用户可见的窗口
    /// 边缘）：Wayland CSD 的 buffer rect 含客户端阴影，不能当内容几何。
    /// 类型表按 `MetaWindowType` 的稳定 ABI 编号；契约无对应取值的编号
    /// 不上报臆造名。
    pub(crate) const LIST_WINDOWS_JS: &'static str = r#"JSON.stringify(global.get_window_actors().map(a => {
            let mw = a.meta_window;
            let rect = f => { let g = f();
                return { x: g.x, y: g.y, width: g.width, height: g.height }; };
            let types = { 0: 'Normal', 1: 'Desktop', 2: 'Dock', 3: 'Dialog',
                4: 'Dialog', 5: 'Utility', 6: 'DropdownMenu', 7: 'Utility',
                8: 'Splash', 9: 'DropdownMenu', 10: 'DropdownMenu',
                11: 'Tooltip', 12: 'Notification', 13: 'DropdownMenu' };
            let ws = mw.get_workspace();
            return { id: mw.get_id(), title: mw.get_title() || '',
                     appId: mw.get_wm_class() || '', pid: mw.get_pid(),
                     minimized: mw.minimized, maximized: mw.maximized,
                     fullscreen: mw.fullscreen,
                     geometry: rect(() => mw.get_frame_rect()),
                     workspace: ws ? ws.index() : null,
                     windowType: types[mw.get_window_type()] || 'Unknown',
                     keepAbove: mw.is_above(),
                     hasFocus: mw.has_focus() };
        }))"#;

    /// 列出全部窗口。
    ///
    /// gnome-shell 的 `Eval` 再包一层 `JSON.stringify`，脚本自身 stringify
    /// 后线上是带引号的 JSON 字符串（见 [`decode_list_payload`]）。解开这层
    /// 后按载荷顺序编号；空数组是「没有窗口」，不是解析失败（C-042）。
    pub async fn list_windows(&self) -> Result<Vec<agent_shell_core::types::WindowInfo>> {
        let entries = decode_list_payload(self.eval_js(Self::LIST_WINDOWS_JS).await?, "windows")?;
        let windows: Vec<_> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, w)| parse::window(w, i as u32))
            .collect();
        // 有载荷却一条都投影不出 = 逐条缺原生标识，不能静默成空集（C-151）。
        if !entries.is_empty() && windows.is_empty() {
            return Err(MutterError::Eval(
                "windows payload dropped every incomplete entry".into(),
            ));
        }
        Ok(windows)
    }

    /// 工作区列表 JS：`Meta.Workspace` 只有序号（没有名称接口），读
    /// `Meta.WorkspaceManager` 的原生序号集合并按序号合成名称；`isActive`
    /// 取活动工作区序号而不是对象身份（GJS 包装对象不保证引用相等）。
    pub(crate) const LIST_WORKSPACES_JS: &'static str = r#"JSON.stringify((() => {
            let wm = global.workspace_manager;
            let active = wm.get_active_workspace_index();
            let out = [];
            for (let i = 0; i < wm.get_n_workspaces(); i++) {
                let ws = wm.get_workspace_by_index(i);
                if (!ws) continue;
                let index = ws.index();
                out.push({ id: index, name: 'Workspace ' + (index + 1),
                           number: index + 1, isActive: index === active });
            }
            return out;
        })())"#;

    /// 列出全部工作区（0 基原生序号 + 1 基展示序号 + 名称 + 活动态）。
    ///
    /// gnome-shell 的 `Eval` 是 `returnValue = JSON.stringify(eval(code))`
    /// （`shellDBus.js`）：脚本自身 `JSON.stringify` 后，线上 `result` 是带引号
    /// 的 JSON 字符串，`eval_js` 单次解析得到 `Value::String`。解开这层只在
    /// 列表消费点（见 [`decode_list_payload`]）——`eval_js` 保持单次解析，避免打断
    /// 依赖字符串判定的 `focus_window`。回退跳与 Extension 跳必须保持同一语义
    /// （C-034 ⑤），不得在真机上退化为空集。
    pub async fn list_workspaces(&self) -> Result<Vec<agent_shell_core::types::WorkspaceInfo>> {
        let entries =
            decode_list_payload(self.eval_js(Self::LIST_WORKSPACES_JS).await?, "workspaces")?;
        let workspaces: Vec<_> = entries.iter().filter_map(parse::workspace).collect();
        // 有载荷却一条都解析不出来 = 字段全不合约，不能静默成空集（C-151）。
        if !entries.is_empty() && workspaces.is_empty() {
            return Err(MutterError::Eval(
                "workspaces payload dropped every incomplete entry".into(),
            ));
        }
        Ok(workspaces)
    }

    /// 当前活动窗口（hasFocus 位筛选；桌面无焦点时 None）。
    pub async fn get_active_window(&self) -> Result<Option<agent_shell_core::types::WindowInfo>> {
        let entries = decode_list_payload(self.eval_js(Self::LIST_WINDOWS_JS).await?, "windows")?;
        let Some(focused) = entries
            .iter()
            .find(|w| w.get("hasFocus").and_then(Value::as_bool).unwrap_or(false))
        else {
            return Ok(None);
        };
        parse::window(focused, 0)
            .map(Some)
            .ok_or_else(|| MutterError::Eval("active window payload missing window id".into()))
    }

    /// 聚焦窗口（meta_window.activate()）。窗口不存在返回错误。
    pub async fn focus_window(&self, native_id: &str) -> Result<()> {
        let id = js_number(native_id)?;
        let found = self
            .eval_js(&format!(
                "(function() {{
                    let a = global.get_window_actors()
                        .find(a => a.meta_window.get_id() == {id});
                    if (!a) return 'false';
                    a.meta_window.activate(global.get_current_time());
                    return 'true';
                }})()"
            ))
            .await?;
        if found.as_str() != Some("true") {
            return Err(MutterError::Eval(format!("window `{native_id}` not found")));
        }
        Ok(())
    }

    /// 关闭窗口（meta_window.delete()）。delete 无回执——乐观语义，
    /// 窗口不存在静默（与 KWin 协议通道同口径）。
    pub async fn close_window(&self, native_id: &str) -> Result<()> {
        let id = js_number(native_id)?;
        self.eval_js(&format!(
            "(global.get_window_actors().find(a => a.meta_window.get_id() == {id})
              ?.meta_window.delete(), null)"
        ))
        .await?;
        Ok(())
    }

    /// 最小化(true)/还原(false)。
    pub async fn minimize_window(&self, native_id: &str, minimize: bool) -> Result<()> {
        let id = js_number(native_id)?;
        let flag = if minimize { "true" } else { "false" };
        self.eval_js(&format!(
            "(global.get_window_actors().find(a => a.meta_window.get_id() == {id})
              ?.meta_window.minimized = {flag}, null)"
        ))
        .await?;
        Ok(())
    }

    /// 最大化(true)/取消最大化(false)。
    pub async fn maximize_window(&self, native_id: &str, maximize: bool) -> Result<()> {
        let id = js_number(native_id)?;
        let flag = if maximize {
            "Meta.MaximizeFlags.BOTH"
        } else {
            "0"
        };
        self.eval_js(&format!(
            "(global.get_window_actors().find(a => a.meta_window.get_id() == {id})
              ?.meta_window.maximize({flag}), null)"
        ))
        .await?;
        Ok(())
    }
}

/// 解开 gnome-shell `Eval` 回包的字符串层，取出脚本返回的 JSON 数组。
///
/// `js/ui/shellDBus.js` 的 `Eval` 是 `returnValue = JSON.stringify(eval(code))`：
/// 脚本自身 `JSON.stringify` 后，线上 `result` 是带引号的 JSON 字符串，`eval_js`
/// 单次解析停在 `Value::String`。解开只作用于列表载荷——`eval_js` 保持单次解析，
/// `focus_window` 依赖字符串判定的判据不被改写。非数组明确失败（C-151）。
fn decode_list_payload(value: Value, what: &str) -> Result<Vec<Value>> {
    let value = match value {
        Value::String(inner) => serde_json::from_str(&inner)
            .map_err(|e| MutterError::Eval(format!("{what} payload: {e}")))?,
        other => other,
    };
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(MutterError::Eval(format!(
            "{what} payload is not a JSON array"
        ))),
    }
}

/// 校验并透传窗口 id：Eval 路径的 meta_window id 是数字。
///
/// 非法输入（含注入向量）直接报错，不进 JS——Eval 是 Shell 进程内
/// 执行面，等价于任意代码执行。
fn js_number(native_id: &str) -> Result<&str> {
    if !native_id.is_empty() && native_id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(native_id)
    } else {
        Err(MutterError::Eval(format!(
            "non-numeric window id `{native_id}` rejected (meta_window ids are numeric)"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::parse_shell_version;
    use agent_shell_core::types::{DesktopEnvironment, Rect, WindowState, WindowType, WorkspaceId};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn parses_eval_window_payload() {
        let w = json!({
            "id": 42u64, "title": "Editor", "appId": "org.gnome.TextEditor",
            "pid": 1234, "minimized": false, "maximized": true, "fullscreen": false,
            "geometry": {"x": 10, "y": 20, "width": 800, "height": 600},
            "hasFocus": true
        });
        let info = parse::window(&w, 3).expect("window parses");
        assert_eq!(info.id.native_id, "42");
        assert_eq!(info.title, "Editor");
        assert_eq!(info.app_id, "org.gnome.TextEditor");
        assert_eq!(info.pid, 1234);
        assert_eq!(info.stacking_order, 3);
        assert!(matches!(info.states.as_slice(), [WindowState::Maximized]));
        assert_eq!(
            info.geometry,
            Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600
            }
        );
    }

    #[test]
    fn string_ids_accepted_for_extension_compat() {
        let w = json!({"id": "win-7", "title": "", "appId": "", "pid": 0});
        let info = parse::window(&w, 0).expect("string id parses");
        assert_eq!(info.id.native_id, "win-7");
    }

    #[test]
    fn missing_id_is_rejected() {
        assert!(parse::window(&json!({"title": "x"}), 0).is_none());
    }

    #[test]
    fn missing_frame_geometry_falls_back_to_content() {
        let w = json!({
            "id": 2u64,
            "geometry": {"x": 5, "y": 5, "width": 300, "height": 200}
        });
        let info = parse::window(&w, 0).unwrap();
        assert_eq!(info.frame_geometry.width, 300);
    }

    #[test]
    fn explicit_frame_geometry_wins_over_content() {
        let w = json!({
            "id": 1u64,
            "geometry": {"x": 5, "y": 5, "width": 300, "height": 200},
            "frameGeometry": {"x": 0, "y": 0, "width": 320, "height": 240}
        });
        let info = parse::window(&w, 0).unwrap();
        assert_eq!(info.geometry.width, 300);
        assert_eq!(info.frame_geometry.width, 320);
    }

    #[test]
    fn parses_workspace_window_type_and_keep_above() {
        // GNOME 51 扩展载荷形状：工作区是 0 基序号，类型是同名字符串。
        let w = json!({
            "id": 1211664006u64, "title": "New Document", "appId": "org.gnome.TextEditor",
            "pid": 1472, "workspace": 0, "windowType": "Dialog", "keepAbove": true,
            "geometry": {"x": 120, "y": 90, "width": 900, "height": 600},
            "frameGeometry": {"x": 120, "y": 60, "width": 900, "height": 630}
        });
        let info = parse::window(&w, 0).expect("payload parses");
        assert_eq!(
            info.workspace_id,
            Some(WorkspaceId {
                native_id: "0".into(),
                de_type: DesktopEnvironment::GNOME,
            })
        );
        assert_eq!(info.window_type, WindowType::Dialog);
        assert!(info.keep_above);
        assert_eq!(info.geometry.height, 600);
        assert_eq!(info.frame_geometry.height, 630);
    }

    #[test]
    fn sticky_window_has_no_workspace() {
        // null = 全部工作区可见；不得伪造 0 号工作区。
        let w = json!({"id": 5u64, "workspace": null, "windowType": "Normal"});
        let info = parse::window(&w, 0).unwrap();
        assert!(info.workspace_id.is_none());
        assert_eq!(info.window_type, WindowType::Normal);
        assert!(!info.keep_above);
    }

    #[test]
    fn unknown_window_type_name_is_unknown() {
        let w = json!({"id": 6u64, "windowType": "OverrideOther"});
        assert_eq!(
            parse::window(&w, 0).unwrap().window_type,
            WindowType::Unknown
        );
    }

    #[test]
    fn parses_workspace_payload() {
        // GNOME 扩展载荷：id 是 0 基原生序号，number 从 1 开始，isActive 由
        // 活动工作区序号判定。
        let ws = json!({"id": 1u64, "name": "Workspace 2", "number": 2u64, "isActive": true});
        let info = parse::workspace(&ws).expect("workspace parses");
        assert_eq!(
            info.id,
            WorkspaceId {
                native_id: "1".into(),
                de_type: DesktopEnvironment::GNOME,
            }
        );
        assert_eq!(info.name, "Workspace 2");
        assert_eq!(info.number, 2);
        assert!(info.is_active);
        assert!(info.monitor_ids.is_empty());
        assert!(info.window_ids.is_empty());
    }

    #[test]
    fn workspace_without_number_is_dropped() {
        // number 缺失/非数字 = 条目不完整；补 0 会把 1 基序号伪造成契约外取值。
        assert!(parse::workspace(&json!({"id": 3u64, "name": "Workspace 4"})).is_none());
        assert!(
            parse::workspace(&json!({"id": 3u64, "name": "Workspace 4", "number": "4"})).is_none()
        );
        // 显式 0 同样违反「从 1 开始的序号」，不能当有效取值透传。
        assert!(parse::workspace(
            &json!({"id": 3u64, "name": "Workspace 4", "number": 0u64, "isActive": false})
        )
        .is_none());
    }

    #[test]
    fn workspace_without_name_is_dropped() {
        // 名称缺失不得补空串：AC-20 的判据是字段齐全且取值正确。
        assert!(parse::workspace(&json!({"id": 0u64, "number": 1u64, "isActive": true})).is_none());
    }

    #[test]
    fn workspace_without_active_flag_is_dropped() {
        // isActive 缺失不得补 false：当前工作区会被误报为非当前。
        assert!(
            parse::workspace(&json!({"id": 0u64, "name": "Workspace 1", "number": 1u64})).is_none()
        );
    }

    #[test]
    fn workspace_without_id_is_dropped() {
        assert!(parse::workspace(&json!({"name": "orphan"})).is_none());
    }

    /// Eval 回包的壳编码层：脚本自身 stringify 后，线上是带引号的 JSON 字符串，
    /// 列表解析必须解开这层；已解码的数组与空数组同语义。
    #[test]
    fn decode_list_payload_unwraps_shell_encoding() {
        let encoded = Value::String(r#"[{"id":1},{"id":2}]"#.into());
        let decoded = decode_list_payload(encoded, "windows").expect("shell-encoded list decodes");
        assert_eq!(decoded.len(), 2, "解开一层后保留全部条目");

        let bare = json!([{"id": 1}]);
        assert_eq!(
            decode_list_payload(bare, "windows")
                .expect("already-decoded list passes through")
                .len(),
            1
        );
        assert!(decode_list_payload(json!([]), "windows")
            .expect("empty desktop is a valid empty list")
            .is_empty());
    }

    /// 非数组与非 JSON 一律明确失败，不得退化成空集（C-151）。
    #[test]
    fn decode_list_payload_rejects_non_arrays() {
        for bad in [
            Value::String("42".into()),
            Value::String("not-json".into()),
            json!(42),
            json!({"id": 1}),
            Value::Null,
        ] {
            assert!(
                matches!(
                    decode_list_payload(bad.clone(), "windows"),
                    Err(MutterError::Eval(_))
                ),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn numeric_ids_only_reach_eval_js() {
        assert_eq!(js_number("12345").unwrap(), "12345");
        assert!(js_number("").is_err());
        assert!(js_number("12; rm -rf /").is_err());
        assert!(js_number("abc").is_err());
        assert!(js_number("-1").is_err());
    }

    #[test]
    fn list_windows_js_mentions_required_api_surface() {
        // 守住 §8.4 操作面：actor 遍历 + 矩形 + 工作区/类型/置顶 + has_focus。
        for needle in [
            "get_window_actors",
            "get_frame_rect",
            "get_workspace",
            "get_window_type",
            "is_above",
            "has_focus",
        ] {
            assert!(
                GnomeEvalBridge::LIST_WINDOWS_JS.contains(needle),
                "LIST_WINDOWS_JS missing `{needle}`"
            );
        }
        // 回归守卫：矩形不得整对象序列化（boxed struct 会变成 `{}`），
        // 工作区取序号而不是把 Meta.Workspace 塞进载荷。
        assert!(GnomeEvalBridge::LIST_WINDOWS_JS.contains("rect(() => mw.get_frame_rect())"));
        assert!(GnomeEvalBridge::LIST_WINDOWS_JS.contains("ws.index()"));
        assert!(!GnomeEvalBridge::LIST_WINDOWS_JS.contains("geometry: mw.get_frame_rect()"));
    }

    /// 独立私有 session bus（并行测试互不争用 `DBUS_SESSION_BUS_ADDRESS`）。
    struct TestBus {
        addr: String,
        child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for Eval bridge tests");
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_address_line(stdout);
            assert!(addr.starts_with("unix:"), "unexpected address: {addr:?}");
            Self { addr, child }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("address parses")
                .build()
                .await
                .expect("connect to private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            // SAFETY: 存活子进程 PID；SIGTERM 让 dbus-daemon 自行清理 socket。
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            let _ = self.child.wait();
        }
    }

    fn read_address_line(stdout: std::process::ChildStdout) -> String {
        use std::io::Read as _;
        let mut reader = std::io::BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0u8; 1];
            match reader.read_exact(&mut buf) {
                Ok(()) => bytes.push(buf[0]),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("read dbus-daemon address: {e}"),
            }
            if buf[0] == b'\n' {
                break;
            }
        }
        let line = String::from_utf8(bytes).expect("address UTF-8");
        assert!(!line.is_empty(), "dbus-daemon printed no address");
        line.trim_end_matches('\n').to_string()
    }

    /// mock `org.gnome.Shell`：记录每次 Eval 脚本，回放固定 `(success, result)`。
    struct FakeShell {
        success: bool,
        result: String,
        scripts: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[zbus::interface(name = "org.gnome.Shell")]
    impl FakeShell {
        fn eval(&self, script: String) -> (bool, String) {
            self.scripts.lock().expect("scripts").push(script);
            (self.success, self.result.clone())
        }
    }

    async fn spawn_shell(
        bus: &TestBus,
        success: bool,
        result: &str,
    ) -> (zbus::Connection, Arc<std::sync::Mutex<Vec<String>>>) {
        let conn = bus.connect().await;
        let scripts = Arc::new(std::sync::Mutex::new(Vec::new()));
        conn.object_server()
            .at(
                SHELL_PATH,
                FakeShell {
                    success,
                    result: result.to_string(),
                    scripts: Arc::clone(&scripts),
                },
            )
            .await
            .expect("register org.gnome.Shell");
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from(SHELL_SERVICE.to_string()).expect("bus name");
        conn.request_name(name).await.expect("claim service");
        (conn, scripts)
    }

    fn version(raw: &str) -> GnomeVersion {
        parse_shell_version(raw).expect("version")
    }

    async fn bridge_with(
        bus: &TestBus,
        success: bool,
        result: &str,
    ) -> (GnomeEvalBridge, Arc<std::sync::Mutex<Vec<String>>>) {
        let (service, scripts) = spawn_shell(bus, success, result).await;
        let client = bus.connect().await;
        // 服务连接必须活到测试结束：挂在 bridge 上通过闭包无法表达，直接泄漏
        // 到测试结束前（Drop 由 bus 子进程退出收敛）。
        std::mem::forget(service);
        (GnomeEvalBridge::new(client, version("45.2")), scripts)
    }

    #[tokio::test]
    async fn probe_succeeds_when_shell_eval_returns_true() {
        let bus = TestBus::start().await;
        let (bridge, scripts) = bridge_with(&bus, true, "null").await;
        bridge.probe().await.expect("probe");
        assert_eq!(scripts.lock().unwrap().as_slice(), ["1 + 1"]);
    }

    #[tokio::test]
    async fn eval_side_failure_reports_version_specific_hint() {
        let bus = TestBus::start().await;
        let (bridge, _scripts) = bridge_with(&bus, false, "").await;
        let err = bridge.eval_js("1").await.expect_err("shell failure");
        let text = err.to_string();
        assert!(text.contains("shell-side failure"), "{text}");
        assert!(text.contains("developer-tools"), "{text}");

        let bus47 = TestBus::start().await;
        let (service, _scripts) = spawn_shell(&bus47, false, "").await;
        let client = bus47.connect().await;
        let bridge47 = GnomeEvalBridge::new(client, version("47.0"));
        let text = bridge47
            .eval_js("1")
            .await
            .expect_err("47+ failure")
            .to_string();
        assert!(text.contains("removed the developer-tools key"), "{text}");
        assert!(text.contains("Shell Extension"), "{text}");
        std::mem::forget(service);
    }

    #[tokio::test]
    async fn eval_rejects_invalid_json_payload() {
        let bus = TestBus::start().await;
        let (bridge, _scripts) = bridge_with(&bus, true, "not-json").await;
        let err = bridge.eval_js("1").await.expect_err("bad json");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("invalid JSON from eval")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn list_windows_decodes_shell_string_and_skips_incomplete_entries() {
        let bus = TestBus::start().await;
        let payload = r#"[{"id":1,"title":"a"},{"title":"missing id"},{"id":3,"title":"c"}]"#;
        let encoded = serde_json::to_string(payload).expect("encode shell result");
        let (bridge, scripts) = bridge_with(&bus, true, &encoded).await;
        let windows = bridge.list_windows().await.expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id.native_id, "1");
        assert_eq!(windows[1].id.native_id, "3");
        assert_eq!(windows[1].stacking_order, 2);
        assert_eq!(
            scripts.lock().unwrap().as_slice(),
            [GnomeEvalBridge::LIST_WINDOWS_JS]
        );
    }

    #[tokio::test]
    async fn list_windows_rejects_payload_that_drops_every_entry() {
        let bus = TestBus::start().await;
        let encoded = serde_json::to_string(r#"[{"title":"no id"}]"#).unwrap();
        let (bridge, _scripts) = bridge_with(&bus, true, &encoded).await;
        let err = bridge
            .list_windows()
            .await
            .expect_err("all entries incomplete");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("dropped every incomplete entry")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn list_windows_accepts_already_decoded_array() {
        let bus = TestBus::start().await;
        let (bridge, _scripts) = bridge_with(&bus, true, r#"[{"id":1,"title":"bare"}]"#).await;
        let windows = bridge.list_windows().await.expect("bare array");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].title, "bare");
    }

    #[tokio::test]
    async fn list_workspaces_parses_complete_entries_only() {
        let bus = TestBus::start().await;
        let payload = r#"[{"id":0,"name":"Workspace 1","number":1,"isActive":true},
                          {"id":1,"name":"broken"}]"#;
        let encoded = serde_json::to_string(payload).unwrap();
        let (bridge, _scripts) = bridge_with(&bus, true, &encoded).await;
        let workspaces = bridge.list_workspaces().await.expect("workspaces");
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].number, 1);
        assert!(workspaces[0].is_active);
    }

    #[tokio::test]
    async fn list_workspaces_rejects_payload_that_drops_every_entry() {
        let bus = TestBus::start().await;
        let encoded = serde_json::to_string(r#"[{"id":0}]"#).unwrap();
        let (bridge, _scripts) = bridge_with(&bus, true, &encoded).await;
        let err = bridge.list_workspaces().await.expect_err("all incomplete");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("workspaces payload dropped every incomplete entry")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn get_active_window_selects_has_focus_or_none() {
        let bus = TestBus::start().await;
        let payload = r#"[{"id":1,"title":"bg","hasFocus":false},
                          {"id":2,"title":"fg","hasFocus":true}]"#;
        let encoded = serde_json::to_string(payload).unwrap();
        let (bridge, _scripts) = bridge_with(&bus, true, &encoded).await;
        let active = bridge
            .get_active_window()
            .await
            .expect("active")
            .expect("window");
        assert_eq!(active.id.native_id, "2");

        let bus2 = TestBus::start().await;
        let encoded = serde_json::to_string(r#"[{"id":1,"hasFocus":false}]"#).unwrap();
        let (bridge2, _s) = bridge_with(&bus2, true, &encoded).await;
        assert!(bridge2.get_active_window().await.expect("none").is_none());

        let bus3 = TestBus::start().await;
        let encoded = serde_json::to_string(r#"[{"title":"no id","hasFocus":true}]"#).unwrap();
        let (bridge3, _s) = bridge_with(&bus3, true, &encoded).await;
        let err = bridge3.get_active_window().await.expect_err("missing id");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("missing window id")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn focus_window_checks_true_reply_and_numeric_ids() {
        let bus = TestBus::start().await;
        let (bridge, scripts) = bridge_with(&bus, true, "\"true\"").await;
        bridge.focus_window("7").await.expect("focus");
        assert!(
            scripts.lock().unwrap()[0].contains("get_id() == 7"),
            "script carries the validated id"
        );

        let bus2 = TestBus::start().await;
        let (bridge2, _s) = bridge_with(&bus2, true, "\"false\"").await;
        let err = bridge2.focus_window("7").await.expect_err("not found");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("not found")),
            "{err:?}"
        );

        let err = bridge2
            .focus_window("7; rm -rf /")
            .await
            .expect_err("injection");
        assert!(
            matches!(&err, MutterError::Eval(m) if m.contains("numeric")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn close_minimize_and_maximize_issue_scripts_with_expected_flags() {
        let bus = TestBus::start().await;
        let (bridge, scripts) = bridge_with(&bus, true, "null").await;
        bridge.close_window("9").await.expect("close");
        bridge.minimize_window("9", true).await.expect("minimize");
        bridge
            .minimize_window("9", false)
            .await
            .expect("unminimize");
        bridge.maximize_window("9", true).await.expect("maximize");
        bridge
            .maximize_window("9", false)
            .await
            .expect("unmaximize");

        let scripts = scripts.lock().unwrap().clone();
        assert_eq!(scripts.len(), 5);
        assert!(scripts[0].contains("meta_window.delete()"));
        assert!(scripts[1].contains(".minimized = true"));
        assert!(scripts[2].contains(".minimized = false"));
        assert!(scripts[3].contains("Meta.MaximizeFlags.BOTH"));
        assert!(scripts[4].contains(".maximize(0)"));
    }
}
