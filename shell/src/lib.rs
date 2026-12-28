//! agent-shell 顶层：[`AgentShell`] 结构与 [`detect_and_assemble`](AgentShell::detect_and_assemble)
//! 装配入口（设计文档 §4.1–4.3）。
//!
//! `AgentShell::detect_and_assemble()` 检测桌面环境 → 选定 backend → 调用
//! 对应 backend 的 `assemble()` 返回 [`ComponentRegistry`]。
//!
//! SSH 场景（无 `WAYLAND_DISPLAY` / `DISPLAY`）检测为 Tty，返回仅含系统服务的
//! 组件注册表（§23.2 SSH 场景仅系统服务可用）。

use agent_shell_core::de_detection::detect_desktop_environment;
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::event::EventHub;
use agent_shell_core::registry::{BackendKind, ComponentRegistry};
use agent_shell_core::types::DesktopEnvironment;

/// 顶层 AgentShell 结构（§4.1）。
///
/// 持有事件枢纽、当前 backend 类型和公共组件装配结果。
pub struct AgentShell {
    /// 事件枢纽（所有组件事件归一化）。
    pub event_hub: EventHub,
    /// 当前 backend（桌面环境）。
    pub backend: BackendKind,
    /// 公共组件装配结果。
    pub components: ComponentRegistry,
}

impl AgentShell {
    /// 检测环境 → 选定 backend → 装配组件（§4.2 装配流程）。
    ///
    /// 流程：
    /// 1. 检测环境：`XDG_SESSION_TYPE` × `XDG_CURRENT_DESKTOP` → `DesktopEnvironment`
    /// 2. 选定 backend——决定公共组件实例的组合
    /// 3. 按 backend 装配清单初始化公共组件（由各 backend 的 `assemble()` 完成）
    /// 4. 返回 `AgentShell`
    pub async fn detect_and_assemble() -> Result<Self> {
        let de = detect_desktop_environment();
        let event_hub = EventHub::new();
        let components = assemble_for(de).await?;
        let backend = BackendKind::from(de);
        Ok(Self {
            event_hub,
            backend,
            components,
        })
    }
}

/// 按检测到的桌面环境分发到对应 backend 的 `assemble()`（§4.3 match 骨架）。
///
/// 未编译对应 backend feature 时返回 `UnsupportedDE`（D2 编译期 features）。
async fn assemble_for(de: DesktopEnvironment) -> Result<ComponentRegistry> {
    match de {
        #[cfg(feature = "kde")]
        DesktopEnvironment::KDE => {
            let backend = agent_shell_backend_kde::KdeBackend::new(
                agent_shell_backend_kde::SessionType::from_env(),
            );
            backend.assemble().await
        }
        #[cfg(not(feature = "kde"))]
        DesktopEnvironment::KDE => Err(unsupported("kde")),

        #[cfg(any(feature = "dde-x11", feature = "dde-treeland"))]
        DesktopEnvironment::DDE => {
            let backend = agent_shell_backend_dde::DdeBackend::new(
                agent_shell_backend_dde::SessionType::from_env(),
            );
            backend.assemble().await
        }
        #[cfg(not(any(feature = "dde-x11", feature = "dde-treeland")))]
        DesktopEnvironment::DDE => Err(AgentShellError::UnsupportedDE(
            "backend features 'dde-x11' and 'dde-treeland' not compiled in; \
             rebuild with --features dde-x11,dde-treeland"
                .to_string(),
        )),

        #[cfg(feature = "gnome")]
        DesktopEnvironment::GNOME => {
            let backend = agent_shell_backend_gnome::GnomeBackend::new(
                agent_shell_backend_gnome::SessionType::from_env(),
            );
            backend.assemble().await
        }
        #[cfg(not(feature = "gnome"))]
        DesktopEnvironment::GNOME => Err(unsupported("gnome")),

        #[cfg(feature = "hyprland")]
        DesktopEnvironment::Hyprland => {
            let backend = agent_shell_backend_hyprland::HyprlandBackend::new();
            backend.assemble().await
        }
        #[cfg(not(feature = "hyprland"))]
        DesktopEnvironment::Hyprland => Err(unsupported("hyprland")),

        #[cfg(feature = "sway")]
        DesktopEnvironment::Sway => {
            let backend = agent_shell_backend_sway::SwayBackend::new();
            backend.assemble().await
        }
        #[cfg(not(feature = "sway"))]
        DesktopEnvironment::Sway => Err(unsupported("sway")),

        DesktopEnvironment::X11Generic => {
            let backend = agent_shell_backend_generic::X11Backend::new();
            backend.assemble().await
        }
        DesktopEnvironment::WLRWayland => {
            let backend = agent_shell_backend_generic::WlrWaylandBackend::new();
            backend.assemble().await
        }
        DesktopEnvironment::Tty => {
            let backend = agent_shell_backend_tty::TtyBackend::new();
            backend.assemble().await
        }
        _ => Err(AgentShellError::UnsupportedDE(format!("{de:?}"))),
    }
}

#[allow(dead_code)]
fn unsupported(feature: &str) -> AgentShellError {
    AgentShellError::UnsupportedDE(format!(
        "backend feature '{feature}' not compiled in; rebuild with --features {feature}"
    ))
}

#[cfg(test)]
mod tests {

    /// TTY 装配在无显示服务器时应返回仅含系统服务的注册表。
    /// 本测试在 CI 无 DBus/Systemd 环境下 init_system/session_manager 可能为 None，
    /// 但 assemble 本身不报错——验证降级语义而非依赖具体服务。
    #[tokio::test]
    async fn tty_assemble_does_not_panic() {
        // 不依赖具体环境——TTY backend 即使无 systemd/logind 也应返回 Ok。
        let reg = agent_shell_backend_tty::TtyBackend::new()
            .assemble()
            .await
            .expect("TTY assemble must not error");
        assert!(reg.compositor.is_none());
        assert!(reg.audio.is_none());
        assert!(reg.input.is_none());
        assert!(reg.capture.is_none());
        assert!(reg.a11y.is_none());
        assert!(reg.clipboard.is_none());
        assert!(reg.power.is_none());
        assert!(reg.notification.is_none());
        assert!(reg.appearance.is_none());
        assert!(reg.launcher.is_none());
    }

    use super::*;
    use std::ffi::OsString;
    use std::io::Read as _;
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;

    use agent_shell_core::registry::BackendKind;
    use agent_shell_core::types::DesktopEnvironment;

    /// env 切换串行化：装配器会读进程环境，并行用例不得互相看到半切换状态。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const ENV_KEYS: &[&str] = &[
        "DBUS_SESSION_BUS_ADDRESS",
        "DBUS_SYSTEM_BUS_ADDRESS",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_RUNTIME_DIR",
        "SWAYSOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "AT_SPI_BUS_ADDRESS",
        "KDE_FULL_SESSION",
        "GNOME_DESKTOP_SESSION_ID",
        "SSH_CONNECTION",
    ];

    struct EnvSandbox {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvSandbox {
        fn clean() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let saved: Vec<(&'static str, Option<OsString>)> =
                ENV_KEYS.iter().map(|k| (*k, std::env::var_os(k))).collect();
            for key in ENV_KEYS {
                std::env::remove_var(key);
            }
            Self { _lock: lock, saved }
        }

        fn point_at(&self, bus_addr: &str) {
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus_addr);
            std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", bus_addr);
        }
    }

    impl Drop for EnvSandbox {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// 私有 session bus（不依赖测试机的真实总线）。
    struct TestBus {
        addr: String,
        child: Child,
    }

    impl TestBus {
        fn start() -> Option<Self> {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut stdout = child.stdout.take()?;
            let mut bytes = Vec::new();
            let mut byte = [0u8; 1];
            while let Ok(1) = stdout.read(&mut byte) {
                if byte[0] == b'\n' {
                    break;
                }
                bytes.push(byte[0]);
            }
            let addr = String::from_utf8(bytes).ok()?.trim().to_string();
            if !addr.starts_with("unix:") {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Some(Self { addr, child })
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[tokio::test]
    async fn every_compiled_backend_assembles_with_a_private_session_bus() {
        let env = EnvSandbox::clean();
        let Some(bus) = TestBus::start() else {
            eprintln!("SKIP: dbus-daemon unavailable; private session bus not started");
            return;
        };
        env.point_at(&bus.addr);

        // 无合成器 / 无 systemd / 无 logind：各后端仍必须完成装配而非报错。
        // 后端 crate 由特性开关编入；`--no-default-features` 下只断言仍编译的
        // 后端（与用例名「every compiled backend」一致）。
        let compiled = [
            (cfg!(feature = "kde"), DesktopEnvironment::KDE),
            (
                cfg!(any(feature = "dde-x11", feature = "dde-treeland")),
                DesktopEnvironment::DDE,
            ),
            (cfg!(feature = "gnome"), DesktopEnvironment::GNOME),
            (cfg!(feature = "hyprland"), DesktopEnvironment::Hyprland),
            (cfg!(feature = "sway"), DesktopEnvironment::Sway),
            (true, DesktopEnvironment::X11Generic),
            (true, DesktopEnvironment::WLRWayland),
            (true, DesktopEnvironment::Tty),
        ];
        for (enabled, de) in compiled {
            if !enabled {
                continue;
            }
            let registry = assemble_for(de)
                .await
                .unwrap_or_else(|e| panic!("{de:?} assemble failed: {e}"));
            assert!(
                registry.compositor.is_none(),
                "{de:?}: no display server, compositor slot must be empty"
            );
            assert!(registry.display_layout.is_none(), "{de:?}");
            // systemd/logind 组件由总线可达性决定是否实例化，不在此断言；
            // 本用例只钉住「无显示服务器时合成器必为空」与剪贴板装配。
            if de == DesktopEnvironment::Tty {
                assert!(registry.clipboard.is_none(), "TTY has no clipboard");
                assert!(registry.audio.is_none());
                assert!(registry.notification.is_none());
            } else {
                assert!(
                    registry.clipboard.is_some(),
                    "{de:?}: clipboard is always assembled for desktop backends"
                );
            }
        }
    }

    #[tokio::test]
    async fn detect_and_assemble_selects_backend_from_xdg_current_desktop() {
        // KDE 后端由 `kde` 特性编入；`--no-default-features` 下该后端不在
        // 二进制里，本用例的前提不成立（默认特性的 CI 腿仍完整执行）。
        if !cfg!(feature = "kde") {
            return;
        }
        let env = EnvSandbox::clean();
        let Some(bus) = TestBus::start() else {
            eprintln!("SKIP: dbus-daemon unavailable; private session bus not started");
            return;
        };
        env.point_at(&bus.addr);
        std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");

        let shell = AgentShell::detect_and_assemble()
            .await
            .expect("KDE assembly must succeed on a private bus");
        assert_eq!(shell.backend, BackendKind::Kde);
        assert!(
            shell.components.clipboard.is_some(),
            "KDE backend always assembles a clipboard component"
        );
        assert!(shell.components.compositor.is_none());
    }

    #[tokio::test]
    async fn assemble_for_budgie_and_xfce_reports_unsupported_de() {
        let _env = EnvSandbox::clean();
        for de in [DesktopEnvironment::Budgie, DesktopEnvironment::XFCE] {
            let err = assemble_for(de).await.unwrap_err();
            let AgentShellError::UnsupportedDE(msg) = &err else {
                panic!("expected UnsupportedDE for {de:?}, got {err:?}");
            };
            assert!(msg.contains(&format!("{de:?}")), "got {msg}");
        }
    }

    #[test]
    fn unsupported_message_names_the_feature_and_rebuild_flag() {
        let msg = unsupported("kde").to_string();
        assert!(msg.contains("'kde'"), "got {msg}");
        assert!(msg.contains("--features kde"), "got {msg}");
    }

    #[cfg(not(any(feature = "dde-x11", feature = "dde-treeland")))]
    #[tokio::test]
    async fn dde_without_channel_features_reports_missing_features_and_rebuild_hint() {
        let _env = EnvSandbox::clean();
        let err = assemble_for(DesktopEnvironment::DDE)
            .await
            .expect_err("DDE channels are compiled out");
        let AgentShellError::UnsupportedDE(msg) = &err else {
            panic!("expected UnsupportedDE, got {err:?}");
        };
        assert!(msg.contains("'dde-x11'"), "got {msg}");
        assert!(msg.contains("'dde-treeland'"), "got {msg}");
        assert!(msg.contains("--features dde-x11,dde-treeland"), "got {msg}");
    }
}
