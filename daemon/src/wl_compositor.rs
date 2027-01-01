//! wlr 系会话（Hyprland / Sway / 通用 wlroots）的通道选择与共享窗口通道包装
//! （C-031 / C-035 / C-036）。
//!
//! 专用 IPC 未编入或连接不可达时回退到 `zwlr_foreign_toplevel_manager_v1`
//! 共享窗口通道；通用 wlroots 会话只走该通道。包装保留会话命名身份，并把
//! 「实际通道 + 切换原因」写入 doctor 行，避免后端名掩盖真实能力来源。

use agent_shell_compositor_wlr_wayland::{
    WlrWaylandCompositor, SHARED_WINDOW_FEATURE, SHARED_WINDOW_INTERFACE,
};
use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
    WindowListProjection,
};
use agent_shell_core::error::Result;
use agent_shell_core::event::EventStream;
use agent_shell_core::types::{
    DesktopEnvironment, MonitorInfo, Rect, WindowId, WindowInfo, WorkspaceId, WorkspaceInfo,
};

/// wlr 系会话分支（与 C-030 检测结果一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WlSessionKind {
    Hyprland,
    Sway,
    Wlroots,
}

impl WlSessionKind {
    /// 专用 IPC 特性名；通用 wlroots 无专用 IPC。
    fn ipc_feature(self) -> Option<&'static str> {
        match self {
            Self::Hyprland => Some(agent_shell_compositor_hyprland::IPC_FEATURE),
            Self::Sway => Some(agent_shell_compositor_sway::IPC_FEATURE),
            Self::Wlroots => None,
        }
    }

    /// 共享窗口通道回退后保留的命名身份（C-035）。
    fn identity(self) -> &'static str {
        match self {
            Self::Hyprland => "hyprland-compositor",
            Self::Sway => "sway-compositor",
            Self::Wlroots => "wlr-wayland-compositor",
        }
    }

    pub(crate) fn de_type(self) -> DesktopEnvironment {
        match self {
            Self::Hyprland => DesktopEnvironment::Hyprland,
            Self::Sway => DesktopEnvironment::Sway,
            Self::Wlroots => DesktopEnvironment::WLRWayland,
        }
    }
}

/// 编译期特性开关决定的通道计划（纯决策，便于单测 C-032 组合）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WlChannelPlan {
    /// 专用 IPC 与共享通道都已编入：先试专用 IPC，失败回退共享通道。
    NativeThenShared,
    /// 仅专用 IPC 已编入：只走专用 IPC，失败报真实根因。
    NativeOnly,
    /// 仅共享窗口通道已编入（或专用 IPC 未编入）：回退共享通道并说明原因。
    SharedOnly { reason: String },
    /// 适用通道均未编入：按 C-032 报缺失特性与重建提示。
    MissingFeatures(Vec<&'static str>),
}

/// 依据会话种类与当前构建编入的特性决定装配计划（C-032）。
pub(crate) fn wl_channel_plan(
    kind: WlSessionKind,
    ipc_compiled: bool,
    shared_compiled: bool,
) -> WlChannelPlan {
    match (kind.ipc_feature(), ipc_compiled, shared_compiled) {
        (Some(_), true, true) => WlChannelPlan::NativeThenShared,
        (Some(_), true, false) => WlChannelPlan::NativeOnly,
        (Some(ipc), false, true) => WlChannelPlan::SharedOnly {
            reason: format!("backend feature '{ipc}' not compiled in; using shared window channel"),
        },
        (Some(ipc), false, false) => {
            WlChannelPlan::MissingFeatures(vec![ipc, SHARED_WINDOW_FEATURE])
        }
        (None, _, true) => WlChannelPlan::SharedOnly {
            reason: String::new(),
        },
        (None, _, false) => WlChannelPlan::MissingFeatures(vec![SHARED_WINDOW_FEATURE]),
    }
}

/// 缺失特性重建提示（C-032：错误文本必须点名特性与重建参数）。
pub(crate) fn missing_features_message(features: &[&'static str]) -> String {
    let quoted = features
        .iter()
        .map(|f| format!("'{f}'"))
        .collect::<Vec<_>>()
        .join(" and ");
    let flags = features.join(",");
    format!("backend feature {quoted} not compiled in; rebuild with --features {flags}")
}

/// 共享窗口通道合成器包装：底层为 wlroots 通用协议实现，对外保留会话身份。
pub(crate) struct SharedWindowCompositor {
    base: WlrWaylandCompositor,
    identity: &'static str,
    de_type: DesktopEnvironment,
    event_source: event::EventSource,
    doctor_lines: Vec<String>,
}

impl SharedWindowCompositor {
    pub(crate) fn new(
        base: WlrWaylandCompositor,
        kind: WlSessionKind,
        switch_reason: Option<&str>,
    ) -> Self {
        let mut doctor_lines = Vec::new();
        doctor_lines.push(format!(
            "✓ 窗口通道       : shared window channel ({SHARED_WINDOW_INTERFACE})"
        ));
        if let Some(reason) = switch_reason.filter(|r| !r.is_empty()) {
            doctor_lines.push(format!(
                "⚠ 专用 IPC       : unavailable ({reason}); switched to shared window channel"
            ));
        }
        doctor_lines.extend(base.doctor_lines());
        Self {
            identity: kind.identity(),
            de_type: kind.de_type(),
            event_source: match kind {
                WlSessionKind::Hyprland => event::EventSource::Hyprland,
                WlSessionKind::Sway => event::EventSource::Sway,
                WlSessionKind::Wlroots => event::EventSource::WlrWayland,
            },
            doctor_lines,
            base,
        }
    }

    pub(crate) fn event_source(&self) -> event::EventSource {
        self.event_source.clone()
    }

    pub(crate) fn de_type(&self) -> DesktopEnvironment {
        self.de_type
    }

    pub(crate) fn doctor_lines(&self) -> Vec<String> {
        self.doctor_lines.clone()
    }
}

#[async_trait::async_trait]
impl DesktopComponent for SharedWindowCompositor {
    fn name(&self) -> &'static str {
        self.identity
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        self.base.is_available()
    }

    async fn health(&self) -> ComponentHealth {
        self.base.health().await
    }
}

#[async_trait::async_trait]
impl CompositorComponent for SharedWindowCompositor {
    fn capabilities(&self) -> BackendCapabilities {
        self.base.capabilities()
    }

    fn window_list_projection(&self) -> WindowListProjection {
        self.base.window_list_projection()
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        self.base.list_windows().await
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        self.base.get_active_window().await
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        self.base.focus_window(id).await
    }

    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        self.base.move_window(id, x, y).await
    }

    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        self.base.resize_window(id, w, h).await
    }

    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        self.base.minimize_window(id).await
    }

    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        self.base.unminimize_window(id).await
    }

    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        self.base.maximize_window(id).await
    }

    async fn close_window(&self, id: &WindowId) -> Result<()> {
        self.base.close_window(id).await
    }

    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        self.base.set_window_geometry(id, geo).await
    }

    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        self.base.get_window_info(id).await
    }

    async fn window_presence(&self, id: &WindowId) -> Result<Option<bool>> {
        self.base.window_presence(id).await
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.base.list_workspaces().await
    }

    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        self.base.activate_workspace(id).await
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        self.base.move_window_to_workspace(wid, ws).await
    }

    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        self.base.list_monitors().await
    }

    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        self.base.subscribe().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_plan_reports_missing_wlroots_feature_with_rebuild_hint() {
        let plan = wl_channel_plan(WlSessionKind::Wlroots, true, false);
        let WlChannelPlan::MissingFeatures(features) = plan else {
            panic!("expected missing feature plan, got {plan:?}");
        };
        assert_eq!(features, vec!["shared-window"]);
        let message = missing_features_message(&features);
        assert!(message.contains("'shared-window'"), "{message}");
        assert!(message.contains("--features shared-window"), "{message}");
    }

    #[test]
    fn named_session_with_own_ipc_and_shared_compiled_out_reports_both_features() {
        for (kind, ipc_feature) in [
            (WlSessionKind::Hyprland, "hyprland-ipc"),
            (WlSessionKind::Sway, "sway-ipc"),
        ] {
            let plan = wl_channel_plan(kind, false, false);
            let WlChannelPlan::MissingFeatures(features) = plan else {
                panic!("{kind:?}: expected missing feature plan, got {plan:?}");
            };
            assert_eq!(features, vec![ipc_feature, "shared-window"]);
            let message = missing_features_message(&features);
            assert!(message.contains(&format!("'{ipc_feature}'")), "{message}");
            assert!(message.contains("'shared-window'"), "{message}");
            assert!(
                message.contains(&format!("--features {ipc_feature},shared-window")),
                "{message}"
            );
        }
    }

    #[test]
    fn named_session_without_own_ipc_falls_back_to_shared_channel() {
        let WlChannelPlan::SharedOnly { reason } =
            wl_channel_plan(WlSessionKind::Hyprland, false, true)
        else {
            panic!("expected shared-only plan");
        };
        assert!(reason.contains("hyprland-ipc"), "{reason}");
        let WlChannelPlan::SharedOnly { reason } =
            wl_channel_plan(WlSessionKind::Sway, false, true)
        else {
            panic!("expected shared-only plan");
        };
        assert!(reason.contains("sway-ipc"), "{reason}");
    }

    #[test]
    fn generic_wlroots_session_uses_shared_channel_only() {
        assert!(matches!(
            wl_channel_plan(WlSessionKind::Wlroots, true, true),
            WlChannelPlan::SharedOnly { .. }
        ));
    }
}
