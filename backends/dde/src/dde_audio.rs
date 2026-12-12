//! DDE 音频封装：`org.deepin.dde.Audio1` / `com.deepin.daemon.Audio`（session bus）。
//!
//! design/13 §21.7（实现示例）+ §21.36.1/§21.36.4（版本兼容实测）：
//! 根对象只暴露属性与 Sink 子对象枚举，音量控制必须落到 Sink 子对象
//! `SetVolume(d)` / `SetMute(b)`。本模块用 zbus 动态代理按小步探测装配，
//! 不生成静态 proxy 宏——两版服务名/路径不同但方法面一致，动态调用点少。

use async_trait::async_trait;
use zbus::zvariant::OwnedObjectPath;

use agent_shell_audio::router::DeAudioWrapper;
use agent_shell_core::component::{
    AudioServerComponent, ComponentHealth, ComponentType, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::services::{AudioDevice, AudioDeviceType, AudioState};

/// DDE25 主服务名。
pub const DDE25_AUDIO: &str = "org.deepin.dde.Audio1";
/// DDE20 服务名（DDE25 上为别名）。
pub const DDE20_AUDIO: &str = "com.deepin.daemon.Audio";

/// 两版根对象路径约定：`/{base}/Audio1` 或 `/{base}/Audio`（§21.36.4）。
const ROOT_PATH_CANDIDATES: [&str; 3] = [
    "/org/deepin/dde/Audio1",
    "/com/deepin/daemon/Audio",
    "/org/deepin/daemon/Audio",
];

/// 命中的服务变体（capability 记录实际使用的接口版本，doctor 输出）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioServiceVariant {
    /// DDE25 主名 `org.deepin.dde.Audio1`。
    Dde25,
    /// DDE20 名（或 DDE25 别名）`com.deepin.daemon.Audio`。
    Dde20,
}

impl AudioServiceVariant {
    fn service_name(self) -> &'static str {
        match self {
            Self::Dde25 => DDE25_AUDIO,
            Self::Dde20 => DDE20_AUDIO,
        }
    }
}

fn dbus_err(context: &str, e: impl std::fmt::Display) -> AgentShellError {
    AgentShellError::DBus(format!("DdeAudio({context}): {e}"))
}

/// DDE 音频封装实例。
///
/// 装配即探测：[`connect`](Self::connect) 依次尝试两个服务名的全部根路径
/// 组合，首个「属性可读」的组合胜出并缓存；此后所有方法走该组合。
pub struct DdeAudio {
    conn: zbus::Connection,
    variant: AudioServiceVariant,
    root_path: OwnedObjectPath,
}

impl std::fmt::Debug for DdeAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DdeAudio")
            .field("variant", &self.variant)
            .field("root_path", &self.root_path.as_str())
            .finish()
    }
}

impl DdeAudio {
    /// 连接 session bus 并探测可用服务（小步：服务在 → 对象在 → 属性可读）。
    pub async fn connect() -> Result<Self> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| AgentShellError::DBus(format!("session bus connect: {e}")))?;
        Self::with_connection(&conn).await
    }

    /// 基于既有 session-bus 连接探测构造。
    ///
    /// 探测顺序（§21.36.1）：先 `org.deepin.dde.Audio1`（DDE25 主），失败退
    /// `com.deepin.daemon.Audio`；每个名字遍历候选根路径，`DefaultSink`
    /// 属性可读即为命中（该属性两版一致存在）。
    pub async fn with_connection(conn: &zbus::Connection) -> Result<Self> {
        for (variant, service) in [
            (AudioServiceVariant::Dde25, DDE25_AUDIO),
            (AudioServiceVariant::Dde20, DDE20_AUDIO),
        ] {
            for path in ROOT_PATH_CANDIDATES {
                let Ok(proxy) =
                    zbus::Proxy::new(conn, service, path, "org.freedesktop.DBus.Properties").await
                else {
                    continue;
                };
                // 小步第三步：DefaultSink 可读 = 对象与方法面真实在位
                // （未注册的服务名在 Get 时直接返回 ServiceUnknown）。
                let probe: std::result::Result<zbus::zvariant::OwnedValue, _> = proxy
                    .call("Get", &("com.deepin.daemon.Audio", "DefaultSink"))
                    .await;
                if probe.is_ok() {
                    return Ok(Self {
                        conn: conn.clone(),
                        variant,
                        root_path: OwnedObjectPath::try_from(path)
                            .expect("static candidate is a valid object path"),
                    });
                }
            }
        }
        Err(AgentShellError::BackendUnavailable(
            "neither org.deepin.dde.Audio1 nor com.deepin.daemon.Audio reachable".into(),
        ))
    }

    /// 命中的服务变体（capability / doctor 报告）。
    pub fn variant(&self) -> AudioServiceVariant {
        self.variant
    }

    fn iface(&self) -> &'static str {
        // 接口名与服务名同域：DDE25 org.deepin.dde.Audio / com.deepin.daemon.Audio
        // 的接口名跟随服务基名（§21.36.1 方法集一致、命名空间不同）。
        match self.variant {
            AudioServiceVariant::Dde25 => "org.deepin.dde.Audio",
            AudioServiceVariant::Dde20 => "com.deepin.daemon.Audio",
        }
    }

    async fn root_proxy(&self) -> Result<zbus::Proxy<'_>> {
        zbus::Proxy::new(
            &self.conn,
            self.variant.service_name(),
            &self.root_path,
            self.iface(),
        )
        .await
        .map_err(|e| dbus_err("root proxy", e))
    }

    async fn sink_proxy<'s>(&self, sink_path: &'s OwnedObjectPath) -> Result<zbus::Proxy<'s>> {
        zbus::Proxy::new(
            &self.conn,
            self.variant.service_name(),
            sink_path,
            self.iface(),
        )
        .await
        .map_err(|e| dbus_err("sink proxy", e))
    }

    /// DefaultSink 属性 → Sink 子对象路径（两版一致的入口）。
    async fn default_sink_path(&self) -> Result<OwnedObjectPath> {
        let p = self.root_proxy().await?;
        let v: zbus::zvariant::OwnedValue = p
            .get_property("DefaultSink")
            .await
            .map_err(|e| dbus_err("get DefaultSink", e))?;
        use std::convert::TryFrom as _;
        let owned = OwnedObjectPath::try_from(v).map_err(|e| dbus_err("sink path decode", e))?;
        Ok(owned)
    }

    /// 默认 Sink 的音量/静音状态。
    async fn sink_state(&self) -> Result<(f64, bool)> {
        let path = self.default_sink_path().await?;
        let p = self.sink_proxy(&path).await?;
        let volume: f64 = p
            .get_property("Volume")
            .await
            .map_err(|e| dbus_err("Volume", e))?;
        let mute: bool = p
            .get_property("Mute")
            .await
            .map_err(|e| dbus_err("Mute", e))?;
        Ok((volume.clamp(0.0, 1.0), mute))
    }

    /// Sinks 属性 → 全部 Sink 子对象路径。
    async fn sink_paths(&self) -> Result<Vec<OwnedObjectPath>> {
        let p = self.root_proxy().await?;
        let v: Vec<OwnedObjectPath> = p
            .get_property("Sinks")
            .await
            .map_err(|e| dbus_err("Sinks", e))?;
        Ok(v)
    }

    /// Sink 子对象短名（路径尾段，如 `/org/deepin/dde/Audio1/Sink0` → `Sink0`）。
    fn sink_name(path: &OwnedObjectPath) -> String {
        path.rsplit('/').next().unwrap_or("").to_string()
    }
}

#[async_trait]
impl DesktopComponent for DdeAudio {
    fn name(&self) -> &'static str {
        "DdeAudio"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::AudioServer
    }

    fn is_available(&self) -> bool {
        // 构造即探测成功——同步视图恒真（失败者根本拿不到实例）。
        true
    }

    async fn health(&self) -> ComponentHealth {
        match self.sink_state().await {
            Ok(_) => ComponentHealth::Healthy,
            Err(_) => ComponentHealth::Degraded(format!(
                "service {:?} reachable but sink state unreadable",
                self.variant.service_name()
            )),
        }
    }
}

#[async_trait]
impl AudioServerComponent for DdeAudio {
    async fn get_volume(&self) -> Result<AudioState> {
        let (volume, muted) = self.sink_state().await?;
        Ok(AudioState {
            volume,
            muted,
            default_sink: Self::sink_name(&self.default_sink_path().await?),
        })
    }

    async fn set_volume(&self, volume: f64) -> Result<()> {
        // §21.36.1：控制统一走 Sink 子对象 SetVolume(d)，clamp 到 0.0-1.0。
        let path = self.default_sink_path().await?;
        let p = self.sink_proxy(&path).await?;
        let _: () = p
            .call("SetVolume", &(volume.clamp(0.0, 1.0),))
            .await
            .map_err(|e| dbus_err("SetVolume", e))?;
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let path = self.default_sink_path().await?;
        let p = self.sink_proxy(&path).await?;
        let _: () = p
            .call("SetMute", &(muted,))
            .await
            .map_err(|e| dbus_err("SetMute", e))?;
        Ok(())
    }

    async fn list_audio_devices(&self) -> Result<Vec<AudioDevice>> {
        let paths = self.sink_paths().await?;
        let default_path = self.default_sink_path().await?;
        let mut devices = Vec::with_capacity(paths.len());
        for path in &paths {
            let Ok(p) = self.sink_proxy(path).await else {
                continue;
            };
            let volume: f64 = p.get_property("Volume").await.unwrap_or(0.0);
            let mute: bool = p.get_property("Mute").await.unwrap_or(false);
            let name = Self::sink_name(path);
            devices.push(AudioDevice {
                description: format!("DDE {}", name),
                is_default: *path == default_path,
                device_type: AudioDeviceType::Sink,
                volume: volume.clamp(0.0, 1.0),
                muted: mute,
                name,
            });
        }
        Ok(devices)
    }

    async fn set_default_sink(&self, sink_name: &str) -> Result<()> {
        // 在 Sinks 列表中按子对象短名匹配后调根对象 SetDefaultSink(o)；
        // 未匹配返回结构化错误（不猜路径）。
        let paths = self.sink_paths().await?;
        let target = paths
            .iter()
            .find(|p| Self::sink_name(p) == sink_name)
            .ok_or_else(|| {
                AgentShellError::DBus(format!("DdeAudio: unknown sink {sink_name:?}"))
            })?;
        let p = self.root_proxy().await?;
        let _: () = p
            .call("SetDefaultSink", &(target,))
            .await
            .map_err(|e| dbus_err("SetDefaultSink", e))?;
        Ok(())
    }
}

#[async_trait]
impl DeAudioWrapper for DdeAudio {
    async fn service_exists(&self) -> bool {
        // 已装配实例：以 DefaultSink 仍可读为「服务仍在」判据。
        match self.root_proxy().await {
            Ok(p) => p
                .get_property::<zbus::zvariant::OwnedValue>("DefaultSink")
                .await
                .is_ok(),
            Err(_) => false,
        }
    }

    fn service_name(&self) -> &'static str {
        self.variant.service_name()
    }

    fn inner(&self) -> &dyn AudioServerComponent {
        self
    }
}

impl DdeAudio {
    /// doctor 输出：实际命中的通道描述。
    pub fn channel_report(&self) -> String {
        match self.variant {
            AudioServiceVariant::Dde25 => {
                format!("{DDE25_AUDIO} @ {} (DDE25)", self.root_path.as_str())
            }
            AudioServiceVariant::Dde20 => {
                format!(
                    "{DDE20_AUDIO} @ {} (DDE20-compatible)",
                    self.root_path.as_str()
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestBus;
    use std::sync::{Arc, Mutex};

    fn path(value: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(value).expect("valid object path")
    }

    #[derive(Default)]
    struct SinkCalls {
        volumes: Vec<f64>,
        mutes: Vec<bool>,
    }

    struct RootState {
        default_sink: OwnedObjectPath,
        sinks: Vec<OwnedObjectPath>,
        set_default: Vec<OwnedObjectPath>,
    }

    #[derive(Clone)]
    struct Root25 {
        state: Arc<Mutex<RootState>>,
    }

    #[zbus::interface(name = "org.deepin.dde.Audio")]
    impl Root25 {
        #[zbus(property)]
        fn default_sink(&self) -> OwnedObjectPath {
            self.state.lock().unwrap().default_sink.clone()
        }

        #[zbus(property)]
        fn sinks(&self) -> Vec<OwnedObjectPath> {
            self.state.lock().unwrap().sinks.clone()
        }

        fn set_default_sink(&self, sink: OwnedObjectPath) {
            self.state.lock().unwrap().set_default.push(sink);
        }
    }

    /// 探测接口（生产代码用 `com.deepin.daemon.Audio` 读 DefaultSink）。
    #[derive(Clone)]
    struct Probe25 {
        sink: OwnedObjectPath,
    }

    #[zbus::interface(name = "com.deepin.daemon.Audio")]
    impl Probe25 {
        #[zbus(property)]
        fn default_sink(&self) -> OwnedObjectPath {
            self.sink.clone()
        }
    }

    #[derive(Clone)]
    struct Sink25 {
        volume: f64,
        mute: bool,
        calls: Arc<Mutex<SinkCalls>>,
    }

    #[zbus::interface(name = "org.deepin.dde.Audio")]
    impl Sink25 {
        #[zbus(property)]
        fn volume(&self) -> f64 {
            self.volume
        }

        #[zbus(property)]
        fn mute(&self) -> bool {
            self.mute
        }

        fn set_volume(&self, volume: f64) {
            self.calls.lock().unwrap().volumes.push(volume);
        }

        fn set_mute(&self, mute: bool) {
            self.calls.lock().unwrap().mutes.push(mute);
        }
    }

    /// Sink 对象只有方法、不暴露 Volume/Mute 属性：设备列表必须回落默认值。
    struct BareSink25;

    #[zbus::interface(name = "org.deepin.dde.Audio")]
    impl BareSink25 {
        fn set_volume(&self, _volume: f64) {}
    }

    /// DefaultSink 返回字符串（类型错误）：解码路径必须报错。
    struct BadTypeRoot25;

    #[zbus::interface(name = "org.deepin.dde.Audio")]
    impl BadTypeRoot25 {
        #[zbus(property)]
        fn default_sink(&self) -> String {
            "/org/deepin/dde/Audio1/Sink0".to_string()
        }
    }

    #[derive(Clone)]
    struct Root20 {
        state: Arc<Mutex<RootState>>,
    }

    #[zbus::interface(name = "com.deepin.daemon.Audio")]
    impl Root20 {
        #[zbus(property)]
        fn default_sink(&self) -> OwnedObjectPath {
            self.state.lock().unwrap().default_sink.clone()
        }

        #[zbus(property)]
        fn sinks(&self) -> Vec<OwnedObjectPath> {
            self.state.lock().unwrap().sinks.clone()
        }

        fn set_default_sink(&self, sink: OwnedObjectPath) {
            self.state.lock().unwrap().set_default.push(sink);
        }
    }

    #[derive(Clone)]
    struct Sink20 {
        volume: f64,
        mute: bool,
        calls: Arc<Mutex<SinkCalls>>,
    }

    #[zbus::interface(name = "com.deepin.daemon.Audio")]
    impl Sink20 {
        #[zbus(property)]
        fn volume(&self) -> f64 {
            self.volume
        }

        #[zbus(property)]
        fn mute(&self) -> bool {
            self.mute
        }

        fn set_volume(&self, volume: f64) {
            self.calls.lock().unwrap().volumes.push(volume);
        }

        fn set_mute(&self, mute: bool) {
            self.calls.lock().unwrap().mutes.push(mute);
        }
    }

    const DDE25_ROOT: &str = "/org/deepin/dde/Audio1";
    const DDE20_ROOT: &str = "/com/deepin/daemon/Audio";

    #[tokio::test]
    async fn dde25_probe_reads_sink_state_and_clamps_volume() {
        let bus = TestBus::start().await;
        let sink0 = path("/org/deepin/dde/Audio1/Sink0");
        let sink1 = path("/org/deepin/dde/Audio1/Sink1");
        let state = Arc::new(Mutex::new(RootState {
            default_sink: sink0.clone(),
            sinks: vec![sink0.clone(), sink1.clone()],
            set_default: Vec::new(),
        }));
        let calls = Arc::new(Mutex::new(SinkCalls::default()));
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                DDE25_ROOT,
                Root25 {
                    state: Arc::clone(&state),
                },
            )
            .await
            .unwrap();
        conn.object_server()
            .at(
                DDE25_ROOT,
                Probe25 {
                    sink: sink0.clone(),
                },
            )
            .await
            .unwrap();
        conn.object_server()
            .at(
                sink0.as_str(),
                Sink25 {
                    volume: 0.35,
                    mute: false,
                    calls: Arc::clone(&calls),
                },
            )
            .await
            .unwrap();
        conn.object_server()
            .at(sink1.as_str(), BareSink25)
            .await
            .unwrap();
        crate::test_support::claim_name(&conn, DDE25_AUDIO).await;

        let audio = DdeAudio::with_connection(&conn)
            .await
            .expect("DDE25 fake service must be discovered");
        assert_eq!(audio.variant(), AudioServiceVariant::Dde25);
        assert_eq!(audio.service_name(), DDE25_AUDIO);
        assert_eq!(audio.root_path.as_str(), DDE25_ROOT);
        assert!(audio.service_exists().await);
        assert!(format!("{audio:?}").contains("Dde25"));

        let state_before = audio.get_volume().await.expect("sink state readable");
        assert!((state_before.volume - 0.35).abs() < f64::EPSILON);
        assert!(!state_before.muted);
        assert_eq!(state_before.default_sink, "Sink0");

        audio.set_volume(1.5).await.expect("clamped high volume");
        audio.set_volume(-0.2).await.expect("clamped low volume");
        audio.set_mute(true).await.expect("mute");
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.volumes, vec![1.0, 0.0], "SetVolume must clamp");
        assert_eq!(recorded.mutes, vec![true]);
        drop(recorded);

        let devices = audio.list_audio_devices().await.expect("sink list");
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Sink0");
        assert_eq!(devices[0].description, "DDE Sink0");
        assert_eq!(devices[0].device_type, AudioDeviceType::Sink);
        assert!(devices[0].is_default);
        assert!((devices[0].volume - 0.35).abs() < f64::EPSILON);
        assert_eq!(devices[1].name, "Sink1");
        assert!(!devices[1].is_default);
        assert_eq!(devices[1].volume, 0.0, "missing Volume falls back to 0");
        assert!(!devices[1].muted, "missing Mute falls back to false");

        audio
            .set_default_sink("Sink1")
            .await
            .expect("known sink is routed");
        assert_eq!(state.lock().unwrap().set_default, vec![sink1]);

        let err = audio
            .set_default_sink("SinkX")
            .await
            .expect_err("unknown sink must be rejected");
        assert!(
            format!("{err}").contains("unknown sink"),
            "unexpected error: {err}"
        );
        assert_eq!(
            state.lock().unwrap().set_default.len(),
            1,
            "rejected sink must not reach the service"
        );

        assert!(matches!(audio.health().await, ComponentHealth::Healthy));
        assert!(audio.channel_report().contains("(DDE25)"));
        assert!(audio.channel_report().contains(DDE25_ROOT));
    }

    #[tokio::test]
    async fn dde20_alias_uses_legacy_service_and_paths() {
        let bus = TestBus::start().await;
        let sink0 = path("/com/deepin/daemon/Audio/Sink0");
        let state = Arc::new(Mutex::new(RootState {
            default_sink: sink0.clone(),
            sinks: vec![sink0.clone()],
            set_default: Vec::new(),
        }));
        let calls = Arc::new(Mutex::new(SinkCalls::default()));
        let conn = bus.connect().await;
        conn.object_server()
            .at(
                DDE20_ROOT,
                Root20 {
                    state: Arc::clone(&state),
                },
            )
            .await
            .unwrap();
        conn.object_server()
            .at(
                sink0.as_str(),
                Sink20 {
                    volume: 0.6,
                    mute: true,
                    calls: Arc::clone(&calls),
                },
            )
            .await
            .unwrap();
        crate::test_support::claim_name(&conn, DDE20_AUDIO).await;

        let audio = DdeAudio::with_connection(&conn)
            .await
            .expect("DDE20 alias must be discovered");
        assert_eq!(audio.variant(), AudioServiceVariant::Dde20);
        assert_eq!(audio.service_name(), DDE20_AUDIO);
        assert_eq!(audio.root_path.as_str(), DDE20_ROOT);

        let state_before = audio.get_volume().await.expect("legacy sink state");
        assert!((state_before.volume - 0.6).abs() < f64::EPSILON);
        assert!(state_before.muted);
        assert_eq!(state_before.default_sink, "Sink0");

        audio.set_volume(0.2).await.expect("legacy SetVolume");
        assert_eq!(calls.lock().unwrap().volumes, vec![0.2]);

        let report = audio.channel_report();
        assert!(report.contains("com.deepin.daemon.Audio @ /com/deepin/daemon/Audio"));
        assert!(report.contains("(DDE20-compatible)"));
    }

    #[tokio::test]
    async fn missing_sink_object_degrades_health() {
        let bus = TestBus::start().await;
        let state = Arc::new(Mutex::new(RootState {
            default_sink: path("/org/deepin/dde/Audio1/NoSuchSink"),
            sinks: Vec::new(),
            set_default: Vec::new(),
        }));
        let conn = bus.connect().await;
        conn.object_server()
            .at(DDE25_ROOT, Root25 { state })
            .await
            .unwrap();
        conn.object_server()
            .at(
                DDE25_ROOT,
                Probe25 {
                    sink: path("/org/deepin/dde/Audio1/NoSuchSink"),
                },
            )
            .await
            .unwrap();
        crate::test_support::claim_name(&conn, DDE25_AUDIO).await;

        let audio = DdeAudio::with_connection(&conn).await.unwrap();
        assert!(
            audio.service_exists().await,
            "DefaultSink is still readable"
        );
        let err = audio.get_volume().await.expect_err("sink object is absent");
        assert!(
            format!("{err}").contains("DdeAudio(Volume)"),
            "unexpected error: {err}"
        );
        match audio.health().await {
            ComponentHealth::Degraded(message) => {
                assert!(message.contains(DDE25_AUDIO), "got: {message}");
                assert!(message.contains("sink state unreadable"), "got: {message}");
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_object_default_sink_reports_decode_error() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        conn.object_server()
            .at(DDE25_ROOT, BadTypeRoot25)
            .await
            .unwrap();
        // 探测接口返回合法路径，命中后 root proxy 才读到字符串类型。
        conn.object_server()
            .at(
                DDE25_ROOT,
                Probe25 {
                    sink: path("/org/deepin/dde/Audio1/Sink0"),
                },
            )
            .await
            .unwrap();
        crate::test_support::claim_name(&conn, DDE25_AUDIO).await;

        let audio = DdeAudio::with_connection(&conn)
            .await
            .expect("probe only requires a readable property");
        let err = audio
            .get_volume()
            .await
            .expect_err("string is not an object path");
        assert!(
            format!("{err}").contains("sink path decode"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn absent_service_is_reported_as_backend_unavailable() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        let err = DdeAudio::with_connection(&conn)
            .await
            .expect_err("no audio service on empty bus");
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "unexpected error: {err:?}"
        );
        assert!(
            format!("{err}").contains("org.deepin.dde.Audio1"),
            "error must name the probes: {err}"
        );
    }

    #[tokio::test]
    async fn stale_instance_reports_missing_service_and_unreadable_state() {
        let bus = TestBus::start().await;
        let conn = bus.connect().await;
        // 直接构造：模拟装配成功后服务从总线上消失（或从未提供）。
        let audio = DdeAudio {
            conn,
            variant: AudioServiceVariant::Dde20,
            root_path: path(DDE20_ROOT),
        };
        assert!(!audio.service_exists().await);
        assert_eq!(
            audio.channel_report(),
            format!("{DDE20_AUDIO} @ {DDE20_ROOT} (DDE20-compatible)")
        );
        let err = audio.set_mute(false).await.expect_err("no service to call");
        assert!(
            format!("{err}").contains("DdeAudio(get DefaultSink)"),
            "unexpected error: {err}"
        );
    }
}
