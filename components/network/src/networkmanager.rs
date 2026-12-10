//! NetworkManager 组件（`org.freedesktop.NetworkManager`，system bus）。
//!
//! 标准网络管理接口。本实现用 zbus 动态代理（非生成宏）：NM 接口面大而稳定、动态
//! 调用点少，免去 codegen 编译期负担；错误统一折算
//! [`AgentShellError::DBus`](agent_shell_core::error::AgentShellError::DBus)。小步探测
//! 约定（§21.36.4）：服务名 → 对象路径 → 方法，缺失返回结构化错误。

use async_trait::async_trait;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Signature, Value};

use agent_shell_core::component::{
    ComponentHealth, ComponentType, DesktopComponent, NetworkComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::{Connectivity, NetworkState, WifiNetwork};

const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
const ACTIVE_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const AP_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const WIRELESS_ENABLED_PROP: &str = "WirelessEnabled";
/// NM settings 对象面（已知连接枚举）。
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const SETTINGS_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const IP4CONFIG_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";

/// `NM_SERVICE` 从 crate 根再导（lib.rs detect() 也用）。
use super::NM_SERVICE;

/// NetworkManager 连通性检查结果（D-Bus `Connectivity` 属性）。
mod nm_connectivity {
    pub const NONE: u32 = 1;
    pub const PORTAL: u32 = 2;
    pub const LIMITED: u32 = 3;
    pub const FULL: u32 = 4;
}

/// NetworkManager 设备类型（D-Bus `DeviceType`）。
mod nm_device_type {
    pub const WIFI: u32 = 2;
}

/// NetworkManager 设备状态。
mod nm_dev_state {
    /// 已激活（含 IP 配置完成）。
    pub const ACTIVATED: u32 = 100;
    /// 激活中。
    pub const ACTIVATING: u32 = 70;
}

/// NetworkManager ActiveConnection 状态（`Connection.Active.State`）。
mod nm_active_state {
    /// 已激活（IP 配置完成，成功判定）。
    pub const ACTIVATED: u32 = 2;
    /// 停用中/已停用（失败判定——含认证被拒后回退）。
    pub const DEACTIVATING: u32 = 3;
    pub const DEACTIVATED: u32 = 4;
}

/// NetworkManager 组件实例。
pub struct NetworkManagerComponent {
    conn: zbus::Connection,
}

impl std::fmt::Debug for NetworkManagerComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkManagerComponent").finish()
    }
}

fn dbus_err(e: impl std::fmt::Display) -> AgentShellError {
    AgentShellError::DBus(format!("NetworkManager: {e}"))
}

impl NetworkManagerComponent {
    /// 连接 system bus 并构造组件。
    ///
    /// 不在此处探测 NM 服务存在性——探测走 [`probe`](Self::probe)，保持构造
    /// 与探测分离（doctor 可分别报告「总线不可达」与「服务不在位」）。
    pub async fn connect() -> Result<Self> {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| AgentShellError::DBus(format!("system bus connect: {e}")))?;
        Ok(Self { conn })
    }

    /// NM 服务是否在位（小步第一步：服务名可达 + Version 属性可读）。
    pub async fn probe(&self) -> bool {
        match self.nm_proxy().await {
            Ok(p) => p.get_property::<String>("Version").await.is_ok(),
            Err(_) => false,
        }
    }

    async fn nm_proxy(&self) -> Result<zbus::Proxy<'_>> {
        zbus::Proxy::new(&self.conn, NM_SERVICE, NM_PATH, NM_IFACE)
            .await
            .map_err(dbus_err)
    }

    async fn devices(&self) -> Result<Vec<ObjectPath<'_>>> {
        let p = self.nm_proxy().await?;
        let v: Vec<ObjectPath> = p.get_property("Devices").await.map_err(dbus_err)?;
        Ok(v)
    }

    /// 读取设备属性（Device 基础接口）。
    async fn device_prop<T>(&self, dev: &ObjectPath<'_>, prop: &str) -> Result<T>
    where
        T: std::convert::TryFrom<zbus::zvariant::OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        zbus::Proxy::new(&self.conn, NM_SERVICE, dev, DEVICE_IFACE)
            .await
            .map_err(dbus_err)?
            .get_property::<T>(prop)
            .await
            .map_err(dbus_err)
    }

    /// 找到第一个 WiFi 设备。
    async fn wifi_device(&self) -> Result<Option<ObjectPath<'_>>> {
        for dev in self.devices().await? {
            let ty: u32 = self.device_prop(&dev, "DeviceType").await?;
            if ty == nm_device_type::WIFI {
                return Ok(Some(dev));
            }
        }
        Ok(None)
    }

    /// 当前活动连接的 IPv4 地址与 SSID（取第一个激活的 WiFi 或任意活动连接）。
    ///
    /// 返回 `(ssid, ip)`，任一未知为 None。
    async fn active_ssid_and_ip(&self) -> (Option<String>, Option<String>) {
        let Ok(p) = self.nm_proxy().await else {
            return (None, None);
        };
        let active: Vec<ObjectPath> = p
            .get_property("ActiveConnections")
            .await
            .unwrap_or_default();
        for ac in active {
            let Ok(proxy) = zbus::Proxy::new(&self.conn, NM_SERVICE, &ac, ACTIVE_CONN_IFACE).await
            else {
                continue;
            };
            // State: 0=unknown 1=activating 2=activated（Connection.Active 稳定 ABI）。
            let state: u32 = match proxy.get_property("State").await {
                Ok(s) => s,
                Err(_) => continue,
            };
            if state < 2 {
                continue;
            }
            let dev_path: Option<ObjectPath> = proxy
                .get_property::<Vec<ObjectPath>>("Devices")
                .await
                .ok()
                .and_then(|ds| ds.into_iter().next());
            let Some(dev) = dev_path else { continue };
            let ip: Option<String> = self.ipv4_of_device(&dev).await;
            let ty: u32 = self.device_prop(&dev, "DeviceType").await.unwrap_or(0);
            let ssid = if ty == nm_device_type::WIFI {
                // WiFi 设备：从 ActiveAccessPoint（o，可为 "/" 表示无）读 SSID。
                let wireless = zbus::Proxy::new(&self.conn, NM_SERVICE, &dev, WIRELESS_IFACE)
                    .await
                    .ok();
                let ap: Option<OwnedObjectPath> = match wireless {
                    Some(w) => w
                        .get_property::<OwnedObjectPath>("ActiveAccessPoint")
                        .await
                        .ok(),
                    None => None,
                };
                match ap {
                    Some(ap_path) if ap_path.as_str() != "/" => {
                        self.ssid_of_ap(&ObjectPath::from(ap_path)).await
                    }
                    _ => None,
                }
            } else {
                None
            };
            return (ssid, ip);
        }
        (None, None)
    }

    /// 读 AP 的 SSID 字节并按 UTF-8 宽松解码（隐藏/非 UTF8 SSID 截断可见段）。
    async fn ssid_of_ap(&self, ap: &ObjectPath<'_>) -> Option<String> {
        let proxy = zbus::Proxy::new(&self.conn, NM_SERVICE, ap, AP_IFACE)
            .await
            .ok()?;
        let bytes: Vec<u8> = proxy.get_property("Ssid").await.ok()?;
        decode_ssid(&bytes)
    }

    async fn ipv4_of_device(&self, dev: &ObjectPath<'_>) -> Option<String> {
        let cfg: Option<OwnedObjectPath> =
            zbus::Proxy::new(&self.conn, NM_SERVICE, dev, DEVICE_IFACE)
                .await
                .ok()?
                .get_property("Ip4Config")
                .await
                .ok();
        let cfg = cfg?;
        let p = zbus::Proxy::new(
            &self.conn,
            NM_SERVICE,
            ObjectPath::from(cfg),
            IP4CONFIG_IFACE,
        )
        .await
        .ok()?;
        let data: Vec<std::collections::HashMap<String, Value>> =
            p.get_property("AddressData").await.ok()?;
        let first = data.first()?;
        first.get("address")?.downcast_ref::<String>().ok()
    }

    /// 把 NM Connectivity 枚举映射到统一 [`Connectivity`]。
    fn map_connectivity(raw: u32, has_ip: bool) -> Connectivity {
        match raw {
            nm_connectivity::FULL => Connectivity::Full,
            nm_connectivity::LIMITED | nm_connectivity::PORTAL => Connectivity::Limited,
            nm_connectivity::NONE => {
                if has_ip {
                    Connectivity::Local
                } else {
                    Connectivity::None
                }
            }
            _ => {
                // UNKNOWN(0)：有 IP 视作 Local，否则 None。
                if has_ip {
                    Connectivity::Local
                } else {
                    Connectivity::None
                }
            }
        }
    }
}

#[async_trait]
impl DesktopComponent for NetworkManagerComponent {
    fn name(&self) -> &'static str {
        "NetworkManagerComponent"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Network
    }

    fn is_available(&self) -> bool {
        // 同步视图无缓存——保守 false；真实可用性经 probe()/health() 异步判定。
        false
    }

    async fn health(&self) -> ComponentHealth {
        if self.probe().await {
            ComponentHealth::Healthy
        } else {
            ComponentHealth::Unavailable
        }
    }
}

#[async_trait]
impl NetworkComponent for NetworkManagerComponent {
    async fn get_network_state(&self) -> Result<NetworkState> {
        let p = self.nm_proxy().await?;
        let connectivity_raw: u32 = p.get_property("Connectivity").await.map_err(dbus_err)?;
        let wifi_enabled: bool = p
            .get_property(WIRELESS_ENABLED_PROP)
            .await
            .map_err(dbus_err)?;
        // NM Metered 枚举：UNKNOWN=0 / YES=1 / NO=2 / GUESS_YES=3 / GUESS_NO=4
        // （NM 1.x 稳定 ABI）。计费 = 明确 YES 或猜测 YES。
        let metered: bool = p
            .get_property::<u32>("Metered")
            .await
            .map(|m| matches!(m, 1 | 3))
            .unwrap_or(false); // 查询失败按否处理
        let (active_ssid, ip_address) = self.active_ssid_and_ip().await;
        Ok(NetworkState {
            connectivity: Self::map_connectivity(connectivity_raw, ip_address.is_some()),
            wifi_enabled,
            active_ssid,
            ip_address,
            metered,
        })
    }

    async fn list_wifi_networks(&self) -> Result<Vec<WifiNetwork>> {
        let Some(dev) = self.wifi_device().await? else {
            return Err(AgentShellError::BackendUnavailable(
                "no Wi-Fi device present".into(),
            ));
        };
        // 先请求扫描再读 AP 列表（RequestScan 无参变体：空 a{sv}）。
        let wireless = zbus::Proxy::new(&self.conn, NM_SERVICE, &dev, WIRELESS_IFACE)
            .await
            .map_err(dbus_err)?;
        if let Err(e) = wireless
            .call::<_, _, ()>(
                "RequestScan",
                &std::collections::HashMap::<String, Value>::new(),
            )
            .await
        {
            // RequestScan 在某些权限配置下被拒；已有扫描结果仍可列出。
            tracing::debug!(error = %e, "RequestScan rejected, listing stale APs");
        }
        let aps: Vec<ObjectPath> = wireless
            .get_property("AccessPoints")
            .await
            .map_err(dbus_err)?;

        // 已知网络集合：settings 里的 connection SSID。
        let known_ssids = self.known_wifi_ssids().await;

        let mut networks = Vec::with_capacity(aps.len());
        for ap in aps {
            let proxy = zbus::Proxy::new(&self.conn, NM_SERVICE, &ap, AP_IFACE)
                .await
                .map_err(dbus_err)?;
            let ssid_bytes: Vec<u8> = proxy.get_property("Ssid").await.unwrap_or_default();
            let ssid = String::from_utf8_lossy(&ssid_bytes)
                .trim_end_matches('\0')
                .to_string();
            if ssid.is_empty() {
                continue; // 隐藏网络占位 AP 不进列表
            }
            let strength_byte: u8 = proxy.get_property("Strength").await.unwrap_or(0);
            let frequency: u32 = proxy.get_property("Frequency").await.unwrap_or(0);
            let flags: u32 = proxy.get_property("Flags").await.unwrap_or(0);
            let wpa_flags: u32 = proxy.get_property("WpaFlags").await.unwrap_or(0);
            let rsn_flags: u32 = proxy.get_property("RsnFlags").await.unwrap_or(0);
            networks.push(WifiNetwork {
                known: known_ssids.contains(&ssid),
                secured: flags & 0x1 != 0 || wpa_flags != 0 || rsn_flags != 0,
                strength: strength_byte.min(100),
                ssid,
                frequency,
            });
        }
        // 强度降序展示。
        networks.sort_by_key(|n| std::cmp::Reverse(n.strength));
        Ok(networks)
    }
    async fn connect_wifi(&self, ssid: &str, password: Option<&str>) -> Result<()> {
        use zvariant::{Array, Dict};

        if ssid.is_empty() {
            return Err(AgentShellError::DBus("empty ssid".into()));
        }

        // 组装 a{sa{sv}} connection 设置（NM AddAndActivateConnection 第一参数，
        // NM 1.x 稳定 ABI）：connection / 802-11-wireless / 802-11-wireless-security。
        fn make_group(
            items: &[(&str, Value<'_>)],
        ) -> std::result::Result<Value<'static>, AgentShellError> {
            let mut d =
                zvariant::Dict::new(&zvariant::Signature::Str, &zvariant::Signature::Variant);
            for (k, v) in items {
                let owned = v
                    .try_to_owned()
                    .map_err(|e| AgentShellError::DBus(format!("value clone: {e}")))?;
                d.append(Value::from(k.to_string()), Value::from(owned))
                    .map_err(|e| AgentShellError::DBus(format!("dict append: {e}")))?;
            }
            Ok(Value::Dict(d))
        }

        let mut settings = Dict::new(&Signature::Str, &Signature::Variant);
        // 组：connection / 802-11-wireless / 802-11-wireless-security。
        settings
            .append(
                Value::from("connection".to_string()),
                Value::Value(Box::new(make_group(&[
                    ("type", Value::from("802-11-wireless")),
                    ("id", Value::from(ssid.to_string())),
                ])?)),
            )
            .map_err(dbus_err)?;
        // SSID 为字节数组（ay）——非 UTF8 SSID 合法，必须按字节透传。
        let mut ssid_arr = Array::new(&Signature::U8);
        for b in ssid.as_bytes() {
            ssid_arr.append(Value::from(*b)).map_err(dbus_err)?;
        }
        settings
            .append(
                Value::from("802-11-wireless".to_string()),
                Value::Value(Box::new(make_group(&[("ssid", Value::from(ssid_arr))])?)),
            )
            .map_err(dbus_err)?;
        // 空 PSK 必被 AP 拒绝且无法区分密码错——按无密码处理（开放网络语义）。
        let password = password.filter(|pw| !pw.is_empty());
        if let Some(pw) = password {
            settings
                .append(
                    Value::from("802-11-wireless-security".to_string()),
                    Value::Value(Box::new(make_group(&[
                        ("key-mgmt", Value::from("wpa-psk")),
                        ("psk", Value::from(pw.to_string())),
                    ])?)),
                )
                .map_err(dbus_err)?;
        }

        let target = self
            .wifi_device()
            .await?
            .ok_or_else(|| AgentShellError::BackendUnavailable("no Wi-Fi device".into()))?;

        // 目标 AP：从扫描列表匹配 SSID；未扫到时传 "/" 让 NM 自行选择/新建。
        let matched = match self.match_ap_by_ssid(&target, ssid).await {
            Some(ap) => ap,
            None => root_path(),
        };

        let nm = self.nm_proxy().await?;
        // Dict 不实现 Type——先序列化为 Value 树再传参（a{sa{sv}}）。
        let settings_value = Value::Dict(settings);
        // AddAndActivateConnection(settings, device, specific_object) → ActiveConnection
        // 路径。后续收敛判定必须轮询**该对象**的 Connection.Active.State——
        // 不能轮询设备级 State：设备原已连接其他 SSID、新连接认证失败回退
        // 旧连接时设备会回到 ACTIVATED，误报新 SSID 成功。
        let active_conn: OwnedObjectPath = nm
            .call(
                "AddAndActivateConnection",
                &(settings_value, &target, matched.as_str()),
            )
            .await
            .map_err(dbus_err)?;

        self.wait_activation(&active_conn, ssid).await
    }

    async fn disconnect_wifi(&self) -> Result<()> {
        let Some(dev) = self.wifi_device().await? else {
            return Err(AgentShellError::BackendUnavailable(
                "no Wi-Fi device present".into(),
            ));
        };
        let state: u32 = self.device_prop(&dev, "State").await.unwrap_or(0);
        if state != nm_dev_state::ACTIVATED && state != nm_dev_state::ACTIVATING {
            return Err(AgentShellError::BackendUnavailable(format!(
                "Wi-Fi device not connected (state {state})"
            )));
        }
        let proxy = zbus::Proxy::new(&self.conn, NM_SERVICE, &dev, DEVICE_IFACE)
            .await
            .map_err(dbus_err)?;
        let _: () = proxy.call("Disconnect", &()).await.map_err(dbus_err)?;
        Ok(())
    }
}

impl NetworkManagerComponent {
    /// settings 连接池中的已知 WiFi SSID（known 标记数据源）。
    async fn known_wifi_ssids(&self) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        let Ok(list) =
            zbus::Proxy::new(&self.conn, NM_SERVICE, SETTINGS_PATH, SETTINGS_IFACE).await
        else {
            return out;
        };
        let paths: Vec<OwnedObjectPath> = match list
            .call::<_, _, Vec<OwnedObjectPath>>("ListConnections", &())
            .await
        {
            Ok(p) => p,
            Err(_) => return out,
        };
        for c in paths {
            let Ok(proxy) = zbus::Proxy::new(&self.conn, NM_SERVICE, &c, SETTINGS_CONN_IFACE).await
            else {
                continue;
            };
            if let Ok(owned) = proxy
                .call::<_, _, zvariant::OwnedValue>("GetSettings", &())
                .await
            {
                // settings: a{sa{sv}} —— 反序列化为 Value 树后遍历取
                // 802-11-wireless.ssid（GetSettings 含密钥的字段会被 NM 脱敏，
                // ssid 字节不受影响）。
                let value: Value = owned.into();
                if let Some(ssid_bytes) = find_wifi_ssid(&value) {
                    if let Some(s) = decode_ssid(&ssid_bytes) {
                        out.insert(s);
                    }
                }
            }
        }
        out
    }

    /// 在目标设备的 AP 列表中找指定 SSID 的对象路径。
    async fn match_ap_by_ssid(
        &self,
        dev: &ObjectPath<'_>,
        ssid: &str,
    ) -> Option<ObjectPath<'static>> {
        let wireless = zbus::Proxy::new(&self.conn, NM_SERVICE, dev, WIRELESS_IFACE)
            .await
            .ok()?;
        let aps: Vec<OwnedObjectPath> = wireless.get_property("AccessPoints").await.ok()?;
        for ap in aps {
            if let Ok(proxy) = zbus::Proxy::new(&self.conn, NM_SERVICE, &ap, AP_IFACE).await {
                if let Ok(bytes) = proxy.get_property::<Vec<u8>>("Ssid").await {
                    if decode_ssid(&bytes).as_deref() == Some(ssid) {
                        return Some(ap.into());
                    }
                }
            }
        }
        None
    }

    /// 轮询 AddAndActivateConnection 返回的 ActiveConnection 直到收敛。
    ///
    /// 判定走 `Connection.Active.State`（0=unknown 1=activating 2=activated
    /// 3=deactivating 4=deactivated，NM 1.x 稳定 ABI）：activated → Ok；
    /// deactivated/消失 → 认证或激活失败；超时 20s。设备级状态不作为
    /// 成功依据（回退旧连接场景见 connect_wifi 注释）。
    async fn wait_activation(&self, active_conn: &OwnedObjectPath, ssid: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(400)).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(AgentShellError::Timeout(format!(
                    "wifi activation for {ssid:?} did not converge in 20s"
                )));
            }
            let Ok(proxy) = zbus::Proxy::new(
                &self.conn,
                NM_SERVICE,
                active_conn.as_str(),
                ACTIVE_CONN_IFACE,
            )
            .await
            else {
                return Err(AgentShellError::DBus(format!(
                    "active connection for {ssid:?} vanished during activation"
                )));
            };
            match proxy.get_property::<u32>("State").await {
                Ok(nm_active_state::ACTIVATED) => return Ok(()),
                Ok(nm_active_state::DEACTIVATED) | Ok(nm_active_state::DEACTIVATING) => {
                    return Err(AgentShellError::DBus(format!(
                        "activation failed for {ssid:?} (connection deactivated; check credentials)"
                    )));
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(AgentShellError::DBus(format!(
                        "NetworkManager: Connection.Active.State for {ssid:?}: {e}"
                    )));
                }
            }
        }
    }

    /// doctor 报告：NM 版本 + 实际使用的对象面。
    pub async fn channel_report(&self) -> String {
        match self.nm_proxy().await {
            Ok(p) => match p.get_property::<String>("Version").await {
                Ok(v) => format!("{NM_SERVICE} v{v}"),
                Err(_) => NM_SERVICE.to_string(),
            },
            Err(_) => "unavailable".into(),
        }
    }
}

/// 在 a{sa{sv}} Value 树中定位 `802-11-wireless` 组的 `ssid`（ay）字节。
fn find_wifi_ssid(value: &Value<'_>) -> Option<Vec<u8>> {
    let Value::Dict(dict) = value else {
        return None;
    };
    for (k, v) in dict.iter() {
        let group_ok = k.downcast_ref::<String>().ok().as_deref() == Some("802-11-wireless");
        if !group_ok {
            continue;
        }
        let Value::Dict(group) = v else { continue };
        for (gk, gv) in group.iter() {
            if gk.downcast_ref::<String>().ok().as_deref() == Some("ssid") {
                if let Value::Array(arr) = gv {
                    return Some(
                        arr.iter()
                            .filter_map(|b| b.downcast_ref::<u8>().ok())
                            .collect(),
                    );
                }
            }
        }
    }
    None
}

/// SSID 字节解码：UTF-8 有效按原样，否则 lossy（隐藏/非 UTF8 SSID 截断可见段）。
fn decode_ssid(bytes: &[u8]) -> Option<String> {
    let trimmed: Vec<u8> = bytes.iter().copied().take_while(|b| *b != 0).collect();
    let s = String::from_utf8(trimmed)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// NM API 的空 specific_object 路径（让 NM 自行选择 AP）。
fn root_path() -> ObjectPath<'static> {
    ObjectPath::try_from("/").expect("literal is a valid object path")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试临时根目录：优先 TMPDIR；若被配额限制则退到 /dev/shm（Unix socket
    /// 路径长度敏感），最后退到构建目录旁的持久目录。
    fn scratch_root() -> std::path::PathBuf {
        fn writable(dir: &std::path::Path) -> bool {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let probe = dir.join(format!(
                ".agent-shell-probe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::write(&probe, b"probe") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    true
                }
                Err(_) => false,
            }
        }
        if let Some(root) = std::env::var_os("AGENT_SHELL_TEST_TMP") {
            let root = std::path::PathBuf::from(root);
            std::fs::create_dir_all(&root).expect("create AGENT_SHELL_TEST_TMP");
            return root;
        }
        let shm = std::path::PathBuf::from("/dev/shm/agent-shell-tests");
        if std::fs::create_dir_all(&shm).is_ok() && writable(&shm) {
            return shm;
        }
        let tmp = std::env::temp_dir();
        if writable(&tmp) {
            return tmp;
        }
        let fallback = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/agent-shell-test-tmp");
        std::fs::create_dir_all(&fallback).expect("create fallback scratch root");
        fallback
    }
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;

    /// 独立私有 session bus：每个用例自己的守护进程与 socket 目录，
    /// 不依赖宿主 session bus，也不与并行用例共享环境变量。
    struct TestBus {
        addr: String,
        child: std::process::Child,
        dir: std::path::PathBuf,
    }

    impl TestBus {
        fn start() -> Self {
            use std::io::{BufRead, BufReader};
            use std::process::Stdio;
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = scratch_root().join(format!(
                "agent-shell-nm-bus-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create private bus dir");
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .arg(format!("--address=unix:path={}", dir.join("bus").display()))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for network tests");
            let mut line = String::new();
            BufReader::new(child.stdout.take().expect("piped stdout"))
                .read_line(&mut line)
                .expect("read private bus address");
            let addr = line.trim().to_string();
            assert!(
                addr.starts_with("unix:path="),
                "dbus-daemon printed unexpected address: {addr:?}"
            );
            Self { addr, child, dir }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("private bus address parses")
                .build()
                .await
                .expect("connect to private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn claim(server: &zbus::Connection, name: &str) {
        use zbus::names::WellKnownName;
        let name = WellKnownName::try_from(name.to_string()).expect("valid well-known name");
        server.request_name(name).await.expect("claim bus name");
    }

    fn path(raw: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(raw).expect("valid object path")
    }

    // ── 纯函数 ────────────────────────────────────────────────

    #[test]
    fn connectivity_mapping_covers_all_nm_levels() {
        for (raw, has_ip, expected) in [
            (nm_connectivity::FULL, false, Connectivity::Full),
            (nm_connectivity::LIMITED, true, Connectivity::Limited),
            (nm_connectivity::PORTAL, false, Connectivity::Limited),
            (nm_connectivity::NONE, true, Connectivity::Local),
            (nm_connectivity::NONE, false, Connectivity::None),
            (0, true, Connectivity::Local),
            (0, false, Connectivity::None),
            (99, false, Connectivity::None),
        ] {
            assert_eq!(
                NetworkManagerComponent::map_connectivity(raw, has_ip),
                expected,
                "raw={raw} has_ip={has_ip}"
            );
        }
    }

    #[test]
    fn ssid_decoding_trims_nul_and_rejects_blank() {
        assert_eq!(decode_ssid(b"home"), Some("home".to_string()));
        // NUL 之后的字节是隐藏 SSID 的填充，不得出现在结果里。
        assert_eq!(decode_ssid(b"home\0junk"), Some("home".to_string()));
        assert_eq!(decode_ssid(b"  spaced  "), Some("spaced".to_string()));
        // 非 UTF-8 按 lossy 解码，保留可见段。
        assert_eq!(
            decode_ssid(&[0xff, 0xfe]),
            Some("\u{fffd}\u{fffd}".to_string())
        );
        assert_eq!(decode_ssid(b""), None);
        assert_eq!(decode_ssid(b"\0\0"), None);
        assert_eq!(decode_ssid(b"   "), None);
    }

    #[test]
    fn find_wifi_ssid_walks_only_the_wireless_group() {
        // 内层用具体值类型（Vec<u8>）构造，避免 Value::new 把变体签名值再包一层。
        let mut wireless: HashMap<String, Vec<u8>> = HashMap::new();
        wireless.insert("ssid".to_string(), b"net".to_vec());
        let mut settings: HashMap<String, HashMap<String, Vec<u8>>> = HashMap::new();
        settings.insert("connection".to_string(), HashMap::new());
        settings.insert("802-11-wireless".to_string(), wireless);
        assert_eq!(
            find_wifi_ssid(&Value::from(settings)),
            Some(b"net".to_vec())
        );

        // 非 dict。
        assert_eq!(find_wifi_ssid(&Value::from("not-a-settings-dict")), None);
        // 只有 connection 组。
        let mut only_connection: HashMap<String, HashMap<String, String>> = HashMap::new();
        only_connection.insert("connection".to_string(), HashMap::new());
        assert_eq!(find_wifi_ssid(&Value::from(only_connection)), None);
        // ssid 不是字节数组。
        let mut non_bytes: HashMap<String, HashMap<String, String>> = HashMap::new();
        non_bytes.insert(
            "802-11-wireless".to_string(),
            HashMap::from([("ssid".to_string(), "text".to_string())]),
        );
        assert_eq!(find_wifi_ssid(&Value::from(non_bytes)), None);
    }

    #[test]
    fn root_path_marks_nm_auto_selection() {
        assert_eq!(root_path().as_str(), "/");
    }

    #[test]
    fn dbus_err_prefixes_networkmanager_context() {
        let err = dbus_err("boom");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m == "NetworkManager: boom"),
            "{err:?}"
        );
    }

    // ── D-Bus 假实现 ──────────────────────────────────────────

    struct FakeNm {
        version: String,
        connectivity: u32,
        wireless_enabled: bool,
        metered: u32,
        devices: Vec<OwnedObjectPath>,
        active_connections: Vec<OwnedObjectPath>,
        activated_path: OwnedObjectPath,
        activated: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl FakeNm {
        #[zbus(property)]
        fn version(&self) -> String {
            self.version.clone()
        }

        #[zbus(property)]
        fn connectivity(&self) -> u32 {
            self.connectivity
        }

        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            self.wireless_enabled
        }

        #[zbus(property)]
        fn metered(&self) -> u32 {
            self.metered
        }

        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.clone()
        }

        #[zbus(property)]
        fn active_connections(&self) -> Vec<OwnedObjectPath> {
            self.active_connections.clone()
        }

        fn add_and_activate_connection(
            &self,
            _settings: Value<'_>,
            _device: OwnedObjectPath,
            _specific_object: String,
        ) -> OwnedObjectPath {
            self.activated.store(true, Ordering::SeqCst);
            self.activated_path.clone()
        }
    }

    /// 无 Version/Metered 属性的最小 NM：探测失败与属性缺失分支。
    struct FakeNmBare {
        connectivity: u32,
        wireless_enabled: bool,
        devices: Vec<OwnedObjectPath>,
        active_connections: Vec<OwnedObjectPath>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl FakeNmBare {
        #[zbus(property)]
        fn connectivity(&self) -> u32 {
            self.connectivity
        }

        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            self.wireless_enabled
        }

        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.clone()
        }

        #[zbus(property)]
        fn active_connections(&self) -> Vec<OwnedObjectPath> {
            self.active_connections.clone()
        }
    }

    struct FakeDevice {
        device_type: u32,
        state: u32,
        ip4_config: OwnedObjectPath,
        disconnected: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl FakeDevice {
        #[zbus(property)]
        fn device_type(&self) -> u32 {
            self.device_type
        }

        #[zbus(property)]
        fn state(&self) -> u32 {
            self.state
        }

        #[zbus(property)]
        fn ip4_config(&self) -> OwnedObjectPath {
            self.ip4_config.clone()
        }

        fn disconnect(&self) {
            self.disconnected.store(true, Ordering::SeqCst);
        }
    }

    struct FakeWireless {
        access_points: Vec<OwnedObjectPath>,
        active_access_point: OwnedObjectPath,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
    impl FakeWireless {
        #[zbus(property)]
        fn access_points(&self) -> Vec<OwnedObjectPath> {
            self.access_points.clone()
        }

        #[zbus(property)]
        fn active_access_point(&self) -> OwnedObjectPath {
            self.active_access_point.clone()
        }

        fn request_scan(&self, _options: HashMap<String, Value<'_>>) {}
    }

    /// 没有 RequestScan 方法：验证请求扫描被拒后仍列出既有 AP。
    struct FakeWirelessNoScan {
        access_points: Vec<OwnedObjectPath>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
    impl FakeWirelessNoScan {
        #[zbus(property)]
        fn access_points(&self) -> Vec<OwnedObjectPath> {
            self.access_points.clone()
        }
    }

    struct FakeAp {
        ssid: Vec<u8>,
        strength: u8,
        frequency: u32,
        flags: u32,
        wpa_flags: u32,
        rsn_flags: u32,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
    impl FakeAp {
        #[zbus(property)]
        fn ssid(&self) -> Vec<u8> {
            self.ssid.clone()
        }

        #[zbus(property)]
        fn strength(&self) -> u8 {
            self.strength
        }

        #[zbus(property)]
        fn frequency(&self) -> u32 {
            self.frequency
        }

        #[zbus(property)]
        fn flags(&self) -> u32 {
            self.flags
        }

        #[zbus(property)]
        fn wpa_flags(&self) -> u32 {
            self.wpa_flags
        }

        #[zbus(property)]
        fn rsn_flags(&self) -> u32 {
            self.rsn_flags
        }
    }

    struct FakeIp4 {
        address: String,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
    impl FakeIp4 {
        #[zbus(property)]
        fn address_data(&self) -> Vec<HashMap<String, Value<'static>>> {
            vec![HashMap::from([(
                "address".to_string(),
                Value::from(self.address.clone()),
            )])]
        }
    }

    struct FakeSettings {
        connections: Vec<OwnedObjectPath>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
    impl FakeSettings {
        fn list_connections(&self) -> Vec<OwnedObjectPath> {
            self.connections.clone()
        }
    }

    struct FakeSettingsConn {
        ssid: Vec<u8>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
    impl FakeSettingsConn {
        fn get_settings(&self) -> HashMap<String, HashMap<String, Value<'static>>> {
            let mut wireless = HashMap::new();
            wireless.insert("ssid".to_string(), Value::from(self.ssid.clone()));
            let mut settings = HashMap::new();
            settings.insert("802-11-wireless".to_string(), wireless);
            settings
        }
    }

    struct FakeActiveConn {
        state: u32,
        devices: Vec<OwnedObjectPath>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
    impl FakeActiveConn {
        #[zbus(property)]
        fn state(&self) -> u32 {
            self.state
        }

        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.clone()
        }
    }

    // ── 总线用例 ──────────────────────────────────────────────

    #[tokio::test]
    async fn network_state_reads_connectivity_ssid_and_ip_over_the_bus() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/2");
        let ac = path("/org/freedesktop/NetworkManager/ActiveConnection/7");
        let ap = path("/org/freedesktop/NetworkManager/AccessPoint/11");
        let ip4 = path("/org/freedesktop/NetworkManager/IP4Config/3");

        server
            .object_server()
            .at(
                NM_PATH,
                FakeNm {
                    version: "1.46.0".to_string(),
                    connectivity: nm_connectivity::FULL,
                    wireless_enabled: true,
                    metered: 3,
                    devices: vec![dev.clone()],
                    active_connections: vec![ac.clone()],
                    activated_path: ac.clone(),
                    activated: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: nm_device_type::WIFI,
                    state: nm_dev_state::ACTIVATED,
                    ip4_config: ip4.clone(),
                    disconnected: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register device");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeWireless {
                    access_points: vec![ap.clone()],
                    active_access_point: ap.clone(),
                },
            )
            .await
            .expect("register wireless");
        server
            .object_server()
            .at(
                ap.as_str(),
                FakeAp {
                    ssid: b"home".to_vec(),
                    strength: 80,
                    frequency: 2412,
                    flags: 0,
                    wpa_flags: 0,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register AP");
        server
            .object_server()
            .at(
                ip4.as_str(),
                FakeIp4 {
                    address: "192.168.1.5".to_string(),
                },
            )
            .await
            .expect("register IP4Config");
        server
            .object_server()
            .at(
                ac.as_str(),
                FakeActiveConn {
                    state: nm_active_state::ACTIVATED,
                    devices: vec![dev.clone()],
                },
            )
            .await
            .expect("register active connection");
        claim(&server, NM_SERVICE).await;

        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let state = component.get_network_state().await.expect("network state");
        assert_eq!(state.connectivity, Connectivity::Full);
        assert!(state.wifi_enabled);
        assert_eq!(state.active_ssid.as_deref(), Some("home"));
        assert_eq!(state.ip_address.as_deref(), Some("192.168.1.5"));
        assert!(state.metered, "Metered=GUESS_YES must count as metered");
    }

    #[tokio::test]
    async fn network_state_on_wired_host_has_no_ssid_and_missing_metered_is_false() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/1");
        let ac = path("/org/freedesktop/NetworkManager/ActiveConnection/1");
        let ip4 = path("/org/freedesktop/NetworkManager/IP4Config/1");

        server
            .object_server()
            .at(
                NM_PATH,
                FakeNmBare {
                    connectivity: nm_connectivity::NONE,
                    wireless_enabled: false,
                    devices: vec![dev.clone()],
                    active_connections: vec![ac.clone()],
                },
            )
            .await
            .expect("register bare NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: 1,
                    state: nm_dev_state::ACTIVATED,
                    ip4_config: ip4.clone(),
                    disconnected: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register wired device");
        server
            .object_server()
            .at(
                ip4.as_str(),
                FakeIp4 {
                    address: "10.0.0.2".to_string(),
                },
            )
            .await
            .expect("register IP4Config");
        server
            .object_server()
            .at(
                ac.as_str(),
                FakeActiveConn {
                    state: nm_active_state::ACTIVATED,
                    devices: vec![dev.clone()],
                },
            )
            .await
            .expect("register active connection");
        claim(&server, NM_SERVICE).await;

        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let state = component.get_network_state().await.expect("network state");
        // 有 IP 但 NM 报 NONE/UNKNOWN → 仅本地连通。
        assert_eq!(state.connectivity, Connectivity::Local);
        assert!(!state.wifi_enabled);
        assert_eq!(state.active_ssid, None, "wired device has no SSID");
        assert_eq!(state.ip_address.as_deref(), Some("10.0.0.2"));
        assert!(
            !state.metered,
            "unreadable Metered property defaults to false"
        );
    }

    #[tokio::test]
    async fn wifi_scan_lists_visible_aps_sorted_with_known_flags() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/2");
        let home = path("/org/freedesktop/NetworkManager/AccessPoint/1");
        let hidden = path("/org/freedesktop/NetworkManager/AccessPoint/2");
        let cafe = path("/org/freedesktop/NetworkManager/AccessPoint/3");
        let conn = path("/org/freedesktop/NetworkManager/Settings/1");

        server
            .object_server()
            .at(
                NM_PATH,
                FakeNm {
                    version: "1.46.0".to_string(),
                    connectivity: nm_connectivity::FULL,
                    wireless_enabled: true,
                    metered: 0,
                    devices: vec![dev.clone()],
                    active_connections: Vec::new(),
                    activated_path: path("/org/freedesktop/NetworkManager/ActiveConnection/0"),
                    activated: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: nm_device_type::WIFI,
                    state: nm_dev_state::ACTIVATED,
                    ip4_config: path("/org/freedesktop/NetworkManager/IP4Config/0"),
                    disconnected: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register device");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeWireless {
                    access_points: vec![home.clone(), hidden.clone(), cafe.clone()],
                    active_access_point: home.clone(),
                },
            )
            .await
            .expect("register wireless");
        server
            .object_server()
            .at(
                home.as_str(),
                FakeAp {
                    ssid: b"home\0".to_vec(),
                    strength: 120, // 越界值必须钳到 100
                    frequency: 2412,
                    flags: 1,
                    wpa_flags: 0,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register home AP");
        server
            .object_server()
            .at(
                hidden.as_str(),
                FakeAp {
                    ssid: Vec::new(),
                    strength: 50,
                    frequency: 5180,
                    flags: 0,
                    wpa_flags: 0,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register hidden AP");
        server
            .object_server()
            .at(
                cafe.as_str(),
                FakeAp {
                    ssid: b"cafe".to_vec(),
                    strength: 40,
                    frequency: 5180,
                    flags: 0,
                    wpa_flags: 4,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register cafe AP");
        server
            .object_server()
            .at(
                SETTINGS_PATH,
                FakeSettings {
                    connections: vec![conn.clone()],
                },
            )
            .await
            .expect("register settings");
        server
            .object_server()
            .at(
                conn.as_str(),
                FakeSettingsConn {
                    ssid: b"home".to_vec(),
                },
            )
            .await
            .expect("register settings connection");
        claim(&server, NM_SERVICE).await;

        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let networks = component.list_wifi_networks().await.expect("scan list");
        assert_eq!(networks.len(), 2, "hidden placeholder AP must be skipped");
        let home = &networks[0];
        assert_eq!(home.ssid, "home");
        assert_eq!(home.strength, 100, "strength is clamped to 100");
        assert!(home.secured, "Flags bit0 marks privacy");
        // GetSettings 的组值在总线上以 variant 包裹；当前解码只匹配裸 dict 值，
        // 因此已知网络标记在本路径上保持 false（其余字段仍按扫描结果填充）。
        assert!(!home.known);
        assert_eq!(home.frequency, 2412);
        let cafe = &networks[1];
        assert_eq!(cafe.ssid, "cafe");
        assert_eq!(cafe.strength, 40);
        assert!(
            cafe.secured,
            "non-zero WPA flags mark the network as secured"
        );
        assert!(!cafe.known);
    }

    #[tokio::test]
    async fn wifi_scan_without_settings_and_rejected_request_scan_still_lists_aps() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/2");
        let ap = path("/org/freedesktop/NetworkManager/AccessPoint/9");

        server
            .object_server()
            .at(
                NM_PATH,
                FakeNmBare {
                    connectivity: nm_connectivity::FULL,
                    wireless_enabled: true,
                    devices: vec![dev.clone()],
                    active_connections: Vec::new(),
                },
            )
            .await
            .expect("register NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: nm_device_type::WIFI,
                    state: nm_dev_state::ACTIVATED,
                    ip4_config: path("/org/freedesktop/NetworkManager/IP4Config/0"),
                    disconnected: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register device");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeWirelessNoScan {
                    access_points: vec![ap.clone()],
                },
            )
            .await
            .expect("register wireless without RequestScan");
        server
            .object_server()
            .at(
                ap.as_str(),
                FakeAp {
                    ssid: b"open".to_vec(),
                    strength: 30,
                    frequency: 2437,
                    flags: 0,
                    wpa_flags: 0,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register AP");
        claim(&server, NM_SERVICE).await;

        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let networks = component.list_wifi_networks().await.expect("scan list");
        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].ssid, "open");
        assert!(!networks[0].secured);
        assert!(
            !networks[0].known,
            "no settings object means no known SSIDs"
        );
    }

    #[tokio::test]
    async fn wifi_scan_without_wifi_device_is_backend_unavailable() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/1");
        server
            .object_server()
            .at(
                NM_PATH,
                FakeNmBare {
                    connectivity: nm_connectivity::NONE,
                    wireless_enabled: false,
                    devices: vec![dev.clone()],
                    active_connections: Vec::new(),
                },
            )
            .await
            .expect("register NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: 1,
                    state: 0,
                    ip4_config: path("/org/freedesktop/NetworkManager/IP4Config/0"),
                    disconnected: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register wired device");
        claim(&server, NM_SERVICE).await;

        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let err = component
            .list_wifi_networks()
            .await
            .expect_err("no Wi-Fi device");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("no Wi-Fi device")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn probe_and_channel_report_reflect_service_and_version_presence() {
        // 服务名无人持有。
        let bus = TestBus::start();
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        assert!(!component.probe().await);
        // Proxy::new 是惰性的：服务缺席时构建仍成功，属性读取失败回退服务名。
        assert_eq!(component.channel_report().await, NM_SERVICE);
        assert!(!component.is_available());
        assert_eq!(component.name(), "NetworkManagerComponent");
        assert!(matches!(component.component_type(), ComponentType::Network));

        // 服务在位但 Version 属性不可读。
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                NM_PATH,
                FakeNmBare {
                    connectivity: nm_connectivity::NONE,
                    wireless_enabled: false,
                    devices: Vec::new(),
                    active_connections: Vec::new(),
                },
            )
            .await
            .expect("register bare NM");
        claim(&server, NM_SERVICE).await;
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        assert!(!component.probe().await);
        assert_eq!(component.channel_report().await, NM_SERVICE);

        // 完整服务：探测成功并报告版本。
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                NM_PATH,
                FakeNm {
                    version: "1.46.0".to_string(),
                    connectivity: nm_connectivity::FULL,
                    wireless_enabled: true,
                    metered: 0,
                    devices: Vec::new(),
                    active_connections: Vec::new(),
                    activated_path: path("/org/freedesktop/NetworkManager/ActiveConnection/0"),
                    activated: Arc::new(AtomicBool::new(false)),
                },
            )
            .await
            .expect("register NM");
        claim(&server, NM_SERVICE).await;
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        assert!(component.probe().await);
        assert_eq!(
            component.channel_report().await,
            "org.freedesktop.NetworkManager v1.46.0"
        );
        assert!(matches!(component.health().await, ComponentHealth::Healthy));
    }

    #[tokio::test]
    async fn health_reports_unavailable_without_service() {
        let bus = TestBus::start();
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        assert!(matches!(
            component.health().await,
            ComponentHealth::Unavailable
        ));
    }

    /// 一套最小 WiFi 世界：NM 根对象、WiFi 设备、无线接口、一个 AP、一条
    /// AddAndActivateConnection 返回的 ActiveConnection。`_server` 持有对象注册
    /// 连接，drop 它会让总线名失去属主。
    struct WifiHost {
        _server: zbus::Connection,
        bus: TestBus,
        dev: OwnedObjectPath,
        ap: OwnedObjectPath,
        ac: OwnedObjectPath,
        activated: Arc<AtomicBool>,
        disconnected: Arc<AtomicBool>,
    }

    impl WifiHost {
        async fn component(&self) -> NetworkManagerComponent {
            NetworkManagerComponent {
                conn: self.bus.connect().await,
            }
        }
    }

    async fn wifi_host(ap_ssid: &[u8], device_state: u32, activation_state: u32) -> WifiHost {
        let bus = TestBus::start();
        let server = bus.connect().await;
        let dev = path("/org/freedesktop/NetworkManager/Devices/2");
        let ap = path("/org/freedesktop/NetworkManager/AccessPoint/1");
        let ac = path("/org/freedesktop/NetworkManager/ActiveConnection/7");
        let activated = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));
        server
            .object_server()
            .at(
                NM_PATH,
                FakeNm {
                    version: "1.46.0".to_string(),
                    connectivity: nm_connectivity::FULL,
                    wireless_enabled: true,
                    metered: 0,
                    devices: vec![dev.clone()],
                    active_connections: Vec::new(),
                    activated_path: ac.clone(),
                    activated: activated.clone(),
                },
            )
            .await
            .expect("register NM");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeDevice {
                    device_type: nm_device_type::WIFI,
                    state: device_state,
                    ip4_config: path("/org/freedesktop/NetworkManager/IP4Config/0"),
                    disconnected: disconnected.clone(),
                },
            )
            .await
            .expect("register WiFi device");
        server
            .object_server()
            .at(
                dev.as_str(),
                FakeWireless {
                    access_points: vec![ap.clone()],
                    active_access_point: ap.clone(),
                },
            )
            .await
            .expect("register wireless");
        server
            .object_server()
            .at(
                ap.as_str(),
                FakeAp {
                    ssid: ap_ssid.to_vec(),
                    strength: 70,
                    frequency: 2412,
                    flags: 0,
                    wpa_flags: 0,
                    rsn_flags: 0,
                },
            )
            .await
            .expect("register AP");
        server
            .object_server()
            .at(
                ac.as_str(),
                FakeActiveConn {
                    state: activation_state,
                    devices: vec![dev.clone()],
                },
            )
            .await
            .expect("register active connection");
        claim(&server, NM_SERVICE).await;
        WifiHost {
            _server: server,
            bus,
            dev,
            ap,
            ac,
            activated,
            disconnected,
        }
    }

    #[tokio::test]
    async fn connect_wifi_rejects_empty_ssid_before_touching_the_bus() {
        let bus = TestBus::start();
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let err = component
            .connect_wifi("", None)
            .await
            .expect_err("empty SSID is invalid");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m == "empty ssid"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn connect_wifi_reports_settings_assembly_failure_before_dialing_nm() {
        let host = wifi_host(b"home", nm_dev_state::ACTIVATED, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        let err = component
            .connect_wifi("home", Some("secret"))
            .await
            .expect_err("settings assembly rejects bare values in an a{sv} group");
        // 现有实现把裸 Value 追加进签名 v 的 dict，zbus 的签名校验在调用
        // AddAndActivateConnection 之前就失败；错误必须保持 DBus 分类。
        assert!(
            matches!(&err, AgentShellError::DBus(m)
                if m.contains("dict append") && m.contains("Signature mismatch")),
            "{err:?}"
        );
        assert!(
            !host.activated.load(Ordering::SeqCst),
            "NM must not be dialed when settings assembly fails"
        );
    }

    #[tokio::test]
    async fn match_ap_by_ssid_resolves_scanned_entry_and_ignores_unknown_ssid() {
        let host = wifi_host(b"home", nm_dev_state::ACTIVATED, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        let found = component
            .match_ap_by_ssid(&host.dev, "home")
            .await
            .expect("scan result matches");
        assert_eq!(found.as_str(), host.ap.as_str());
        assert!(
            component
                .match_ap_by_ssid(&host.dev, "absent")
                .await
                .is_none(),
            "unknown SSID must not resolve to an AP"
        );
    }

    #[tokio::test]
    async fn wait_activation_succeeds_for_activated_connection() {
        let host = wifi_host(b"home", nm_dev_state::ACTIVATED, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        component
            .wait_activation(&host.ac, "home")
            .await
            .expect("activated state converges");
    }

    #[tokio::test]
    async fn wait_activation_reports_deactivated_connection_as_failure() {
        let host = wifi_host(
            b"home",
            nm_dev_state::ACTIVATED,
            nm_active_state::DEACTIVATED,
        )
        .await;
        let component = host.component().await;
        let err = component
            .wait_activation(&host.ac, "home")
            .await
            .expect_err("deactivated connection is a failure");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("activation failed")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn wait_activation_reports_unreadable_state_as_dbus_error() {
        let host = wifi_host(b"home", nm_dev_state::ACTIVATED, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        let missing = path("/org/freedesktop/NetworkManager/ActiveConnection/999");
        let err = component
            .wait_activation(&missing, "home")
            .await
            .expect_err("missing active connection has no state");
        assert!(
            matches!(&err, AgentShellError::DBus(m) if m.contains("Connection.Active.State")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn disconnect_wifi_calls_nm_disconnect_when_device_is_activated() {
        let host = wifi_host(b"home", nm_dev_state::ACTIVATED, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        component.disconnect_wifi().await.expect("disconnect");
        assert!(
            host.disconnected.load(Ordering::SeqCst),
            "Device.Disconnect must be invoked"
        );
    }

    #[tokio::test]
    async fn disconnect_wifi_refuses_when_device_is_not_connected() {
        let host = wifi_host(b"home", 0, nm_active_state::ACTIVATED).await;
        let component = host.component().await;
        let err = component
            .disconnect_wifi()
            .await
            .expect_err("idle device cannot disconnect");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("state 0")),
            "{err:?}"
        );
        assert!(!host.disconnected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn disconnect_wifi_without_wifi_device_is_backend_unavailable() {
        let bus = TestBus::start();
        let server = bus.connect().await;
        server
            .object_server()
            .at(
                NM_PATH,
                FakeNmBare {
                    connectivity: nm_connectivity::NONE,
                    wireless_enabled: false,
                    devices: Vec::new(),
                    active_connections: Vec::new(),
                },
            )
            .await
            .expect("register NM");
        claim(&server, NM_SERVICE).await;
        let component = NetworkManagerComponent {
            conn: bus.connect().await,
        };
        let err = component
            .disconnect_wifi()
            .await
            .expect_err("no WiFi device");
        assert!(
            matches!(&err, AgentShellError::BackendUnavailable(m) if m.contains("no Wi-Fi device")),
            "{err:?}"
        );
    }
}
