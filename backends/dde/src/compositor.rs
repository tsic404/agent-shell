//! DDE 合成器形态检测：Treeland vs X11（C-031 / C-035）。
//!
//! DDE Wayland 仅选择 Treeland 通道；`deepin-kwin Wayland` 不属于 DDE 支持通道。
//! 会话类型由显示端点独立判定（`WAYLAND_DISPLAY`/`WAYLAND_SOCKET` 存在即
//! Wayland，即使同时存在 XWayland 的 `DISPLAY`）；X11 会话走 EWMH + dde-api D-Bus。

use agent_shell_core::error::AgentShellError;
use agent_shell_displayserver_wayland::WaylandDisplayServer;

/// deepin-kwin 公布的 KWin 私有窗口管理协议接口名（不再作为 DDE 支持通道，
/// 仅保留常量供测试断言「不得选中」）。
pub const ORG_KDE_WINDOW_MANAGEMENT: &str = "org_kde_plasma_window_management";
/// Treeland 外部窗口管理协议接口名。
pub const TREELAND_FOREIGN_TOPLEVEL: &str = "treeland_foreign_toplevel_manager_v1";
/// Treeland 桌面状态协议接口名。
pub const TREELAND_WINDOW_MANAGEMENT: &str = "treeland_window_management_v1";

/// DDE 合成器形态（§10.4 复合装配的分支键）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositorKind {
    /// Treeland（DDE v25 Wayland 唯一支持通道，treeland_* 私有协议）。
    Treeland,
    /// X11 会话（EWMH/ICCCM 基础通道）。
    X11,
}

impl CompositorKind {
    /// doctor 展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Treeland => "Treeland (Wayland)",
            Self::X11 => "X11",
        }
    }
}

/// 纯函数版形态判定：给定 registry 中已公布的接口集合与是否为 Wayland
/// 连接，返回合成器形态；无法判定时返回 `None`。注入式设计使检测逻辑
/// 可离线单测。
///
/// `org_kde_plasma_window_management` 不再命中任何 DDE 通道（C-035：
/// deepin-kwin Wayland 不属于 DDE 支持通道）；只认 treeland_* 私有协议。
pub fn classify(wl_connected: bool, interfaces: &[&str]) -> Option<CompositorKind> {
    if !wl_connected {
        // 非 Wayland：有 X11 形态由调用方按 DISPLAY 判定，这里只认显式传入。
        return None;
    }
    if interfaces.contains(&TREELAND_FOREIGN_TOPLEVEL)
        || interfaces.contains(&TREELAND_WINDOW_MANAGEMENT)
    {
        return Some(CompositorKind::Treeland);
    }
    None
}

/// 连接真实显示环境并检测合成器形态。
///
/// 会话类型由显示端点独立判定（C-030）：存在 `WAYLAND_DISPLAY`/`WAYLAND_SOCKET`
/// 即 Wayland 会话，只探测 Wayland registry 分类，不因 XWayland 的 `DISPLAY`
/// 回退到 X11。非 Wayland 且 `DISPLAY` 存在 → X11。两者皆缺 → `None`。
pub async fn detect_compositor() -> Option<CompositorKind> {
    if crate::assemble::SessionType::from_env() == crate::assemble::SessionType::Wayland {
        // 同步 wayland-client 调用包进阻塞安全上下文（连接含 roundtrip IO）。
        let wl = tokio::task::spawn_blocking(WaylandDisplayServer::connect);
        let server = match wl.await {
            Ok(Ok(server)) => server,
            // 连接失败 = Wayland 会话不可达，属正常探测路径而非 X11 回退。
            Ok(Err(AgentShellError::BackendUnavailable(_))) | Err(_) => return None,
            Ok(Err(e)) => {
                tracing::debug!("dde compositor: wayland probe failed unexpectedly: {e}");
                return None;
            }
        };
        let globals: Vec<String> = server
            .globals()
            .contents()
            .clone_list()
            .iter()
            .map(|g| g.interface.clone())
            .collect();
        let interfaces: Vec<&str> = globals.iter().map(String::as_str).collect();
        return classify(true, &interfaces);
    }
    if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
        return Some(CompositorKind::X11);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{EnvGuard, ENV_LOCK};

    #[test]
    fn treeland_protocols_select_treeland_and_other_protocols_do_not() {
        // C-035：DDE Wayland 仅选择 Treeland；deepin-kwin Wayland 不在支持面。
        let kwin_only = vec![ORG_KDE_WINDOW_MANAGEMENT];
        assert_eq!(classify(true, &kwin_only), None);

        let foreign = vec![TREELAND_FOREIGN_TOPLEVEL];
        assert_eq!(classify(true, &foreign), Some(CompositorKind::Treeland));

        let both = vec![ORG_KDE_WINDOW_MANAGEMENT, TREELAND_FOREIGN_TOPLEVEL];
        assert_eq!(classify(true, &both), Some(CompositorKind::Treeland));

        let wm_variant = vec![TREELAND_WINDOW_MANAGEMENT];
        assert_eq!(classify(true, &wm_variant), Some(CompositorKind::Treeland));
    }

    #[test]
    fn no_detected_compositor_is_none() {
        assert_eq!(classify(false, &[ORG_KDE_WINDOW_MANAGEMENT]), None);
        assert_eq!(classify(false, &[TREELAND_FOREIGN_TOPLEVEL]), None);
        assert_eq!(classify(true, &[]), None);
    }

    #[test]
    fn labels_are_stable() {
        assert_eq!(CompositorKind::Treeland.label(), "Treeland (Wayland)");
        assert_eq!(CompositorKind::X11.label(), "X11");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wayland_session_with_xwayland_display_never_falls_back_to_x11() {
        // C-035：DDE Wayland 只走 Treeland；不可达时返回 None，不回退 X11。
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            ("WAYLAND_DISPLAY", Some("wayland-does-not-exist")),
            ("WAYLAND_SOCKET", None),
            ("DISPLAY", Some(":0")),
        ]);
        assert_eq!(detect_compositor().await, None);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn native_x11_session_detects_x11_and_missing_display_is_none() {
        let _guard = ENV_LOCK.lock().unwrap();
        {
            let _env = EnvGuard::set(&[
                ("WAYLAND_DISPLAY", None),
                ("WAYLAND_SOCKET", None),
                ("DISPLAY", Some(":0")),
            ]);
            assert_eq!(detect_compositor().await, Some(CompositorKind::X11));
        }
        let _env = EnvGuard::set(&[
            ("WAYLAND_DISPLAY", None),
            ("WAYLAND_SOCKET", None),
            ("DISPLAY", None),
        ]);
        assert_eq!(detect_compositor().await, None);
    }
}
