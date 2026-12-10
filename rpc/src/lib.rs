//! agent-shell CLI-daemon JSON-RPC 2.0 协议（设计文档 §22.2 D1）。
//!
//! CLI 是瞬态无状态客户端，daemon 持有全部系统连接。本 crate 定义双方
//! 共享的：请求/响应信封、方法名常量、参数与结果载荷（serde 序列化）。
//! 传输为 JSON-RPC 2.0 over stdio——每行一个消息（newline-delimited）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 显式套接字端点的共用判定（空白归零、对端 uid 校验）。
pub mod endpoint;

/// 窗口目标解析的共用语义（多命中报错、标识等价、候选渲染）。
pub mod window_target;

/// 输入按键模型（CLI 与 daemon 共用，§22.2 协议载荷）。
///
/// CLI 侧解析组合键语法（快速失败），daemon 侧执行注入；双方以本模块
/// 的类型为协议契约——避免两套定义漂移（审查项 #3）。
pub mod keys {
    use serde::{Deserialize, Serialize};

    /// 按键组合。
    #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct KeyCombo {
        pub keys: Vec<Key>,
        pub modifiers: ModifierMask,
    }

    /// 单个按键。
    #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum Key {
        Char(char),
        Named(KeyName),
    }

    /// 命名按键（F1..F12 全量；F1/F2 曾被遗漏，审查锚定）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum KeyName {
        Return,
        Escape,
        BackSpace,
        Tab,
        Space,
        Left,
        Right,
        Up,
        Down,
        Home,
        End,
        PageUp,
        PageDown,
        Insert,
        Delete,
        Menu,
        F1,
        F2,
        F3,
        F4,
        F5,
        F6,
        F7,
        F8,
        F9,
        F10,
        F11,
        F12,
    }

    /// 修饰键掩码。
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct ModifierMask {
        pub ctrl: bool,
        pub alt: bool,
        pub shift: bool,
        pub meta: bool,
    }
}

/// 方法名常量（`域.操作` 命名，§22.2 协议示例 `windows.list`）。
pub mod method {
    /// 完整健康诊断。
    pub const DOCTOR: &str = "doctor.run";
    /// DE/后端能力报告。
    pub const INFO: &str = "info.show";
    /// 窗口列表。
    pub const WINDOWS_LIST: &str = "windows.list";
    /// 单窗查询。
    pub const WINDOW_INFO: &str = "windows.info";
    /// 窗口写操作（focus/move/resize/minimize/restore/close，按 params.op 分派）。
    pub const WINDOW_OP: &str = "windows.op";
    /// 工作区列表。
    pub const WORKSPACES_LIST: &str = "workspaces.list";
    /// 工作区切换。
    pub const WORKSPACE_SWITCH: &str = "workspaces.switch";
    /// 输入注入。
    pub const INPUT_SEND: &str = "input.send";
    /// 截图落盘（daemon 侧执行捕获与写文件）。
    pub const SCREENSHOT_CAPTURE: &str = "screenshot.capture";
    /// AT-SPI Registry 可达性探测。
    ///
    /// 写副作用：Registry 已退出但可激活时按需拉起 registryd（会话内重启
    /// 恢复），状态行注明 `Registry started on demand`；a11y bus 本身不激活。
    pub const A11Y_STATUS: &str = "a11y.status";
    /// 语义查询（role/name 过滤，§14.3）。
    pub const A11Y_QUERY: &str = "a11y.query";
    /// 触发元素 AT-SPI Action（DoAction(0)，§14.4）。
    pub const A11Y_ACTION: &str = "a11y.action";
    // ── 事件（§22.5 D4）──
    /// 订阅事件流（返回 subscriber_id；事件经 notification 推送）。
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    /// 取消订阅。
    pub const EVENTS_UNSUBSCRIBE: &str = "events.unsubscribe";
    /// 回放环形缓冲历史事件。
    pub const EVENTS_REPLAY: &str = "events.replay";
    /// 事件推送通知（daemon → 订阅者，无 id）。
    pub const EVENTS_NOTIFY: &str = "events.notify";
    // ── daemon 管理（§22.2）──
    /// daemon 状态查询。
    pub const DAEMON_STATUS: &str = "daemon.status";
    /// 存活探测：不取 daemon 状态锁、无副作用，供默认入口判定端点是否可应答
    /// （ADR-017）。一条长命令占着状态锁时仍必须立即应答。
    pub const DAEMON_PING: &str = "daemon.ping";
    /// 查看 portal 会话。
    pub const DAEMON_SESSIONS: &str = "daemon.sessions";
    // ── IME（§22.8 D7）──
    /// 列出可用输入法引擎。
    pub const IME_ENGINE_LIST: &str = "ime.engine.list";
    /// 设置当前引擎。
    pub const IME_ENGINE_SET: &str = "ime.engine.set";
    /// 查询当前引擎。
    pub const IME_ENGINE_CURRENT: &str = "ime.engine.current";
    /// 通过 IME 输入文本（非 ASCII）。
    pub const IME_TYPE: &str = "ime.type";
    // ── 扩展系统服务（§21.35）──
    /// 安全状态。
    pub const SECURITY_STATUS: &str = "security.status";
    /// 授权操作。
    pub const SECURITY_GRANT: &str = "security.grant";
    /// 撤销授权。
    pub const SECURITY_REVOKE: &str = "security.revoke";
    /// 审计日志。
    pub const SECURITY_AUDIT: &str = "security.audit";
    /// 获取亮度。
    pub const BRIGHTNESS_GET: &str = "brightness.get";
    /// 设置亮度。
    pub const BRIGHTNESS_SET: &str = "brightness.set";
    /// 文件选择器。
    pub const FILE_PICK: &str = "file.pick";
    /// 文件删除到回收站。
    pub const FILE_TRASH: &str = "file.trash";
    /// 打开目录。
    pub const FILE_OPEN_DIR: &str = "file.open_directory";
    /// 查询默认应用。
    pub const MIME_GET: &str = "mime.get";
    /// 设置默认应用。
    pub const MIME_SET: &str = "mime.set";
    /// 默认浏览器。
    pub const MIME_DEFAULT_BROWSER: &str = "mime.default_browser";
    /// 蓝牙扫描。
    pub const BLUETOOTH_SCAN: &str = "bluetooth.scan";
    /// 蓝牙连接。
    pub const BLUETOOTH_CONNECT: &str = "bluetooth.connect";
    /// 蓝牙断开。
    pub const BLUETOOTH_DISCONNECT: &str = "bluetooth.disconnect";
    /// 蓝牙列表。
    pub const BLUETOOTH_LIST: &str = "bluetooth.list";
    /// Flatpak 列表。
    pub const FLATPAK_LIST: &str = "flatpak.list";
    /// Flatpak 安装。
    pub const FLATPAK_INSTALL: &str = "flatpak.install";
    /// 软件更新检查。
    pub const SOFTWARE_UPDATES: &str = "software.updates";
    /// 触控板状态。
    pub const TOUCHPAD_STATUS: &str = "touchpad.status";
    /// 触控板设置。
    pub const TOUCHPAD_SET: &str = "touchpad.set";
    /// 键盘布局列表。
    pub const KBD_LAYOUT_LIST: &str = "kbd.layout.list";
    /// 键盘布局设置。
    pub const KBD_LAYOUT_SET: &str = "kbd.layout.set";
    /// 密钥存储。
    pub const SECRET_SET: &str = "secret.set";
    /// 密钥读取。
    pub const SECRET_GET: &str = "secret.get";
    /// 快捷键绑定。
    pub const SHORTCUT_BIND: &str = "shortcut.bind";
    /// 快捷键触发。
    pub const SHORTCUT_TRIGGER: &str = "shortcut.trigger";
    /// Timer 列表。
    pub const TIMER_LIST: &str = "timer.list";
    /// Timer 下次触发。
    pub const TIMER_NEXT: &str = "timer.next";
    // ── GNOME Shell 扩展（§8.1 安装/启用）──
    /// 扩展安装/启用状态。
    pub const EXTENSION_STATUS: &str = "extension.status";
    /// 安装并启用（落盘 metadata.json + extension.js + user-enabled 标记）。
    pub const EXTENSION_INSTALL: &str = "extension.install";
    /// 启用已安装的扩展（user-enabled 标记）。
    pub const EXTENSION_ENABLE: &str = "extension.enable";
    /// 卸载扩展（移除文件并清启用标记）。
    pub const EXTENSION_UNINSTALL: &str = "extension.uninstall";
    // ── rootd 特权代理（§23.4）──
    /// 启停/启用/禁用/重载系统服务（rootd ServiceStart/Stop/Restart/Enable/Disable/Reload）。
    pub const SERVICE_CONTROL: &str = "service.control";
    /// 重载 systemd 管理器配置（rootd DaemonReload）。
    pub const DAEMON_RELOAD: &str = "daemon.reload";
    /// 查看系统日志（rootd JournalQuery）。
    pub const SYSTEM_LOG_VIEW: &str = "system-log.view";
    /// 挂载文件系统（rootd Mount，§23.4）。
    pub const MOUNT: &str = "mount.mount";
    /// 卸载文件系统（rootd Unmount，§23.4）。
    pub const UNMOUNT: &str = "mount.unmount";
    /// 杀进程（rootd ProcessKill，§23.4）。
    pub const PROCESS_KILL: &str = "process.kill";
    /// rootd 版本对账（rootd Hello）。
    pub const ROOTD_HELLO: &str = "rootd.hello";
    /// 设置系统主机名（rootd HostnameSet）。
    pub const HOSTNAME_SET: &str = "hostname.set";
    /// 查询 job 状态（rootd JobStatus）。
    pub const JOB_STATUS: &str = "job.status";
    /// 安装系统软件包（rootd PackageInstall）。
    pub const PACKAGE_INSTALL: &str = "package.install";
    /// 移除系统软件包（rootd PackageRemove）。
    pub const PACKAGE_REMOVE: &str = "package.remove";
    /// 升级系统软件包（rootd PackageUpdate）。
    pub const PACKAGE_UPDATE: &str = "package.update";
    /// 刷新包元数据缓存（rootd PackageRefresh）。
    pub const PACKAGE_REFRESH: &str = "package.refresh";
    /// 读取内核参数（rootd SysctlGet）。
    pub const SYSCTL_GET: &str = "sysctl.get";
    /// 设置内核参数（rootd SysctlSet）。
    pub const SYSCTL_SET: &str = "sysctl.set";
}

/// Mount/Unmount 共用的 polkit action id（§23.4.2）。
pub const MOUNT_POLKIT_ACTION: &str = "com.agentshell.mount";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    /// 构造请求；`jsonrpc` 字段固定 `"2.0"`。
    pub fn new(id: u64, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            method: method.to_string(),
            params: Some(params),
        }
    }

    /// 无参请求。
    pub fn without_params(id: u64, method: &str) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            method: method.to_string(),
            params: None,
        }
    }

    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).expect("Request is JSON-serializable");
        s.push('\n');
        s
    }

    /// 解析一行；校验 `jsonrpc: "2.0"` 标识。
    pub fn from_line(line: &str) -> Result<Self, String> {
        let req: Request =
            serde_json::from_str(line).map_err(|e| format!("bad request line: {e}"))?;
        if req.jsonrpc != "2.0" {
            return Err(format!("unsupported jsonrpc version: {}", req.jsonrpc));
        }
        Ok(req)
    }
}

/// JSON-RPC 2.0 响应（daemon → CLI）。成功携带 `result`，失败携带 `error`。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(RpcError {
                code: code as i32,
                message: message.into(),
                data: None,
            }),
        }
    }

    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).expect("Response is JSON-serializable");
        s.push('\n');
        s
    }

    pub fn from_line(line: &str) -> Result<Self, String> {
        serde_json::from_str(line).map_err(|e| format!("bad response line: {e}"))
    }
}

/// JSON-RPC 2.0 通知（daemon → 订阅者，无 id 字段，§22.5 D4）。
///
/// 事件订阅（`events.subscribe`）生效后，daemon 在每一条匹配事件上以
/// `events.notify` 方法推送一行通知；同一 stdio 连接上的普通请求响应
/// 与通知共享行流，接收端按 `id` 有无区分。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

impl Notification {
    /// 构造事件推送通知。
    pub fn event(params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            method: method::EVENTS_NOTIFY.into(),
            params,
        }
    }

    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).expect("Notification is JSON-serializable");
        s.push('\n');
        s
    }
}

/// 错误对象。code 采用 JSON-RPC 2.0 规范保留区间 + 应用自定义区间。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// 错误码（-32768..-32000 为规范保留；1000+ 为应用自定义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum RpcErrorCode {
    ParseError = -32700,
    InvalidRequest = -32600,
    InvalidParams = -32602,
    InternalError = -32603,
    /// daemon 未运行且自动激活失败。
    DaemonUnavailable = 1001,
    /// 后端/组件不可用（会话类型不支持等）。
    BackendUnavailable = 1002,
    /// 目标不存在（窗口未找到等）。
    NotFound = 1003,
    /// 操作被拒绝（权限/策略）。
    Denied = 1004,
    /// 底层系统调用失败。
    BackendError = 1005,
    /// 需要用户确认（安全判定为 Confirm，纯后端无 UI 时短路返回）。
    ConfirmationRequired = 1006,
    /// 特权操作授权失败（polkit 拒绝/不可用）。
    AuthenticationRequired = 1007,
    /// 未知方法。取自定义段而非规范码 -32601：调用方按项目码表分派，
    /// 方法级错误混入规范段会让这一支落在分派表外。
    MethodNotFound = 1008,
}

// ───────────────────────── 载荷定义 ─────────────────────────

/// windows.list 结果条目（§22.2 表格）。
///
/// `from_cache` 是查询结果级别的属性（整批命中缓存与否），不在逐项条目中
/// 重复——由响应外层的 `from_cache` 字段携带，避免逐项冗余与契约漂移。
///
/// `stacking_order`/`states`/`window_type`/`keep_above` 为后增字段，均带
/// `#[serde(default)]`：新 CLI 反序列化旧 daemon 的 9 字段条目时不得硬失败
/// （daemon 常驻会话、postinst 升级不重启，混合版本同传一线上）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WindowEntry {
    pub native_id: String,
    pub title: String,
    pub app_id: String,
    pub pid: u32,
    /// 窗口几何信息（§17.2 要求 windows.list 含 geometry）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    /// 工作区标识（§17.2 要求 windows.list 含 workspace）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 层叠顺序（z-order，越大越靠上）。
    #[serde(default)]
    pub stacking_order: u32,
    /// 窗口状态集合（多状态可共存；PascalCase 串，与 `windows info` 对齐）。
    #[serde(default)]
    pub states: Vec<String>,
    /// 窗口类型（EWMH 归一化；PascalCase 串，与 `windows info` 对齐）。
    #[serde(default)]
    pub window_type: String,
    /// 是否置顶（keep-above）。
    #[serde(default)]
    pub keep_above: bool,
}

/// workspaces.list 条目：core `WorkspaceInfo` → 协议扁平 JSON。
///
/// 与 [`WindowEntry`] 同理——daemon 把结构化 `WorkspaceInfo`（core 类型，含
/// `WorkspaceId`/`monitor_ids`/`window_ids`）投影为协议类型，CLI 仅依赖 rpc crate。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceEntry {
    /// 原生工作区标识（`workspaces.switch` 的定位键）。
    pub id: String,
    /// 工作区名称。
    pub name: String,
    /// 工作区编号（从 1 开始）。
    pub number: u32,
    /// 是否为当前活动工作区。
    pub is_active: bool,
}

/// windows.op 参数。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WindowOpParams {
    pub op: WindowOpKind,
    pub target: String,
}

/// 窗口写操作种类。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WindowOpKind {
    Focus,
    Move,
    Resize,
    Minimize,
    /// 还原最小化窗口（幂等：目标已还原同样成功）。
    Restore,
    Close,
}

/// input.send 参数。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InputParams {
    pub kind: InputKind,
    /// key: 组合键串（"ctrl+c"）；type: 文本；click: 按钮 + 可选坐标；scroll: dx,dy。
    pub payload: Value,
}

/// 输入操作种类。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Key,
    TypeText,
    Click,
    Scroll,
}

/// screenshot.capture 参数（daemon 侧落盘后返回尺寸信息）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CaptureParams {
    /// X11 window id 十进制串；None = root。
    pub window: Option<String>,
    /// 区域裁剪 X,Y,W,H。
    pub area: Option<[i32; 4]>,
    /// daemon 侧输出路径（CLI 与 daemon 同机同用户，共享文件系统）。
    pub output_path: String,
    /// 交互确认等待预算（毫秒）；缺省取 [`DEFAULT_CAPTURE_WAIT_MS`]。
    ///
    /// 只延长门户确认界面的等待，不改变单次 RPC 或方法调用的预算。
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// 交互捕获确认等待的默认预算（毫秒）。
pub const DEFAULT_CAPTURE_WAIT_MS: u64 = 3_000;
/// 确认等待预算下限：过短会让一次确认都来不及完成。
pub const MIN_CAPTURE_WAIT_MS: u64 = 500;
/// 确认等待预算上限：与 C-154 的可配置等待预算同量级，避免无界等待。
pub const MAX_CAPTURE_WAIT_MS: u64 = 120_000;

/// screenshot.capture 结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CaptureResult {
    pub width: u32,
    pub height: u32,
    pub path: String,
}

/// doctor.run 结果行集合（渲染由 CLI 完成）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DoctorResult {
    pub lines: Vec<String>,
    pub healthy: bool,
}

/// info.show 能力状态。布尔不足以表达第三态——懒启动能力（如 KWin
/// 事件脚本首次 `subscribe()` 才 load）在激活前为 false，但不代表永久
/// 不可用；用 `Lazy` 与 `Disabled` 区分，避免 `info` 与 `doctor` 语义冲突。
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    /// 能力可用。
    Enabled,
    /// 能力不可用。
    Disabled,
    /// 懒启动：首次订阅/调用时建立，激活前不可断言永久不可用。
    Lazy,
}

impl CapabilityStatus {
    /// 布尔真值映射（懒启动语义由调用方按能力名覆盖）。
    pub fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// 混合版本兼容：旧 daemon 的 `capabilities` 值是布尔，新线格式是
/// snake_case 字符串。daemon 常驻用户会话、postinst 升级不重启，新 CLI
/// 反序列化旧 daemon 的布尔时不能硬失败——故手写 `Deserialize` 同收两种，
/// `Serialize` 仍走 snake_case 字符串（前向线格式）。
impl<'de> Deserialize<'de> for CapabilityStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StatusVisitor;

        impl<'de> serde::de::Visitor<'de> for StatusVisitor {
            type Value = CapabilityStatus;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a boolean or a capability status string")
            }

            fn visit_bool<E>(self, enabled: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(CapabilityStatus::from_bool(enabled))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "enabled" => Ok(CapabilityStatus::Enabled),
                    "disabled" => Ok(CapabilityStatus::Disabled),
                    "lazy" => Ok(CapabilityStatus::Lazy),
                    other => Err(E::unknown_variant(other, &["enabled", "disabled", "lazy"])),
                }
            }
        }

        deserializer.deserialize_any(StatusVisitor)
    }
}

/// info.show 结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InfoResult {
    /// DE 检测摘要（core detect_report 渲染）。
    pub detection: String,
    /// 会话合成器后端身份（daemon 装配真值，与健康体检的合成器行同源）。
    ///
    /// 缺省留给旧版本 daemon：`None` 是「未上报」，不得解释成某个具体后端。
    #[serde(default)]
    pub backend: Option<String>,
    /// 能力位表：name → 状态。
    pub capabilities: Vec<(String, CapabilityStatus)>,
}

/// a11y.status 结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct A11yStatusResult {
    pub available: bool,
    pub detail: String,
}

/// a11y.query 结果条目（daemon 侧 `ElementNode` 的协议投影，§14.3）。
///
/// rpc crate 保持与重依赖（zbus/a11y crate）解耦——daemon 把
/// `components/a11y` 的节点投影为纯数据字段，CLI/MCP 只消费本结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct A11yElementResult {
    pub bus_name: String,
    pub path: String,
    pub name: String,
    pub role: String,
    pub role_code: u32,
    pub states: u64,
}

/// a11y.query 结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct A11yQueryResult {
    pub count: usize,
    pub elements: Vec<A11yElementResult>,
}
// ───────────────────────── GNOME Shell 扩展载荷 ─────────────────────────

/// extension.status / install / enable / uninstall 结果（§8.1）。
///
/// `dir` 为已安装目录（用户优先）；`note` 携带可操作提示（未安装/未启用/
/// 启用失败时非空），CLI 渲染与 doctor 共用同一字段语义。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExtensionStatus {
    pub id: String,
    pub installed: bool,
    pub enabled: bool,
    pub dir: Option<String>,
    pub note: Option<String>,
}

// ───────────────────────── 事件 / daemon / IME 载荷 ─────────────────────────

/// IME type 结果（§22.8 D7）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ImeTypeResult {
    pub committed: String,
    pub verified: bool,
}

/// daemon.status 结果（§22.2）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DaemonStatusResult {
    pub running: bool,
    /// 当前窗口缓存条目数。窗口缓存是 TTL 短缓存（`windows.list` 触发、2s 过期）；
    /// 冷缓存时窗口走合成器实时查询、无条目可报告，故省略该字段而非输出恒 0。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_cached: Option<usize>,
    pub subscribers: usize,
    pub ime_engine: Option<String>,
}

/// portal 会话条目（daemon.sessions 结果）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionEntry {
    pub kind: String,
    pub restore_token: String,
    pub created_at: String,
    pub persist_mode: u32,
}

/// events.replay 结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventsReplayResult {
    pub count: usize,
    pub events: Vec<Value>,
}

/// daemon 二进制定位（CLI 与 MCP 共享）。
pub mod daemon_bin {
    /// daemon 二进制名。
    pub const NAME: &str = "agent-shell-daemon";

    /// 定位 daemon 二进制（查找顺序：同目录 → workspace target → PATH）。
    ///
    /// workspace target 目录优先于 PATH，避免 `~/.local/bin` 等位置已安装的
    /// 旧版遮蔽本次构建的新二进制。`extra_target_dirs` 由调用方注入（cli 与
    /// mcp 的 workspace 相对层级不同），避免在本模块硬编码 crate 位置。
    pub fn find_daemon_binary(extra_target_dirs: &[&str]) -> Result<String, String> {
        let dirs = candidate_dirs(extra_target_dirs);
        for dir in &dirs {
            let p = std::path::Path::new(dir).join(NAME);
            if p.is_file() {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
        Err(format!(
            "daemon binary `{NAME}` not found in candidate dirs: {}",
            dirs.join(", ")
        ))
    }

    /// 查找目录候选列表（顺序即优先级）。
    pub fn candidate_dirs(extra_target_dirs: &[&str]) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        // 1. 同目录下（调用方自身所在目录）。
        if let Ok(exe) = std::env::current_exe() {
            if let Some(d) = exe.parent() {
                dirs.push(d.to_string_lossy().into_owned());
            }
        }
        // 2. workspace target 目录（开发构建产物，优先于 PATH）。
        //    extra_target_dirs 由调用方提供，指向 workspace 根下的 target。
        for candidate in extra_target_dirs {
            dirs.push(candidate.to_string());
        }
        // 3. PATH 兜底（已安装 daemon）。
        if let Ok(path) = std::env::var("PATH") {
            for dir in path.split(':') {
                if !dir.is_empty() {
                    dirs.push(dir.to_string());
                }
            }
        }
        dirs
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// workspace target 目录必须排在 PATH 之前——核心契约。
        /// 比较时跳过调用方自身所在目录（exe_dir，合法的绝对路径且
        /// 优先级更高），仅验证 PATH 兜底段在 target 之后。
        #[test]
        fn target_dirs_precede_path_entries() {
            let dirs = candidate_dirs(&["target/debug", "target/release"]);
            assert!(!dirs.is_empty(), "candidate_dirs must not be empty");
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent().map(|p| p.to_string_lossy().into_owned()));
            let first_target_debug = dirs
                .iter()
                .position(|d| d == "target/debug")
                .expect("target/debug is a candidate");
            let first_path_entry = dirs
                .iter()
                .position(|d| {
                    std::path::Path::new(d).is_absolute() && Some(d.as_str()) != exe_dir.as_deref()
                })
                .unwrap_or(usize::MAX);
            assert!(
                first_target_debug < first_path_entry,
                "target/debug must precede any PATH-sourced absolute entry — \
                 got dirs={dirs:?}"
            );
        }

        /// target/debug 先于 target/release——debug 构建在开发周期中更新更频繁，
        /// 应优先命中以反映最新改动。
        #[test]
        fn debug_precedes_release() {
            let dirs = candidate_dirs(&["target/debug", "target/release"]);
            assert!(!dirs.is_empty());
            let dbg = dirs.iter().position(|d| d == "target/debug").unwrap();
            let rel = dirs.iter().position(|d| d == "target/release").unwrap();
            assert!(dbg < rel);
        }

        /// 同目录（调用方自身目录）优先级最高——adjacent binary 规则。
        #[test]
        fn exe_dir_is_first_if_available() {
            let dirs = candidate_dirs(&[]);
            assert!(!dirs.is_empty(), "candidate_dirs must not be empty");
            if let Ok(exe) = std::env::current_exe() {
                if let Some(parent) = exe.parent() {
                    assert_eq!(dirs[0], parent.to_string_lossy());
                }
            }
        }

        /// extra_target_dirs 注入的目录出现在 exe_dir 之后、PATH 之前。
        #[test]
        fn extra_dirs_between_exe_and_path() {
            let extra = "custom/target/path";
            let dirs = candidate_dirs(&[extra]);
            assert!(!dirs.is_empty());
            let extra_idx = dirs
                .iter()
                .position(|d| d == extra)
                .expect("extra dir must be present");
            let path_idx = dirs
                .iter()
                .position(|d| {
                    std::path::Path::new(d).is_absolute()
                        && d != extra
                        && std::env::var("PATH")
                            .map(|p| p.split(':').any(|entry| entry == d))
                            .unwrap_or(false)
                })
                .unwrap_or(usize::MAX);
            assert!(extra_idx < path_idx, "extra dir must precede PATH entries");
        }
    }
}

/// 人类可读时长解析（CLI 与 MCP 共享）。
///
/// CLI `windows wait --timeout` 与 MCP `wait_for_window` 的 `timeout` 字段
/// 共用本模块的解析语义，避免两处定义漂移（与 §22.2 协议载荷同源的契约
/// 思路一致）。
pub mod duration {
    /// 解析人类可读时长（`10s`、`500ms`、`2m`、`1h`）为毫秒。
    ///
    /// 支持单位后缀 `ms`/`s`/`m`/`h`（大小写不敏感）；无后缀的裸数字按
    /// 毫秒处理，与 `--timeout-ms`/`timeout_ms` 语义一致。数值须为非负
    /// 整数，可选小数（如 `1.5s`，小数部分按毫秒截断）。乘法溢出或非法
    /// 单位返回带示例的错误串。
    pub fn parse_duration(spec: &str) -> Result<u64, String> {
        let s = spec.trim();
        if s.is_empty() {
            return Err("空时长串（期望形如 `10s`、`500ms`、`2m`）".to_string());
        }
        let (whole, frac, unit) = split_duration(s);
        let whole: u64 = whole
            .parse()
            .map_err(|_| format!("非法时长 `{s}`：期望形如 `10s`、`500ms`、`2m`"))?;
        let multiplier_ms = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            other => return Err(format!("非法时长单位 `{other}`（支持 ms/s/m/h）")),
        };
        let whole_ms = whole
            .checked_mul(multiplier_ms)
            .ok_or_else(|| format!("时长超出范围 `{s}`（期望形如 `10s`、`500ms`、`2m`）"))?;
        // 小数部分按毫秒截断：frac * multiplier / 10^len，除不尽部分舍去。
        if frac.is_empty() {
            return Ok(whole_ms);
        }
        // 全精度计算用 u128：frac(≤1.8e19) × multiplier(≤3.6e6) ≈ 6.5e25，
        // 远小于 u128 上限，无需截断位数即可精确且不溢出；商 < multiplier
        // 故结果可安全回落到 u64。
        let frac_len = frac.len() as u32;
        let frac: u128 = frac
            .parse()
            .map_err(|_| format!("非法时长 `{s}`：期望形如 `10s`、`500ms`、`2m`"))?;
        let denom = 10u128
            .checked_pow(frac_len)
            .ok_or_else(|| format!("非法时长 `{s}`：期望形如 `10s`、`500ms`、`2m`"))?;
        let frac_ms = frac
            .checked_mul(multiplier_ms as u128)
            .and_then(|v| v.checked_div(denom))
            .ok_or_else(|| format!("时长超出范围 `{s}`（期望形如 `10s`、`500ms`、`2m`）"))?
            as u64;
        whole_ms
            .checked_add(frac_ms)
            .ok_or_else(|| format!("时长超出范围 `{s}`（期望形如 `10s`、`500ms`、`2m`）"))
    }

    /// 把时长串切成 (整数部分, 小数部分, 单位部分)。
    ///
    /// 整数部分是首个非 ASCII 数字/小数点前的数字；小数部分是小数点后的
    /// 连续数字（无小数点则为空）；单位部分是剩余部分，交由调用方 `trim`。
    fn split_duration(s: &str) -> (&str, &str, &str) {
        let bytes = s.as_bytes();
        let whole_end = bytes
            .iter()
            .position(|&b| !b.is_ascii_digit())
            .unwrap_or(bytes.len());
        if bytes.get(whole_end) == Some(&b'.')
            && bytes.get(whole_end + 1).is_some_and(|b| b.is_ascii_digit())
        {
            let frac_end = bytes[whole_end + 1..]
                .iter()
                .position(|&b| !b.is_ascii_digit())
                .map(|i| whole_end + 1 + i)
                .unwrap_or(bytes.len());
            (&s[..whole_end], &s[whole_end + 1..frac_end], &s[frac_end..])
        } else {
            (&s[..whole_end], "", &s[whole_end..])
        }
    }

    #[cfg(test)]
    mod tests {
        use super::parse_duration;

        #[test]
        fn parses_duration_units_to_ms() {
            assert_eq!(parse_duration("10s").unwrap(), 10_000);
            assert_eq!(parse_duration("500ms").unwrap(), 500);
            assert_eq!(parse_duration("2m").unwrap(), 120_000);
            assert_eq!(parse_duration("1h").unwrap(), 3_600_000);
            // 裸数字 = 毫秒，与 `--timeout-ms`/`timeout_ms` 语义一致。
            assert_eq!(parse_duration("15000").unwrap(), 15_000);
            // 大小写不敏感，前后空白容忍。
            assert_eq!(parse_duration(" 3S ").unwrap(), 3_000);
            // 数字与单位之间的空白容忍。
            assert_eq!(parse_duration("1 s").unwrap(), 1_000);
            // 小数秒折算为毫秒。
            assert_eq!(parse_duration("1.5s").unwrap(), 1_500);
            assert_eq!(parse_duration("0.25s").unwrap(), 250);
            // 长小数按毫秒精度截断，不溢出（审查项）。
            assert_eq!(parse_duration("0.9999999999999999999s").unwrap(), 999);
            // m/h 单位小数全精度折算（u128，不截断位数，无 off-by-1ms）。
            assert_eq!(parse_duration("1.1234837m").unwrap(), 67_409);
            assert_eq!(parse_duration("0.12346112h").unwrap(), 444_460);
        }

        #[test]
        fn rejects_invalid_duration() {
            assert!(parse_duration("").is_err());
            assert!(parse_duration("abc").is_err());
            assert!(parse_duration("10x").is_err());
            assert!(parse_duration("-5s").is_err());
            // 小数点后无数字仍按非法输入报错（审查项：不回退旧语义）。
            assert!(parse_duration("1.s").is_err());
            assert!(parse_duration("1.").is_err());
            assert!(parse_duration("18446744073709551616s").is_err());
            assert!(parse_duration("18446744073709551615s").is_err());
        }

        #[test]
        fn empty_or_whitespace_input_yields_readable_error() {
            // 空串/仅空白输入报错串应为可读提示，而非空反引号。
            for spec in ["", "   ", "\t\n", "  "] {
                let err = parse_duration(spec).unwrap_err();
                assert!(!err.contains("``"), "{spec:?} -> {err}");
                assert!(err.contains("空时长串"), "{spec:?} -> {err}");
            }
        }

        #[test]
        fn unit_error_trims_leading_whitespace() {
            // 非法单位提示串不应含前导空白。
            let err = parse_duration("1 x").unwrap_err();
            assert!(!err.contains("` x"), "{err}");
            assert!(err.contains("`x`"), "{err}");
        }

        #[test]
        fn bare_numeric_error_trims_leading_whitespace() {
            // 无数字前缀输入（仅空白+单位）报错提示串不应含前导空白。
            let err = parse_duration(" s").unwrap_err();
            assert!(!err.contains("` s"), "{err}");
            assert!(err.contains("`s`"), "{err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn window_op_kind_snake_case() {
        assert_eq!(
            serde_json::to_value(WindowOpKind::Minimize).expect("ser"),
            json!("minimize")
        );
        assert_eq!(
            serde_json::to_value(WindowOpKind::Restore).expect("ser"),
            json!("restore")
        );
        assert_eq!(
            serde_json::from_value::<WindowOpKind>(json!("restore")).expect("de"),
            WindowOpKind::Restore
        );
        assert_eq!(
            serde_json::from_value::<WindowOpKind>(json!("focus")).expect("de"),
            WindowOpKind::Focus
        );
    }

    /// daemon windows_list 只发 native_id/title/app_id/pid
    /// 逐项，from_cache 仅在响应外层。WindowEntry 必须能从 daemon 实际发送的
    /// 逐项 JSON 反序列化——逐项 from_cache 字段会导致 missing field 反序列化失败。
    #[test]
    fn window_entry_deserializes_daemon_item_shape() {
        let item = json!({
            "native_id": "0x1200009",
            "title": "Editor — main.rs",
            "app_id": "org.kde.kate",
            "pid": 4242
        });
        let w: WindowEntry = serde_json::from_value(item).expect("de");
        assert_eq!(w.native_id, "0x1200009");
        assert_eq!(w.pid, 4242);
    }

    /// 旧 daemon 9 字段条目（无新增字段）反序列化：新字段落默认值，不硬失败。
    #[test]
    fn window_entry_defaults_new_fields_when_absent() {
        let item = json!({
            "native_id": "0x1200009",
            "title": "Editor — main.rs",
            "app_id": "org.kde.kate",
            "pid": 4242,
            "x": 0,
            "y": 0,
            "width": 800,
            "height": 600,
            "workspace": null
        });
        let w: WindowEntry = serde_json::from_value(item).expect("de");
        assert_eq!(w.stacking_order, 0);
        assert_eq!(w.states, Vec::<String>::new());
        assert_eq!(w.window_type, "");
        assert!(!w.keep_above);
    }

    /// 新 daemon 条目携带 4 个新增字段，反序列化后逐字段保留（值形状与
    /// `windows info` 一致：states/window_type 为 PascalCase 串）。
    #[test]
    fn window_entry_deserializes_new_fields() {
        let item = json!({
            "native_id": "0x1200009",
            "title": "Editor — main.rs",
            "app_id": "org.kde.kate",
            "pid": 4242,
            "x": 10,
            "y": 20,
            "width": 800,
            "height": 600,
            "workspace": "1",
            "stacking_order": 3,
            "states": ["Maximized", "FullScreen"],
            "window_type": "Normal",
            "keep_above": true
        });
        let w: WindowEntry = serde_json::from_value(item).expect("de");
        assert_eq!(w.stacking_order, 3);
        assert_eq!(
            w.states,
            vec!["Maximized".to_string(), "FullScreen".to_string()]
        );
        assert_eq!(w.window_type, "Normal");
        assert!(w.keep_above);
    }

    /// 响应外层 from_cache 仍可解析——它是查询结果级别字段，不属于逐项条目。
    #[test]
    fn windows_list_response_carries_top_level_from_cache() {
        let resp = json!({
            "windows": [
                {"native_id": "a", "title": "T", "app_id": "app", "pid": 1}
            ],
            "from_cache": true
        });
        #[derive(serde::Deserialize)]
        struct W {
            windows: Vec<WindowEntry>,
            from_cache: bool,
        }
        let w: W = serde_json::from_value(resp).expect("de");
        assert!(w.from_cache);
        assert_eq!(w.windows.len(), 1);
    }

    #[test]
    fn request_roundtrip_preserves_fields() {
        let r = Request::new(
            7,
            method::WINDOWS_LIST,
            serde_json::json!({"filter": "kate"}),
        );
        assert_eq!(Request::from_line(&r.to_line()).expect("parse"), r);
    }

    #[test]
    fn request_without_params_omits_field() {
        let r = Request::without_params(1, method::DOCTOR);
        assert!(!r.to_line().contains("params"));
        assert_eq!(Request::from_line(&r.to_line()).expect("parse"), r);
    }

    #[test]
    fn request_rejects_wrong_version() {
        assert!(Request::from_line(r#"{"jsonrpc":"1.0","id":1,"method":"x"}"#).is_err());
    }

    #[test]
    fn response_ok_and_err_roundtrip() {
        let ok = Response::ok(3, json!({"windows": []}));
        assert!(ok.error.is_none());
        assert_eq!(Response::from_line(&ok.to_line()).expect("parse"), ok);

        let err = Response::err(3, RpcErrorCode::NotFound, "window gone");
        assert!(err.result.is_none());
        assert_eq!(
            err.error.as_ref().expect("err").code,
            RpcErrorCode::NotFound as i32
        );
        assert_eq!(Response::from_line(&err.to_line()).expect("parse"), err);
    }

    #[test]
    fn input_params_deserializes_kinds() {
        let v = json!({"kind": "type_text", "payload": {"text": "hi"}});
        let p: InputParams = serde_json::from_value(v).expect("de");
        assert_eq!(p.kind, InputKind::TypeText);
        assert_eq!(p.payload["text"], "hi");
    }

    #[test]
    fn capture_params_carries_area() {
        let v = json!({"area": [0, 0, 800, 600], "output_path": "/tmp/s.ppm"});
        let p: CaptureParams = serde_json::from_value(v).expect("de");
        assert_eq!(p.area, Some([0, 0, 800, 600]));
        assert_eq!(p.window, None);
    }

    /// 混合版本兼容：旧 daemon 发布尔 `capabilities` 值、新
    /// daemon 发 snake_case 字符串，`CapabilityStatus` 两种都收，且新线格式
    /// 字符串往返稳定。
    #[test]
    fn capability_status_roundtrips_bool_and_snake_case() {
        // 旧布尔 JSON → 枚举。
        assert_eq!(
            serde_json::from_value::<CapabilityStatus>(json!(true)).expect("de bool"),
            CapabilityStatus::Enabled
        );
        assert_eq!(
            serde_json::from_value::<CapabilityStatus>(json!(false)).expect("de bool"),
            CapabilityStatus::Disabled
        );
        // 新 snake_case 字符串 → 枚举。
        assert_eq!(
            serde_json::from_value::<CapabilityStatus>(json!("lazy")).expect("de str"),
            CapabilityStatus::Lazy
        );
        // 枚举 → snake_case 字符串，且能原样反序列化回来。
        for status in [
            CapabilityStatus::Enabled,
            CapabilityStatus::Disabled,
            CapabilityStatus::Lazy,
        ] {
            let v = serde_json::to_value(status).expect("ser");
            assert!(v.is_string(), "serialized must be a string, got {v}");
            assert_eq!(
                serde_json::from_value::<CapabilityStatus>(v).expect("de roundtrip"),
                status
            );
        }
    }

    /// 旧 daemon 不带 `backend` 字段：新客户端按 `None` 解析为「未上报」，
    /// 不推断任何具体后端；新线格式原样保留后端身份。
    #[test]
    fn info_result_defaults_missing_backend_and_roundtrips_reported_backend() {
        let legacy = json!({
            "detection": "legacy daemon",
            "capabilities": [["window_management", true]],
        });
        let r: InfoResult = serde_json::from_value(legacy).expect("legacy InfoResult");
        assert_eq!(r.backend, None);

        let r = InfoResult {
            detection: "KDE (wayland)".into(),
            backend: Some("kwin-compositor".into()),
            capabilities: Vec::new(),
        };
        let v = serde_json::to_value(&r).expect("InfoResult serializable");
        assert_eq!(v["backend"], "kwin-compositor");
        let roundtrip: InfoResult = serde_json::from_value(v).expect("InfoResult roundtrip");
        assert_eq!(roundtrip, r);
    }

    /// extension.* 结果结构往返稳定：CLI 从 daemon JSON 反序列化，
    /// `note` 缺省为 null 亦能解析（部分成功场景）。
    #[test]
    fn extension_status_roundtrips() {
        let s = ExtensionStatus {
            id: "agent-shell-bridge@tsic.top".into(),
            installed: true,
            enabled: true,
            dir: Some(
                "/home/u/.local/share/gnome-shell/extensions/agent-shell-bridge@tsic.top".into(),
            ),
            note: None,
        };
        let v = serde_json::to_value(&s).expect("ser");
        let back: ExtensionStatus = serde_json::from_value(v).expect("de");
        assert_eq!(back, s);
        // note 缺省字段 → None。
        let minimal: ExtensionStatus = serde_json::from_value(json!({
            "id": "agent-shell-bridge@tsic.top",
            "installed": false,
            "enabled": false,
            "dir": null,
        }))
        .expect("de minimal");
        assert_eq!(minimal.note, None);
    }

    /// 事件通知没有 `id` 字段：接收端据此与请求响应区分（§22.5 D4）。
    #[test]
    fn notification_has_no_id_and_roundtrips_params() {
        let notification =
            Notification::event(json!({"category": "window", "event": "WindowOpened"}));
        assert_eq!(notification.method, method::EVENTS_NOTIFY);
        let line = notification.to_line();
        assert!(
            !line.contains("\"id\""),
            "notifications must not carry an id: {line}"
        );
        let parsed: Notification = serde_json::from_str(&line).expect("notification parses");
        assert_eq!(parsed, notification);
        assert_eq!(parsed.params["event"], "WindowOpened");
    }

    /// 两侧的解析错误必须指明朝向，便于区分「daemon 发坏帧」与「CLI 发坏帧」。
    #[test]
    fn request_and_response_parse_errors_name_the_direction() {
        assert!(Request::from_line("not json")
            .expect_err("garbage request must fail")
            .contains("bad request line"));
        assert!(Response::from_line("not json")
            .expect_err("garbage response must fail")
            .contains("bad response line"));
    }

    /// 错误码线格式：规范保留段 + 项目自定义段不得漂移。
    #[test]
    fn error_codes_keep_the_wire_contract() {
        assert_eq!(RpcErrorCode::ParseError as i32, -32700);
        assert_eq!(RpcErrorCode::InvalidRequest as i32, -32600);
        assert_eq!(RpcErrorCode::InvalidParams as i32, -32602);
        assert_eq!(RpcErrorCode::InternalError as i32, -32603);
        assert_eq!(RpcErrorCode::DaemonUnavailable as i32, 1001);
        assert_eq!(RpcErrorCode::MethodNotFound as i32, 1008);

        let value =
            serde_json::to_value(Response::err(1, RpcErrorCode::InvalidParams, "bad params"))
                .expect("response serializes");
        assert_eq!(value["error"]["code"], -32602);
        assert_eq!(value["error"]["message"], "bad params");
        assert!(
            value["error"].get("data").is_none(),
            "absent data must be omitted: {value}"
        );
    }

    /// 截图等待预算的显式值与缺省值都保持线格式兼容。
    #[test]
    fn capture_params_carry_wait_budget() {
        let params = CaptureParams {
            window: Some("0x1".into()),
            area: None,
            output_path: "/tmp/x.ppm".into(),
            wait_ms: Some(1_500),
        };
        let roundtrip: CaptureParams =
            serde_json::from_value(serde_json::to_value(&params).expect("ser"))
                .expect("de roundtrip");
        assert_eq!(roundtrip, params);

        let legacy: CaptureParams =
            serde_json::from_value(json!({"output_path": "/tmp/y.ppm"})).expect("de legacy");
        assert_eq!(
            legacy.wait_ms, None,
            "missing wait_ms is the daemon default"
        );
    }

    /// 冷窗口缓存时省略 `windows_cached`，不输出恒 0 的误导值。
    #[test]
    fn daemon_status_omits_absent_cache_count() {
        let value = serde_json::to_value(DaemonStatusResult {
            running: true,
            windows_cached: None,
            subscribers: 2,
            ime_engine: None,
        })
        .expect("ser");
        assert!(value.get("windows_cached").is_none(), "{value}");
        assert_eq!(value["subscribers"], 2);

        let back: DaemonStatusResult = serde_json::from_value(json!({
            "running": false,
            "subscribers": 0,
            "ime_engine": "pinyin"
        }))
        .expect("de");
        assert_eq!(back.windows_cached, None);
        assert_eq!(back.ime_engine.as_deref(), Some("pinyin"));
    }

    /// daemon 二进制定位失败时列出搜索过的目录（错误必须可排障）。
    #[test]
    fn find_daemon_binary_reports_searched_candidates() {
        let missing = "/nonexistent/agent-shell-test-target";
        match daemon_bin::find_daemon_binary(&[missing]) {
            Ok(path) => assert!(
                path.ends_with(daemon_bin::NAME),
                "found path must point at the daemon binary: {path}"
            ),
            Err(error) => {
                assert!(error.contains(daemon_bin::NAME), "{error}");
                assert!(error.contains(missing), "must list searched dirs: {error}");
            }
        }
    }
}
