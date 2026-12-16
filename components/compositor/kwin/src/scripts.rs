//! 预置 KWin JS 脚本模板 + KWin 5/6 兼容层（设计文档 §7.4 / §7.5 / §7.7）。
//!
//! 所有脚本通过 callDBus → `com.agent_shell.Response` 回传 JSON 结果
//! （§7.3 策略 B/C）。参数注入采用两段式：
//!
//! 1. 模板中的 `%ARG%` 命名占位符由 [`render`] 按 `args` 表替换
//!    （`%ID%` 窗口 id、`%X%`/`%Y%`/`%W%`/`%H%` 几何、`%NUM%` 整数）；
//! 2. 替换值统一经 [`js_string`]/[`js_int`] 转义，杜绝脚本注入——
//!    KWin 脚本在 compositor 进程内执行，等价于任意代码执行面。
//!
//! KWin 5/6 差异集中在 [`Compat`] 的几何/虚拟桌面表达式上。

use crate::error::KWinError;
use crate::error::Result;
use serde_json::Value;

/// callDBus 回传目标的总线名基名。
///
/// 每个 daemon 实例实际申请的是带唯一后缀的名字（见 `KWinBridge`），脚本模板
/// 只持有基名与占位符——固定名会被同机另一个 daemon（瞬态实例或重启重叠）
/// 排队/占用，脚本回传落到别人的响应服务，本实例所有脚本查询都会等到超时。
pub const RESPONSE_SERVICE: &str = "com.agent_shell.Response";
/// 响应服务对象路径。
pub const RESPONSE_PATH: &str = "/com/agent_shell/response";
/// 响应服务接口名。
pub const RESPONSE_IFACE: &str = "com.agent_shell.Response";
/// 回传方法名。
pub const RESPONSE_METHOD: &str = "sendResult";

/// 请求 id 占位符：`subst` 阶段替换为本次查询的 UUID。
///
/// 回传 payload 统一为 `{"req": "<id>", "result": <expr>}`——响应服务按
/// req 路由到对应等待者，并发查询互不串扰（🔴1）。
pub const REQ_ID_TOKEN: &str = "__AGENT_SHELL_REQ_ID__";
/// 响应服务总线名占位符：渲染后由 `KWinBridge` 替换为本实例的唯一名。
pub const RESPONSE_NAME_TOKEN: &str = "__AGENT_SHELL_RESPONSE_NAME__";

/// 脚本尾部：把结果序列化后带请求 id 经 callDBus 回传。
///
/// 统一 `JSON.stringify`——KWin 5 的 callDBus 不支持直接传 JS 对象。
/// payload 形如 `{"req": <token→UUID>, "result": <expr>}`；REQ_ID_TOKEN 与
/// RESPONSE_NAME_TOKEN 由 `KWinBridge::run_script_raw` 替换为真实值，响应服务
/// 据此路由到对应等待者（并发查询互不串扰）。
fn send_result(expr: &str) -> String {
    format!(
        "callDBus(\"{service}\", \"{path}\", \"{iface}\", \"{method}\", \
         JSON.stringify({{ req: \"{token}\", result: {expr} }}));",
        service = RESPONSE_NAME_TOKEN,
        path = RESPONSE_PATH,
        iface = RESPONSE_IFACE,
        method = RESPONSE_METHOD,
        token = REQ_ID_TOKEN,
    )
}

/// 长驻事件脚本专用推送尾部：回传**不带 `req` 字段**的裸 JSON。
///
/// 「有 req 即一次性查询、无 req 即事件推送」的分界由此单一来源保证：
/// EventMonitor 模板只经此函数推送，不触碰 REQ_ID_TOKEN，因此不需要请求 id
/// 替换即可被 ResponseService 正确分流到事件队列；总线名仍由
/// [`RESPONSE_NAME_TOKEN`] 注入本实例的唯一名。
pub fn push_event(expr: &str) -> String {
    format!(
        "callDBus(\"{service}\", \"{path}\", \"{iface}\", \"{method}\", \
         JSON.stringify({expr}));",
        service = RESPONSE_NAME_TOKEN,
        path = RESPONSE_PATH,
        iface = RESPONSE_IFACE,
        method = RESPONSE_METHOD,
    )
}

/// 事件监视器轮询间隔（毫秒）。
///
/// 信号回调在部分 KWin 版本（实测 6.7.5）不触发，轮询是**保证通道**：间隔即
/// 事件上限延迟。500ms 对「观察桌面变化」足够灵敏，单次轮询仅遍历窗口列表
/// （实测 ~16 窗，开销可忽略）。
pub(crate) const EVENT_POLL_INTERVAL_MS: u64 = 500;

/// 预置脚本清单（14 个，设计文档 §7.4）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScriptTemplate {
    /// 窗口列表。
    ListWindows,
    /// 当前活动窗口。
    GetActiveWindow,
    /// 聚焦窗口。
    FocusWindow,
    /// 移动窗口。
    MoveWindow,
    /// 缩放窗口。
    ResizeWindow,
    /// 关闭窗口。
    CloseWindow,
    /// 一次设定窗口几何。
    SetWindowGeometry,
    /// 最小化(%NUM%=1)/还原(%NUM%=0)窗口。
    MinimizeWindow,
    /// 最大化(%NUM%=1)/还原(%NUM%=0)窗口。
    MaximizeWindow,
    /// 列出虚拟桌面。
    ListWorkspaces,
    /// 切换虚拟桌面（%ID%）。
    SwitchWorkspace,
    /// 移动窗口到虚拟桌面（%ID% + %WS%）。
    MoveWindowToWorkspace,
    /// 列出显示器。
    ListMonitors,
    /// 长驻事件订阅脚本（不 stop，见 event_script.rs）。
    EventMonitor,
}

impl ScriptTemplate {
    /// 脚本文件名（日志与 loadScript 标识用）。
    pub fn file_name(&self) -> &'static str {
        match self {
            Self::ListWindows => "list_windows.js",
            Self::GetActiveWindow => "get_active_window.js",
            Self::FocusWindow => "focus_window.js",
            Self::MoveWindow => "move_window.js",
            Self::ResizeWindow => "resize_window.js",
            Self::CloseWindow => "close_window.js",
            Self::SetWindowGeometry => "set_window_geometry.js",
            Self::MinimizeWindow => "minimize_window.js",
            Self::MaximizeWindow => "maximize_window.js",
            Self::ListWorkspaces => "list_workspaces.js",
            Self::SwitchWorkspace => "switch_workspace.js",
            Self::MoveWindowToWorkspace => "move_window_to_workspace.js",
            Self::ListMonitors => "list_monitors.js",
            Self::EventMonitor => "event_monitor.js",
        }
    }

    /// 渲染为可直接 loadScript/run 的完整脚本文本。
    ///
    /// - `v6`: 按 KWin 6 API 生成；false 走 v5 兼容表达式；
    /// - `args`: 占位符取值表（键名不带百分号）。
    pub fn render(&self, v6: bool, args: &[(&str, Value)]) -> Result<String> {
        let body = Compat { v6 }.body(*self);
        subst(&body, args)
    }
}

/// KWin 5/6 Scripting API 兼容层（§7.5 版本表）：
///
/// | API | KWin 5 | KWin 6 |
/// |-----|--------|--------|
/// | 窗口几何 | w.geometry | w.frameGeometry |
/// | 虚拟桌面 | w.desktop (int) | w.desktops (VirtualDesktop 数组) |
/// | 当前桌面 | workspace.currentDesktop (int) | workspace.currentDesktop (VirtualDesktop) |
/// | 窗口 ID | w.internalId / w.id 兜底 | w.internalId |
struct Compat {
    v6: bool,
}

impl Compat {
    /// 窗口 id 表达式（v5 老版本无 internalId 时兜底 w.id）。
    fn window_id(&self) -> String {
        "(w.internalId !== undefined ? w.internalId.toString() : String(w.id))".into()
    }

    /// 几何读取表达式：v6 优先 frameGeometry，v5 用 geometry。
    fn frame_geometry(&self) -> String {
        if self.v6 {
            "(w.frameGeometry || w.geometry)".into()
        } else {
            "w.geometry".into()
        }
    }

    /// 桌面 id 读取表达式。
    fn desktop_id(&self) -> String {
        if self.v6 {
            "(w.desktops && w.desktops.length ? w.desktops[0].id : -1)".into()
        } else {
            "(typeof w.desktop === \"number\" ? w.desktop : -1)".into()
        }
    }

    /// 按模板返回脚本体（含 %…% 占位符）。
    fn body(&self, tpl: ScriptTemplate) -> String {
        let gid = self.window_id();
        match tpl {
            ScriptTemplate::ListWindows => format!(
                "var windows = workspace.windowList();\n\
                 var result = [];\n\
                 for (var i = 0; i < windows.length; i++) {{\n\
                 \x20   var w = windows[i];\n\
                 \x20   var g = {geo};\n\
                 \x20   result.push({{\n\
                 \x20       id: {gid},\n\
                 \x20       title: w.caption,\n\
                 \x20       appId: w.resourceClass || w.resourceName || \"\",\n\
                 \x20       pid: w.pid,\n\
                 \x20       geometry: {{ x: g.x, y: g.y, width: g.width, height: g.height }},\n\
                 \x20       frameGeometry: {{ x: g.x, y: g.y, width: g.width, height: g.height }},\n\
                 \x20       minimized: w.minimized === true,\n\
                 \x20       maximized: (w.maximizeMode === 3),\n\
                 \x20       fullscreen: w.fullScreen === true,\n\
                 \x20       keepAbove: w.keepAbove === true,\n\
                 \x20       desktop: {did},\n\
                 \x20       stackingOrder: i,\n\
                 \x20       windowType: w.windowType,\n\
                 \x20       desktopFile: w.desktopFileName || \"\"\n\
                 \x20   }});\n\
                 }}\n{send}",
                gid = gid,
                geo = self.frame_geometry(),
                did = self.desktop_id(),
                send = send_result("result"),
            ),
            ScriptTemplate::GetActiveWindow => format!(
                "var w = workspace.activeWindow;\n\
                 var result = null;\n\
                 if (w) {{ result = {{ id: {gid}, title: w.caption,\n\
                 \x20   appId: w.resourceClass || w.resourceName || \"\", pid: w.pid }}; }}\n{send}",
                gid = gid,
                send = send_result("result"),
            ),
            ScriptTemplate::FocusWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{ workspace.activeWindow = w;\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            // 协议不支持 set_geometry（§7.2），移动/缩放始终走本通道。
            ScriptTemplate::MoveWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{\n\
                 \x20   var g = {geo};\n\
                 \x20   w.frameGeometry = {{ x: %X%, y: %Y%, width: g.width, height: g.height }};\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                geo = self.frame_geometry(),
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::ResizeWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{\n\
                 \x20   var g = {geo};\n\
                 \x20   w.frameGeometry = {{ x: g.x, y: g.y, width: %W%, height: %H% }};\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                geo = self.frame_geometry(),
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::CloseWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                if (w) {{ w.closeWindow();\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::SetWindowGeometry => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{\n\
                 \x20   w.frameGeometry = {{ x: %X%, y: %Y%, width: %W%, height: %H% }};\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::MinimizeWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{ w.minimized = (%NUM% === 1);\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::MaximizeWindow => format!(
                "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                 if (w) {{\n\
                 \x20   if (%NUM% === 1) {{ if (w.setMaximize !== undefined) {{ w.setMaximize(true, true); }} else {{ w.maximizeMode = 3; }} }}\n\
                 \x20   else {{ if (w.setMaximize !== undefined) {{ w.setMaximize(false, false); }} else {{ w.maximizeMode = 0; }} }}\n\
                 \x20   {ok}\n}} else {{ {err}\n}}",
                gid = gid,
                ok = send_result("{ success: true }"),
                err = send_result("{ success: false, error: \"Window not found\" }"),
            ),
            ScriptTemplate::ListWorkspaces => {
                if self.v6 {
                    format!(
                        "var result = [];\n\
                         var dts = workspace.desktops;\n\
                         for (var i = 0; i < dts.length; i++) {{\n\
                         \x20   var d = dts[i];\n\
                         \x20   result.push({{ id: String(d.id), name: d.name || (\"Desktop \" + (i + 1)),\n\
                         \x20           number: i + 1, isActive: false }});\n\
                         }}\n\
                         var cur = workspace.currentDesktop;\n\
                         for (var j = 0; j < result.length; j++) {{ if (String(cur.id) === result[j].id) {{ result[j].isActive = true; }} }}\n{send}",
                        send = send_result("result"),
                    )
                } else {
                    format!(
                        "var n = workspace.desktops;\n\
                         var result = [];\n\
                         for (var k = 1; k <= n; k++) {{\n\
                         \x20   result.push({{ id: String(k), name: \"Desktop \" + k, number: k,\n\
                         \x20           isActive: (workspace.currentDesktop === k) }});\n\
                         }}\n{send}",
                        send = send_result("result"),
                    )
                }
            }
            ScriptTemplate::SwitchWorkspace => {
                if self.v6 {
                    format!(
                        "var d = workspace.desktops.find(function(d) {{ return String(d.id) === %WS%; }});\n\
                         if (d) {{ workspace.currentDesktop = d;\n\
                         \x20   {ok}\n}} else {{ {err}\n}}",
                        ok = send_result("{ success: true }"),
                        err = send_result("{ success: false, error: \"Workspace not found\" }"),
                    )
                } else {
                    // v5：桌面号为 int——校验范围后再赋值，无效输入报错
                    // 而非假成功（🟡4）。
                    format!(
                        "var n = parseInt(%WS%, 10);\n\
                         if (isNaN(n) || n < 1 || n > workspace.desktops) {{ {err}\n}} else {{\n\
                         \x20   workspace.currentDesktop = n;\n\
                         \x20   {ok}\n}}",
                        ok = send_result("{ success: true }"),
                        err = send_result("{ success: false, error: \"Workspace not found\" }"),
                    )
                }
            }
            ScriptTemplate::MoveWindowToWorkspace => {
                if self.v6 {
                    format!(
                        "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                         var d = workspace.desktops.find(function(d) {{ return String(d.id) === %WS%; }});\n\
                         if (w && d) {{ w.desktops = [d];\n\
                         \x20   {ok}\n}} else {{ {err}\n}}",
                        gid = gid,
                        ok = send_result("{ success: true }"),
                        err = send_result("{ success: false, error: \"Window or workspace not found\" }"),
                    )
                } else {
                    format!(
                        "var w = workspace.windowList().find(function(w) {{ return {gid} === %ID%; }});\n\
                         if (w) {{ w.desktop = parseInt(%WS%, 10);\n\
                         \x20   {ok}\n}} else {{ {err}\n}}",
                        gid = gid,
                        ok = send_result("{ success: true }"),
                        err = send_result("{ success: false, error: \"Window not found\" }"),
                    )
                }
            }
            ScriptTemplate::ListMonitors => format!(
                "var screens = workspace.screens;\n\
                 var result = [];\n\
                 for (var m = 0; m < screens.length; m++) {{\n\
                 \x20   var s = screens[m];\n\
                 \x20   result.push({{ id: s.name, name: s.name,\n\
                 \x20           geometry: {{ x: s.geometry.x, y: s.geometry.y,\n\
                 \x20                       width: s.geometry.width, height: s.geometry.height }},\n\
                 \x20           scale: s.scale, isPrimary: (m === 0) }});\n\
                 }}\n{send}",
                send = send_result("result"),
            ),
            // 长驻事件脚本（§7.4）：workspace 信号 + QTimer 轮询兜底，不 stop（event_script.rs）。
            ScriptTemplate::EventMonitor => {
                // 🔴1：必须走 push_event（无 req 字段）——send_result 会包上
                // REQ_ID_TOKEN 且长驻脚本不经 token 替换，推送会被按查询
                // 路由而静默丢弃。
                let push = push_event("payload");
                // 信号名随 KWin 5/6 分派（KWin 6 windowAdded/windowRemoved/
                // windowActivated；KWin 5 clientAdded/clientRemoved/clientActivated），
                // 列表/活动窗口访问器同理（windowList/activeWindow vs clientList/activeClient）。
                let (added, removed, activated) = if self.v6 {
                    ("windowAdded", "windowRemoved", "windowActivated")
                } else {
                    ("clientAdded", "clientRemoved", "clientActivated")
                };
                let (list, active) = if self.v6 {
                    ("workspace.windowList()", "workspace.activeWindow")
                } else {
                    ("workspace.clientList()", "workspace.activeClient")
                };
                // 信号只作低延迟通道，**不作为唯一来源**：实测 KWin 6.7.5 下
                // 三个 connect 全部成功、脚本引擎存活（QTimer 回调正常），但
                // windowAdded/windowActivated/windowRemoved 回调从不触发——
                // 只靠信号会让订阅静默收不到任何窗口事件。故以 QTimer 轮询
                // `windowList()` 差分作为**保证通道**，信号回调复用同一份状态
                // （`__known`/`__active`）只做去重后的即时上报，两条路径不会重复。
                //
                // 关闭检测必须两阶段（先收集 `gone` 再逐个 `__closedId`）：在
                // `for...in` 内 `delete __known[id]` 实测会让 QJSEngine 中断该
                // 循环，windowClosed 一条都推不出去（开窗正常、关窗静默丢失）。
                format!(
                    "function __push(payload) {{\n\
                     \x20   payload.occurred_at = Date.now();\n\
                     {push}\n\
                     }}\n\
                     function __wid(w) {{\n\
                     \x20   return w.internalId !== undefined ? w.internalId.toString() : String(w.id);\n\
                     }}\n\
                     var __known = {{}};\n\
                     var __active = null;\n\
                     function __opened(w) {{\n\
                     \x20   var id = __wid(w);\n\
                     \x20   if (__known[id]) return;\n\
                     \x20   __known[id] = true;\n\
                     \x20   __push({{ event: \"windowOpened\", id: id }});\n\
                     }}\n\
                     function __closed(w) {{ __closedId(__wid(w)); }}\n\
                     function __closedId(id) {{\n\
                     \x20   if (!__known[id]) return;\n\
                     \x20   __push({{ event: \"windowClosed\", id: id }});\n\
                     \x20   delete __known[id];\n\
                     }}\n\
                     function __focused(w) {{\n\
                     \x20   if (!w) return;\n\
                     \x20   var id = __wid(w);\n\
                     \x20   if (__active === id) return;\n\
                     \x20   __active = id;\n\
                     \x20   __push({{ event: \"windowFocused\", id: id }});\n\
                     }}\n\
                     function __tick() {{\n\
                     \x20   var ws = {list};\n\
                     \x20   var seen = {{}};\n\
                     \x20   for (var i = 0; i < ws.length; i++) {{\n\
                     \x20       seen[__wid(ws[i])] = true;\n\
                     \x20       __opened(ws[i]);\n\
                     \x20   }}\n\
                     \x20   var gone = [];\n\
                     \x20   for (var id in __known) {{\n\
                     \x20       if (!seen[id]) gone.push(id);\n\
                     \x20   }}\n\
                     \x20   for (var i = 0; i < gone.length; i++) __closedId(gone[i]);\n\
                     \x20   __focused({active});\n\
                     }}\n\
                     try {{\n\
                     \x20   workspace.{added}.connect(__opened);\n\
                     \x20   workspace.{removed}.connect(__closed);\n\
                     \x20   workspace.{activated}.connect(__focused);\n\
                     }} catch (e) {{\n\
                     \x20   __push({{ event: \"__signal_error__\", error: String(e) }});\n\
                     }}\n\
                     try {{\n\
                     \x20   var __seed = {list};\n\
                     \x20   for (var i = 0; i < __seed.length; i++) {{ __known[__wid(__seed[i])] = true; }}\n\
                     \x20   var __aw = {active};\n\
                     \x20   if (__aw) __active = __wid(__aw);\n\
                     \x20   var __timer = new QTimer();\n\
                     \x20   __timer.interval = {poll_ms};\n\
                     \x20   __timer.timeout.connect(__tick);\n\
                     \x20   __timer.start();\n\
                     \x20   __push({{ event: \"__ready__\" }});\n\
                     }} catch (e) {{\n\
                     \x20   __push({{ event: \"__error__\", error: String(e) }});\n\
                     }}\n",
                    poll_ms = EVENT_POLL_INTERVAL_MS
                )
            }
        }
    }
}

/// 占位符替换：`%KEY%` → args 中对应值（字符串转义 / 数值直写）。
///
/// 未提供的占位符保持原样并报错——带未替换占位符的脚本是 bug，
/// 宁可失败也不静默注入字面量 `%ID%` 到 JS。
fn subst(body: &str, args: &[(&str, Value)]) -> Result<String> {
    let mut out = body.to_string();
    for (key, val) in args {
        let token = format!("%{key}%");
        let replacement = match val {
            Value::String(s) => js_string(s),
            Value::Number(n) => n.to_string(),
            other => {
                return Err(KWinError::InvalidScriptOutput(format!(
                    "unsupported arg type for %{key}%: {other}"
                )))
            }
        };
        if !out.contains(&token) {
            return Err(KWinError::Scripting(format!(
                "template has no placeholder {token}"
            )));
        }
        out = out.replace(&token, &replacement);
    }
    // 剩余任何 %XXX% 占位符都说明调用方漏传参数（req id 占位符不含 '%'，
    // 不受此检查影响，最后统一替换——避免用户值被二次替换的顺序问题）。
    if out.contains('%') {
        return Err(KWinError::Scripting(format!(
            "unresolved placeholder in rendered script: {}",
            out.split('%').nth(1).unwrap_or("?")
        )));
    }
    // REQ_ID_TOKEN 原样保留在输出里，由 KWinBridge::run_script_raw 注入真实 UUID。
    Ok(out)
}

/// Rust 字符串 → 安全 JS 字符串字面量（引号/反斜杠/控制字符转义）。
fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render_v6(tpl: ScriptTemplate, args: &[(&str, Value)]) -> String {
        tpl.render(true, args).expect("render should succeed")
    }

    #[test]
    fn all_templates_render_without_args_or_with_expected_args() {
        // 无参模板必须零参可渲染。
        for tpl in [
            ScriptTemplate::ListWindows,
            ScriptTemplate::GetActiveWindow,
            ScriptTemplate::ListWorkspaces,
            ScriptTemplate::ListMonitors,
            ScriptTemplate::EventMonitor,
        ] {
            let _ = tpl
                .render(true, &[])
                .unwrap_or_else(|_| panic!("{}", tpl.file_name()));
            let _ = tpl
                .render(false, &[])
                .unwrap_or_else(|_| panic!("{}", tpl.file_name()));
        }
        // 带参模板缺参时报错而非渲染出残留占位符。
        assert!(ScriptTemplate::FocusWindow.render(true, &[]).is_err());
    }

    #[test]
    fn list_windows_uses_desktops_array_on_v6_and_int_on_v5() {
        let v6 = render_v6(ScriptTemplate::ListWindows, &[]);
        assert!(v6.contains("w.desktops && w.desktops.length"));
        let v5 = ScriptTemplate::ListWindows.render(false, &[]).unwrap();
        assert!(v5.contains("typeof w.desktop === \"number\""));
    }

    #[test]
    fn move_window_substitutes_geometry() {
        let script = render_v6(
            ScriptTemplate::MoveWindow,
            &[("ID", json!("abcd")), ("X", json!(100)), ("Y", json!(50))],
        );
        assert!(script.contains("\"abcd\""));
        assert!(script.contains("x: 100, y: 50"));
        assert!(!script.contains("%ID%"));
    }

    #[test]
    fn window_id_is_injection_safe() {
        let payload = "x\"); malicious(); (\"";
        let script = render_v6(ScriptTemplate::FocusWindow, &[("ID", json!(payload))]);
        // js_string 必须把 payload 的每个 `"` 转义为 `\"`，使恶意片段
        // 停留在字符串字面量内。期望 needle：`"x\"); malicious(); (\""`。
        let mut needle = String::from("\"");
        for c in payload.chars() {
            if c == '"' {
                needle.push_str("\\\"");
            } else {
                needle.push(c);
            }
        }
        needle.push('"');
        assert!(
            script.contains(&needle),
            "escaped payload not found verbatim; script: {script}"
        );
    }

    #[test]
    fn event_monitor_registers_version_correct_signals_without_final_result() {
        let v6 = render_v6(ScriptTemplate::EventMonitor, &[]);
        assert!(v6.contains("workspace.windowAdded.connect"));
        assert!(v6.contains("workspace.windowRemoved.connect"));
        assert!(v6.contains("workspace.windowActivated.connect"));
        // 两版都没有 activeWindowChanged——用错会 .connect 抛错零注册。
        assert!(!v6.contains("activeWindowChanged"));
        // 轮询是保证通道：信号回调在 KWin 6.7.5 实测不触发，只有信号会让
        // 订阅静默收不到事件——脚本必须同时带 QTimer 轮询与版本正确的列表访问器。
        assert!(v6.contains("new QTimer()"));
        assert!(v6.contains("workspace.windowList()"));
        assert!(v6.contains("workspace.activeWindow"));
        assert!(v6.contains(&format!("__timer.interval = {EVENT_POLL_INTERVAL_MS};")));

        let v5 = ScriptTemplate::EventMonitor.render(false, &[]).unwrap();
        assert!(v5.contains("workspace.clientAdded.connect"));
        assert!(v5.contains("workspace.clientRemoved.connect"));
        assert!(v5.contains("workspace.clientActivated.connect"));
        assert!(!v5.contains("activeWindowChanged"));
        assert!(v5.contains("workspace.clientList()"));
        assert!(v5.contains("workspace.activeClient"));

        // 长驻脚本没有一次性结果回传语句。
        assert!(!v6.contains("JSON.stringify(result)"));
    }

    #[test]
    fn event_monitor_pushes_bare_json_without_req_field() {
        // 跨模块契约（复审 🔴1）：event_monitor.js 不经 token 替换直接加载，
        // 其推送 payload 绝不能含 req 字段——否则 ResponseService 会把它
        // 当一次性查询路由而静默丢弃。
        let script = render_v6(ScriptTemplate::EventMonitor, &[]);
        assert!(!script.contains(REQ_ID_TOKEN));
        assert!(!script.contains("req:"));
        // 推送语句是裸 JSON 序列化。
        assert!(script.contains("JSON.stringify(payload)"));

        // 对照：一次性模板的回传必含 req 字段与待替换 token。
        let query = render_v6(ScriptTemplate::ListWindows, &[]);
        assert!(query.contains("req:"));
        assert!(query.contains(REQ_ID_TOKEN));
    }

    /// `__push` 统一写入 `occurred_at`（KWin 信号分发时刻 `Date.now()`），
    /// 作为事件身份参与判重键 `(event, id, occurred_at)`（见 dbus_bridge 的
    /// `EventDeduper`）——据此区分「同一事件的 N 份副本」与「同窗口的连续
    /// 真实事件」；缺失 `occurred_at` 的旧格式历史遗留实例改以 `(event, id)`
    /// 短窗兜底判重。
    #[test]
    fn event_monitor_push_carries_occurred_at() {
        let v6 = render_v6(ScriptTemplate::EventMonitor, &[]);
        assert!(
            v6.contains("payload.occurred_at = Date.now()"),
            "event payload must carry occurred_at; script: {v6}"
        );
        let v5 = ScriptTemplate::EventMonitor.render(false, &[]).unwrap();
        assert!(v5.contains("payload.occurred_at = Date.now()"));
    }

    /// 脚本装配结果必须在脚本内可见：信号连接失败推 `__signal_error__`
    /// （非致命——轮询仍保证事件），轮询启动失败推 `__error__`（致命，
    /// subscribe 据此报错），成功推 `__ready__`——这是 spawn_event_monitor
    /// 判定「订阅成功但零事件」的依据。
    #[test]
    fn event_monitor_reports_registration_markers() {
        let v6 = render_v6(ScriptTemplate::EventMonitor, &[]);
        assert!(v6.contains("try {"));
        assert!(v6.contains("} catch (e)"));
        assert!(v6.contains(r#"{ event: "__ready__" }"#));
        assert!(v6.contains(r#"{ event: "__error__", error: String(e) }"#));
        assert!(v6.contains(r#"{ event: "__signal_error__", error: String(e) }"#));
        // 标记经 __push 推送，与普通事件共用同一 sendResult 通道。
        assert!(v6.matches("__push").count() >= 4);

        // v5 同样具备装配标记（clientAdded/clientRemoved/clientActivated）。
        let v5 = ScriptTemplate::EventMonitor.render(false, &[]).unwrap();
        assert!(v5.contains(r#"{ event: "__ready__" }"#));
        assert!(v5.contains(r#"{ event: "__error__", error: String(e) }"#));
    }

    /// 首次快照必须静默播种（不推送既有窗口）：订阅语义是「从此刻起的变化」，
    /// 否则每次 subscribe 都会把当前全部窗口当 WindowOpened 回放一遍。
    #[test]
    fn event_monitor_seeds_snapshot_silently() {
        let v6 = render_v6(ScriptTemplate::EventMonitor, &[]);
        let seed = v6
            .split("var __seed = workspace.windowList();")
            .nth(1)
            .expect("seed block present");
        let seed_until_timer = seed.split("var __timer").next().unwrap();
        assert!(
            !seed_until_timer.contains("__push"),
            "seeding must not push events; got: {seed_until_timer}"
        );
        assert!(seed_until_timer.contains("__known[__wid(__seed[i])] = true"));
    }

    /// 关窗检测必须是**两阶段**（先收集 `gone` 再逐个上报）：在 `for...in` 内
    /// 直接调 `__closedId` 会在 `delete __known[id]` 处让 QJSEngine 中断该循环，
    /// windowClosed 一条都推不出去（实测 KDE 6.7.5 开窗正常、关窗静默丢失）。
    /// 回退成单阶段必须让本测试变红。
    #[test]
    fn event_monitor_reports_closes_in_two_phases() {
        let v6 = render_v6(ScriptTemplate::EventMonitor, &[]);
        assert!(
            v6.contains("var gone = [];"),
            "no close sweep collector: {v6}"
        );
        assert!(
            v6.contains("gone.push(id);"),
            "sweep must collect ids: {v6}"
        );
        assert!(
            v6.contains("__closedId(gone[i]);"),
            "collected ids must be reported outside the loop: {v6}"
        );

        // for...in 循环体只做收集：体内出现 __closedId 即单阶段回退。
        let (_, after_head) = v6
            .split_once("for (var id in __known) {")
            .expect("close sweep loop present");
        let loop_body = after_head
            .split_once('}')
            .expect("close sweep loop body closed")
            .0;
        assert!(
            !loop_body.contains("__closedId"),
            "for...in body must only collect ids, not report: {loop_body}"
        );
        assert!(
            loop_body.contains("gone.push(id)"),
            "for...in body must collect: {loop_body}"
        );

        // v5 同一套两阶段模式（仅列表/活动窗口访问器不同）。
        let v5 = ScriptTemplate::EventMonitor.render(false, &[]).unwrap();
        assert!(v5.contains("var gone = [];"), "{v5}");
        assert!(v5.contains("__closedId(gone[i]);"), "{v5}");
    }

    #[test]
    fn maximize_uses_setmaximize_when_available() {
        let script = render_v6(
            ScriptTemplate::MaximizeWindow,
            &[("ID", json!("u1")), ("NUM", json!(1))],
        );
        assert!(script.contains("setMaximize(true, true)"));
        assert!(script.contains("maximizeMode = 3"));
    }

    #[test]
    fn unknown_arg_key_errors() {
        assert!(ScriptTemplate::ListWindows
            .render(true, &[("NOPE", json!("x"))])
            .is_err());
    }

    /// 模板 `"%ID%"` 外层引号 + `js_string` 二次引号 →
    /// `""uuid""` JS 解析错误 → callDBus 永不发出 → 5s 超时。
    /// 修复后 String 参数只出现一次引号（由 js_string 统一负责）。
    #[test]
    fn string_arg_not_double_quoted() {
        let script = render_v6(ScriptTemplate::FocusWindow, &[("ID", json!("abc-123"))]);
        // 期望 `=== "abc-123"`，而非 `=== ""abc-123""`。
        assert!(
            script.contains("=== \"abc-123\""),
            "single-quoted string literal not found; script: {script}"
        );
        assert!(
            !script.contains("\"\"abc-123\"\""),
            "double-quoted string literal leaked through; script: {script}"
        );
    }

    /// %WS% 同样受双重引号影响——v6 桌面 id 为字符串。
    #[test]
    fn workspace_arg_not_double_quoted_v6() {
        let script = render_v6(ScriptTemplate::SwitchWorkspace, &[("WS", json!("desk-42"))]);
        assert!(
            script.contains("=== \"desk-42\""),
            "single-quoted workspace id not found; script: {script}"
        );
        assert!(
            !script.contains("\"\"desk-42\"\""),
            "double-quoted workspace id leaked through; script: {script}"
        );
    }

    /// v5 `parseInt("%WS%")` 同样被双重引号影响。
    #[test]
    fn workspace_arg_not_double_quoted_v5() {
        let script = ScriptTemplate::SwitchWorkspace
            .render(false, &[("WS", json!("3"))])
            .unwrap();
        assert!(
            script.contains("parseInt(\"3\", 10)"),
            "single-quoted parseInt arg not found; script: {script}"
        );
        assert!(
            !script.contains("parseInt(\"\"3\"\", 10)"),
            "double-quoted parseInt arg leaked through; script: {script}"
        );
    }

    /// KWin 6 loadScript 上下文无 `Qt` 全局对象，
    /// `Qt.rect(...)` 报 `Qt is not defined` → 脚本异常 → 5s 超时。
    /// 修复后用纯 JS 对象 `{x, y, width, height}` 赋值 frameGeometry，
    /// KWin 6 注册了 QJSValue→RectF 转换器读取这四个属性。
    #[test]
    fn geometry_templates_use_plain_object_not_qt_rect() {
        let move_script = render_v6(
            ScriptTemplate::MoveWindow,
            &[("ID", json!("w1")), ("X", json!(10)), ("Y", json!(20))],
        );
        assert!(
            move_script.contains("frameGeometry = { x: 10, y: 20"),
            "move must use plain JS object; script: {move_script}"
        );
        assert!(
            !move_script.contains("Qt.rect"),
            "move must not use Qt.rect; script: {move_script}"
        );

        let resize_script = render_v6(
            ScriptTemplate::ResizeWindow,
            &[("ID", json!("w1")), ("W", json!(800)), ("H", json!(600))],
        );
        assert!(
            resize_script.contains("frameGeometry = { x: g.x, y: g.y, width: 800, height: 600 }"),
            "resize must use plain JS object; script: {resize_script}"
        );
        assert!(
            !resize_script.contains("Qt.rect"),
            "resize must not use Qt.rect; script: {resize_script}"
        );

        let set_geom = render_v6(
            ScriptTemplate::SetWindowGeometry,
            &[
                ("ID", json!("w1")),
                ("X", json!(0)),
                ("Y", json!(0)),
                ("W", json!(1920)),
                ("H", json!(1080)),
            ],
        );
        assert!(
            set_geom.contains("frameGeometry = { x: 0, y: 0, width: 1920, height: 1080 }"),
            "set_geometry must use plain JS object; script: {set_geom}"
        );
        assert!(
            !set_geom.contains("Qt.rect"),
            "set_geometry must not use Qt.rect; script: {set_geom}"
        );
    }

    /// KWin 6 `XdgToplevelWindow` 无 `close()` 方法，
    /// 报 `Property 'close' is not a function` → 5s 超时。
    /// KWin 6 `Window` 基类的 `public Q_SLOTS` 中是 `closeWindow()`。
    #[test]
    fn close_template_uses_closewindow_not_close() {
        let script = render_v6(ScriptTemplate::CloseWindow, &[("ID", json!("w1"))]);
        assert!(
            script.contains("w.closeWindow()"),
            "close must use closeWindow(); script: {script}"
        );
        assert!(
            !script.contains("w.close()"),
            "close must not use w.close(); script: {script}"
        );
    }

    #[test]
    fn file_names_cover_every_template_uniquely() {
        let names: Vec<&str> = [
            ScriptTemplate::ListWindows,
            ScriptTemplate::GetActiveWindow,
            ScriptTemplate::FocusWindow,
            ScriptTemplate::MoveWindow,
            ScriptTemplate::ResizeWindow,
            ScriptTemplate::CloseWindow,
            ScriptTemplate::SetWindowGeometry,
            ScriptTemplate::MinimizeWindow,
            ScriptTemplate::MaximizeWindow,
            ScriptTemplate::ListWorkspaces,
            ScriptTemplate::SwitchWorkspace,
            ScriptTemplate::MoveWindowToWorkspace,
            ScriptTemplate::ListMonitors,
            ScriptTemplate::EventMonitor,
        ]
        .iter()
        .map(ScriptTemplate::file_name)
        .collect();
        assert_eq!(names.len(), 14);
        for name in &names {
            assert!(name.ends_with(".js"), "not a script name: {name}");
        }
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), 14, "file names must be distinct");
    }

    /// 每个带参模板在 v5/v6 下都能渲染；v5 用 geometry/整数桌面，v6 用
    /// frameGeometry/desktops 数组——版本兼容层不可整体塌成一支。
    #[test]
    fn parameterized_templates_render_both_versions() {
        let cases: &[(ScriptTemplate, &[(&str, Value)])] = &[
            (ScriptTemplate::FocusWindow, &[("ID", json!("w1"))]),
            (
                ScriptTemplate::MoveWindow,
                &[("ID", json!("w1")), ("X", json!(10)), ("Y", json!(20))],
            ),
            (
                ScriptTemplate::ResizeWindow,
                &[("ID", json!("w1")), ("W", json!(800)), ("H", json!(600))],
            ),
            (ScriptTemplate::CloseWindow, &[("ID", json!("w1"))]),
            (
                ScriptTemplate::SetWindowGeometry,
                &[
                    ("ID", json!("w1")),
                    ("X", json!(10)),
                    ("Y", json!(20)),
                    ("W", json!(800)),
                    ("H", json!(600)),
                ],
            ),
            (
                ScriptTemplate::MinimizeWindow,
                &[("ID", json!("w1")), ("NUM", json!(1))],
            ),
            (
                ScriptTemplate::MaximizeWindow,
                &[("ID", json!("w1")), ("NUM", json!(1))],
            ),
            (ScriptTemplate::SwitchWorkspace, &[("WS", json!("2"))]),
            (
                ScriptTemplate::MoveWindowToWorkspace,
                &[("ID", json!("w1")), ("WS", json!("2"))],
            ),
        ];
        for (tpl, args) in cases {
            for v6 in [true, false] {
                let script = tpl
                    .render(v6, args)
                    .unwrap_or_else(|e| panic!("{} v6={v6}: {e}", tpl.file_name()));
                assert!(
                    !script.contains('%'),
                    "unresolved placeholder in {}: {script}",
                    tpl.file_name()
                );
                assert!(script.contains("sendResult"), "{}", tpl.file_name());
            }
        }

        let move_args: &[(&str, Value)] =
            &[("ID", json!("w1")), ("X", json!(10)), ("Y", json!(20))];
        let v6_move = ScriptTemplate::MoveWindow.render(true, move_args).unwrap();
        assert!(v6_move.contains("w.frameGeometry || w.geometry"));
        let v5_move = ScriptTemplate::MoveWindow.render(false, move_args).unwrap();
        assert!(v5_move.contains("var g = w.geometry;"));
        assert!(!v5_move.contains("frameGeometry ||"));

        let resize_args: &[(&str, Value)] =
            &[("ID", json!("w1")), ("W", json!(800)), ("H", json!(600))];
        let v5_resize = ScriptTemplate::ResizeWindow
            .render(false, resize_args)
            .unwrap();
        assert!(v5_resize.contains("var g = w.geometry;"));

        let ws_args: &[(&str, Value)] = &[("WS", json!("2"))];
        let v5_ws = ScriptTemplate::SwitchWorkspace
            .render(false, ws_args)
            .unwrap();
        assert!(v5_ws.contains("parseInt(\"2\", 10)"));
        assert!(v5_ws.contains("n < 1 || n > workspace.desktops"));
        let v6_ws = ScriptTemplate::SwitchWorkspace
            .render(true, ws_args)
            .unwrap();
        assert!(v6_ws.contains("workspace.desktops.find"));
        let mv_args: &[(&str, Value)] = &[("ID", json!("w1")), ("WS", json!("2"))];
        let v5_mv = ScriptTemplate::MoveWindowToWorkspace
            .render(false, mv_args)
            .unwrap();
        assert!(v5_mv.contains("w.desktop = parseInt(\"2\", 10)"));
        let v5_list_ws = ScriptTemplate::ListWorkspaces.render(false, &[]).unwrap();
        assert!(v5_list_ws.contains("workspace.currentDesktop === k"));
        let v6_list_ws = ScriptTemplate::ListWorkspaces.render(true, &[]).unwrap();
        assert!(v6_list_ws.contains("String(cur.id) === result[j].id"));
    }

    /// 参数只接受字符串/数值；布尔/数组等必须报错，绝不把 JS 字面量拼进脚本。
    #[test]
    fn subst_rejects_unsupported_arg_types() {
        let err = ScriptTemplate::ListWindows
            .render(true, &[("X", json!(true))])
            .expect_err("bool arg must fail");
        assert!(
            err.to_string().contains("unsupported arg type for %X%"),
            "got: {err}"
        );
        assert!(
            matches!(err, KWinError::InvalidScriptOutput(_)),
            "unexpected kind: {err:?}"
        );
        let err = ScriptTemplate::ListWindows
            .render(true, &[("X", json!(["a"]))])
            .expect_err("array arg must fail");
        assert!(matches!(err, KWinError::InvalidScriptOutput(_)));
    }

    /// 漏传参数分两种：模板根本没有该占位符 vs 渲染后仍残留占位符。
    #[test]
    fn subst_reports_unknown_key_and_unresolved_placeholder() {
        let err = ScriptTemplate::FocusWindow
            .render(true, &[("X", json!(1))])
            .expect_err("template has no %X%");
        assert!(
            err.to_string().contains("template has no placeholder %X%"),
            "got: {err}"
        );

        let err = ScriptTemplate::MoveWindow
            .render(true, &[("ID", json!("w1"))])
            .expect_err("missing X/Y must fail");
        assert!(
            err.to_string().contains("unresolved placeholder"),
            "got: {err}"
        );
    }

    /// JS 字符串转义：引号/反斜杠/换行/回车/制表/控制字符都必须转义，
    /// 否则脚本注入面直接暴露。
    #[test]
    fn js_string_escapes_quotes_backslashes_and_controls() {
        assert_eq!(js_string("plain"), "\"plain\"");
        assert_eq!(js_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(js_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(js_string("a\nb\rc\td"), "\"a\\nb\\rc\\td\"");
        assert_eq!(js_string("\u{1}"), "\"\\u0001\"");
    }

    /// 一次性回传带 req；事件推送不带 req，两者共用 sendResult 契约。
    #[test]
    fn result_pushes_carry_contract_and_events_omit_req() {
        let result = send_result("x");
        assert!(result.contains(RESPONSE_NAME_TOKEN));
        assert!(result.contains(RESPONSE_PATH));
        assert!(result.contains(RESPONSE_IFACE));
        assert!(result.contains(RESPONSE_METHOD));
        assert!(result.contains(&format!("req: \"{REQ_ID_TOKEN}\"")));

        let event = push_event("{ event: \"x\" }");
        assert!(event.contains(RESPONSE_NAME_TOKEN));
        assert!(event.contains(RESPONSE_METHOD));
        assert!(!event.contains("req:"));
    }
}
