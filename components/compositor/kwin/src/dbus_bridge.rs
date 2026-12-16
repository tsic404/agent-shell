//! D-Bus ↔ KWin Scripting 桥接（设计文档 §7.3 / §7.5，`dbus_bridge.rs`）。
//!
//! KWin 5.27 与 6 的 `loadScript` 均返回 int32 脚本 id，实例注册路径因版本
//! 而异（V6 `/Scripting/Script<id>`，V5 `/<id>`）；`run` 无返回值，结果经
//! 响应服务 + 请求 id 回传（策略 B/C，见 §7.5）。长驻事件脚本的推送走独立
//! 事件队列（[`EventQueue`]，见 [`crate::event_script`]），与一次性查询的
//! 按 id 表完全隔离。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Mutex};
use uuid::Uuid;
use zbus::zvariant::ObjectPath;
use zbus::{Connection, Proxy};

use crate::error::{KWinError, Result};
use crate::scripts::ScriptTemplate;
use crate::scripts::RESPONSE_IFACE;
use crate::scripts::RESPONSE_NAME_TOKEN;
use crate::scripts::RESPONSE_PATH;
use crate::scripts::RESPONSE_SERVICE;

/// Scripting 默认超时（§7.3：5s / 1 重试）。
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(5);

/// org.kde.KWin Scripting 服务常量（§3.5 调研记录）。
///
/// 兼容性注记：`Scripting` 单例在 KWin 内部构造完成前不会
/// 注册 `/Scripting`（upstream `scripting.cpp` 构造尾部才 registerObject）。
/// 会话早期探测可能返回 UnknownObject/UnknownInterface——这是时序现象，
/// 不是接口被移除；调用方应重试或降级，而非判定能力缺失。所有
/// Scripting 方法调用统一使用本服务名 + `/Scripting` 路径 +
/// `org.kde.kwin.Scripting` 接口，不做版本分支。
pub const SCRIPTING_SERVICE: &str = "org.kde.KWin";
/// Scripting 对象路径（`loadScript`/`unloadScript` 等接口所在）。
pub const SCRIPTING_PATH: &str = "/Scripting";

/// 每个桥接实例的响应服务总线名序号：与 pid 组合，跨进程与进程内均唯一。
static RESPONSE_NAME_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 本实例唯一的响应服务总线名。
///
/// 固定名（`com.agent_shell.Response`）被同机另一个 daemon 排队/占用后，
/// KWin 脚本的 callDBus 会落到别人的响应服务；本实例的每次脚本查询都只能
/// 等到 SCRIPT_TIMEOUT。瞬态 daemon 或重叠重启会让这种情况自然发生，
/// 所以名字必须每实例唯一。
fn instance_response_bus_name() -> String {
    let seq = RESPONSE_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{RESPONSE_SERVICE}.p{}.i{seq}", std::process::id())
}

/// 探测 Scripting 桥接可用性：对 `/Scripting` 做一次 introspect 并检查
/// `org.kde.kwin.Scripting` 接口是否出现。
///
/// 供 doctor 与降级链在**不加载脚本**的前提下确认通道健康。注意上游
/// `loadScript` 返回 int（`loadedScripts` 在 KWin 5.27/6 不存在）——探测刻意
/// 不依赖任何具体方法签名。
pub async fn probe_scripting(conn: &Connection) -> Result<()> {
    let node = zbus::fdo::IntrospectableProxy::builder(conn)
        .destination(SCRIPTING_SERVICE)
        .expect("static service name")
        .path(SCRIPTING_PATH)
        .expect("static object path")
        .build()
        .await
        .map_err(|e| KWinError::Scripting(format!("scripting probe build: {e}")))?;
    let xml = node.introspect().await.map_err(|e| {
        // UnknownObject = 服务可达但 /Scripting 未注册（能力缺失，非时序）；
        // 其余（ServiceUnknown/NoReply/连接断开）属瞬时不可达，可自愈重试。
        // introspect() 把标准 FDO 错误反序列化为 `zbus::fdo::Error`。
        if matches!(&e, zbus::fdo::Error::UnknownObject(_)) {
            KWinError::ScriptingUnavailable(format!(
                "scripting probe: {SCRIPTING_SERVICE}{SCRIPTING_PATH} not registered: {e}"
            ))
        } else {
            KWinError::Scripting(format!(
                "scripting probe: {SCRIPTING_SERVICE}{SCRIPTING_PATH} unreachable: {e} \
                 (KWin may still be starting; retry later)"
            ))
        }
    })?;
    if scripting_interface_advertised(&xml) {
        Ok(())
    } else {
        Err(KWinError::ScriptingUnavailable(format!(
            "scripting probe: org.kde.kwin.Scripting interface not advertised at \
             {SCRIPTING_PATH} (introspection returned no such interface)"
        )))
    }
}

/// introspection XML 是否广告了 `org.kde.kwin.Scripting` 接口。
///
/// 只认精确的接口声明属性 `name="org.kde.kwin.Scripting"`（上游
/// `Q_CLASSINFO("D-Bus Interface", ...)` 经 introspection 导出的唯一
/// 形态）——裸子串会误匹配 `org.kde.kwin.Scripting.Foo` 等无关引用。
fn scripting_interface_advertised(xml: &str) -> bool {
    xml.contains("<interface name=\"org.kde.kwin.Scripting\"")
}

/// 按请求 id 分发回传的共享表（ResponseService 写、查询协程读删）。
#[derive(Default)]
struct ResponseRouter {
    /// req_id → 该查询的回传接收端。
    waiters: HashMap<String, oneshot::Sender<String>>,
}

impl ResponseRouter {
    /// 注册等待者，返回接收端。
    fn register(&mut self, req_id: String) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        self.waiters.insert(req_id, tx);
        rx
    }

    /// 按 id 投递；无匹配等待者（如迟到/伪造回传）则丢弃并计数。
    fn dispatch(&mut self, req_id: &str, payload: String) -> bool {
        match self.waiters.remove(req_id) {
            Some(tx) => tx.send(payload).is_ok(),
            None => false,
        }
    }

    /// 清理已放弃的等待者（超时后调用，防止表无限增长）。
    fn abandon(&mut self, req_id: &str) {
        self.waiters.remove(req_id);
    }
}

type SharedRouter = Arc<Mutex<ResponseRouter>>;

/// 事件推送去重（归一化前）：同一 `kwin_wayland` 内残留的 `event_monitor`
/// 脚本实例会把同一条真实事件推送 N 次。判重分两档：
/// - 新格式（带 `occurred_at`）：键 = `(event, id, occurred_at)` 精确判重，
///   同 `(event, id)` 但 `occurred_at` 不同的真实事件（快速 alt-tab A→B→A、
///   焦点抖动、同窗口连续事件）判独立，不被误吞；
/// - 旧格式（历史遗留实例无 `occurred_at`）：键 = `(event, id)`，以
///   [`MERGE_WINDOW_MS`] 内的**到达时刻邻近**判「同一事件的 legacy/new
///   副本」——legacy 标记按到达时刻记录、合并后清除，不粘滞污染整窗。
///
/// `receipt_ms`（桥接接收时刻）仅用于窗口过期与副本邻近判定，不冒充事件
/// 发生时刻。
///
/// 窗口依据：同一信号发射时各实例经异步 `callDBus`（fire-and-forget）在
/// **微秒级**入队，桥接在 ~1-2ms 内收齐全部副本；窗口生命周期事件
/// （开关/聚焦）含合成器工作，间隔通常 >20ms。取 20ms 约 10 倍副本突发
/// 量级、远低于真实事件间隔，既不漏判副本也不误吞连续事件。
///
/// 降级语义：若某实例的副本延迟 >5ms（`MERGE_WINDOW_MS`），legacy/new 不再
/// 互相合并，退化为**多投递**（该副本单独成一条）而非漏投递——合并窗口
/// （5ms）严格低于真实事件间隔（>20ms），同键下一条不同 `occurred_at` 的
/// 真实事件必然落在窗口外，不会被当作副本吸收。
const DEDUP_WINDOW_MS: u64 = 20;

/// 副本邻近窗口：同一次信号发射的 legacy（无 `occurred_at`）与新格式
/// （带 `occurred_at`）副本经异步 `callDBus` 在微秒级到达，桥接收齐约
/// 1-2ms；取 5ms 覆盖 DBus 调度抖动，又远低于真实事件间隔（>20ms），
/// 不会把连续真实事件误判为副本。
const MERGE_WINDOW_MS: u64 = 5;

/// 去重时钟：生产取桥接接收毫秒，测试注入假时钟以确定性覆盖边界。
type DedupClock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// 共享去重句柄：由合成器组件（[`crate::KWinCompositor`]）持有，桥接克隆
/// 同一实例，使判重状态生命周期与合成器一致而非与单条连接一致。当前无桥接
/// 重建路径，句柄为前瞻性持有。
pub(crate) type EventDeduperHandle = Arc<Mutex<EventDeduper>>;

pub(crate) struct EventDeduper {
    /// (event, id) → 窗口内的去重状态。
    seen: HashMap<(String, String), DedupBucket>,
    clock: DedupClock,
    /// 新格式 `(event, id, occurred_at)` 精确命中次数（tracing 计数）。
    occurred_ats_hits: u64,
    /// 距 legacy 副本 ≤ [`MERGE_WINDOW_MS`] 判重复次数（tracing 计数）。
    legacy_twin_hits: u64,
    /// 距新格式副本 ≤ [`MERGE_WINDOW_MS`] 判重复次数（tracing 计数）。
    new_twin_hits: u64,
}

/// 同一 `(event, id)` 在滑动窗口内的去重状态。
struct DedupBucket {
    /// 最近一次接收时刻（窗口过期依据）。
    last_receipt: u64,
    /// 新格式已见 `occurred_at` 集合（精确判重）。
    occurred_ats: HashSet<u64>,
    /// 最近一次新格式事件的接收时刻（旧格式事件据此判「new twin」）。
    last_new_at: Option<u64>,
    /// 最近一次旧格式事件的接收时刻（新格式事件据此判「legacy twin」）。
    legacy_at: Option<u64>,
}

impl EventDeduper {
    fn new() -> Self {
        Self::with_clock(Arc::new(receipt_ms))
    }

    /// 新建组件级共享句柄（生产构造路径：合成器持有、桥接克隆）。
    pub(crate) fn new_shared() -> EventDeduperHandle {
        Arc::new(Mutex::new(Self::new()))
    }

    fn with_clock(clock: DedupClock) -> Self {
        Self {
            seen: HashMap::new(),
            clock,
            occurred_ats_hits: 0,
            legacy_twin_hits: 0,
            new_twin_hits: 0,
        }
    }

    /// 是否为重复事件。新格式按 `(event, id, occurred_at)` 精确判重，仅在
    /// [`MERGE_WINDOW_MS`] 内邻近的 legacy 副本判「legacy twin」；旧格式
    /// 按到达时刻邻近判「同事件副本」（legacy 或 new）。
    ///
    /// 命中时按类别累加 tracing 计数（`occurred_ats` / `legacy_twin` /
    /// `new_twin`）并发射一条 `debug` 事件——三类命中数现场可观测，用于确认
    /// 窗口余量是否被吃穿（副本到达 >5ms 时 legacy/new twin 命中归零、退化为
    /// 多投递）。
    fn is_duplicate(&mut self, payload: &Value) -> bool {
        let now = (self.clock)();
        let (Some(event), Some(id)) = (
            payload.get("event").and_then(Value::as_str),
            payload.get("id").and_then(Value::as_str),
        ) else {
            // 无 event/id 的事件（理论不可达）不参与去重，直接放行。
            return false;
        };
        let occurred_at = payload.get("occurred_at").and_then(Value::as_u64);
        let key = (event.to_string(), id.to_string());

        self.seen
            .retain(|_, b| now.saturating_sub(b.last_receipt) <= DEDUP_WINDOW_MS);

        // 命中类别先记入局部布尔，待 bucket 借用释放后统一累加计数，
        // 避免跨字段可变借用冲突（seen 与计数字段互斥）。
        let mut occurred_ats_hit = false;
        let mut legacy_twin_hit = false;
        let mut new_twin_hit = false;

        match self.seen.get_mut(&key) {
            Some(bucket) => {
                match occurred_at {
                    Some(t) => {
                        if bucket.occurred_ats.contains(&t) {
                            occurred_ats_hit = true;
                        } else {
                            let legacy_twin = bucket
                                .legacy_at
                                .is_some_and(|lat| now.saturating_sub(lat) <= MERGE_WINDOW_MS);
                            bucket.occurred_ats.insert(t);
                            bucket.last_new_at = Some(now);
                            if legacy_twin {
                                // 合并后清除 legacy 标记，避免粘滞污染整窗。
                                bucket.legacy_at = None;
                                legacy_twin_hit = true;
                            }
                        }
                    }
                    None => {
                        let legacy_twin = bucket
                            .legacy_at
                            .is_some_and(|lat| now.saturating_sub(lat) <= MERGE_WINDOW_MS);
                        let new_twin = bucket
                            .last_new_at
                            .is_some_and(|nat| now.saturating_sub(nat) <= MERGE_WINDOW_MS);
                        if legacy_twin {
                            legacy_twin_hit = true;
                        }
                        if new_twin {
                            new_twin_hit = true;
                        }
                        if !(legacy_twin || new_twin) {
                            bucket.legacy_at = Some(now);
                        }
                    }
                }
                bucket.last_receipt = now;
            }
            None => {
                let mut bucket = DedupBucket {
                    last_receipt: now,
                    occurred_ats: HashSet::new(),
                    last_new_at: None,
                    legacy_at: None,
                };
                match occurred_at {
                    Some(t) => {
                        bucket.occurred_ats.insert(t);
                        bucket.last_new_at = Some(now);
                    }
                    None => bucket.legacy_at = Some(now),
                }
                self.seen.insert(key, bucket);
            }
        }

        if occurred_ats_hit {
            self.occurred_ats_hits += 1;
        }
        if legacy_twin_hit {
            self.legacy_twin_hits += 1;
        }
        if new_twin_hit {
            self.new_twin_hits += 1;
        }

        let duplicate = occurred_ats_hit || legacy_twin_hit || new_twin_hit;
        if duplicate {
            let kind = if occurred_ats_hit {
                "occurred_ats"
            } else if legacy_twin_hit {
                "legacy_twin"
            } else {
                "new_twin"
            };
            tracing::debug!(
                kind,
                event,
                id,
                occurred_ats_hits = self.occurred_ats_hits,
                legacy_twin_hits = self.legacy_twin_hits,
                new_twin_hits = self.new_twin_hits,
                "duplicate event push dropped"
            );
        }
        duplicate
    }
}

/// 进程内单调毫秒时钟：桥接**接收**事件推送的时刻（仅用于去重窗口过期，
/// 与 `event` crate 的毫秒口径一致，不冒充事件发生时刻）。
fn receipt_ms() -> u64 {
    use std::sync::LazyLock;
    static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
    Instant::now().duration_since(*EPOCH).as_millis() as u64
}

/// 事件脚本信号注册验证结果：`event_monitor.js` 的 `__ready__`/`__error__`
/// 标记经 [`ResponseService::send_result`] 路由至此，供
/// [`crate::event_script::spawn_event_monitor`] 判定信号是否真实接线。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RegistrationOutcome {
    /// 三个信号全部 `connect` 成功。
    Ready,
    /// 某个 `connect` 抛错，脚本装配中止（携带异常文本）。
    Failed(String),
}

/// D-Bus ↔ KWin Scripting 桥接（补充通道入口）。
pub struct KWinBridge {
    /// session bus 连接（Scripting 调用与响应服务共用，保活句柄）。
    conn: Connection,
    /// 本实例申请的唯一响应服务总线名（见 [`instance_response_bus_name`]）。
    response_bus_name: String,
    /// 按请求 id 的回传路由表。
    router: SharedRouter,
    /// 事件推送接收端（subscribe 时取走；Some=未订阅）。
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<Value>>>,
    /// 事件脚本信号注册标记的接收通道（spawn_event_monitor 验证用；
    /// 标记先到即被响应服务消费，后续 subscribe 重新 prepare 覆盖）。
    registration: Arc<Mutex<Option<oneshot::Sender<RegistrationOutcome>>>>,
    /// 事件去重句柄（组件级共享；桥接重建时由合成器复用同一实例）。
    dedup: EventDeduperHandle,
    /// 无等待者（doctor 默认态 / 残留实例）时记录的最近一次注册标记，
    /// 供 doctor 区分「未加载」与「加载后零注册」。std Mutex——doctor_lines
    /// 同步读取。
    late_registration: Arc<std::sync::Mutex<Option<RegistrationOutcome>>>,
}

impl KWinBridge {
    /// 建桥：连接 session bus 并注册本实例唯一的响应服务总线名，
    /// 同时创建**独立**的事件去重句柄。
    ///
    /// 总线不可达即失败——补充通道整体不可用时上层应报
    /// BackendUnavailable（Wayland 协议通道不受影响）。
    ///
    /// 每次调用都新建去重句柄，不保证跨重建去重；组件级装配（`KWinCompositor`）
    /// 应经 [`connect_with_dedup`] 注入组件持有的共享句柄。
    pub async fn connect() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| KWinError::Scripting(format!("session bus connect: {e}")))?;
        Self::with_connection(conn).await
    }

    /// 组件级装配：注入组件持有的共享去重句柄建桥，使判重状态的生命周期与
    /// 合成器（组件）一致而非与单条连接一致。
    ///
    /// 当前代码无桥接重建路径（`KWinBridge` 仅在 `new_wayland`/`new_x11`
    /// 各构造一次，`ensure_event_pipeline` 重试复用同一桥接）：本入口为未来
    /// 桥接重建的前瞻性接线点——届时复用本句柄判重历史即不归零。
    pub(crate) async fn connect_with_dedup(dedup: EventDeduperHandle) -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| KWinError::Scripting(format!("session bus connect: {e}")))?;
        Self::with_dedup(conn, dedup).await
    }

    /// 基于既有 session bus 连接建桥（KdeBackend 共享 dbus 句柄场景），
    /// 创建**独立**的事件去重句柄——不保证跨重建去重；组件级装配应经
    /// [`with_dedup`] 注入组件持有的共享句柄。
    pub async fn with_connection(conn: Connection) -> Result<Self> {
        Self::with_dedup(conn, EventDeduper::new_shared()).await
    }

    /// 基于既有连接建桥，注入组件级共享去重句柄（组件级装配路径；与
    /// [`connect_with_dedup`] 同语义，仅连接来源不同）。
    pub(crate) async fn with_dedup(conn: Connection, dedup: EventDeduperHandle) -> Result<Self> {
        let response_bus_name = instance_response_bus_name();
        let router = Arc::new(Mutex::new(ResponseRouter::default()));
        // 事件推送队列：event_monitor.js 的每次 sendResult 进这里，
        // 不进按 id 路由表（事件没有请求 id，见 🔴1）。接收端由桥接持有，
        // subscribe() 时取走；未订阅前的事件在 channel 缓存不丢失。
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        // 信号注册标记通道：spawn_event_monitor 在 run 前 prepare，响应服务
        // 收到 __ready__/__error__ 标记时消费并投递，事件队列保持纯净。
        let registration = Arc::new(Mutex::new(None::<oneshot::Sender<RegistrationOutcome>>));
        let late_registration = Arc::new(std::sync::Mutex::new(None::<RegistrationOutcome>));

        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::clone(&registration),
            dedup: Arc::clone(&dedup),
            late_registration: Arc::clone(&late_registration),
        };
        // 在既有连接上挂载响应服务 + 申请 well-known 总线名——单一连接，
        // 保活即保活服务（无需第二个连接句柄）。
        conn.object_server()
            .at(RESPONSE_PATH, service)
            .await
            .map_err(|e| KWinError::Scripting(format!("serve_at: {e}")))?;
        use zbus::names::WellKnownName;
        let bus_name = WellKnownName::try_from(response_bus_name.clone())
            .map_err(|e| KWinError::Scripting(format!("invalid bus name: {e}")))?;
        if let Err(e) = conn.request_name(bus_name).await {
            return Err(KWinError::Scripting(format!(
                "claim {response_bus_name}: {e}"
            )));
        }

        Ok(Self {
            conn,
            response_bus_name,
            router,
            event_rx: Mutex::new(Some(event_rx)),
            registration,
            dedup,
            late_registration,
        })
    }

    /// 共享去重句柄（`for_test` 同步组件字段，及未来桥接重建路径复用）。
    pub(crate) fn dedup(&self) -> EventDeduperHandle {
        Arc::clone(&self.dedup)
    }

    /// 底层连接（版本探测等复用）。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// 本实例的响应服务总线名（测试与诊断用）。
    #[cfg(test)]
    pub(crate) fn response_bus_name(&self) -> &str {
        &self.response_bus_name
    }

    /// 执行一段**完整**的 KWin JS 脚本文本，等待其 callDBus 回传并返回 JSON。
    ///
    /// 流程（§7.5）：注册按 id 等待 → loadScript(文件路径) → run →
    /// 等待回传（超时兜底 stop）。脚本执行于 compositor 进程内，
    /// 任何异常都只体现为「无回传」→ 超时。
    pub async fn run_script(&self, script_name: &str, v6: bool, js: &str) -> Result<Value> {
        let raw = self.run_script_raw(script_name, v6, js).await?;
        serde_json::from_str(&raw)
            .map_err(|e| KWinError::InvalidScriptOutput(format!("{script_name}: {e}")))
    }

    /// 渲染预置模板并执行（一次性查询的标准入口）。
    pub async fn run_template(
        &self,
        tpl: ScriptTemplate,
        v6: bool,
        args: &[(&str, Value)],
    ) -> Result<Value> {
        let name = tpl.file_name();
        let js = self.render_script(tpl, v6, args)?;
        self.run_script(name, v6, &js).await
    }

    /// 渲染模板并注入本实例的唯一响应服务总线名。
    pub(crate) fn render_script(
        &self,
        tpl: ScriptTemplate,
        v6: bool,
        args: &[(&str, Value)],
    ) -> Result<String> {
        let js = tpl.render(v6, args)?;
        Ok(js.replace(RESPONSE_NAME_TOKEN, &self.response_bus_name))
    }

    /// 执行脚本并返回原始 JSON 字符串（不做解析）。
    ///
    /// KWin `loadScript(path, pluginName)` 只接受**文件路径**（上游
    /// `Script::run()` 从磁盘读脚本；传内联源码会被当作路径打开，产生
    /// `FileError: Could not open var windows…`）。因此
    /// 渲染好的脚本体先落盘为 0600 临时文件，run 完成后立即删除。
    async fn run_script_raw(&self, script_name: &str, v6: bool, js: &str) -> Result<String> {
        // 每次查询一个请求 id：内联包装把结果包成 {"req": id, "result": ...}
        // 回传，响应服务按 id 路由——并发查询互不消费对方回传（🔴1）。
        let req_id = Uuid::new_v4().to_string();
        let rx = self.router.lock().await.register(req_id.clone());
        let wrapped = js
            .replace(crate::scripts::REQ_ID_TOKEN, &req_id)
            .replace(RESPONSE_NAME_TOKEN, &self.response_bus_name);

        // KWin 只从磁盘读脚本：落盘临时文件，run 结束后删除。
        // pluginName 用本次请求 UUID——KWin 对已加载的同名插件返回 -1 哨兵，
        // 固定名会在并发/重入查询时互相顶掉（isScriptLoaded 命中旧实例）。
        let staged = match StagedScript::stage(script_name, &wrapped) {
            Ok(s) => s,
            Err(e) => {
                self.router.lock().await.abandon(&req_id);
                return Err(e);
            }
        };

        let scripting = ScriptingProxy::new(&self.conn)
            .await
            .map_err(|e| KWinError::Scripting(format!("scripting proxy: {e}")))?;
        let path = match scripting.load_script(&staged, v6).await {
            Ok(p) => p,
            Err(e) => {
                // loadScript 失败：回收等待者再报错（await 版，无滞留）。
                self.router.lock().await.abandon(&req_id);
                return Err(KWinError::Scripting(format!(
                    "loadScript({script_name}): {e}"
                )));
            }
        };
        let script = match ScriptInstance::new(&self.conn, &path).await {
            Ok(s) => s,
            Err(e) => {
                self.router.lock().await.abandon(&req_id);
                return Err(e);
            }
        };

        // 时序（🔴2）：run 发起执行 → 等待回传（含超时）→ 之后才 stop。
        // run 仅异步发起，若先 stop，脚本体可能在求值前被卸载，
        // callDBus 永远不会发出。临时文件同理——必须活到回传之后：
        // 上游在 run() 的 D-Bus 调用线程内完成读盘+求值，回传到达即已读完。
        if let Err(e) = script.run().await {
            self.router.lock().await.abandon(&req_id);
            // run 失败仍要清理脚本注册与临时文件。
            let _ = script.stop().await;
            drop(staged);
            return Err(KWinError::Scripting(format!("run({script_name}): {e}")));
        }

        let outcome = tokio::time::timeout(SCRIPT_TIMEOUT, rx).await;
        // 回传已到（或已超时），现在才能安全卸载脚本；stop 失败仅告警。
        if let Err(e) = script.stop().await {
            tracing::warn!(script = script_name, "post-response stop failed: {e}");
        }
        // 删除临时文件（Drop 语义；此后磁盘上无脚本体残留）。
        drop(staged);

        let received = match outcome {
            // 等待者被 drop（理论不可达）：视为协议异常。
            Ok(Err(_)) | Err(_) => {
                self.router.lock().await.abandon(&req_id);
                return Err(KWinError::ResponseTimeout {
                    script: script_name.to_string(),
                    timeout_secs: SCRIPT_TIMEOUT.as_secs(),
                });
            }
            Ok(Ok(payload)) => payload,
        };

        // 校验回传确实属于本请求（防御性：id 不匹配视为串扰，报错而非错配）。
        let parsed: Value = serde_json::from_str(&received)
            .map_err(|e| KWinError::InvalidScriptOutput(format!("{script_name}: {e}")))?;
        if parsed.get("req").and_then(Value::as_str) != Some(req_id.as_str()) {
            return Err(KWinError::InvalidScriptOutput(format!(
                "{script_name}: response id mismatch"
            )));
        }
        Ok(parsed
            .get("result")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string())
    }

    /// 取长驻事件推送队列的接收端（subscribe 用；仅首次有效）。
    pub(crate) async fn take_event_stream(&self) -> Option<KWinEventStream> {
        self.event_rx
            .lock()
            .await
            .take()
            .map(|rx| KWinEventStream { rx: Mutex::new(rx) })
    }

    /// 取长驻事件推送队列的**原始**接收端（`subscribe_raw` 用；仅首次有效）。
    ///
    /// 与 [`take_event_stream`] 共享同一底层队列——两者仅能取走一次，保证
    /// 近似映射流（`KWinEventStream`）与归一化流（`KWinRawSource`）互斥。
    pub(crate) async fn take_raw_event_rx(&self) -> Option<mpsc::UnboundedReceiver<Value>> {
        self.event_rx.lock().await.take()
    }

    /// 预备事件脚本信号注册验证：注册等待 `__ready__`/`__error__` 标记的
    /// 接收端。必须在脚本 `run` 之前调用——标记先于 `run` 返回到达时由
    /// 响应服务路由至此而非事件队列。后续 prepare 会覆盖前次未消费的通道。
    ///
    /// 同时清除上一次记录的「无等待者」标记：新一轮注册尝试会重新判定脚本
    /// 状态，旧的残留/外部实例证据不得滞留成永久误报。
    pub(crate) async fn prepare_registration(&self) -> oneshot::Receiver<RegistrationOutcome> {
        let (tx, rx) = oneshot::channel();
        *self.registration.lock().await = Some(tx);
        *self
            .late_registration
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        rx
    }

    /// 无等待者时记录的最近一次注册标记（doctor 诊断用）。
    pub(crate) fn late_registration(&self) -> Option<RegistrationOutcome> {
        self.late_registration
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

#[cfg(test)]
impl KWinBridge {
    /// 测试注入：模拟无等待者时已记录的注册标记（doctor 渲染测试用）。
    pub(crate) fn record_late_registration(&self, outcome: RegistrationOutcome) {
        *self.late_registration.lock().expect("not poisoned") = Some(outcome);
    }
}

/// `com.agent_shell.Response` 响应服务（§7.3 策略 B，升级版）。
///
/// `sendResult(payload)` 的 payload 约定：
/// - 一次性查询：`{"req": "<uuid>", "result": <json>}` → 按 req 路由；
/// - 事件推送（无 req 字段）：整条 JSON 进事件队列；
/// - 信号注册标记：`{"event": "__ready__"}` / `{"event": "__error__", ...}`
///   → 路由到注册通道（不污染事件队列）。
struct ResponseService {
    router: SharedRouter,
    events: mpsc::UnboundedSender<Value>,
    registration: Arc<Mutex<Option<oneshot::Sender<RegistrationOutcome>>>>,
    dedup: EventDeduperHandle,
    late_registration: Arc<std::sync::Mutex<Option<RegistrationOutcome>>>,
}
#[zbus::interface(name = "com.agent_shell.Response")]
impl ResponseService {
    /// JS 侧 `callDBus(..., "sendResult", json)` 的接收端。
    #[zbus(name = "sendResult")]
    async fn send_result(&self, payload: String) {
        let parsed: Result<Value, _> = serde_json::from_str(&payload);
        let value = match parsed {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("sendResult non-JSON payload dropped: {e}");
                return;
            }
        };
        match value.get("req").and_then(Value::as_str) {
            Some(req_id) => {
                let matched = self.router.lock().await.dispatch(req_id, payload);
                if !matched {
                    tracing::debug!(req = req_id, "no waiter for response (late/duplicate)");
                }
            }
            // 无请求 id → 信号注册标记单独路由，其余走事件队列。
            None => match value.get("event").and_then(Value::as_str) {
                Some("__ready__") => {
                    self.deliver_registration(RegistrationOutcome::Ready).await;
                }
                Some("__error__") => {
                    let msg = value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown signal connect error")
                        .to_string();
                    self.deliver_registration(RegistrationOutcome::Failed(msg))
                        .await;
                }
                // 信号连接失败**非致命**：QTimer 轮询是保证通道，事件仍会到达。
                // 只记诊断，不进事件队列（进队会被归一化当未知事件静默丢弃）。
                Some("__signal_error__") => {
                    let detail = value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    tracing::warn!(
                        error = detail,
                        "event script workspace signal connect failed; polling fallback active"
                    );
                }
                _ => {
                    // 归一化前去重：残留 event_monitor 实例把同一条真实事件
                    // 推送 N 次——以完整 payload（含 occurred_at）判重，窗口内
                    // 相同的推送只保留第一条。命中计数与 tracing 由
                    // `EventDeduper::is_duplicate` 内部发射。
                    let mut dedup = self.dedup.lock().await;
                    if dedup.is_duplicate(&value) {
                        return;
                    }
                    let _ = self.events.send(value);
                }
            },
        }
    }
}

impl ResponseService {
    /// 投递注册标记到等待者；无等待者或发送失败（接收端已 drop，如
    /// `spawn_event_monitor` 超时后迟到的标记）时记录到 `late_registration`
    /// 而非静默丢弃，使 doctor 能区分「未加载」与「加载后零注册」。
    async fn deliver_registration(&self, outcome: RegistrationOutcome) {
        match self.registration.lock().await.take() {
            Some(tx) => {
                // 发送失败 = 接收端已 drop：与无等待者同义，不得吞掉标记。
                if let Err(outcome) = tx.send(outcome) {
                    self.record_late(outcome);
                }
            }
            None => self.record_late(outcome),
        }
    }

    /// 记录「无等待者」的注册标记供 doctor 诊断（同步 `std::sync::Mutex`，
    /// doctor_lines 同步读取）。
    fn record_late(&self, outcome: RegistrationOutcome) {
        *self
            .late_registration
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(outcome);
    }
}

#[cfg(test)]
impl ResponseService {
    fn for_test() -> Self {
        let (events, _rx) = mpsc::unbounded_channel();
        Self {
            router: Arc::new(Mutex::new(ResponseRouter::default())),
            events,
            registration: Arc::new(Mutex::new(None)),
            dedup: EventDeduper::new_shared(),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

/// 长驻事件脚本推送的读取端。
///
/// 实现 core `EventStream`：把 event_monitor.js 的推送映射为可表达的
/// `DesktopEvent` 变体；T3b 归一化任务落地后由 EventHub 管线替换。
/// 无法归一化的载荷跳过（不阻塞流）。
pub struct KWinEventStream {
    rx: Mutex<mpsc::UnboundedReceiver<Value>>,
}

#[async_trait::async_trait]
impl agent_shell_core::EventStream for KWinEventStream {
    /// 下一条可归一化的事件；未识别载荷跳过，桥接关闭返回 None。
    ///
    /// 仅映射可忠实表达的变体：`windowClosed` → [`DesktopEvent::WindowClosed`]
    /// （该变体仅需 id）。`windowOpened`/`windowFocused` 需要完整
    /// [`WindowInfo`]，本流无 resolver 拿不到，跳过而非伪报为 Closed——
    /// 否则消费方会据 `WindowClosed` 移除窗口缓存，语义错误。
    async fn next_event(&self) -> Option<agent_shell_core::event::DesktopEvent> {
        loop {
            let value = self.rx.lock().await.recv().await?;
            let source = agent_shell_core::event::EventSource::KWinWayland;
            let occurred_at = std::time::Instant::now();
            let id = value.get("id").and_then(Value::as_str).map(|native_id| {
                agent_shell_core::types::WindowId {
                    native_id: native_id.to_string(),
                    de_type: agent_shell_core::DesktopEnvironment::KDE,
                }
            });
            match (value.get("event").and_then(Value::as_str), id) {
                (Some("windowClosed"), Some(id)) => {
                    return Some(agent_shell_core::event::DesktopEvent::WindowClosed {
                        id,
                        source,
                        occurred_at,
                    });
                }
                // windowOpened/windowFocused 需要完整 WindowInfo（本流无
                // resolver），伪报为 Closed 会误导消费方——跳过。
                _ => continue, // 未识别或无法忠实表达的事件：跳过，等待下一条
            }
        }
    }
}

/// 引用 iface 常量避免 unused（单一来源契约）。
const _: &str = RESPONSE_IFACE;

/// 已落盘待执行的 KWin 脚本（设计文档 §7.5）。
///
/// KWin `loadScript(filePath, pluginName)` 只把参数当**路径**——`Script::run()`
/// 从磁盘读文件，打开失败即回 `FileError: Could not open <内容>`。因此脚本体
/// 先写临时文件，本类型持有到 Drop 删除，生命周期由 Rust 所有权表达。
///
/// `plugin_name` 每次唯一：KWin 对同名已加载插件返回 -1 哨兵，固定名会让
/// 并发/重入查询互相顶掉。
#[derive(Debug)]
pub(crate) struct StagedScript {
    file: tempfile::NamedTempFile,
    /// 传给 KWin 的唯一插件名（`agent_shell-<uuid>`）。
    pub(crate) plugin_name: String,
}

impl StagedScript {
    /// 把脚本体写入 0600 临时文件并生成唯一插件名。
    ///
    /// 文件后缀保留 `.js`（仅便于人工排查；KWin 不看后缀）。
    pub(crate) fn stage(script_name: &str, js: &str) -> Result<Self> {
        Self::stage_named(script_name, &format!("agent_shell-{}", Uuid::new_v4()), js)
    }

    /// 固定插件名落盘：长驻 `event_monitor` 用固定名——下次会话启动时按名
    /// `unloadScript` 清理异常退出的残留实例，避免每次叠加一个新实例。
    pub(crate) fn stage_named(script_name: &str, plugin_name: &str, js: &str) -> Result<Self> {
        let mut file = tempfile::Builder::new()
            .prefix("agent-shell-")
            .suffix(".js")
            .tempfile()
            .map_err(|e| KWinError::Scripting(format!("stage script {script_name}: {e}")))?;
        use std::io::Write as _;
        file.write_all(js.as_bytes())
            .and_then(|_| file.flush())
            .map_err(|e| KWinError::Scripting(format!("write script {script_name}: {e}")))?;
        Ok(Self {
            plugin_name: plugin_name.to_string(),
            file,
        })
    }

    /// KWin `loadScript` 第一参：脚本文件的绝对路径。
    ///
    /// 非 UTF-8 `$TMPDIR`（罕见但真实存在）按 `to_string_lossy` 近似——
    /// D-Bus 字符串本就只能传 UTF-8，此时打开失败会以 FileError 暴露，
    /// 绝不静默传空串。
    pub(crate) fn path(&self) -> std::borrow::Cow<'_, str> {
        self.file.path().to_string_lossy()
    }
}

#[cfg(test)]
mod staged_tests {
    use super::*;

    /// stage 产物必须是真实存在的文件路径 + 唯一插件名；
    /// Drop 后文件被删除（不留脚本体在磁盘上）。
    #[test]
    fn staged_script_roundtrip_and_cleanup() {
        super::tests::ensure_writable_tmpdir();
        let path;
        let name_a;
        {
            let s = StagedScript::stage("list_windows.js", "var windows = 1;").unwrap();
            path = s.path().to_string();
            name_a = s.plugin_name.clone();
            assert!(
                std::path::Path::new(&path).exists(),
                "staged file must exist"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "var windows = 1;");
        }
        assert!(
            !std::path::Path::new(&path).exists(),
            "drop must remove the staged file"
        );
        // 插件名每次唯一（KWin -1 哨兵防御）。
        let s2 = StagedScript::stage("list_windows.js", "").unwrap();
        assert_ne!(name_a, s2.plugin_name);
        assert!(s2.plugin_name.starts_with("agent_shell-"));
    }

    /// 审查阻塞项 2 回归：`load_script` 的 -1 哨兵检查——负 id 必须报
    /// 「pluginName conflict」根因错误，绝不能产出 `/Scripting/Script-1`
    /// 或 `/-1` 这类非法路径让下游报「bad path」掩盖真实原因。
    #[test]
    fn negative_script_id_maps_to_plugin_conflict_error() {
        // 直接锁定哨兵→错误的映射契约：任何 <0 的 id 都不得生成对象路径。
        let path_v6 = script_object_path(-1, true);
        let path_v5 = script_object_path(-1, false);
        assert!(zbus::zvariant::ObjectPath::try_from(path_v6.as_str()).is_err());
        assert!(zbus::zvariant::ObjectPath::try_from(path_v5.as_str()).is_err());
    }

    /// 空脚本体也必须可落盘（KWin 侧会因空脚本 deleteLater，但 stage
    /// 本身不得失败）——审查建议的异常路径覆盖。
    #[test]
    fn stage_accepts_empty_body() {
        super::tests::ensure_writable_tmpdir();
        let s = StagedScript::stage("empty.js", "").unwrap();
        assert!(std::path::Path::new(s.path().as_ref()).exists());
    }
}

// ───────────────────────── Scripting 代理 ─────────────────────────

/// `org.kde.kwin.Scripting` 代理（`loadScript` / `unloadScript` / `start`）。
struct ScriptingProxy<'a> {
    inner: Proxy<'a>,
}

impl<'a> ScriptingProxy<'a> {
    async fn new(conn: &'a Connection) -> zbus::Result<Self> {
        Ok(Self {
            inner: Proxy::new(
                conn,
                SCRIPTING_SERVICE,
                ObjectPath::try_from(SCRIPTING_PATH)?,
                "org.kde.kwin.Scripting",
            )
            .await?,
        })
    }

    /// 加载已落盘脚本，返回脚本实例的对象路径。
    ///
    /// KWin 签名：`loadScript(filePath, pluginName) -> int32`——第一参是
    /// **文件路径**（上游 `Script::run()` 从磁盘读），第二参是去重插件名
    /// （同名已加载返回 -1）。KWin 5.27 与 6 的差异仅在实例注册路径
    /// （`src/scripting/scripting.cpp`）：KWin 6 注册于 `/Scripting/Script<id>`，
    /// KWin 5 注册于 `/<id>`。按 `v6` 分发构造，调用方拿到的路径可直接
    /// 喂给 [`ScriptInstance::new`]。
    async fn load_script(&self, staged: &StagedScript, v6: bool) -> Result<String> {
        let reply = self
            .inner
            .call_method("loadScript", &(staged.path(), staged.plugin_name.as_str()))
            .await
            .map_err(|e| KWinError::Scripting(format!("loadScript D-Bus call: {e}")))?;
        let id: i32 = reply
            .body()
            .deserialize()
            .map_err(|e| KWinError::Scripting(format!("loadScript reply: {e}")))?;
        // -1 哨兵（上游 isScriptLoaded 命中）：报根因「插件名冲突」而非
        // 让下游 ScriptInstance::new 以「bad path /Scripting/Script-1」
        // 掩盖真实原因。UUID pluginName 下概率趋零，仍按契约显式拒绝。
        if id < 0 {
            return Err(KWinError::Scripting(format!(
                "loadScript({}) returned {id}: pluginName conflict (already loaded)",
                staged.plugin_name
            )));
        }
        Ok(script_object_path(id, v6))
    }

    /// 按插件名卸载已加载脚本（`unloadScript(pluginName) -> bool`）。
    ///
    /// 返回是否确有实例被卸载。用于启动即收敛：清理上次会话因 SIGKILL/
    /// panic 异常退出而残留的 `event_monitor` 实例。
    async fn unload_script(&self, plugin_name: &str) -> Result<bool> {
        let reply = self
            .inner
            .call_method("unloadScript", &(plugin_name,))
            .await
            .map_err(|e| KWinError::Scripting(format!("unloadScript D-Bus call: {e}")))?;
        reply
            .body()
            .deserialize()
            .map_err(|e| KWinError::Scripting(format!("unloadScript reply: {e}")))
    }
}

/// `org.kde.kwin.Script` 实例代理（run / stop），按动态对象路径构建。
pub(crate) struct ScriptInstance<'a> {
    inner: Proxy<'a>,
}

impl<'a> ScriptInstance<'a> {
    pub(crate) async fn new(conn: &'a Connection, path: &str) -> Result<Self> {
        let obj_path = ObjectPath::try_from(path.to_string())
            .map_err(|e| KWinError::Scripting(format!("bad path {path}: {e}")))?;
        let inner = Proxy::new(conn, SCRIPTING_SERVICE, obj_path, "org.kde.kwin.Script")
            .await
            .map_err(|e| KWinError::Scripting(format!("script proxy {path}: {e}")))?;
        Ok(Self { inner })
    }

    /// 执行脚本（异步发起；结果经 callDBus 回传而非返回值）。
    pub(crate) async fn run(&self) -> zbus::Result<()> {
        self.inner.call_method("run", &()).await?;
        Ok(())
    }

    /// 停止并卸载脚本。
    pub(crate) async fn stop(&self) -> zbus::Result<()> {
        self.inner.call_method("stop", &()).await?;
        Ok(())
    }
}

/// 供 event_script 复用：在指定连接上落盘并加载脚本，返回
/// （对象路径, 暂存文件句柄）。句柄必须存活至脚本 stop——KWin 的 run
/// 是异步读盘，提前删文件会让后续重载失败。
///
/// `plugin_name` 由调用方给定：长驻 `event_monitor` 用固定名（启动即收敛
/// 可卸载），一次性查询用 UUID（并发互不顶掉）。
pub(crate) async fn load_script_via(
    conn: &Connection,
    js: &str,
    v6: bool,
    plugin_name: &str,
) -> Result<(String, StagedScript)> {
    let staged = StagedScript::stage_named("event_monitor.js", plugin_name, js)?;
    let scripting = ScriptingProxy::new(conn)
        .await
        .map_err(|e| KWinError::Scripting(format!("scripting proxy: {e}")))?;
    scripting
        .load_script(&staged, v6)
        .await
        .map(|p| (p, staged))
        .map_err(|e| KWinError::Scripting(format!("loadScript: {e}")))
}

/// 卸载固定插件名的长驻事件脚本（启动即收敛）。返回是否确有实例被卸载。
///
/// 上次会话因 SIGKILL/panic 异常退出时 `serve_connection` 退出钩子不执行，
/// 脚本实例残留于 KWin——本函数在下次会话装配前按固定名清理，配合
/// `load_script_via` 的固定名加载，保证**本版本起**任何时刻至多一个
/// `event_monitor`。历史遗留的旧版 UUID 插件名实例无法按名枚举（KWin 5.27/6
/// 的 `org.kde.kwin.Scripting` 接口无 `loadedScripts` 方法），由归一化前去重
/// 兜底投递正确性。
pub(crate) async fn unload_event_monitor(conn: &Connection, plugin_name: &str) -> Result<bool> {
    let scripting = ScriptingProxy::new(conn)
        .await
        .map_err(|e| KWinError::Scripting(format!("scripting proxy: {e}")))?;
    scripting.unload_script(plugin_name).await
}

/// KWin 侧固定插件名事件脚本是否仍在装载列表（跨进程可观察的装配态）。
///
/// 脚本实例活在 KWin 内、不随瞬态 daemon 退出消失（daemon 退出钩子不再卸载
/// 它），故 doctor 在任何进程里都能据此区分「订阅过、脚本已装配」与「从未
/// 装配」——只看进程内句柄会把前者误报为未加载。
pub(crate) async fn event_monitor_loaded(conn: &Connection, plugin_name: &str) -> Result<bool> {
    let scripting = ScriptingProxy::new(conn)
        .await
        .map_err(|e| KWinError::Scripting(format!("scripting proxy: {e}")))?;
    scripting
        .inner
        .call_method("isScriptLoaded", &(plugin_name,))
        .await
        .map_err(|e| KWinError::Scripting(format!("isScriptLoaded D-Bus call: {e}")))?
        .body()
        .deserialize()
        .map_err(|e| KWinError::Scripting(format!("isScriptLoaded reply: {e}")))
}

/// `loadScript` 返回的 int32 脚本 id → 实例对象路径（版本分发的单一来源）。
///
/// KWin 6：`/Scripting/Script<id>`；KWin 5：`/<id>`。
fn script_object_path(id: i32, v6: bool) -> String {
    if v6 {
        format!("/Scripting/Script{id}")
    } else {
        format!("/{id}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::scripts::{push_event, ScriptTemplate};
    /// 把测试临时目录指向 `CARGO_TARGET_DIR` 下（避免共享 `/tmp` 项目配额
    /// 耗尽时所有落盘脚本测试集体失败）。仅测试进程内设置一次。
    pub(crate) fn ensure_writable_tmpdir() {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let base = std::env::var_os("CARGO_TARGET_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("kwin-unit-test-tmp");
            if std::fs::create_dir_all(&base).is_ok() {
                std::env::set_var("TMPDIR", &base);
            }
        });
    }

    // ─────────── 共享测试支撑：私有 session bus + 假 KWin Scripting 服务 ───────────

    /// 独立私有 session bus（避免 `Connection::session()` 环境变量在并行
    /// 测试间竞争）。
    pub(crate) struct TestBus {
        addr: String,
        _child: std::process::Child,
    }

    impl TestBus {
        pub(crate) async fn start() -> Self {
            ensure_writable_tmpdir();
            use std::process::Stdio;
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed for kwin d-bus tests");
            let stdout = child.stdout.take().expect("piped stdout");
            let addr = read_address_line(stdout);
            assert!(
                addr.starts_with("unix:"),
                "dbus-daemon printed unexpected address: {addr:?}"
            );
            Self {
                addr,
                _child: child,
            }
        }

        pub(crate) async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.addr.as_str())
                .expect("dbus-daemon address must parse")
                .build()
                .await
                .expect("connect to private session bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            // SIGTERM 让 dbus-daemon 走正常退出路径清理 /tmp/dbus-* socket。
            // SAFETY: `_child.id()` 是存活子进程 PID，发 SIGTERM 无内存安全风险。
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
        let line = String::from_utf8(bytes).expect("dbus-daemon address must be UTF-8");
        assert!(!line.is_empty(), "dbus-daemon printed no address line");
        line.trim_end_matches('\n').to_string()
    }

    /// 假 KWin Scripting 服务状态：每次 `run` 按队列回传一份结果/推送。
    pub(crate) struct FakeScriptingState {
        path: Option<String>,
        pub(crate) plugin_name: Option<String>,
        pub(crate) load_id: i32,
        pub(crate) unload_result: bool,
        pub(crate) loaded: bool,
        pub(crate) fail_load: Option<String>,
        pub(crate) fail_run: Option<String>,
        pub(crate) fail_stop: Option<String>,
        pub(crate) results: std::collections::VecDeque<Value>,
        /// 每次 run 先按序推送的原始 payload（注册标记 / 事件）。
        pub(crate) pre_pushes: std::collections::VecDeque<String>,
        /// 覆盖回传正文（测试非法 JSON / req id 不匹配）。
        pub(crate) raw_reply: Option<String>,
        pub(crate) stop_calls: u32,
        pub(crate) load_calls: u32,
    }

    impl Default for FakeScriptingState {
        fn default() -> Self {
            Self {
                path: None,
                plugin_name: None,
                load_id: 0,
                unload_result: true,
                loaded: false,
                fail_load: None,
                fail_run: None,
                fail_stop: None,
                results: std::collections::VecDeque::new(),
                pre_pushes: std::collections::VecDeque::new(),
                raw_reply: None,
                stop_calls: 0,
                load_calls: 0,
            }
        }
    }

    pub(crate) struct FakeScripting {
        pub(crate) state: Arc<std::sync::Mutex<FakeScriptingState>>,
        _conn: Connection,
    }

    impl FakeScripting {
        pub(crate) fn push_result(&self, v: Value) {
            self.state.lock().unwrap().results.push_back(v);
        }
        pub(crate) fn push_payload(&self, payload: impl Into<String>) {
            self.state
                .lock()
                .unwrap()
                .pre_pushes
                .push_back(payload.into());
        }
        pub(crate) fn set(&self, f: impl FnOnce(&mut FakeScriptingState)) {
            f(&mut self.state.lock().unwrap());
        }
    }

    #[derive(Clone)]
    struct FakeScriptingService {
        state: Arc<std::sync::Mutex<FakeScriptingState>>,
    }

    #[zbus::interface(name = "org.kde.kwin.Scripting")]
    impl FakeScriptingService {
        #[zbus(name = "loadScript")]
        fn load_script(&self, file_path: String, plugin_name: String) -> zbus::fdo::Result<i32> {
            let mut st = self.state.lock().unwrap();
            st.load_calls += 1;
            if let Some(e) = st.fail_load.take() {
                return Err(zbus::fdo::Error::Failed(e));
            }
            st.path = Some(file_path);
            st.plugin_name = Some(plugin_name);
            Ok(st.load_id)
        }

        #[zbus(name = "unloadScript")]
        fn unload_script(&self, _plugin_name: String) -> bool {
            self.state.lock().unwrap().unload_result
        }

        #[zbus(name = "isScriptLoaded")]
        fn is_script_loaded(&self, _plugin_name: String) -> bool {
            self.state.lock().unwrap().loaded
        }
    }

    #[derive(Clone)]
    struct FakeScriptService {
        state: Arc<std::sync::Mutex<FakeScriptingState>>,
        conn: Connection,
    }

    #[zbus::interface(name = "org.kde.kwin.Script")]
    impl FakeScriptService {
        /// 读取落盘脚本中的 req id，按配置回传结果与推送。
        #[zbus(name = "run")]
        async fn run(&self) -> zbus::fdo::Result<()> {
            let (path, fail_run, raw_reply, result, pushes) = {
                let mut st = self.state.lock().unwrap();
                let pushes: Vec<String> = st.pre_pushes.drain(..).collect();
                (
                    st.path.clone(),
                    st.fail_run.take(),
                    st.raw_reply.take(),
                    st.results.pop_front(),
                    pushes,
                )
            };
            if let Some(e) = fail_run {
                return Err(zbus::fdo::Error::Failed(e));
            }
            let path =
                path.ok_or_else(|| zbus::fdo::Error::Failed("no staged script path".into()))?;
            let js = std::fs::read_to_string(&path)
                .map_err(|e| zbus::fdo::Error::Failed(format!("read staged script: {e}")))?;
            let req = extract_req_id(&js);
            let response_name = extract_response_name(&js).ok_or_else(|| {
                zbus::fdo::Error::Failed("staged script has no callDBus response name".into())
            })?;
            let proxy = Proxy::new(
                &self.conn,
                response_name.as_str(),
                RESPONSE_PATH,
                RESPONSE_IFACE,
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            for push in pushes {
                proxy
                    .call_method("sendResult", &(push,))
                    .await
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            }
            // 长驻事件脚本不带 req：只推送事件/注册标记，没有一次性结果回传。
            let payload = match (raw_reply, req) {
                (Some(raw), _) => Some(raw),
                (None, Some(req)) => Some(
                    serde_json::json!({
                        "req": req,
                        "result": result.unwrap_or(Value::Null),
                    })
                    .to_string(),
                ),
                (None, None) => None,
            };
            if let Some(payload) = payload {
                proxy
                    .call_method("sendResult", &(payload,))
                    .await
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            }
            Ok(())
        }

        #[zbus(name = "stop")]
        fn stop(&self) -> zbus::fdo::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.stop_calls += 1;
            if let Some(e) = st.fail_stop.take() {
                return Err(zbus::fdo::Error::Failed(e));
            }
            Ok(())
        }
    }

    fn extract_req_id(js: &str) -> Option<String> {
        let marker = "req: \"";
        let start = js.find(marker)? + marker.len();
        let rest = &js[start..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    }

    fn extract_response_name(js: &str) -> Option<String> {
        let marker = "callDBus(\"";
        let start = js.find(marker)? + marker.len();
        let rest = &js[start..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    }

    /// 在既有连接上注册假 `org.kde.KWin` `/Scripting`（含 `/Scripting/Script0`
    /// 实例对象）并申领总线名。
    pub(crate) async fn spawn_fake_scripting(conn: &Connection) -> FakeScripting {
        let state = Arc::new(std::sync::Mutex::new(FakeScriptingState::default()));
        let scripting = FakeScriptingService {
            state: Arc::clone(&state),
        };
        let instance = FakeScriptService {
            state: Arc::clone(&state),
            conn: conn.clone(),
        };
        conn.object_server()
            .at("/Scripting", scripting)
            .await
            .expect("register /Scripting");
        conn.object_server()
            .at("/Scripting/Script0", instance)
            .await
            .expect("register /Scripting/Script0");
        conn.request_name("org.kde.KWin")
            .await
            .expect("claim org.kde.KWin");
        FakeScripting {
            state,
            _conn: conn.clone(),
        }
    }

    /// 注册 `org.kde.KWin` 但不注册 `/Scripting`（确证缺失形态）。
    pub(crate) async fn spawn_kwin_without_scripting(conn: &Connection) {
        let _ = conn.object_server();
        conn.request_name("org.kde.KWin")
            .await
            .expect("claim org.kde.KWin");
    }

    /// 跨模块契约（复审 🔴1 + 🟡3）：EventMonitor 模板的推送语句产物
    /// 必须被 ResponseService 分流到**事件队列**而非按 req 路由丢弃；
    /// 一次性查询的回传则必须进路由表。
    #[tokio::test]
    async fn event_monitor_payload_routes_to_event_queue_not_router() {
        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: Arc::new(Mutex::new(EventDeduper::new())),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };

        // 1) 用真实模板渲染出 event_monitor.js 的推送语句。
        let script = ScriptTemplate::EventMonitor
            .render(true, &[])
            .expect("render");
        // 抽取 __push 的调用形态：模拟 JS 端 sendResult 收到的 payload。
        assert!(
            script.contains("JSON.stringify(payload)"),
            "script: {script}"
        );
        let payload = serde_json::json!({ "event": "windowOpened", "id": "abc-1" });

        // 2) 喂给响应服务：应进事件队列，路由表零占用。
        service.send_result(payload.to_string()).await;
        let got = event_rx.recv().await.expect("event queued");
        assert_eq!(
            got.get("event").and_then(Value::as_str),
            Some("windowOpened")
        );
        assert!(router.lock().await.waiters.is_empty());
    }

    /// Scripting 流 `next_event` 的映射契约：仅 `windowClosed` 产出
    /// [`agent_shell_core::event::DesktopEvent::WindowClosed`]；`windowOpened`/
    /// `windowFocused` 需要完整 `WindowInfo`（本流无 resolver），跳过而非伪报
    /// 为 Closed——否则消费方会据 `WindowClosed` 移除窗口缓存。open/focus 先
    /// 入队、closed 殿后时，单次 `next_event` 跳过前两者仍返回 closed，证明
    /// 跳过后流不阻塞。
    #[tokio::test]
    async fn kwin_event_stream_maps_only_window_closed_and_skips_open_focus() {
        use agent_shell_core::event::{
            DesktopEvent, EventSource as CoreEventSource, EventStream as _,
        };

        let (tx, rx) = mpsc::unbounded_channel();
        let stream = KWinEventStream { rx: Mutex::new(rx) };
        for (event, id) in [
            ("windowOpened", "42"),
            ("windowFocused", "43"),
            ("windowClosed", "44"),
        ] {
            tx.send(serde_json::json!({ "event": event, "id": id }))
                .expect("send");
        }

        let evt = stream.next_event().await.expect("closed must be emitted");
        match evt {
            DesktopEvent::WindowClosed { id, source, .. } => {
                assert_eq!(id.native_id, "44");
                assert_eq!(id.de_type, agent_shell_core::DesktopEnvironment::KDE);
                assert_eq!(source, CoreEventSource::KWinWayland);
            }
            other => panic!("expected WindowClosed for windowClosed, got {other:?}"),
        }

        // 仅 open/focus（无 closed）时流不产出任何事件：sender drop 后
        // next_event 返回 None（流结束），而非误报 WindowClosed。
        let (tx_open_focus, rx_open_focus) = mpsc::unbounded_channel();
        let stream_open_focus = KWinEventStream {
            rx: Mutex::new(rx_open_focus),
        };
        tx_open_focus
            .send(serde_json::json!({ "event": "windowOpened", "id": "42" }))
            .expect("send");
        tx_open_focus
            .send(serde_json::json!({ "event": "windowFocused", "id": "42" }))
            .expect("send");
        drop(tx_open_focus);
        assert!(stream_open_focus.next_event().await.is_none());
    }

    /// 归一化前去重的键语义：新格式按 `(event, id, occurred_at)` 精确判重，
    /// 旧格式（无 `occurred_at` 的历史遗留实例）以 `(event, id)` 短窗兜底。
    /// 覆盖：同 `(event, id)` 不同 `occurred_at` 的真实事件独立不被误吞
    /// （快速 alt-tab / 焦点抖动）；旧+新混存副本合并；不同 id 独立；窗口
    /// 过期后重新放行。
    #[test]
    fn event_deduper_preserves_distinct_events_and_dedups_legacy() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let clock = Arc::new(AtomicU64::new(0));
        let make_now = || {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let mut dedup = EventDeduper::with_clock(make_now());

        // 同 (event, id, occurred_at) 副本：第一条放行，后续重复。
        let focus_a = serde_json::json!({
            "event": "windowFocused", "id": "A", "occurred_at": 100
        });
        assert!(!dedup.is_duplicate(&focus_a));
        assert!(dedup.is_duplicate(&focus_a));

        // 同 (event, id) 不同 occurred_at（快速 alt-tab A→B→A 的第二次 A 焦点、
        // 焦点抖动）：独立真实事件，不被误吞。
        let focus_a_again = serde_json::json!({
            "event": "windowFocused", "id": "A", "occurred_at": 300
        });
        assert!(!dedup.is_duplicate(&focus_a_again));

        // 旧格式（遗留实例）先到：放行；新格式同事件后到：判重丢弃。
        let legacy_fmt = serde_json::json!({ "event": "windowClosed", "id": "7" });
        let new_fmt = serde_json::json!({
            "event": "windowClosed", "id": "7", "occurred_at": 500
        });
        assert!(!dedup.is_duplicate(&legacy_fmt));
        assert!(dedup.is_duplicate(&new_fmt));
        // 回归：legacy E1 → 新格式 E1 合并后，legacy 标记已清除——随后
        // 同 (event, id) 不同 occurred_at 的新格式 E2 必须放行（粘滞标记
        // 不得毒化整窗、误吞第二条真实事件）。
        let new_fmt_distinct = serde_json::json!({
            "event": "windowClosed", "id": "7", "occurred_at": 501
        });
        assert!(!dedup.is_duplicate(&new_fmt_distinct));
        // 反之：新格式先到放行，旧格式后到判重丢弃。
        let mut dedup2 = EventDeduper::with_clock(make_now());
        assert!(!dedup2.is_duplicate(&new_fmt));
        assert!(dedup2.is_duplicate(&legacy_fmt));

        // 不同 id（另一窗口）：独立。
        let closed_8 = serde_json::json!({
            "event": "windowClosed", "id": "8", "occurred_at": 500
        });
        assert!(!dedup.is_duplicate(&closed_8));
        // 窗口过期后同 (event, id) 不再算重复（滑动窗口清空）。
        clock.store(DEDUP_WINDOW_MS + 1, Ordering::SeqCst);
        assert!(!dedup.is_duplicate(&legacy_fmt));
    }

    /// tracing 计数语义：三类命中（occurred_ats 精确 / legacy twin /
    /// new twin）各自累加，供现场确认窗口余量是否被吃穿。恒定时钟使邻近
    /// 判定确定。
    #[test]
    fn event_deduper_counts_hit_kinds() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let clock = Arc::new(AtomicU64::new(0));
        let make_now = || {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let mut dedup = EventDeduper::with_clock(make_now());

        // occurred_ats 精确命中：同 (event, id, occurred_at) 副本。
        let new_fmt = serde_json::json!({
            "event": "windowFocused", "id": "A", "occurred_at": 100
        });
        assert!(!dedup.is_duplicate(&new_fmt));
        assert!(dedup.is_duplicate(&new_fmt));
        assert_eq!(dedup.occurred_ats_hits, 1);

        // legacy twin：旧格式（无 occurred_at）先到，新格式后到判重复。
        let legacy = serde_json::json!({ "event": "windowClosed", "id": "7" });
        let new_fmt2 = serde_json::json!({
            "event": "windowClosed", "id": "7", "occurred_at": 200
        });
        assert!(!dedup.is_duplicate(&legacy));
        assert!(dedup.is_duplicate(&new_fmt2));
        assert_eq!(dedup.legacy_twin_hits, 1);

        // new twin：新格式先到，旧格式后到判重复（反向）。
        let mut dedup2 = EventDeduper::with_clock(make_now());
        let new_fmt3 = serde_json::json!({
            "event": "windowOpened", "id": "9", "occurred_at": 300
        });
        let legacy3 = serde_json::json!({ "event": "windowOpened", "id": "9" });
        assert!(!dedup2.is_duplicate(&new_fmt3));
        assert!(dedup2.is_duplicate(&legacy3));
        assert_eq!(dedup2.new_twin_hits, 1);
        assert_eq!(dedup2.legacy_twin_hits, 0);
        assert_eq!(dedup2.occurred_ats_hits, 0);
    }

    /// 残留 event_monitor 实例把同一真实事件推送 N 次：响应服务只投递第一条，
    /// 其余重复推送被丢弃——事件队列下游只见到一次；不同 id 的真实事件不受
    /// 影响（同 id 的窗口过期后重放语义由纯函数单测覆盖）。
    ///
    /// 注入假时钟：真实时钟下 12 次 `send_result().await` 须在
    /// `MERGE_WINDOW_MS=5ms` 内完成，CI 负载下余量不足会 flaky；恒定时钟使
    /// 12 份副本共享同一接收时刻，确定性落在合并窗口内。
    #[tokio::test]
    async fn send_result_drops_duplicate_event_pushes() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let clock = Arc::new(AtomicU64::new(0));
        let now = {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: Arc::new(Mutex::new(EventDeduper::with_clock(now))),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };

        // 旧格式（无 occurred_at）+ 新格式（带 occurred_at）同事件混推：
        // 历史遗留实例与当前实例对同一真实事件的 N 份副本只投递一次。
        let legacy = serde_json::json!({ "event": "windowClosed", "id": "7" }).to_string();
        let new_fmt =
            serde_json::json!({ "event": "windowClosed", "id": "7", "occurred_at": 49846 })
                .to_string();
        for _ in 0..6 {
            service.send_result(legacy.clone()).await;
            service.send_result(new_fmt.clone()).await;
        }

        let got = event_rx.recv().await.expect("first event delivered");
        assert_eq!(
            got.get("event").and_then(Value::as_str),
            Some("windowClosed")
        );
        assert_eq!(got.get("id").and_then(Value::as_str), Some("7"));
        assert!(
            event_rx.try_recv().is_err(),
            "mixed-format duplicate pushes must collapse to one delivery"
        );

        // 不同窗口（不同 id）的事件：独立，必须送达。
        let other = serde_json::json!({ "event": "windowClosed", "id": "8", "occurred_at": 49846 })
            .to_string();
        service.send_result(other).await;
        let got = event_rx.recv().await.expect("distinct event delivered");
        assert_eq!(got.get("id").and_then(Value::as_str), Some("8"));
    }

    /// 跨桥接重建去重保真：判重状态由组件级共享句柄持有，而非每连接的
    /// `ResponseService`。旧桥接收到事件后「重建」新桥接（复用同一句柄），
    /// 新桥接收到同一事件副本仍判重丢弃——重建瞬间不出现短时重复投递。
    ///
    /// 注入恒定时钟：真实时钟下两次 `send_result().await` 若跨过
    /// `DEDUP_WINDOW_MS=20ms` 边界会 flaky；恒定时钟使窗口永不滑动。
    #[tokio::test]
    async fn shared_dedup_survives_bridge_rebuild() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let clock = Arc::new(AtomicU64::new(0));
        let now = {
            let c = Arc::clone(&clock);
            Arc::new(move || c.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let dedup = Arc::new(Mutex::new(EventDeduper::with_clock(now)));

        // 旧桥接的响应服务（重建前）。
        let (events_a, mut rx_a) = mpsc::unbounded_channel();
        let old_service = ResponseService {
            router: Arc::new(Mutex::new(ResponseRouter::default())),
            events: events_a,
            registration: Arc::new(Mutex::new(None)),
            dedup: Arc::clone(&dedup),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };
        // 新桥接的响应服务（重建后）：注入同一组件级去重句柄。
        let (events_b, mut rx_b) = mpsc::unbounded_channel();
        let new_service = ResponseService {
            router: Arc::new(Mutex::new(ResponseRouter::default())),
            events: events_b,
            registration: Arc::new(Mutex::new(None)),
            dedup: Arc::clone(&dedup),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };

        let evt = serde_json::json!({ "event": "windowClosed", "id": "7", "occurred_at": 49846 })
            .to_string();
        // 重建前旧桥接收到并投递该事件。
        old_service.send_result(evt.clone()).await;
        assert_eq!(
            rx_a.recv()
                .await
                .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_string)),
            Some("7".to_string())
        );
        // 重建后新桥接收到同一事件副本：共享句柄判重，不得再次投递。
        new_service.send_result(evt).await;
        assert!(
            rx_b.try_recv().is_err(),
            "duplicate across bridge rebuild must be dropped by shared dedup"
        );
    }

    #[tokio::test]
    async fn query_payload_with_req_id_routes_to_waiter() {
        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: Arc::new(Mutex::new(EventDeduper::new())),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };

        // 注册一个等待者（模拟进行中的一次性查询）。
        let rx = router.lock().await.register("req-42".to_string());

        // 一次性模板的回传形态：req 字段 + result 包装。
        let reply = format!(
            "{{\"req\": \"req-42\", \"result\": {}}}",
            serde_json::json!([{ "id": "w1" }])
        );
        service.send_result(reply).await;
        let got = rx.await.expect("waiter received");
        assert!(got.contains("\"req-42\""));

        // 事件队列必须为空（查询回传不污染事件流）。
        let router_now = router.lock().await;
        assert!(router_now.waiters.is_empty());
    }

    /// 信号注册标记（__ready__ / __error__）必须路由到注册通道而非事件
    /// 队列——否则验证等待者永远等不到，且标记会污染下游事件流。
    #[tokio::test]
    async fn registration_markers_route_to_registration_channel_not_events() {
        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let registration = Arc::new(Mutex::new(None::<oneshot::Sender<RegistrationOutcome>>));
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::clone(&registration),
            dedup: Arc::new(Mutex::new(EventDeduper::new())),
            late_registration: Arc::new(std::sync::Mutex::new(None)),
        };

        // __ready__ → 注册通道 Ready。
        let (tx, rx) = oneshot::channel();
        *registration.lock().await = Some(tx);
        service
            .send_result(r#"{"event": "__ready__"}"#.to_string())
            .await;
        assert_eq!(
            rx.await.expect("ready delivered"),
            RegistrationOutcome::Ready
        );

        // __error__ → 注册通道 Failed(msg)。
        let (tx, rx) = oneshot::channel();
        *registration.lock().await = Some(tx);
        service
            .send_result(r#"{"event": "__error__", "error": "boom"}"#.to_string())
            .await;
        assert_eq!(
            rx.await.expect("error delivered"),
            RegistrationOutcome::Failed("boom".to_string())
        );

        // 两次标记都不得进事件队列。
        assert!(
            event_rx.try_recv().is_err(),
            "markers must skip event queue"
        );
    }

    /// 无等待者（doctor 默认态 / 残留实例）时，注册标记不得被静默丢弃——
    /// 记录到 `late_registration`，供 doctor 区分「未加载」与「加载后零注册」。
    #[tokio::test]
    async fn registration_markers_without_waiter_are_recorded_not_dropped() {
        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let late_registration = Arc::new(std::sync::Mutex::new(None::<RegistrationOutcome>));
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: EventDeduper::new_shared(),
            late_registration: Arc::clone(&late_registration),
        };

        // 无等待者：__ready__ 记录为 Ready。
        service
            .send_result(r#"{"event": "__ready__"}"#.to_string())
            .await;
        assert_eq!(
            *late_registration.lock().expect("not poisoned"),
            Some(RegistrationOutcome::Ready)
        );

        // 无等待者：__error__ 覆盖为 Failed(msg)。
        service
            .send_result(r#"{"event": "__error__", "error": "boom"}"#.to_string())
            .await;
        assert_eq!(
            *late_registration.lock().expect("not poisoned"),
            Some(RegistrationOutcome::Failed("boom".to_string()))
        );

        // 标记仍不得进事件队列。
        assert!(
            event_rx.try_recv().is_err(),
            "unattended markers must skip event queue"
        );
    }

    /// `tx.send` 失败（接收端已 drop，如 spawn_event_monitor 超时后迟到的
    /// 标记）不得被吞掉——按无等待者记录到 `late_registration`。
    #[tokio::test]
    async fn registration_marker_with_dropped_waiter_is_recorded() {
        let router: SharedRouter = Arc::new(Mutex::new(ResponseRouter::default()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let late_registration = Arc::new(std::sync::Mutex::new(None::<RegistrationOutcome>));
        // 制造 stale sender：接收端立即 drop，模拟 5s 超时后的残留等待者。
        let (tx, rx) = oneshot::channel();
        drop(rx);
        let registration = Arc::new(Mutex::new(Some(tx)));
        let service = ResponseService {
            router: Arc::clone(&router),
            events: event_tx,
            registration: Arc::clone(&registration),
            dedup: EventDeduper::new_shared(),
            late_registration: Arc::clone(&late_registration),
        };

        service
            .send_result(r#"{"event": "__error__", "error": "late"}"#.to_string())
            .await;

        // 发送失败仍须记录，且 sender 已被 take 清空。
        assert_eq!(
            *late_registration.lock().expect("not poisoned"),
            Some(RegistrationOutcome::Failed("late".to_string()))
        );
        assert!(
            registration.lock().await.is_none(),
            "stale sender must be consumed"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "markers must skip event queue"
        );
    }

    /// 完整接口声明的 introspection XML 应被识别。
    #[test]
    fn probe_matches_full_interface_declaration() {
        let xml = r#"<node>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"/>
  </interface>
  <interface name="org.kde.kwin.Scripting">
    <method name="loadScript"/>
  </interface>
</node>"#;
        assert!(scripting_interface_advertised(xml));
    }

    /// 无 Scripting 接口的 XML（KWin 启动早期 / 对象缺失）
    /// 必须判为不可用——旧实现的无条件 ✓ 会掩盖该状态。
    #[test]
    fn probe_rejects_xml_without_scripting_interface() {
        let xml = r#"<node>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"/>
  </interface>
  <interface name="org.kde.KWin.VirtualDesktopManager"/>
</node>"#;
        assert!(!scripting_interface_advertised(xml));
    }

    /// 审查 🟡3 回归：`org.kde.kwin.Scripting.Foo` 等近似子串引用不得
    /// 误判为接口已广告——匹配收窄到 `<interface name="...">` 精确声明。
    #[test]
    fn probe_rejects_near_miss_interface_references() {
        let xml = r#"<node>
  <interface name="org.kde.kwin.Scripting.Client">
    <method name="ping"/>
  </interface>
  <annotation name="org.kde.kwin.Scripting.Debug" value="1"/>
</node>"#;
        assert!(!scripting_interface_advertised(xml));
    }

    /// push_event 与 send_result 的分界回归：长驻脚本推送绝不能带 req。
    #[test]
    fn push_event_output_has_no_req_field() {
        let stmt = push_event("{ event: \"x\" }");
        assert!(!stmt.contains("req:"));
        assert!(!stmt.contains(crate::scripts::REQ_ID_TOKEN));
    }

    /// KWin 5.27 与 6 的 `loadScript` 都返回 int32 脚本
    /// id，差异仅在实例注册路径——V6 `/Scripting/Script<id>`（此前按
    /// OwnedObjectPath 反序列化直接 SignatureMismatch）、V5 `/<id>`。
    #[test]
    fn script_object_path_dispatches_by_version() {
        // V6：`/Scripting/Script<id>`。
        assert_eq!(script_object_path(0, true), "/Scripting/Script0");
        assert_eq!(script_object_path(7, true), "/Scripting/Script7");
        // V5：`/<id>`。
        assert_eq!(script_object_path(0, false), "/0");
        assert_eq!(script_object_path(7, false), "/7");
    }

    /// KWin `-1` 哨兵语义：loadScript 对「插件名已加载」返回 -1（无新
    /// 实例）。产出的字符串是**故意非法**的对象路径——zvariant 只接受
    /// 字母数字/`_`/`/`，`-` 被拒绝——因此 [`ScriptInstance::new`] 以
    /// `bad path` 报错而非静默构造出错误实例。断言锁定该拒绝行为。
    #[test]
    fn sentinel_minus_one_yields_rejected_path() {
        let path = script_object_path(-1, true);
        assert_eq!(path, "/Scripting/Script-1");
        assert!(
            zbus::zvariant::ObjectPath::try_from(path.as_str()).is_err(),
            "-1 sentinel must NOT form a valid object path"
        );
        assert_eq!(script_object_path(-1, false), "/-1");
        assert!(
            zbus::zvariant::ObjectPath::try_from("/-1").is_err(),
            "v5 -1 sentinel must NOT form a valid object path either"
        );
    }

    #[test]
    fn int_reply_deserializes_as_i32_not_object_path() {
        // KWin 5.27 与 6 的 loadScript 回复均为 int32 签名 "i"。按
        // OwnedObjectPath 反序列化必须失败（SignatureMismatch）——这是
        // 修复前的故障路径；随后按 i32 解析得到脚本 id。
        let msg = zbus::message::Message::method_call("/Scripting", "loadScript")
            .and_then(|b| b.build(&(42_i32,)))
            .expect("marshal");
        let body = msg.body();
        assert!(
            body.deserialize::<zbus::zvariant::OwnedObjectPath>()
                .is_err(),
            "int reply must NOT deserialize as OwnedObjectPath"
        );
        let id: i32 = body.deserialize().expect("int32 id");
        assert_eq!(script_object_path(id, true), "/Scripting/Script42");
        assert_eq!(script_object_path(id, false), "/42");
    }

    /// `send_result` 方法必须以 `sendResult`（camelCase）
    /// 暴露在 D-Bus 上，与脚本模板 `RESPONSE_METHOD = "sendResult"` 对齐。
    ///
    /// zbus v5 默认将 Rust 方法名 `send_result` 导出为 PascalCase
    /// `SendResult`，而 D-Bus 方法名大小写敏感 → 脚本 callDBus
    /// `"sendResult"` 命中 UnknownMethod → 5s timeout。通过
    /// `#[zbus(name = "sendResult")]` 显式对齐后，introspection XML
    /// 必须广告 `sendResult` 且不含 `SendResult`。
    #[test]
    fn response_method_exposed_as_send_result() {
        let service = ResponseService::for_test();
        let mut xml = String::new();
        zbus::object_server::Interface::introspect_to_writer(&service, &mut xml, 0);
        assert!(
            xml.contains(r#"method name="sendResult""#),
            "introspection must advertise sendResult; got: {xml}"
        );
        assert!(
            !xml.contains(r#"method name="SendResult""#),
            "default PascalCase SendResult must NOT appear; got: {xml}"
        );
    }

    async fn bridge_on(bus: &TestBus) -> KWinBridge {
        KWinBridge::with_connection(bus.connect().await)
            .await
            .expect("build bridge on private bus")
    }

    /// 完整链路：loadScript → run → callDBus 回传 → 按 req 路由 → 结果 JSON。
    #[tokio::test]
    async fn run_template_roundtrips_script_result() {
        let bus = TestBus::start().await;
        let fake_conn = bus.connect().await;
        let fake = spawn_fake_scripting(&fake_conn).await;
        let bridge = bridge_on(&bus).await;

        fake.push_result(serde_json::json!([{ "id": "w1" }]));
        let got = bridge
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect("template roundtrip");
        assert_eq!(got, serde_json::json!([{ "id": "w1" }]));

        // 落盘文件在回传后被删除，插件名由桥接生成（UUID，非固定）。
        let state = fake.state.lock().unwrap();
        assert_eq!(state.load_calls, 1);
        assert_eq!(state.stop_calls, 1);
        let plugin = state.plugin_name.clone().expect("plugin name recorded");
        assert!(plugin.starts_with("agent_shell-"), "got {plugin}");
    }

    /// 同一 session bus 上两个桥接实例必须各自拿到唯一的响应服务名并各自
    /// 收到自己的脚本回传：固定名会让第二个实例排队、脚本回传到第一个实例
    /// 后无人认领，查询只能等到超时（AC-121 观察到的 5s 窗口）。
    #[tokio::test]
    async fn concurrent_bridges_roundtrip_their_own_script_results() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let first = bridge_on(&bus).await;
        let second = bridge_on(&bus).await;
        assert_ne!(first.response_bus_name(), second.response_bus_name());

        fake.push_result(serde_json::json!([{ "id": "w1" }]));
        fake.push_result(serde_json::json!([{ "id": "w2" }]));
        let a = first
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect("first bridge roundtrip");
        let b = second
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect("second bridge roundtrip");
        assert_eq!(a, serde_json::json!([{ "id": "w1" }]));
        assert_eq!(b, serde_json::json!([{ "id": "w2" }]));
    }

    #[tokio::test]
    async fn run_script_returns_raw_result_value() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let bridge = bridge_on(&bus).await;
        fake.push_result(serde_json::json!({ "ok": true }));

        let js = format!(
            "callDBus(\"{}\", \"{}\", \"{}\", \"{}\", JSON.stringify({{ req: \"{}\" }}));",
            RESPONSE_NAME_TOKEN,
            RESPONSE_PATH,
            RESPONSE_IFACE,
            crate::scripts::RESPONSE_METHOD,
            crate::scripts::REQ_ID_TOKEN,
        );
        let got = bridge
            .run_script("inline.js", true, &js)
            .await
            .expect("run_script parses result");
        assert_eq!(got, serde_json::json!({ "ok": true }));
    }

    /// loadScript 返回 -1（插件名已加载）必须报根因，不构造非法对象路径。
    #[tokio::test]
    async fn negative_load_id_reports_plugin_conflict() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        fake.set(|s| s.load_id = -1);
        let bridge = bridge_on(&bus).await;

        let err = bridge
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect_err("negative id must fail");
        let msg = err.to_string();
        assert!(msg.contains("pluginName conflict"), "got: {msg}");
        assert!(msg.contains("returned -1"), "got: {msg}");
    }

    /// 回传不是合法 JSON → InvalidScriptOutput（不静默当空结果）。
    #[tokio::test]
    async fn malformed_response_reports_invalid_output() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        fake.set(|s| s.raw_reply = Some("not-json".to_string()));
        let bridge = bridge_on(&bus).await;

        let err = bridge
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect_err("malformed payload must fail");
        assert!(
            err.to_string().contains("list_windows.js"),
            "error must name the script: {err}"
        );
    }

    #[tokio::test]
    async fn load_script_failure_is_wrapped_with_script_name() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        fake.set(|s| s.fail_load = Some("boom".to_string()));
        let bridge = bridge_on(&bus).await;

        let err = bridge
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect_err("load failure must surface");
        let msg = err.to_string();
        assert!(msg.contains("loadScript(list_windows.js)"), "got: {msg}");
        assert!(msg.contains("boom"), "got: {msg}");
    }

    #[tokio::test]
    async fn script_run_failure_stops_and_reports() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        fake.set(|s| s.fail_run = Some("run blew up".to_string()));
        let bridge = bridge_on(&bus).await;

        let err = bridge
            .run_template(ScriptTemplate::ListWindows, true, &[])
            .await
            .expect_err("run failure must surface");
        let msg = err.to_string();
        assert!(msg.contains("run(list_windows.js)"), "got: {msg}");
        assert!(msg.contains("run blew up"), "got: {msg}");
        // run 失败仍必须清理脚本实例（stop 被调用）。
        assert_eq!(fake.state.lock().unwrap().stop_calls, 1);
    }

    #[tokio::test]
    async fn probe_scripting_reports_ok_when_interface_advertised() {
        let bus = TestBus::start().await;
        let _fake = spawn_fake_scripting(&bus.connect().await).await;
        let probe_conn = bus.connect().await;
        assert!(probe_scripting(&probe_conn).await.is_ok());
    }

    /// 服务可达但 `/Scripting` 未注册 → 确证缺失（能力缺失，非时序）。
    #[tokio::test]
    async fn probe_scripting_reports_missing_object_as_unavailable() {
        let bus = TestBus::start().await;
        let kwin_conn = bus.connect().await;
        spawn_kwin_without_scripting(&kwin_conn).await;
        let probe_conn = bus.connect().await;

        let err = probe_scripting(&probe_conn)
            .await
            .expect_err("missing /Scripting must fail");
        assert!(
            matches!(err, KWinError::ScriptingUnavailable(_)),
            "expected permanent failure, got {err:?}"
        );
        assert!(err.to_string().contains("not registered"), "got: {err}");
    }

    /// 无 org.kde.KWin 服务 → 瞬时不可达，消息必须保留重试提示。
    #[tokio::test]
    async fn probe_scripting_reports_unreachable_with_retry_hint() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;

        let err = probe_scripting(&conn)
            .await
            .expect_err("unreachable service must fail");
        assert!(
            matches!(err, KWinError::Scripting(_)),
            "expected transient failure, got {err:?}"
        );
        assert!(err.to_string().contains("retry later"), "got: {err}");
    }

    #[tokio::test]
    async fn unload_and_is_loaded_roundtrip() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let conn = bus.connect().await;

        fake.set(|s| s.unload_result = true);
        assert!(unload_event_monitor(&conn, "agent_shell_event_monitor")
            .await
            .expect("unload succeeds"));
        fake.set(|s| {
            s.unload_result = false;
            s.loaded = true;
        });
        assert!(!unload_event_monitor(&conn, "agent_shell_event_monitor")
            .await
            .expect("unload returns false"));
        assert!(event_monitor_loaded(&conn, "agent_shell_event_monitor")
            .await
            .expect("isScriptLoaded succeeds"));
        fake.set(|s| s.loaded = false);
        assert!(!event_monitor_loaded(&conn, "agent_shell_event_monitor")
            .await
            .expect("isScriptLoaded succeeds"));
    }

    /// 长驻脚本装配：固定插件名 + 暂存文件必须存活到调用方 stop。
    #[tokio::test]
    async fn load_script_via_returns_path_and_live_staged_file() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        let conn = bus.connect().await;

        let (path, staged) =
            load_script_via(&conn, "var x = 1;", true, "agent_shell_event_monitor")
                .await
                .expect("load script");
        assert_eq!(path, "/Scripting/Script0");
        assert_eq!(staged.plugin_name, "agent_shell_event_monitor");
        assert!(std::path::Path::new(staged.path().as_ref()).exists());
        assert_eq!(
            fake.state.lock().unwrap().plugin_name.as_deref(),
            Some("agent_shell_event_monitor")
        );
    }

    #[tokio::test]
    async fn script_instance_rejects_invalid_object_path() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let err = ScriptInstance::new(&conn, "not/a/path")
            .await
            .err()
            .expect("invalid path must fail");
        assert!(err.to_string().contains("bad path"), "got: {err}");
    }

    /// 路由表语义：注册→投递成功；未知 id 丢弃；放弃后不再投递。
    #[tokio::test]
    async fn response_router_dispatches_once_and_forgets_abandoned() {
        let mut router = ResponseRouter::default();
        let rx = router.register("r1".to_string());
        assert!(router.dispatch("r1", "payload".to_string()));
        assert_eq!(rx.await.expect("delivered"), "payload");
        // 已消费的等待者不可重复投递。
        assert!(!router.dispatch("r1", "again".to_string()));
        // 未知 id 直接丢弃。
        assert!(!router.dispatch("nope", "x".to_string()));

        let _rx = router.register("r2".to_string());
        router.abandon("r2");
        assert!(!router.dispatch("r2", "late".to_string()));
        assert!(router.waiters.is_empty());
    }

    /// 非 JSON payload 只记诊断：既不投递事件，也不污染注册标记。
    #[tokio::test]
    async fn non_json_payload_is_dropped_without_side_effects() {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let late_registration = Arc::new(std::sync::Mutex::new(None::<RegistrationOutcome>));
        let service = ResponseService {
            router: Arc::new(Mutex::new(ResponseRouter::default())),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: EventDeduper::new_shared(),
            late_registration: Arc::clone(&late_registration),
        };

        service.send_result("not-json".to_string()).await;
        assert!(event_rx.try_recv().is_err());
        assert!(late_registration.lock().unwrap().is_none());
    }

    /// `__signal_error__` 是非致命诊断：轮询兜底仍在，标记不得进事件队列。
    #[tokio::test]
    async fn signal_error_marker_does_not_enter_event_queue() {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let late_registration = Arc::new(std::sync::Mutex::new(None::<RegistrationOutcome>));
        let service = ResponseService {
            router: Arc::new(Mutex::new(ResponseRouter::default())),
            events: event_tx,
            registration: Arc::new(Mutex::new(None)),
            dedup: EventDeduper::new_shared(),
            late_registration: Arc::clone(&late_registration),
        };

        service
            .send_result(r#"{"event": "__signal_error__", "error": "connect failed"}"#.to_string())
            .await;
        assert!(event_rx.try_recv().is_err());
        assert!(late_registration.lock().unwrap().is_none());
    }

    /// 事件队列是一次性取走的：raw 与近似映射流互斥，第二次取返回 None。
    #[tokio::test]
    async fn event_streams_are_taken_at_most_once() {
        let bus = TestBus::start().await;
        let bridge = bridge_on(&bus).await;
        assert!(bridge.take_raw_event_rx().await.is_some());
        assert!(bridge.take_raw_event_rx().await.is_none());

        let bridge = bridge_on(&bus).await;
        assert!(bridge.take_event_stream().await.is_some());
        assert!(bridge.take_event_stream().await.is_none());
    }

    /// 新一轮注册尝试清除上一轮的「无等待者」残留证据。
    #[tokio::test]
    async fn prepare_registration_clears_late_marker() {
        let bus = TestBus::start().await;
        let bridge = bridge_on(&bus).await;
        bridge.record_late_registration(RegistrationOutcome::Ready);
        assert_eq!(bridge.late_registration(), Some(RegistrationOutcome::Ready));
        let _rx = bridge.prepare_registration().await;
        assert_eq!(bridge.late_registration(), None);
    }

    #[tokio::test]
    async fn load_script_via_wraps_load_failure() {
        let bus = TestBus::start().await;
        let fake = spawn_fake_scripting(&bus.connect().await).await;
        fake.set(|s| s.fail_load = Some("disk full".into()));
        let conn = bus.connect().await;

        let err = load_script_via(&conn, "var x = 1;", true, "plugin")
            .await
            .expect_err("load failure must surface");
        let msg = err.to_string();
        assert!(msg.contains("loadScript:"), "got: {msg}");
        assert!(msg.contains("disk full"), "got: {msg}");
    }

    /// 无 org.kde.KWin 时卸载/装载查询报带方法名的 Scripting 错误。
    #[tokio::test]
    async fn monitor_lifecycle_queries_report_unreachable_calls() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let err = event_monitor_loaded(&conn, "plugin")
            .await
            .expect_err("unreachable isScriptLoaded must fail");
        assert!(
            err.to_string().contains("isScriptLoaded D-Bus call"),
            "got: {err}"
        );
        let err = unload_event_monitor(&conn, "plugin")
            .await
            .expect_err("unreachable unloadScript must fail");
        assert!(
            err.to_string().contains("unloadScript D-Bus call"),
            "got: {err}"
        );
    }

    /// 服务在、`/Scripting` 对象在，但接口不是 org.kde.kwin.Scripting：
    /// introspection 未广告该接口 → 确证缺失（不误判为可用）。
    struct WrongScriptingInterface;

    #[zbus::interface(name = "com.example.NotScripting")]
    impl WrongScriptingInterface {
        fn ping(&self) {}
    }

    #[tokio::test]
    async fn probe_rejects_object_without_scripting_interface() {
        let bus = TestBus::start().await;
        let service_conn = bus.connect().await;
        service_conn
            .object_server()
            .at("/Scripting", WrongScriptingInterface)
            .await
            .expect("register wrong interface");
        service_conn
            .request_name("org.kde.KWin")
            .await
            .expect("claim org.kde.KWin");
        let probe_conn = bus.connect().await;

        let err = probe_scripting(&probe_conn)
            .await
            .expect_err("missing interface must fail");
        assert!(
            matches!(err, KWinError::ScriptingUnavailable(_)),
            "got: {err:?}"
        );
        assert!(
            err.to_string().contains("interface not advertised"),
            "got: {err}"
        );
    }

    /// 无 event/id 的载荷不参与去重（理论不可达，但契约是直接放行）。
    #[test]
    fn deduper_passes_payloads_without_event_or_id() {
        let mut dedup = EventDeduper::new();
        assert!(!dedup.is_duplicate(&serde_json::json!({ "event": "windowClosed" })));
        assert!(!dedup.is_duplicate(&serde_json::json!({ "id": "w1" })));
        assert!(!dedup.is_duplicate(&serde_json::json!({ "other": true })));
        assert!(dedup.seen.is_empty(), "no bucket for unrecognized payloads");
    }
}
