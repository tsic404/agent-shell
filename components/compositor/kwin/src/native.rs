//! KWin 原生 D-Bus 通道（设计文档 §7.7 / §21.36.2，`native.rs`）。
//!
//! KWin 5.x 的 Wayland 会话可能不注册 `/Scripting` 对象路径（DDE 20 /
//! uos-PC 实测 kwin_wayland 5.27.2），此时 Scripting 桥接的 `loadScript`
//! 整体不可用。本模块提供不依赖 Scripting 的原生 `org.kde.KWin` 通道：
//!
//! - 窗口信息：`org.kde.KWin` `/KWin` 的 `getWindowInfo(uuid) -> a{sv}`
//!   （KWin 5.27 起存在；KWin 5.0 仅 `queryWindowInfo` 交互选窗，不可用于枚举）；
//! - 工作区：`org.kde.KWin.VirtualDesktopManager` 的 `desktops`（`a(uss)`，
//!   每项 `(position, id, name)`）与 `current`（当前桌面 id）属性。
//!
//! 窗口 uuid 枚举不由本模块承担——由 `wayland::WindowManagement` 的
//! `get_stacking_order`（`org_kde_plasma_window_management` v17+）经
//! wl_registry 枚举，本模块按 uuid 回读详情，二者组合等价于 Scripting
//! `list_windows.js` 的 `workspace.windowList()`。

use std::collections::HashMap;

use agent_shell_core::types::{DesktopEnvironment, Rect, WindowId, WindowInfo, WindowState};
use zbus::zvariant::{ObjectPath, OwnedValue};
use zbus::{Connection, Proxy};

use crate::error::{KWinError, Result};

/// `org.kde.KWin` 原生接口对象路径（`/KWin`，与 Scripting 的 `/Scripting` 并列）。
pub const KWIN_PATH: &str = "/KWin";
/// `org.kde.KWin` 原生接口名。
pub const KWIN_IFACE: &str = "org.kde.KWin";
/// `org.kde.KWin.VirtualDesktopManager` 对象路径（KWin 5.27 `virtualdesktopmanageradaptor`）。
pub const VD_PATH: &str = "/VirtualDesktopManager";
/// `org.kde.KWin.VirtualDesktopManager` 接口名。
pub const VD_IFACE: &str = "org.kde.KWin.VirtualDesktopManager";

/// 单窗详情 `getWindowInfo(uuid) -> a{sv}` 的解析结果 → core [`WindowInfo`]。
///
/// 字段取自 KWin `dbusinterface.cpp` `clientToVariantMap`：`caption` /
/// `resourceClass` / `resourceName` / `desktopFile` / `uuid` / `desktops`（桌面
/// id 数组）/ `minimized` / `maximizeHorizontal` / `maximizeVertical` /
/// `fullscreen` / `keepAbove` / `type`（`NET::WindowType` 整数枚举）。几何字段
/// `x`/`y`/`width`/`height` 由 `QRect` 序列化为 double（company-04 aarch64
/// 实测 `"x" d 242`），以 [`as_coord_i32`] 宽容归一化为 i32。该 map **不含
/// pid**（KWin 未导出），`pid` 恒 0；缺失字段按默认值兜底（同 Scripting 口径）。
///
/// `uuid` 缺失返回 `None`——调用方按 uuid 枚举，回读结果必须可回溯到该 uuid，
/// 否则是竞态（窗口已销毁）而非可渲染的窗口条目。
pub fn parse_window(map: &HashMap<String, OwnedValue>, stacking_order: u32) -> Option<WindowInfo> {
    let id_str = map.get("uuid").and_then(as_string)?;

    let rect = |kx: &str, ky: &str, kw: &str, kh: &str| Rect {
        x: map.get(kx).and_then(as_coord_i32).unwrap_or(0),
        y: map.get(ky).and_then(as_coord_i32).unwrap_or(0),
        width: map.get(kw).and_then(as_coord_i32).unwrap_or(0),
        height: map.get(kh).and_then(as_coord_i32).unwrap_or(0),
    };

    let mut states = Vec::new();
    if map.get("minimized").and_then(as_bool).unwrap_or(false) {
        states.push(WindowState::Minimized);
    }
    if map
        .get("maximizeHorizontal")
        .and_then(as_bool)
        .unwrap_or(false)
        || map
            .get("maximizeVertical")
            .and_then(as_bool)
            .unwrap_or(false)
    {
        states.push(WindowState::Maximized);
    }
    if map.get("fullscreen").and_then(as_bool).unwrap_or(false) {
        states.push(WindowState::FullScreen);
    }
    if states.is_empty() {
        states.push(WindowState::Normal);
    }

    let workspace_id = map
        .get("desktops")
        .and_then(as_string_vec)
        .and_then(|v| v.into_iter().next())
        .map(|id| agent_shell_core::types::WorkspaceId {
            native_id: id,
            de_type: DesktopEnvironment::KDE,
        });

    Some(WindowInfo {
        id: WindowId {
            native_id: id_str,
            de_type: DesktopEnvironment::KDE,
        },
        title: map.get("caption").and_then(as_string).unwrap_or_default(),
        app_id: map
            .get("resourceClass")
            .and_then(as_string)
            .unwrap_or_default(),
        // clientToVariantMap 不导出 pid（见模块 doc）。
        pid: None,
        geometry: rect("x", "y", "width", "height"),
        // KWin 原生通道不提供 frameGeometry；置 default（全零）表示未知，
        // 与 X11 EWMH `x11_build_window_info` 的口径一致——不得把内容几何
        // 误报为外框。
        frame_geometry: Rect::default(),
        states,
        workspace_id,
        monitor_id: None,
        stacking_order,
        desktop_file: map
            .get("desktopFile")
            .and_then(as_string)
            .filter(|s| !s.is_empty()),
        window_type: map
            .get("type")
            .and_then(as_i32)
            .map(parse_window_type_int)
            .unwrap_or(agent_shell_core::types::WindowType::Unknown),
        icon_geometry: None,
        keep_above: map.get("keepAbove").and_then(as_bool).unwrap_or(false),
    })
}

/// KWin `NET::WindowType` 整数枚举 → core [`WindowType`]。
///
/// `clientToVariantMap` 的 `type` 字段是 `NET::WindowType`（`netwm_def.h`）
/// 整数值，非字符串——枚举值归一化到 core 窗口类型（与 Scripting
/// `parse_window_type` 的字符串映射对齐）。未知/未定义值归 `Unknown`。
fn parse_window_type_int(t: i32) -> agent_shell_core::types::WindowType {
    use agent_shell_core::types::WindowType;
    match t {
        0 => WindowType::Normal,        // NET::Normal
        1 => WindowType::Desktop,       // NET::Desktop
        2 => WindowType::Dock,          // NET::Dock
        4 => WindowType::DropdownMenu,  // NET::Menu（tear-off menu）
        5 => WindowType::Dialog,        // NET::Dialog
        8 => WindowType::Utility,       // NET::Utility
        9 => WindowType::Splash,        // NET::Splash
        10 => WindowType::DropdownMenu, // NET::DropdownMenu
        12 => WindowType::Tooltip,      // NET::Tooltip
        13 => WindowType::Notification, // NET::Notification
        _ => WindowType::Unknown,
    }
}

/// `org.kde.KWin` 原生通道（非 Scripting）：两个裸 proxy 分别挂
/// `/KWin`（窗口方法）与 `/VirtualDesktopManager`（工作区属性）。
///
/// 用裸 [`Proxy`] 而非 `#[zbus::proxy]`——`getWindowInfo` 返回 `a{sv}`，裸
/// proxy 直接把回执 body 反序列化为 `HashMap<String, OwnedValue>`，比生成
/// trait 的类型别名更直观，也便于把「uuid 不存在」与「服务不可达」分开处理。
pub struct KWinNative {
    /// `/KWin` · `org.kde.KWin`（getWindowInfo 等窗口方法）。
    inner: Proxy<'static>,
    /// `/VirtualDesktopManager` · `org.kde.KWin.VirtualDesktopManager`（工作区）。
    vd: Proxy<'static>,
}

impl KWinNative {
    /// 建代理：`org.kde.KWin` 的 `/KWin` 与 `/VirtualDesktopManager` 两个对象。
    /// 各自持有一份 `Connection` clone 保活（`Connection` 内部 Arc，开销可忽略）。
    pub async fn new(conn: Connection) -> Result<Self> {
        let inner = Proxy::new_owned(
            conn.clone(),
            "org.kde.KWin",
            ObjectPath::try_from(KWIN_PATH)
                .map_err(|e| KWinError::Scripting(format!("bad kwin path: {e}")))?,
            KWIN_IFACE,
        )
        .await
        .map_err(|e| KWinError::Scripting(format!("org.kde.KWin proxy: {e}")))?;
        let vd = Proxy::new_owned(
            conn,
            "org.kde.KWin",
            ObjectPath::try_from(VD_PATH)
                .map_err(|e| KWinError::Scripting(format!("bad vd path: {e}")))?,
            VD_IFACE,
        )
        .await
        .map_err(|e| KWinError::Scripting(format!("VirtualDesktopManager proxy: {e}")))?;
        Ok(Self { inner, vd })
    }

    /// 单窗详情（`getWindowInfo(uuid)`）。uuid 不存在返回空 map（KWin 语义：
    /// `findAbstractClient` 未命中即 `{}`），调用方据此跳过。
    pub async fn window_info(&self, uuid: &str) -> Result<HashMap<String, OwnedValue>> {
        let reply = self
            .inner
            .call_method("getWindowInfo", &(uuid,))
            .await
            .map_err(|e| KWinError::Scripting(format!("getWindowInfo({uuid}): {e}")))?;
        reply
            .body()
            .deserialize::<HashMap<String, OwnedValue>>()
            .map_err(|e| KWinError::Scripting(format!("getWindowInfo reply: {e}")))
    }

    /// `org.kde.KWin.VirtualDesktopManager` 的 `desktops` 属性（`a(uss)`，
    /// 每项 `(position, id, name)`，按 position 升序）。
    ///
    /// 首位是无符号 `u32`：KWin XML 声明 `a(iss)`，但 `DBusDesktopDataStruct.position`
    /// 是 C++ `uint`，QtDBus 用 QVariant 序列化时不强绑定 XML 签名，实际 wire
    /// 为 `a(uss)`（目标机 busctl 实测 `VARIANT "a(uss)"`，UINT32 0/1/2）——
    /// zvariant 严格签名匹配，用 `i32` 读会返回 `incorrect type` 恒失败。
    /// `position` 由调用方转 1 基 `number`。
    pub async fn desktops(&self) -> Result<Vec<(u32, String, String)>> {
        self.vd
            .get_property::<Vec<(u32, String, String)>>("desktops")
            .await
            .map_err(|e| KWinError::Scripting(format!("VirtualDesktopManager.desktops: {e}")))
    }

    /// `org.kde.KWin.VirtualDesktopManager` 的 `current` 属性（当前桌面 id）。
    pub async fn current_desktop(&self) -> Result<String> {
        self.vd
            .get_property::<String>("current")
            .await
            .map_err(|e| KWinError::Scripting(format!("VirtualDesktopManager.current: {e}")))
    }

    /// 激活工作区：解析 id 为已知桌面 id 后写 `VirtualDesktopManager.current`。
    ///
    /// KWin 5.x Scripting 列表返回 1 基数字 id，而原生 `desktops()` 返回 UUID——
    /// 先做数字→UUID 翻译（`desktops()[k-1]`）再做存在性守卫，未知 id 显式
    /// 拒绝。KWin D-Bus 对越界输入语义不一致（有时夹取、有时拒绝），透传会
    /// 让行为随 KWin 版本漂移；拒绝口径与 Scripting 通道「无效输入报错」一致。
    pub async fn set_current_desktop(&self, id: &str) -> Result<()> {
        let desktops = self.desktops().await?;
        let resolved = resolve_desktop_id(&desktops, id)
            .ok_or_else(|| KWinError::Scripting(format!("workspace not found: {id}")))?;
        self.vd
            .set_property("current", resolved)
            .await
            .map_err(|e| KWinError::Scripting(format!("VirtualDesktopManager.set current: {e}")))
    }

    /// 原生工作区列表：`desktops`（`a(uss)` → `(position, id, name)`）+ `current`
    /// 组装 core [`WorkspaceInfo`]。`native_id` 取桌面 id（与 `getWindowInfo`
    /// 返回的 `desktops` 数组同源），`number` 取 position+1——`position` 是
    /// `x11DesktopNumber() - 1`（0 基，KWin `desktopCreated`/`desktops` 实测），
    /// 而 core `number` 与 X11/Scripting 口径一致为 1 基。
    ///
    /// `current` 读取失败直接传播——`.ok()` 吞错误会把全部工作区误报为
    /// inactive，误导调用方。
    pub async fn workspaces(&self) -> Result<Vec<agent_shell_core::types::WorkspaceInfo>> {
        use agent_shell_core::types::{DesktopEnvironment, WorkspaceId, WorkspaceInfo};
        let desktops = self.desktops().await?;
        let current = self.current_desktop().await?;
        Ok(desktops
            .into_iter()
            .map(|(position, id, name)| WorkspaceInfo {
                id: WorkspaceId {
                    native_id: id.clone(),
                    de_type: DesktopEnvironment::KDE,
                },
                name,
                number: position.saturating_add(1),
                is_active: current == id,
                monitor_ids: Vec::new(),
                window_ids: Vec::new(),
            })
            .collect())
    }
}

/// `OwnedValue` → `bool`（`minimized` / `fullscreen` 等布尔字段）。
fn as_bool(v: &OwnedValue) -> Option<bool> {
    v.downcast_ref::<bool>().ok()
}

/// `OwnedValue` → `i32`（`type` 字段；QVariantMap 的 int 均为 32 位）。
fn as_i32(v: &OwnedValue) -> Option<i32> {
    v.downcast_ref::<i32>().ok()
}

/// `OwnedValue` → `i32`（几何/坐标字段）。
///
/// KWin `clientToVariantMap` 把 `QRect` 的几何序列化为 double（company-04
/// aarch64 实测 `"x" d 242`），QVariant int 则为 32 位——几何按 f64/i64/i32
/// 三种形态归一化为 i32。仅 `downcast_ref::<i32>` 会在 double 形态得
/// `IncorrectType`，几何恒 0。
fn as_coord_i32(v: &OwnedValue) -> Option<i32> {
    v.downcast_ref::<f64>()
        .ok()
        .map(|f| f as i32)
        .or_else(|| v.downcast_ref::<i64>().ok().map(|i| i as i32))
        .or_else(|| v.downcast_ref::<i32>().ok())
}

/// `OwnedValue` → `String`（caption / resourceClass / uuid 等）。
fn as_string(v: &OwnedValue) -> Option<String> {
    v.downcast_ref::<String>().ok()
}

/// `OwnedValue` → `Vec<String>`（`desktops` 字段，QStringList → `as`）。
///
/// zvariant 无 `TryFrom<&Value> for Vec<String>`——数组以 `Value::Array` 呈现，
/// 先匹配取 `Array`，再逐元素 `downcast_ref::<String>` 转出。
fn as_string_vec(v: &OwnedValue) -> Option<Vec<String>> {
    let inner: &zbus::zvariant::Value<'static> = v;
    match inner {
        zbus::zvariant::Value::Array(arr) => arr
            .inner()
            .iter()
            .map(|e| e.downcast_ref::<String>().ok())
            .collect(),
        _ => None,
    }
}

/// 输入 id → `desktops`（`a(uss)` → `(position, id, name)`）中的桌面 id（纯函数，可单测）。
///
/// 直接 UUID 命中则原样返回；否则按 KWin 5.x Scripting 列表的 1 基数字 id
/// 口径翻译为 `desktops()[k-1]` 的 UUID；其余返回 None（未知/越界 id）。
fn resolve_desktop_id<'a>(desktops: &'a [(u32, String, String)], id: &str) -> Option<&'a str> {
    if let Some((_, did, _)) = desktops.iter().find(|(_, did, _)| did == id) {
        return Some(did.as_str());
    }
    let k: usize = id.parse().ok()?;
    desktops
        .get(k.checked_sub(1)?)
        .map(|(_, did, _)| did.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shell_core::types::WindowState;
    use std::sync::Arc;

    use crate::dbus_bridge::tests::TestBus;

    #[derive(Clone)]
    struct FakeKWinApi {
        info: Arc<std::sync::Mutex<HashMap<String, HashMap<String, OwnedValue>>>>,
        _conn: Connection,
    }

    #[zbus::interface(name = "org.kde.KWin")]
    impl FakeKWinApi {
        #[zbus(name = "getWindowInfo")]
        fn get_window_info(&self, uuid: String) -> HashMap<String, OwnedValue> {
            self.info
                .lock()
                .unwrap()
                .get(&uuid)
                .cloned()
                .unwrap_or_default()
        }
    }

    #[derive(Clone)]
    struct FakeVdm {
        desktops: Vec<(u32, String, String)>,
        current: Arc<std::sync::Mutex<String>>,
        _conn: Connection,
    }

    #[zbus::interface(name = "org.kde.KWin.VirtualDesktopManager")]
    impl FakeVdm {
        #[zbus(property, name = "desktops")]
        fn desktops(&self) -> Vec<(u32, String, String)> {
            self.desktops.clone()
        }

        #[zbus(property, name = "current")]
        fn current(&self) -> String {
            self.current.lock().unwrap().clone()
        }

        #[zbus(property, name = "current")]
        fn set_current(&self, value: String) {
            *self.current.lock().unwrap() = value;
        }
    }

    /// 在私有 bus 上注册假 `/KWin` + `/VirtualDesktopManager`，返回原生通道
    /// 与当前桌面 id 观测点。
    async fn native_with_fake(
        bus: &TestBus,
        info: HashMap<String, HashMap<String, OwnedValue>>,
    ) -> (KWinNative, Arc<std::sync::Mutex<String>>) {
        let service_conn = bus.connect().await;
        let current = Arc::new(std::sync::Mutex::new("vd-uuid-1".to_string()));
        service_conn
            .object_server()
            .at(
                KWIN_PATH,
                FakeKWinApi {
                    info: Arc::new(std::sync::Mutex::new(info)),
                    _conn: service_conn.clone(),
                },
            )
            .await
            .expect("register /KWin");
        service_conn
            .object_server()
            .at(
                VD_PATH,
                FakeVdm {
                    desktops: vec![
                        (0, "vd-uuid-1".to_string(), "Desktop 1".to_string()),
                        (1, "vd-uuid-2".to_string(), "Desktop 2".to_string()),
                    ],
                    current: Arc::clone(&current),
                    _conn: service_conn.clone(),
                },
            )
            .await
            .expect("register /VirtualDesktopManager");
        service_conn
            .request_name("org.kde.KWin")
            .await
            .expect("claim org.kde.KWin");
        let client_conn = bus.connect().await;
        let native = KWinNative::new(client_conn)
            .await
            .expect("native proxies build");
        (native, current)
    }

    /// `getWindowInfo` 的 a{sv} 回执直接反序列化为变体映射；未知 uuid 为空 map。
    #[tokio::test]
    async fn window_info_roundtrips_variant_map() {
        let bus = TestBus::start().await;
        let mut info = HashMap::new();
        let mut entry = HashMap::new();
        entry.insert("uuid".to_string(), s("u-1"));
        entry.insert("caption".to_string(), s("Terminal"));
        entry.insert("x".to_string(), OwnedValue::from(10.0_f64));
        info.insert("u-1".to_string(), entry);
        let (native, _) = native_with_fake(&bus, info).await;

        let map = native.window_info("u-1").await.expect("getWindowInfo");
        assert_eq!(
            map.get("caption").and_then(as_string).as_deref(),
            Some("Terminal")
        );
        assert_eq!(map.get("x").and_then(as_coord_i32), Some(10));

        let missing = native.window_info("nope").await.expect("empty map");
        assert!(missing.is_empty());
    }

    /// VirtualDesktopManager 属性：desktops 的 a(uss) 与 current 原样回读。
    #[tokio::test]
    async fn desktops_and_current_properties_roundtrip() {
        let bus = TestBus::start().await;
        let (native, _) = native_with_fake(&bus, HashMap::new()).await;
        assert_eq!(
            native.desktops().await.expect("desktops"),
            vec![
                (0, "vd-uuid-1".to_string(), "Desktop 1".to_string()),
                (1, "vd-uuid-2".to_string(), "Desktop 2".to_string()),
            ]
        );
        assert_eq!(
            native.current_desktop().await.expect("current"),
            "vd-uuid-1"
        );
    }

    /// 工作区装配：number = position + 1，当前 id 即 is_active。
    #[tokio::test]
    async fn workspaces_assembles_numbers_and_active_flag() {
        let bus = TestBus::start().await;
        let (native, _) = native_with_fake(&bus, HashMap::new()).await;
        let ws = native.workspaces().await.expect("workspaces");
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0].number, 1);
        assert!(ws[0].is_active);
        assert_eq!(ws[0].name, "Desktop 1");
        assert_eq!(ws[1].number, 2);
        assert!(!ws[1].is_active);
    }

    /// 数字 id 翻译为 UUID 后写 current；未知 id 显式拒绝，不交给 KWin 夹取。
    #[tokio::test]
    async fn set_current_desktop_resolves_ids_and_rejects_unknown() {
        let bus = TestBus::start().await;
        let (native, current) = native_with_fake(&bus, HashMap::new()).await;

        native.set_current_desktop("2").await.expect("numeric id");
        assert_eq!(*current.lock().unwrap(), "vd-uuid-2");

        native
            .set_current_desktop("vd-uuid-1")
            .await
            .expect("uuid id");
        assert_eq!(*current.lock().unwrap(), "vd-uuid-1");

        let err = native
            .set_current_desktop("9")
            .await
            .expect_err("unknown id must fail");
        assert!(
            err.to_string().contains("workspace not found: 9"),
            "got: {err}"
        );
    }

    /// 服务不可达：各 D-Bus 调用报带接口名的 Scripting 错误。
    #[tokio::test]
    async fn unreachable_service_errors_name_the_call() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let native = KWinNative::new(conn).await.expect("proxies build lazily");

        let err = native.window_info("u-1").await.expect_err("no service");
        assert!(err.to_string().contains("getWindowInfo(u-1)"), "got: {err}");
        let err = native.desktops().await.expect_err("no service");
        assert!(
            err.to_string().contains("VirtualDesktopManager.desktops"),
            "got: {err}"
        );
        let err = native.current_desktop().await.expect_err("no service");
        assert!(
            err.to_string().contains("VirtualDesktopManager.current"),
            "got: {err}"
        );
    }
    use zbus::zvariant::{Array, Str, Value};

    fn s(v: &str) -> OwnedValue {
        OwnedValue::from(Str::from(v).to_owned())
    }

    fn string_array(items: &[&str]) -> OwnedValue {
        let elements: Vec<Value<'static>> = items
            .iter()
            .map(|v| Value::Str(Str::from(*v).to_owned()))
            .collect();
        let array = Array::from(elements);
        OwnedValue::try_from(array).expect("build string array OwnedValue")
    }

    /// `getWindowInfo` 的 `clientToVariantMap` 形态 → core `WindowInfo`。
    #[test]
    fn parse_window_maps_kwin_native_fields() {
        let mut map = HashMap::new();
        map.insert("uuid".to_string(), s("{f8b1-..}"));
        map.insert("caption".to_string(), s("Terminal"));
        map.insert("resourceClass".to_string(), s("konsole"));
        map.insert("x".to_string(), OwnedValue::from(10i32));
        map.insert("y".to_string(), OwnedValue::from(20i32));
        map.insert("width".to_string(), OwnedValue::from(800i32));
        map.insert("height".to_string(), OwnedValue::from(600i32));
        map.insert("minimized".to_string(), OwnedValue::from(false));
        map.insert("maximizeHorizontal".to_string(), OwnedValue::from(false));
        map.insert("maximizeVertical".to_string(), OwnedValue::from(false));
        map.insert("fullscreen".to_string(), OwnedValue::from(true));
        map.insert("keepAbove".to_string(), OwnedValue::from(true));
        map.insert("desktopFile".to_string(), s("org.kde.konsole.desktop"));
        map.insert("type".to_string(), OwnedValue::from(0i32));
        map.insert("desktops".to_string(), string_array(&["vd-uuid-1"]));

        let w = parse_window(&map, 3).expect("window must parse");
        assert_eq!(w.id.native_id, "{f8b1-..}");
        assert_eq!(w.title, "Terminal");
        assert_eq!(w.app_id, "konsole");
        // clientToVariantMap 无 pid 字段 → 恒 0。
        assert_eq!(w.pid, None);
        assert_eq!(w.geometry.x, 10);
        assert_eq!(w.geometry.y, 20);
        assert_eq!(w.geometry.width, 800);
        assert_eq!(w.geometry.height, 600);
        assert_eq!(w.stacking_order, 3);
        assert!(w.states.contains(&WindowState::FullScreen));
        assert!(!w.states.contains(&WindowState::Minimized));
        assert!(w.keep_above);
        assert_eq!(
            w.workspace_id.as_ref().map(|w| w.native_id.as_str()),
            Some("vd-uuid-1")
        );
        assert_eq!(w.window_type, agent_shell_core::types::WindowType::Normal);
    }

    /// `getWindowInfo` 真实 wire 形态：几何字段为 double（`"x" d 242`，`QRect`
    /// 序列化）而非 i32——必须宽容归一化回读非零几何，否则 `windows list`
    /// 原生通道恒 0。
    #[test]
    fn parse_window_maps_double_geometry() {
        let mut map = HashMap::new();
        map.insert("uuid".to_string(), s("{f8b1-..}"));
        map.insert("x".to_string(), OwnedValue::from(242.0_f64));
        map.insert("y".to_string(), OwnedValue::from(270.0_f64));
        map.insert("width".to_string(), OwnedValue::from(1676.0_f64));
        map.insert("height".to_string(), OwnedValue::from(900.0_f64));

        let w = parse_window(&map, 0).expect("window must parse");
        assert_ne!(w.geometry, Rect::default(), "geometry must not be all-zero");
        assert_eq!(
            w.geometry,
            Rect {
                x: 242,
                y: 270,
                width: 1676,
                height: 900,
            }
        );
    }

    /// `NET::WindowType` 整数枚举 → core `WindowType`（type 字段是整数非字符串）。
    #[test]
    fn window_type_maps_integer_enum() {
        use agent_shell_core::types::WindowType;
        let mut map = HashMap::new();
        map.insert("uuid".to_string(), s("u-1"));
        map.insert("type".to_string(), OwnedValue::from(13i32)); // NET::Notification
        assert_eq!(
            parse_window(&map, 0).unwrap().window_type,
            WindowType::Notification
        );
        // 字符串 type（错误形态）→ 不命中 as_i32 → Unknown。
        map.insert("type".to_string(), s("normal"));
        assert_eq!(
            parse_window(&map, 0).unwrap().window_type,
            WindowType::Unknown
        );
    }

    /// uuid 缺失 → 竞态（窗口已销毁），跳过而非渲染空 id。
    #[test]
    fn parse_window_without_uuid_is_none() {
        let mut map = HashMap::new();
        map.insert("caption".to_string(), s("orphan"));
        assert!(parse_window(&map, 0).is_none());
    }

    /// 布尔几何字段缺失按默认值兜底；无状态 → Normal。
    #[test]
    fn parse_window_defaults_missing_fields() {
        let mut map = HashMap::new();
        map.insert("uuid".to_string(), s("u-1"));
        let w = parse_window(&map, 0).expect("minimal window");
        assert_eq!(w.geometry, Rect::default());
        assert_eq!(w.states, vec![WindowState::Normal]);
        assert_eq!(w.title, "");
        assert_eq!(w.pid, None);
        assert_eq!(w.window_type, agent_shell_core::types::WindowType::Unknown);
    }

    /// `desktops` wire 签名契约：实际 wire 为 `a(uss)`（C++ uint position，
    /// busctl 实测 VARIANT "a(uss)"），XML 的 `a(iss)` 是误导声明——锁定
    /// 本实现依赖的真实类型选择（用 `i32` 读会 `incorrect type` 恒失败）。
    #[test]
    fn desktops_wire_signature_is_a_uss() {
        use zbus::zvariant::Type;
        assert_eq!(
            Vec::<(u32, String, String)>::SIGNATURE.to_string(),
            "a(uss)",
            "KWin VirtualDesktopManager.desktops actual wire is a(uss)"
        );
        assert_eq!(
            Vec::<(i32, String, String)>::SIGNATURE.to_string(),
            "a(iss)",
            "sanity: i32 position would read a(iss), which mismatches actual wire"
        );
    }

    /// 端到端反序列化：`desktops` 的 `a(uss)` wire 数据只能反序列化为
    /// `Vec<(u32,..)>`，`Vec<(i32,..)>` 因签名不匹配（`a(iss)`）失败——
    /// 上一版用 `i32` 读 `a(uss)` 正是 TC-004 目标机恒失败的根因。
    #[test]
    fn a_uss_wire_data_rejects_i32_position() {
        use zbus::zvariant::serialized::Context;
        use zbus::zvariant::{to_bytes, LE};

        let data: Vec<(u32, String, String)> =
            vec![(1, "vd-1".to_string(), "Desktop 1".to_string())];
        let ctx = Context::new_dbus(LE, 0);
        let bytes = to_bytes(ctx, &data).expect("serialize a(uss)");

        let (back, _): (Vec<(u32, String, String)>, usize) =
            bytes.deserialize().expect("a(uss) -> Vec<(u32,..)>");
        assert_eq!(back, data);

        let err = bytes.deserialize::<(Vec<(i32, String, String)>, usize)>();
        assert!(
            err.is_err(),
            "a(uss) must NOT deserialize into Vec<(i32,..)> (signature mismatch)"
        );
    }

    /// 数字 id → UUID 翻译：KWin 5.x Scripting 列表返回 1 基数字 id，原生
    /// `desktops()` 返回 UUID；`resolve_desktop_id` 闭合该映射（纯函数）。
    #[test]
    fn resolve_desktop_id_translates_numeric_to_uuid() {
        let desktops = vec![
            (0u32, "vd-uuid-1".to_string(), "Desktop 1".to_string()),
            (1u32, "vd-uuid-2".to_string(), "Desktop 2".to_string()),
        ];
        // 直接 UUID 命中，原样返回。
        assert_eq!(
            resolve_desktop_id(&desktops, "vd-uuid-1"),
            Some("vd-uuid-1")
        );
        assert_eq!(
            resolve_desktop_id(&desktops, "vd-uuid-2"),
            Some("vd-uuid-2")
        );
        // 1 基数字 id → desktops()[k-1] 的 UUID。
        assert_eq!(resolve_desktop_id(&desktops, "1"), Some("vd-uuid-1"));
        assert_eq!(resolve_desktop_id(&desktops, "2"), Some("vd-uuid-2"));
        // 越界/非法 → None。
        assert_eq!(resolve_desktop_id(&desktops, "0"), None);
        assert_eq!(resolve_desktop_id(&desktops, "3"), None);
        assert_eq!(resolve_desktop_id(&desktops, ""), None);
        assert_eq!(resolve_desktop_id(&desktops, "abc"), None);
        assert_eq!(resolve_desktop_id(&desktops, "-1"), None);
    }

    /// NET::WindowType 整数表：每个已知值映射到对应 core 类型，未知值 Unknown。
    #[test]
    fn window_type_int_table_maps_every_known_value() {
        use agent_shell_core::types::WindowType;
        let cases = [
            (0, WindowType::Normal),
            (1, WindowType::Desktop),
            (2, WindowType::Dock),
            (4, WindowType::DropdownMenu),
            (5, WindowType::Dialog),
            (8, WindowType::Utility),
            (9, WindowType::Splash),
            (10, WindowType::DropdownMenu),
            (12, WindowType::Tooltip),
            (13, WindowType::Notification),
            (3, WindowType::Unknown),
            (99, WindowType::Unknown),
        ];
        for (raw, want) in cases {
            assert_eq!(parse_window_type_int(raw), want, "type {raw}");
        }
    }

    /// 多状态共存与空 desktopFile 过滤；desktops 非数组时不产生 workspace。
    #[test]
    fn parse_window_combines_states_and_filters_empty_desktop_file() {
        let mut map = HashMap::new();
        map.insert("uuid".to_string(), s("u-1"));
        map.insert("minimized".to_string(), OwnedValue::from(true));
        map.insert("maximizeVertical".to_string(), OwnedValue::from(true));
        map.insert("fullscreen".to_string(), OwnedValue::from(true));
        map.insert("keepAbove".to_string(), OwnedValue::from(false));
        map.insert("desktopFile".to_string(), s(""));
        map.insert("desktops".to_string(), s("not-an-array"));

        let w = parse_window(&map, 0).expect("window");
        assert_eq!(
            w.states,
            vec![
                WindowState::Minimized,
                WindowState::Maximized,
                WindowState::FullScreen
            ]
        );
        assert_eq!(w.desktop_file, None);
        assert_eq!(w.workspace_id, None);
        assert!(!w.keep_above);
    }

    /// 几何坐标的 i64/i32 形态都被归一化；字符串等错误类型被忽略。
    #[test]
    fn coordinate_normalization_accepts_i64_and_i32_but_not_strings() {
        assert_eq!(as_coord_i32(&OwnedValue::from(42_i64)), Some(42));
        assert_eq!(as_coord_i32(&OwnedValue::from(43_i32)), Some(43));
        assert_eq!(as_coord_i32(&s("44")), None);
        assert!(as_string_vec(&s("not-an-array")).is_none());
    }
}
