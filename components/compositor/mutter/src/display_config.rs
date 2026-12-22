//! org.gnome.Mutter.DisplayConfig（设计文档 §8.4 / §3.5 调研）。
//!
//! 接口提供 `GetCurrentState`（读监视器/逻辑监视器状态）与 `ApplyMonitorsConfig`
//! （method 0=verify/1=temporary/2=persistent）。本模块只做读路径（list_monitors）；
//! Apply 签名原样保留供未来 display 配置复用，capabilities.monitor_layout=true 仅代表可读。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use agent_shell_core::types::{DesktopLayout, LayoutError, LayoutMode, Rect};
use serde::{Deserialize, Serialize};
use zbus::zvariant::OwnedValue;
use zbus::Connection;

use crate::error::{MutterError, Result, DISPLAY_CONFIG_PATH, DISPLAY_CONFIG_SERVICE};

/// `GetCurrentState` 的底层方法超时。
///
/// 略小于输入操作预算（`INPUT_TIMEOUT` = 1s）：响应丢失时阻塞调用在预算内
/// 自己返回，`query_layout` 的外层截止不会先取消等待而留下运行中的读取。
pub const LAYOUT_READ_BUDGET: Duration = Duration::from_millis(800);

/// Mutter 51.1 `GetCurrentState` 的真实 D-Bus 返回签名：
/// `u a((ssss)a(siiddada{sv})a{sv}) a(iiduba(ssss)a{sv}) a{sv}`。
///
/// 不能把 monitors / logical_monitors 当 `av`：zbus 按回复签名反序列化，
/// `av` 会让真实回复在进入布局换算前就因签名不匹配失败。
type WireConnector = (String, String, String, String);
type WireMode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type WireMonitor = (WireConnector, Vec<WireMode>, HashMap<String, OwnedValue>);
type WireLogicalMonitor = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<WireConnector>,
    HashMap<String, OwnedValue>,
);
type WireCurrentState = (
    u32,
    Vec<WireMonitor>,
    Vec<WireLogicalMonitor>,
    HashMap<String, OwnedValue>,
);

/// ApplyMonitorsConfig method 值（§3.5：0 verify | 1 temporary | 2 persistent）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMethod {
    /// 校验配置合法性，不实际应用。
    Verify = 0,
    /// 临时应用（重启失效）。
    Temporary = 1,
    /// 持久化应用。
    Persistent = 2,
}

/// GetCurrentState 返回的监视器布局快照。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MonitorLayout {
    /// 配置序列号（Apply 时必须回传；每次布局变更递增）。
    pub serial: u32,
    /// 顶部属性 `layout-mode` 原值：None 表示缺省（按逻辑布局），1 逻辑，2 物理。
    #[serde(default)]
    pub layout_mode: Option<u32>,
    /// 物理监视器列表。
    pub monitors: Vec<PhysicalMonitor>,
    /// 逻辑监视器列表（缩放后的布局单元）。
    pub logical_monitors: Vec<LogicalMonitor>,
}

/// 物理监视器（GetCurrentState monitors 数组元素）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhysicalMonitor {
    /// 连接器名（如 "DP-1"、"eDP-1"）。
    pub connector: String,
    /// 制造商。
    pub vendor: String,
    /// 产品名。
    pub product: String,
    /// 序列号。
    pub serial: String,
    /// 可用模式。
    pub modes: Vec<MonitorMode>,
    /// 当前活动模式的 id（modes 内 `is-current` 属性命中者；探测失败
    /// 时回退首个模式——单模式监视器上两者等价）。
    pub current_mode: Option<String>,
    /// `current_mode` 是否来自显式的 `is-current` 属性（而非回退首个模式）。
    ///
    /// 布局换算要求活动模式必须是合成器明确标记的当前模式；回退值只能供
    /// 监视器列表兜底展示，不能用于绝对坐标映射（C-054 不猜测缺失几何）。
    #[serde(default)]
    pub current_mode_explicit: bool,
}

impl PhysicalMonitor {
    /// 当前活动模式的尺寸（物理像素）。
    ///
    /// `current_mode` 未命中 modes 或缺失时返回 None——调用方以默认
    /// 值兜底，不猜测尺寸。
    pub fn active_mode_size(&self) -> Option<(i32, i32)> {
        let id = self.current_mode.as_deref()?;
        self.modes
            .iter()
            .find(|m| m.id == id)
            .map(|m| (m.width, m.height))
    }

    /// 仅当 `is-current` 明确标记活动模式时返回该模式尺寸；回退值不算。
    pub fn explicit_active_mode_size(&self) -> Option<(i32, i32)> {
        if !self.current_mode_explicit {
            return None;
        }
        self.active_mode_size()
    }
}

/// 监视器显示模式。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorMode {
    /// 模式 id（Mutter 内部标识，Apply 时按 connector+id 引用）。
    pub id: String,
    /// 物理像素宽。
    pub width: i32,
    /// 物理像素高。
    pub height: i32,
    /// 刷新率 (Hz)。
    pub refresh: f64,
}

/// 逻辑监视器（GetCurrentState logical_monitors 数组元素）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogicalMonitor {
    /// 布局 X 坐标（逻辑像素）。
    pub x: i32,
    /// 布局 Y 坐标。
    pub y: i32,
    /// 缩放因子。
    pub scale: f64,
    /// 变换（0 normal … 7 270° flipped）。
    pub transform: u32,
    /// 是否主逻辑监视器。
    pub primary: bool,
    /// 承载该逻辑监视器的物理连接器名列表。
    pub connectors: Vec<String>,
}

/// 布局中 90° / 270°（含镜像变换）的 transform 值：宽高交换。
fn transform_swaps_axes(transform: u32) -> std::result::Result<bool, LayoutError> {
    match transform {
        0 | 2 | 4 | 6 => Ok(false),
        1 | 3 | 5 | 7 => Ok(true),
        other => Err(LayoutError::Invalid(format!("unknown transform {other}"))),
    }
}

/// 舍入到最近整数，半整取大。
fn round_half_up(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

impl MonitorLayout {
    /// 把 GetCurrentState 的解析结果换算成活动桌面布局（C-054）。
    ///
    /// 任一逻辑显示器缺活动输出、缺当前模式、镜像输出尺寸不一致、模式未知或
    /// 几何矛盾时返回 `LayoutError::Invalid`，不猜测几何。
    pub fn to_desktop_layout(&self) -> std::result::Result<DesktopLayout, LayoutError> {
        let mode = match self.layout_mode {
            // Mutter 的 layout-mode 枚举从 1 开始（1=logical，2=physical）。
            None | Some(1) => LayoutMode::Logical,
            Some(2) => LayoutMode::Physical,
            Some(other) => {
                return Err(LayoutError::Invalid(format!("unknown layout-mode {other}")))
            }
        };
        if self.logical_monitors.is_empty() {
            return Err(LayoutError::Invalid("no active logical monitor".into()));
        }

        let mut by_connector: HashMap<&str, &PhysicalMonitor> = HashMap::new();
        for monitor in &self.monitors {
            if by_connector
                .insert(monitor.connector.as_str(), monitor)
                .is_some()
            {
                return Err(LayoutError::Invalid(format!(
                    "duplicate physical monitor {}",
                    monitor.connector
                )));
            }
        }

        let mut used_connectors: HashSet<&str> = HashSet::new();
        let mut rects = Vec::with_capacity(self.logical_monitors.len());
        for (index, lm) in self.logical_monitors.iter().enumerate() {
            if !lm.scale.is_finite() || lm.scale <= 0.0 {
                return Err(LayoutError::Invalid(format!(
                    "logical monitor {index} has invalid scale {}",
                    lm.scale
                )));
            }
            let swap = transform_swaps_axes(lm.transform)?;
            if lm.connectors.is_empty() {
                return Err(LayoutError::Invalid(format!(
                    "logical monitor {index} has no active output"
                )));
            }
            let mut raw_size: Option<(i64, i64)> = None;
            for connector in &lm.connectors {
                if !used_connectors.insert(connector.as_str()) {
                    return Err(LayoutError::Invalid(format!(
                        "output {connector} belongs to multiple logical monitors"
                    )));
                }
                let Some(monitor) = by_connector.get(connector.as_str()) else {
                    return Err(LayoutError::Invalid(format!(
                        "logical monitor {index} references missing output {connector}"
                    )));
                };
                let Some((w, h)) = monitor.explicit_active_mode_size() else {
                    return Err(LayoutError::Invalid(format!(
                        "output {connector} has no active mode"
                    )));
                };
                if w <= 0 || h <= 0 {
                    return Err(LayoutError::Invalid(format!(
                        "output {connector} has non-positive active mode {w}x{h}"
                    )));
                }
                let derived = if swap {
                    (i64::from(h), i64::from(w))
                } else {
                    (i64::from(w), i64::from(h))
                };
                match raw_size {
                    None => raw_size = Some(derived),
                    Some(previous) if previous != derived => {
                        return Err(LayoutError::Invalid(format!(
                            "mirrored outputs of logical monitor {index} disagree on mode size"
                        )))
                    }
                    Some(_) => {}
                }
            }
            let Some((raw_w, raw_h)) = raw_size else {
                return Err(LayoutError::Invalid(format!(
                    "logical monitor {index} has no active output"
                )));
            };
            let (width, height) = match mode {
                LayoutMode::Logical => (
                    round_half_up(raw_w as f64 / lm.scale),
                    round_half_up(raw_h as f64 / lm.scale),
                ),
                LayoutMode::Physical => (raw_w, raw_h),
            };
            if width <= 0 || height <= 0 {
                return Err(LayoutError::Invalid(format!(
                    "logical monitor {index} has non-positive size {width}x{height}"
                )));
            }
            let right = i64::from(lm.x) + width;
            let bottom = i64::from(lm.y) + height;
            if i32::try_from(right).is_err() || i32::try_from(bottom).is_err() {
                return Err(LayoutError::Invalid(format!(
                    "logical monitor {index} exceeds desktop coordinate range"
                )));
            }
            rects.push(Rect {
                x: lm.x,
                y: lm.y,
                width: width as i32,
                height: height as i32,
            });
        }

        let layout = DesktopLayout {
            serial: self.serial,
            mode,
            monitors: rects,
        };
        if layout.bounds().is_none() {
            return Err(LayoutError::Invalid(
                "desktop bounding box is not representable".into(),
            ));
        }
        Ok(layout)
    }
}

/// org.gnome.Mutter.DisplayConfig proxy（读 + 写全量方法）。
///
/// `GetCurrentState` 的返回类型与 Mutter 真实签名一致；数组元素由 zvariant
/// 按结构体逐字段解码，不再把 `a((ssss)…)` / `a(iidub…)` 当作 `av`。
#[zbus::proxy(
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig",
    interface = "org.gnome.Mutter.DisplayConfig"
)]
trait DisplayConfig {
    fn get_current_state(&self) -> zbus::Result<WireCurrentState>;

    #[allow(dead_code)]
    fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: zbus::zvariant::Value<'_>,
        properties: std::collections::HashMap<String, zbus::zvariant::Value<'_>>,
    ) -> zbus::Result<()>;
}

/// Mutter DisplayConfig 客户端。
///
/// 复用共享 session bus 连接；`GetCurrentState` 按 Mutter 真实签名解码，
/// 属性键有增删时由上层忽略未知键，结构性字段缺失或矛盾则由布局换算拒绝。
pub struct DisplayConfig {
    conn: Connection,
}

impl DisplayConfig {
    /// 建桥：复用既有 session bus 连接。
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    async fn proxy(&self) -> Result<DisplayConfigProxy<'_>> {
        DisplayConfigProxy::new(&self.conn).await.map_err(|e| {
            MutterError::DisplayConfig(format!("{DISPLAY_CONFIG_SERVICE} unreachable: {e}"))
        })
    }

    /// 探测接口可用性（只读 GetCurrentState，无副作用）。
    pub async fn probe(&self) -> Result<()> {
        self.get_current_state().await.map(|_| ())
    }

    /// 读取当前监视器状态并解析 monitors / logical_monitors（§8.4 验收）。
    ///
    /// 返回签名与 Mutter 51.1 完全一致：monitors 元素为
    /// `((ssss)a(siiddada{sv})a{sv})`，logical_monitors 元素为
    /// `(iiduba(ssss)a{sv})`，属性为 `a{sv}`。
    pub async fn get_current_state(&self) -> Result<MonitorLayout> {
        let proxy = self.proxy().await?;
        let reply = tokio::time::timeout(LAYOUT_READ_BUDGET, proxy.get_current_state())
            .await
            .map_err(|_| {
                MutterError::DisplayConfig(format!(
                    "GetCurrentState timed out within {}ms",
                    LAYOUT_READ_BUDGET.as_millis()
                ))
            })?
            .map_err(|e| MutterError::DisplayConfig(format!("GetCurrentState failed: {e}")))?;
        parse_current_state(reply)
    }

    /// ApplyMonitorsConfig（写路径；供未来 display 配置任务复用）。
    ///
    /// serial 必须来自最近一次 [`Self::get_current_state`]——过期序列号
    /// 报 `InvalidArgs`（上游语义）。logical_monitors 按
    /// `a(iiduba(ssa{sv}))` 构造后传入。
    #[allow(dead_code)]
    pub(crate) async fn apply_monitors_config(
        &self,
        serial: u32,
        method: ApplyMethod,
        logical_monitors: zbus::zvariant::Value<'_>,
        properties: std::collections::HashMap<String, zbus::zvariant::Value<'_>>,
    ) -> Result<()> {
        self.proxy()
            .await?
            .apply_monitors_config(serial, method as u32, logical_monitors, properties)
            .await
            .map_err(|e| MutterError::DisplayConfig(format!("ApplyMonitorsConfig failed: {e}")))
    }
}

/// 解析 GetCurrentState 返回值（async 与 blocking 两条传输共用）。
fn parse_current_state(reply: WireCurrentState) -> Result<MonitorLayout> {
    let (serial, monitors_raw, logical_raw, props) = reply;
    // 属性存在但类型不符按未知值处理，由 `to_desktop_layout` 拒绝，不静默回落到逻辑模式。
    let layout_mode = props
        .get("layout-mode")
        .map(|value| value.downcast_ref::<u32>().ok().unwrap_or(u32::MAX));
    let mut monitors = Vec::new();
    for ((connector, vendor, product, monitor_serial), modes_raw, _props) in monitors_raw {
        let mut modes = Vec::new();
        // is-current 标志（上游文档：mode props a{sv} 内 "is-current" b）。
        let mut current_mode: Option<String> = None;
        for (id, width, height, refresh, _preferred_scale, _supported_scales, mode_props) in
            modes_raw
        {
            if current_mode.is_none()
                && mode_props
                    .get("is-current")
                    .is_some_and(|v| v.downcast_ref::<bool>() == Ok(true))
            {
                current_mode = Some(id.clone());
            }
            modes.push(MonitorMode {
                id,
                width,
                height,
                refresh,
            });
        }
        let current_mode_explicit = current_mode.is_some();
        // is-current 未命中时回退首个模式 id（单模式监视器等价）。
        let current_mode = current_mode.or_else(|| modes.first().map(|m| m.id.clone()));
        monitors.push(PhysicalMonitor {
            connector,
            vendor,
            product,
            serial: monitor_serial,
            modes,
            current_mode,
            current_mode_explicit,
        });
    }

    let mut logical_monitors = Vec::new();
    for (x, y, scale, transform, primary, connectors_raw, _props) in logical_raw {
        let connectors = connectors_raw
            .into_iter()
            .map(|(connector, _, _, _)| connector)
            .collect();
        logical_monitors.push(LogicalMonitor {
            x,
            y,
            scale,
            transform,
            primary,
            connectors,
        });
    }

    Ok(MonitorLayout {
        serial,
        layout_mode,
        monitors,
        logical_monitors,
    })
}

/// 同步读取当前桌面布局（输入链的 Mutter 布局来源）。
///
/// 必须在同步/阻塞线程中调用；内部另起线程建立独立的当前线程 runtime 连接
/// 同一用户会话总线，避免嵌套 tokio runtime。`budget` 覆盖建连、握手续证与
/// `GetCurrentState` 回复解析全程，保证合成器或总线无应答时阻塞线程自行退出，
/// 不在常驻 daemon 中累积。
pub fn read_desktop_layout_within(
    budget: Duration,
) -> std::result::Result<DesktopLayout, LayoutError> {
    let layout = get_current_state_blocking_with_timeout(budget, None)
        .map_err(|e| LayoutError::Read(e.to_string()))?;
    layout.to_desktop_layout()
}

/// 缺省预算的同步布局读取（兼容直接调用方）。
pub fn read_desktop_layout() -> std::result::Result<DesktopLayout, LayoutError> {
    read_desktop_layout_within(LAYOUT_READ_BUDGET)
}

fn get_current_state_blocking_with_timeout(
    timeout: Duration,
    addr: Option<String>,
) -> Result<MonitorLayout> {
    #[cfg(test)]
    BLOCKING_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    struct InFlightGuard;
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            #[cfg(test)]
            BLOCKING_READS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let guard = InFlightGuard;
    std::thread::spawn(move || -> Result<MonitorLayout> {
        let _guard = guard;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| MutterError::DisplayConfig(format!("layout read runtime failed: {e}")))?;
        runtime.block_on(async move {
            let read = async move {
                let builder = match addr.as_deref() {
                    Some(address) => zbus::connection::Builder::address(address),
                    None => zbus::connection::Builder::session(),
                }
                .map_err(|e| {
                    MutterError::DisplayConfig(format!("session bus connect failed: {e}"))
                })?;
                // 握手与认证发生在 build() 内部，不受 method_timeout 约束；
                // 整个 async 流程共用同一截止才不会在静默总线上留下读取线程。
                let conn = builder.build().await.map_err(|e| {
                    MutterError::DisplayConfig(format!("session bus connect failed: {e}"))
                })?;
                let proxy = zbus::Proxy::new(
                    &conn,
                    DISPLAY_CONFIG_SERVICE,
                    DISPLAY_CONFIG_PATH,
                    DISPLAY_CONFIG_SERVICE,
                )
                .await
                .map_err(|e| {
                    MutterError::DisplayConfig(format!("{DISPLAY_CONFIG_SERVICE} unreachable: {e}"))
                })?;
                let reply: WireCurrentState =
                    proxy.call("GetCurrentState", &()).await.map_err(|e| {
                        MutterError::DisplayConfig(format!("GetCurrentState failed: {e}"))
                    })?;
                parse_current_state(reply)
            };
            match tokio::time::timeout(timeout, read).await {
                Ok(result) => result,
                Err(_) => Err(MutterError::DisplayConfig(format!(
                    "GetCurrentState did not complete within {}ms",
                    timeout.as_millis()
                ))),
            }
        })
    })
    .join()
    .map_err(|_| MutterError::DisplayConfig("GetCurrentState thread panicked".into()))?
}

#[cfg(test)]
static BLOCKING_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 两个阻塞读取用例共享 `BLOCKING_READS`，必须串行执行才能断言返回时归零。
#[cfg(test)]
static BLOCKING_READ_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_mode_size_resolves_current_mode() {
        // 🔴3：list_monitors 的尺寸来源——current_mode 命中 modes。
        let pm = PhysicalMonitor {
            connector: "DP-1".into(),
            vendor: "V".into(),
            product: "P".into(),
            serial: "S".into(),
            modes: vec![
                MonitorMode {
                    id: "1920x1080@60".into(),
                    width: 1920,
                    height: 1080,
                    refresh: 60.0,
                },
                MonitorMode {
                    id: "2560x1440@144".into(),
                    width: 2560,
                    height: 1440,
                    refresh: 144.0,
                },
            ],
            current_mode: Some("2560x1440@144".into()),
            current_mode_explicit: true,
        };
        assert_eq!(pm.active_mode_size(), Some((2560, 1440)));
    }

    #[test]
    fn active_mode_size_none_when_id_unknown() {
        // current_mode 未命中 modes → None（调用方以 0 兜底 + warn，
        // 不猜测尺寸）。
        let pm = PhysicalMonitor {
            connector: "DP-1".into(),
            vendor: "V".into(),
            product: "P".into(),
            serial: "S".into(),
            modes: vec![MonitorMode {
                id: "a".into(),
                width: 100,
                height: 200,
                refresh: 60.0,
            }],
            current_mode: Some("missing".into()),
            current_mode_explicit: true,
        };
        assert_eq!(pm.active_mode_size(), None);
    }

    #[test]
    fn physical_monitor_defaults_current_mode_to_first() {
        // 解析路径的回退语义：is-current 未命中时取首个模式 id。
        let pm = PhysicalMonitor {
            connector: "eDP-1".into(),
            vendor: "V".into(),
            product: "P".into(),
            serial: "S".into(),
            modes: vec![MonitorMode {
                id: "only".into(),
                width: 800,
                height: 600,
                refresh: 60.0,
            }],
            current_mode: None,
            current_mode_explicit: false,
        };
        assert_eq!(pm.active_mode_size(), None); // current=None 直接 None
    }

    #[test]
    fn apply_method_values_match_mutter_contract() {
        assert_eq!(ApplyMethod::Verify as u32, 0);
        assert_eq!(ApplyMethod::Temporary as u32, 1);
        assert_eq!(ApplyMethod::Persistent as u32, 2);
    }

    #[test]
    fn layout_defaults_are_empty() {
        let l = MonitorLayout::default();
        assert_eq!(l.serial, 0);
        assert_eq!(l.layout_mode, None);
        assert!(l.monitors.is_empty());
        assert!(l.logical_monitors.is_empty());
    }

    fn monitor(connector: &str, width: i32, height: i32, explicit: bool) -> PhysicalMonitor {
        PhysicalMonitor {
            connector: connector.into(),
            vendor: String::new(),
            product: String::new(),
            serial: String::new(),
            modes: vec![MonitorMode {
                id: format!("{width}x{height}@60"),
                width,
                height,
                refresh: 60.0,
            }],
            current_mode: Some(format!("{width}x{height}@60")),
            current_mode_explicit: explicit,
        }
    }

    fn logical(x: i32, y: i32, scale: f64, transform: u32, connectors: &[&str]) -> LogicalMonitor {
        LogicalMonitor {
            x,
            y,
            scale,
            transform,
            primary: false,
            connectors: connectors.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn desktop_layout_matches_logical_sample_from_criteria() {
        let layout = MonitorLayout {
            serial: 7,
            layout_mode: None,
            monitors: vec![
                monitor("A", 1920, 1080, true),
                monitor("B", 2000, 1125, true),
            ],
            logical_monitors: vec![
                logical(-1280, -80, 1.5, 0, &["A"]),
                logical(0, 40, 1.25, 0, &["B"]),
            ],
        };
        let desktop = layout.to_desktop_layout().expect("valid layout");
        assert_eq!(desktop.serial, 7);
        assert_eq!(desktop.mode, LayoutMode::Logical);
        assert_eq!(
            desktop.monitors,
            vec![
                Rect {
                    x: -1280,
                    y: -80,
                    width: 1280,
                    height: 720,
                },
                Rect {
                    x: 0,
                    y: 40,
                    width: 1600,
                    height: 900,
                },
            ]
        );
        assert_eq!(
            desktop.bounds(),
            Some(Rect {
                x: -1280,
                y: -80,
                width: 2880,
                height: 1020,
            })
        );
        assert!(desktop.contains(800, 420));
        assert!(!desktop.contains(-640, 800), "gap between A and B");
        assert!(!desktop.contains(1600, 420), "right edge is exclusive");
    }

    #[test]
    fn desktop_layout_swaps_rotated_axes_and_rounds_half_up() {
        let rotated = MonitorLayout {
            serial: 1,
            layout_mode: Some(1),
            monitors: vec![monitor("eDP-1", 1920, 1080, true)],
            logical_monitors: vec![logical(0, 0, 1.5, 1, &["eDP-1"])],
        };
        let logical_layout = rotated.to_desktop_layout().expect("logical layout");
        assert_eq!(
            logical_layout.monitors,
            vec![Rect {
                x: 0,
                y: 0,
                width: 720,
                height: 1280,
            }]
        );

        let mut physical = rotated.clone();
        physical.layout_mode = Some(2);
        let physical_layout = physical.to_desktop_layout().expect("physical layout");
        assert_eq!(physical_layout.mode, LayoutMode::Physical);
        assert_eq!(
            physical_layout.monitors,
            vec![Rect {
                x: 0,
                y: 0,
                width: 1080,
                height: 1920,
            }]
        );

        // 半整取大：1925 / 2 = 962.5 → 963。
        let half = MonitorLayout {
            serial: 2,
            layout_mode: None,
            monitors: vec![monitor("DP-1", 1925, 1080, true)],
            logical_monitors: vec![logical(0, 0, 2.0, 0, &["DP-1"])],
        };
        assert_eq!(
            half.to_desktop_layout().expect("half-up").monitors[0].width,
            963
        );
    }

    #[test]
    fn desktop_layout_rejects_missing_or_contradictory_geometry() {
        let base = MonitorLayout {
            serial: 1,
            layout_mode: None,
            monitors: vec![monitor("DP-1", 1920, 1080, true)],
            logical_monitors: vec![logical(0, 0, 1.0, 0, &["DP-1"])],
        };
        assert!(base.to_desktop_layout().is_ok());

        let unknown_mode = MonitorLayout {
            layout_mode: Some(9),
            ..base.clone()
        };
        assert!(matches!(
            unknown_mode.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("layout-mode")
        ));

        let zero_mode = MonitorLayout {
            layout_mode: Some(0),
            ..base.clone()
        };
        assert!(
            matches!(zero_mode.to_desktop_layout(), Err(LayoutError::Invalid(_))),
            "layout-mode 0 is not a mutter layout mode"
        );

        let unknown_transform = MonitorLayout {
            logical_monitors: vec![logical(0, 0, 1.0, 9, &["DP-1"])],
            ..base.clone()
        };
        assert!(matches!(
            unknown_transform.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("transform")
        ));

        let missing_output = MonitorLayout {
            logical_monitors: vec![logical(0, 0, 1.0, 0, &["HDMI-1"])],
            ..base.clone()
        };
        assert!(matches!(
            missing_output.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("missing output")
        ));

        let no_explicit_mode = MonitorLayout {
            monitors: vec![monitor("DP-1", 1920, 1080, false)],
            ..base.clone()
        };
        assert!(matches!(
            no_explicit_mode.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("no active mode")
        ));

        let contradicted_mirror = MonitorLayout {
            monitors: vec![
                monitor("DP-1", 1920, 1080, true),
                monitor("HDMI-1", 2560, 1440, true),
            ],
            logical_monitors: vec![logical(0, 0, 1.0, 0, &["DP-1", "HDMI-1"])],
            ..base.clone()
        };
        assert!(matches!(
            contradicted_mirror.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("mirrored")
        ));

        let reused_output = MonitorLayout {
            logical_monitors: vec![
                logical(0, 0, 1.0, 0, &["DP-1"]),
                logical(1920, 0, 1.0, 0, &["DP-1"]),
            ],
            ..base.clone()
        };
        assert!(matches!(
            reused_output.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("multiple logical monitors")
        ));

        let zero_scale = MonitorLayout {
            logical_monitors: vec![logical(0, 0, 0.0, 0, &["DP-1"])],
            ..base.clone()
        };
        assert!(matches!(
            zero_scale.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("scale")
        ));

        let no_active_output = MonitorLayout {
            logical_monitors: vec![logical(0, 0, 1.0, 0, &[])],
            ..base
        };
        assert!(matches!(
            no_active_output.to_desktop_layout(),
            Err(LayoutError::Invalid(msg)) if msg.contains("no active output")
        ));
    }

    #[test]
    fn logical_monitor_roundtrip() {
        // 序列化形状稳定（doctor/日志输出依赖）。
        let lm = LogicalMonitor {
            x: 1920,
            y: 0,
            scale: 1.5,
            transform: 0,
            primary: true,
            connectors: vec!["DP-1".into()],
        };
        let json = serde_json::to_string(&lm).unwrap();
        assert!(json.contains("1920"));
        assert!(json.contains("1.5"));
        assert!(json.contains("DP-1"));
    }

    #[test]
    fn malformed_layout_mode_property_is_not_treated_as_logical() {
        let mut props = HashMap::new();
        props.insert("layout-mode".to_string(), ov(Value::from("logical")));
        let parsed =
            parse_current_state((1, Vec::new(), Vec::new(), props)).expect("parse monitors");
        assert_eq!(parsed.layout_mode, Some(u32::MAX));
        assert!(matches!(
            parsed.to_desktop_layout(),
            Err(LayoutError::Invalid(_))
        ));
    }

    use std::collections::HashMap;
    use std::process::Stdio;
    use zbus::zvariant::{OwnedValue, Value};

    /// 独立私有 session bus（避免进程级环境变量与并行测试竞争）。
    struct TestBus {
        addr: String,
        _child: std::process::Child,
    }

    impl TestBus {
        async fn start() -> Self {
            let mut child = {
                let _fork_guard = crate::fork_guard::lock();
                std::process::Command::new("dbus-daemon")
                    .args(["--session", "--nofork", "--print-address=1"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("dbus-daemon must be installed for display config tests")
            };
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_address_line(stdout);
            assert!(addr.starts_with("unix:"), "unexpected address {addr:?}");
            Self {
                addr,
                _child: child,
            }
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
            // SIGTERM 让 dbus-daemon 自行清理 /tmp/dbus-* socket。
            unsafe { libc::kill(self._child.id() as i32, libc::SIGTERM) };
            let _ = self._child.wait();
        }
    }

    fn read_address_line(stdout: std::process::ChildStdout) -> String {
        use std::io::Read as _;
        let mut reader = std::io::BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0u8; 1];
            match reader.read_exact(&mut buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("read dbus-daemon address: {e}"),
            }
            bytes.push(buf[0]);
            if buf[0] == b'\n' {
                break;
            }
        }
        let line = String::from_utf8(bytes).expect("address is UTF-8");
        line.trim_end_matches('\n').to_string()
    }

    fn ov(value: Value<'static>) -> OwnedValue {
        OwnedValue::try_from(value).expect("owned value")
    }

    fn mode_tuple(id: &str, w: i32, h: i32, refresh: f64, current: Option<bool>) -> WireMode {
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        if let Some(flag) = current {
            props.insert("is-current".to_string(), ov(Value::from(flag)));
        }
        (id.to_string(), w, h, refresh, 1.0, vec![1.0], props)
    }

    fn connector_tuple(name: &str) -> WireConnector {
        (
            name.to_string(),
            String::new(),
            String::new(),
            String::new(),
        )
    }

    /// mock `org.gnome.Mutter.DisplayConfig`：返回固定 GetCurrentState 载荷。
    /// 返回类型与 Mutter 51.1 真实签名一致（不是 `av`）。
    struct FakeDisplayConfig;

    #[zbus::interface(name = "org.gnome.Mutter.DisplayConfig")]
    impl FakeDisplayConfig {
        #[zbus(out_args("serial", "monitors", "logical_monitors", "properties"))]
        fn get_current_state(
            &self,
        ) -> (
            u32,
            Vec<WireMonitor>,
            Vec<WireLogicalMonitor>,
            HashMap<String, OwnedValue>,
        ) {
            let dp = (
                (
                    "DP-1".to_string(),
                    "Vendor".to_string(),
                    "Product".to_string(),
                    "Serial".to_string(),
                ),
                vec![
                    mode_tuple("1920x1080@60", 1920, 1080, 60.0, Some(true)),
                    mode_tuple("2560x1440@144", 2560, 1440, 144.0, None),
                ],
                HashMap::<String, OwnedValue>::new(),
            );
            let edp = (
                (
                    "eDP-1".to_string(),
                    "Vendor".to_string(),
                    "Product".to_string(),
                    "Serial".to_string(),
                ),
                vec![mode_tuple("2560x1440@144", 2560, 1440, 144.0, Some(true))],
                HashMap::<String, OwnedValue>::new(),
            );
            let logical_dp = (
                0i32,
                0i32,
                1.5f64,
                0u32,
                true,
                vec![connector_tuple("DP-1")],
                HashMap::<String, OwnedValue>::new(),
            );
            let logical_edp = (
                1280i32,
                0i32,
                2.0f64,
                1u32,
                false,
                vec![connector_tuple("eDP-1")],
                HashMap::<String, OwnedValue>::new(),
            );
            let mut props = HashMap::new();
            props.insert("layout-mode".to_string(), ov(Value::from(1u32)));
            (42, vec![dp, edp], vec![logical_dp, logical_edp], props)
        }
    }

    /// 不回复 `GetCurrentState` 的合成器：验证底层读取按预算退出。
    struct HangingDisplayConfig;

    #[zbus::interface(name = "org.gnome.Mutter.DisplayConfig")]
    impl HangingDisplayConfig {
        #[zbus(out_args("serial", "monitors", "logical_monitors", "properties"))]
        async fn get_current_state(
            &self,
        ) -> (
            u32,
            Vec<WireMonitor>,
            Vec<WireLogicalMonitor>,
            HashMap<String, OwnedValue>,
        ) {
            std::future::pending::<()>().await;
            unreachable!("pending never resolves")
        }
    }

    async fn spawn_fake_display_config(bus: &TestBus) -> zbus::Connection {
        let conn = bus.connect().await;
        conn.object_server()
            .at(crate::error::DISPLAY_CONFIG_PATH, FakeDisplayConfig)
            .await
            .expect("register DisplayConfig");
        use zbus::names::WellKnownName;
        conn.request_name(
            WellKnownName::try_from(DISPLAY_CONFIG_SERVICE.to_string())
                .expect("valid service name"),
        )
        .await
        .expect("claim DisplayConfig name");
        conn
    }

    /// Mutter 51.1 `org.gnome.Mutter.DisplayConfig.GetCurrentState` 的真实回复签名。
    const MUTTER_GET_CURRENT_STATE_SIGNATURE: &str =
        "ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv}";

    fn method_out_signature(xml: &str, method: &str) -> String {
        let open = format!("<method name=\"{method}\">");
        let start = xml.find(&open).expect("method present in introspection");
        let body = &xml[start..];
        let end = body
            .find("</method>")
            .expect("method close in introspection");
        let mut signature = String::new();
        let mut rest = &body[..end];
        while let Some(pos) = rest.find("type=\"") {
            rest = &rest[pos + "type=\"".len()..];
            let close = rest.find('"').expect("type attribute close");
            signature.push_str(&rest[..close]);
            rest = &rest[close + 1..];
        }
        signature
    }

    #[tokio::test]
    async fn fake_display_config_advertises_real_mutter_signature() {
        let bus = TestBus::start().await;
        let _svc = spawn_fake_display_config(&bus).await;
        let conn = bus.connect().await;
        let node = zbus::fdo::IntrospectableProxy::builder(&conn)
            .destination(DISPLAY_CONFIG_SERVICE)
            .expect("static service name")
            .path(crate::error::DISPLAY_CONFIG_PATH)
            .expect("static object path")
            .build()
            .await
            .expect("introspectable proxy");
        let xml = node.introspect().await.expect("introspect");
        assert_eq!(
            method_out_signature(&xml, "GetCurrentState"),
            MUTTER_GET_CURRENT_STATE_SIGNATURE,
            "fixture must advertise Mutter 51.1's real multi-argument reply signature; got:\n{xml}"
        );
    }

    #[tokio::test]
    async fn get_current_state_parses_monitors_modes_and_logical_layout() {
        let bus = TestBus::start().await;
        let _svc = spawn_fake_display_config(&bus).await;
        let conn = bus.connect().await;
        let client = DisplayConfig::new(conn);

        client.probe().await.expect("probe hits GetCurrentState");
        let layout = client.get_current_state().await.expect("state parses");

        assert_eq!(layout.serial, 42);
        assert_eq!(layout.layout_mode, Some(1), "layout-mode property parsed");
        assert_eq!(layout.monitors.len(), 2);

        let dp = &layout.monitors[0];
        assert_eq!(dp.connector, "DP-1");
        assert_eq!(dp.modes.len(), 2);
        assert_eq!(
            dp.current_mode.as_deref(),
            Some("1920x1080@60"),
            "is-current=true wins over the first mode"
        );
        assert_eq!(dp.active_mode_size(), Some((1920, 1080)));
        assert!(dp.current_mode_explicit);
        assert_eq!(dp.modes[1].refresh, 144.0);

        let edp = &layout.monitors[1];
        assert_eq!(
            edp.current_mode.as_deref(),
            Some("2560x1440@144"),
            "explicit is-current selects the active mode"
        );
        assert_eq!(edp.active_mode_size(), Some((2560, 1440)));
        assert!(
            edp.current_mode_explicit,
            "is-current marks the active mode as explicit"
        );
        assert_eq!(edp.explicit_active_mode_size(), Some((2560, 1440)));

        assert_eq!(layout.logical_monitors.len(), 2);
        let first = &layout.logical_monitors[0];
        assert_eq!(first.x, 0);
        assert_eq!(first.scale, 1.5);
        assert!(first.primary);
        assert_eq!(first.connectors, ["DP-1"]);
        let second = &layout.logical_monitors[1];
        assert_eq!(second.x, 1280);
        assert_eq!(second.scale, 2.0);
        assert_eq!(second.transform, 1);
        assert!(!second.primary);
        assert_eq!(second.connectors, ["eDP-1"]);

        let desktop = layout.to_desktop_layout().expect("non-empty layout");
        assert_eq!(desktop.serial, 42);
        assert_eq!(
            desktop.monitors,
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                Rect {
                    x: 1280,
                    y: 0,
                    width: 720,
                    height: 1280,
                },
            ]
        );
    }

    #[test]
    fn layout_conversion_rejects_output_without_explicit_active_mode() {
        let monitor = (
            (
                "eDP-1".to_string(),
                "Vendor".to_string(),
                "Product".to_string(),
                "Serial".to_string(),
            ),
            vec![mode_tuple("2560x1440@144", 2560, 1440, 144.0, None)],
            HashMap::<String, OwnedValue>::new(),
        );
        let logical = (
            0i32,
            0i32,
            2.0f64,
            0u32,
            true,
            vec![connector_tuple("eDP-1")],
            HashMap::<String, OwnedValue>::new(),
        );
        let layout = parse_current_state((7, vec![monitor], vec![logical], HashMap::new()))
            .expect("monitor listing keeps the first-mode fallback");
        assert_eq!(
            layout.monitors[0].current_mode.as_deref(),
            Some("2560x1440@144")
        );
        assert!(!layout.monitors[0].current_mode_explicit);
        let err = layout
            .to_desktop_layout()
            .expect_err("fallback mode is not trustworthy geometry");
        assert!(
            matches!(&err, LayoutError::Invalid(m) if m.contains("eDP-1 has no active mode")),
            "{err:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_layout_read_parses_real_signature_through_production_path() {
        let _serial = BLOCKING_READ_LOCK.lock().await;
        let bus = TestBus::start().await;
        let _svc = spawn_fake_display_config(&bus).await;
        let addr = bus.addr.clone();
        let layout = tokio::task::spawn_blocking(move || {
            get_current_state_blocking_with_timeout(Duration::from_millis(500), Some(addr))
        })
        .await
        .expect("blocking task")
        .expect("blocking state parses");
        assert_eq!(layout.serial, 42);
        let desktop = layout.to_desktop_layout().expect("non-empty layout");
        assert_eq!(desktop.serial, 42);
        assert_eq!(
            desktop.monitors,
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                Rect {
                    x: 1280,
                    y: 0,
                    width: 720,
                    height: 1280,
                },
            ]
        );
        assert_eq!(BLOCKING_READS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_layout_read_timeout_releases_reader_before_returning() {
        let _serial = BLOCKING_READ_LOCK.lock().await;
        let bus = TestBus::start().await;
        let server = bus.connect().await;
        server
            .object_server()
            .at(crate::error::DISPLAY_CONFIG_PATH, HangingDisplayConfig)
            .await
            .expect("register hanging DisplayConfig");
        server
            .request_name(
                zbus::names::WellKnownName::try_from(DISPLAY_CONFIG_SERVICE.to_string())
                    .expect("valid service name"),
            )
            .await
            .expect("claim DisplayConfig name");

        let addr = bus.addr.clone();
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                get_current_state_blocking_with_timeout(Duration::from_millis(50), Some(addr))
            }),
        )
        .await
        .expect("bounded layout read must return before the test deadline")
        .expect("blocking task");
        assert!(outcome.is_err(), "silent Mutter must fail the read");
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "layout read must be bounded by its method timeout: {:?}",
            started.elapsed()
        );
        assert_eq!(
            BLOCKING_READS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the blocking reader thread must exit before the request returns"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_layout_read_bounds_silent_handshake_and_releases_reader() {
        let _serial = BLOCKING_READ_LOCK.lock().await;
        // 监听但不读写的原始 socket：可以完成 TCP/unix connect，但不回复 D-Bus
        // 认证与 Hello；只有把握手也放进同一截止，读取线程才不会残留在常驻 daemon。
        let path = std::env::temp_dir().join(format!(
            "agent-shell-silent-bus-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind silent bus");
        let addr = format!("unix:path={}", path.display());

        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                get_current_state_blocking_with_timeout(Duration::from_millis(50), Some(addr))
            }),
        )
        .await
        .expect("bounded layout read must return before the test deadline")
        .expect("blocking task");
        let err = outcome.expect_err("silent handshake must fail the read");
        assert!(
            err.to_string().contains("did not complete within 50ms"),
            "got: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "handshake must share the layout read deadline: {:?}",
            started.elapsed()
        );
        assert_eq!(
            BLOCKING_READS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the reader thread must exit even when the bus handshake stalls"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn get_current_state_without_service_maps_to_display_config_error() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let client = DisplayConfig::new(conn);
        let err = client.probe().await.expect_err("no service on bus");
        assert!(matches!(err, MutterError::DisplayConfig(_)), "{err:?}");
    }
}
