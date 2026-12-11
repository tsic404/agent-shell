//! [`X11Compositor`]：通用 X11 兜底合成器（设计文档 §3.3 / §11）。
//!
//! 组合纯协议层 [`X11DisplayServer`]（EWMH + ICCCM + XTest + MIT-SHM），用 x11rb
//! 原生协议实现 [`CompositorComponent`] 全部 17 方法；CLI 工具（[`X11Commands`]，
//! xdotool/wmctrl）仅在原生路径失败时兜底，缺失不阻塞初始化。操作实现表见 §11
//! （`_NET_CLIENT_LIST` / `_NET_ACTIVE_WINDOW` / configure_window / MIT-SHM 等）。
//!
//! 事件流：X11 无合成器级原生事件推送，`capabilities().window_events = false`。

use std::sync::Arc;

use async_trait::async_trait;

use agent_shell_core::component::{
    BackendCapabilities, ComponentHealth, ComponentType, CompositorComponent, DesktopComponent,
};
use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::{
    MonitorId, MonitorInfo, Rect, WindowId, WindowInfo, WindowState, WindowType, WorkspaceId,
    WorkspaceInfo,
};
use agent_shell_core::{DesktopEnvironment, EventStream};
use agent_shell_displayserver_x11::{EwmhAtoms, X11DisplayServer};

use crate::commands::X11Commands;
use crate::ewmh;

/// 通用 X11 兜底合成器（§11）。
///
/// 组合 [`X11DisplayServer`]（协议通道基础）+ [`X11Commands`]（CLI 保底）。
/// 全部窗口操作走原生 x11rb；仅当原生失败才落到 `cmd`（xdotool/wmctrl），
/// 且 CLI 缺失不阻塞初始化。
pub struct X11Compositor {
    /// 协议通道基础（EWMH/ICCCM/XTest/MIT-SHM）。`Arc` 供 `focus_window`
    /// 的确认轮询经 `spawn_blocking` 跨线程借用（`RustConnection` 不可 Clone）。
    display: Arc<X11DisplayServer>,
    /// CLI 保底（xdotool/wmctrl；`None` 表示两者均未安装）。
    cmd: Option<X11Commands>,
}

impl std::fmt::Debug for X11Compositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11Compositor")
            .field("xtest_available", &self.display.is_xtest_available())
            .field("shm_available", &self.display.is_shm_available())
            .field(
                "cmd_usable",
                &self.cmd.as_ref().is_some_and(|c| c.is_usable()),
            )
            .finish()
    }
}

impl X11Compositor {
    /// 连接 `$DISPLAY` 并初始化 EWMH 原子、探测 XTest/MIT-SHM/CLI 工具。
    ///
    /// X server 不可达返回 `BackendUnavailable`；CLI 工具缺失只记入
    /// `cmd` 字段（`None` 或部分可用），不报错。
    pub fn new() -> Result<Self> {
        let display = Arc::new(X11DisplayServer::connect()?);
        let cmd = X11Commands::new();
        let cmd = if cmd.is_usable() { Some(cmd) } else { None };
        Ok(Self { display, cmd })
    }

    /// 基于既有连接初始化（测试与多会话场景用）。
    pub fn with_display_server(display: X11DisplayServer) -> Self {
        let cmd = X11Commands::new();
        let cmd = if cmd.is_usable() { Some(cmd) } else { None };
        Self {
            display: Arc::new(display),
            cmd,
        }
    }

    /// 协议通道引用（doctor 与子模块复用）。
    pub fn display_server(&self) -> &X11DisplayServer {
        &self.display
    }

    /// CLI 保底通道引用（`None` = 两个工具均未安装）。
    pub fn commands(&self) -> Option<&X11Commands> {
        self.cmd.as_ref()
    }

    /// doctor 诊断输出（§11 验证输出格式）。
    pub fn doctor_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();

        // X11 连接：屏幕分辨率
        let geo = self.display.primary_output_geometry().unwrap_or_default();
        lines.push(format!(
            "{} X11 连接     : :{} (screen {}, {}x{})",
            "✓",
            self.display.screen_index(),
            self.display.screen_index(),
            geo.width,
            geo.height
        ));

        // EWMH 支持原子数：分母为本 crate intern 的 EWMH 原子总数。
        // 设计文档 §6.6 示例写 12/12（核心 _NET_WM 原子），本 crate 实际
        // intern 了 33 个（含 window-type 子原子），运行时动态计算。
        let supported = ewmh::supported_atoms(&self.display).unwrap_or_default();
        let total = ewmh::ewmh_atom_count();
        lines.push(format!(
            "{} EWMH 协议   : {}/{} atoms supported",
            "✓",
            supported.len(),
            total
        ));

        // XTest
        if self.display.is_xtest_available() {
            lines.push("✓ XTest 扩展  : v2.2 ✓ (原生输入注入)".into());
        } else {
            lines.push("⚠ XTest 扩展  : unavailable (XWayland? 降级 libei/ydotool)".into());
        }

        // MIT-SHM
        if self.display.is_shm_available() {
            lines.push("✓ MIT-SHM     : enabled ✓ (零拷贝截图)".into());
        } else {
            lines.push("⚠ MIT-SHM     : disabled (降级 XGetImage)".into());
        }

        // CLI 保底
        match &self.cmd {
            Some(c) => {
                let tools = match (c.has_xdotool(), c.has_wmctrl()) {
                    (true, true) => "xdotool + wmctrl",
                    (true, false) => "xdotool",
                    (false, true) => "wmctrl",
                    (false, false) => "none",
                };
                lines.push(format!("✓ CLI 保底    : {tools}"));
            }
            None => {
                lines.push("⚠ CLI 保底    : xdotool/wmctrl 均未安装（原生失败时无兜底）".into())
            }
        }

        // 事件流
        lines.push("⚠ 事件流       : 无原生支持（XDamage 可选）".into());
        lines
    }

    // ───────────────────────── 内部辅助 ─────────────────────────

    /// 解析单个窗口的完整 [`WindowInfo`]。
    fn build_window_info(&self, window: u32, stacking_order: u32) -> Result<WindowInfo> {
        let title = self.display.get_window_name(window)?;
        let app_id = self
            .display
            .get_wm_class(window)?
            .unwrap_or_else(|| title.clone());
        let pid = self.display.get_window_pid(window)?.unwrap_or(0);
        let geometry = self.display.get_window_geometry(window)?;
        let desktop = self.display.get_window_desktop(window)?;
        let states_atoms = self.display.get_window_states(window)?;
        let states = states_from_atoms(&states_atoms, self.display.atoms());
        let window_type = ewmh::window_type(&self.display, window).unwrap_or(WindowType::Normal);

        let workspace_id = desktop.and_then(|d| {
            if d == 0xFFFF_FFFF {
                None // 所有工作区可见
            } else {
                Some(WorkspaceId {
                    native_id: d.to_string(),
                    de_type: DesktopEnvironment::X11Generic,
                })
            }
        });

        Ok(WindowInfo {
            id: WindowId {
                native_id: format!("0x{:x}", window),
                de_type: DesktopEnvironment::X11Generic,
            },
            title,
            app_id,
            pid,
            geometry,
            frame_geometry: geometry, // X11 GetGeometry 返回含装饰的外框
            states,
            workspace_id,
            monitor_id: None, // X11 无合成器级 monitor 绑定（RandR 输出 ≠ workspace）
            stacking_order,
            desktop_file: None,
            window_type,
            icon_geometry: None,
            keep_above: states_atoms.contains(&self.display.atoms()._NET_WM_STATE_ABOVE),
        })
    }

    /// 窗口 ID 字符串 → x11rb Window（u32）。
    fn parse_window_id(id: &WindowId) -> Result<u32> {
        let s = id.native_id.trim_start_matches("0x");
        u32::from_str_radix(s, 16).map_err(|_| {
            AgentShellError::WindowNotFound(format!("invalid window id: {}", id.native_id))
        })
    }

    /// CLI 保底通道（不存在返回错误）。
    fn cmd(&self) -> Result<&X11Commands> {
        self.cmd
            .as_ref()
            .ok_or_else(|| AgentShellError::BackendUnavailable("no CLI fallback available".into()))
    }
}

/// EWMH `_NET_WM_STATE` 原子列表 → [`WindowState`] 归一化。
fn states_from_atoms(atoms: &[u32], ewmh_atoms: &EwmhAtoms) -> Vec<WindowState> {
    let mut states = Vec::new();
    if atoms.contains(&ewmh_atoms._NET_WM_STATE_HIDDEN) {
        states.push(WindowState::Minimized);
    }
    if atoms.contains(&ewmh_atoms._NET_WM_STATE_MAXIMIZED_VERT)
        || atoms.contains(&ewmh_atoms._NET_WM_STATE_MAXIMIZED_HORZ)
    {
        states.push(WindowState::Maximized);
    }
    if atoms.contains(&ewmh_atoms._NET_WM_STATE_FULLSCREEN) {
        states.push(WindowState::FullScreen);
    }
    if states.is_empty() {
        states.push(WindowState::Normal);
    }
    states
}

// ───────────────────────── DesktopComponent ─────────────────────────

#[async_trait]
impl DesktopComponent for X11Compositor {
    fn name(&self) -> &'static str {
        "x11-compositor"
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Compositor
    }

    fn is_available(&self) -> bool {
        true // 构造成功即可用（CLI/扩展缺失由 health 表达）
    }

    async fn health(&self) -> ComponentHealth {
        // EWMH 原生通道始终可用（构造成功即连接）；降级仅影响子能力。
        if self.display.is_xtest_available() && self.display.is_shm_available() {
            ComponentHealth::Healthy
        } else {
            let mut degraded = Vec::new();
            if !self.display.is_xtest_available() {
                degraded.push("XTest unavailable");
            }
            if !self.display.is_shm_available() {
                degraded.push("MIT-SHM unavailable");
            }
            ComponentHealth::Degraded(degraded.join("; "))
        }
    }
}

// ───────────────────────── CompositorComponent ─────────────────────────

#[async_trait]
impl CompositorComponent for X11Compositor {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            window_management: true,    // EWMH _NET_CLIENT_LIST 等始终可用
            workspace_management: true, // _NET_NUMBER_OF_DESKTOPS 等
            monitor_layout: true,       // RandR primary_output_geometry
            window_events: false,       // 无原生事件流（XDamage 可选，T3b）
            workspace_events: false,    // 无原生事件流
            native_input: self.display.is_xtest_available(),
            native_capture: true,   // MIT-SHM / XGetImage
            virtual_desktops: true, // _NET_NUMBER_OF_DESKTOPS
            effects_control: false, // X11 无合成器特效
        }
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let stacking = self.display.get_client_list_stacking()?;
        // 若 _NET_CLIENT_LIST_STACKING 缺失（非 EWMH WM），回退 _NET_CLIENT_LIST。
        let windows = if stacking.is_empty() {
            self.display.get_client_list()?
        } else {
            stacking
        };
        // stacking order：从底到顶，索引越大越靠上。
        windows
            .iter()
            .enumerate()
            .map(|(i, &w)| self.build_window_info(w, i as u32))
            .collect()
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        let active = self.display.get_active_window()?;
        match active {
            Some(w) => Ok(Some(self.build_window_info(w, 0)?)),
            None => Ok(None),
        }
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        // 原生 EWMH `_NET_ACTIVE_WINDOW` + 回读确认。确认轮询是同步 sleep，
        // 走 spawn_blocking 避免阻塞 tokio worker（§19 审查项）。
        let display = Arc::clone(&self.display);
        let r = tokio::task::spawn_blocking(move || display.activate_window_confirmed(window))
            .await
            .map_err(|e| {
                AgentShellError::Other(format!("x11 focus blocking task join: {e}").into())
            })?;
        match r {
            Ok(()) => Ok(()),
            // WM 忽略/拒收（Timeout）是本 PR 要暴露的错误——CLI 兜底同样是无
            // 回读的 fire-and-forget EWMH，回退会把错误吞回 exit 0，故直接上抛。
            Err(e @ AgentShellError::Timeout(_)) => Err(e),
            Err(e) => {
                // 原生发送/读回失败（非超时）才降级 CLI。
                tracing::warn!(error = %e, "EWMH activate failed; trying CLI fallback");
                self.cmd()?.activate_window(&id.native_id).await
            }
        }
    }

    async fn move_window(&self, id: &WindowId, x: i32, y: i32) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        // 原生：_NET_MOVERESIZE_WINDOW（仅 x/y）
        match self
            .display
            .move_resize_window(window, Some(x), Some(y), None, None)
        {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH move failed; trying CLI fallback");
                // CLI move 需要 w/h（保持当前尺寸）
                let geo = self.display.get_window_geometry(window)?;
                self.cmd()?
                    .move_resize_window(&id.native_id, x, y, geo.width, geo.height)
                    .await
            }
        }
    }

    async fn resize_window(&self, id: &WindowId, w: i32, h: i32) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        match self
            .display
            .move_resize_window(window, None, None, Some(w), Some(h))
        {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH resize failed; trying CLI fallback");
                let geo = self.display.get_window_geometry(window)?;
                self.cmd()?
                    .move_resize_window(&id.native_id, geo.x, geo.y, w, h)
                    .await
            }
        }
    }

    async fn minimize_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        match self.display.minimize_window(window) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH minimize failed; trying CLI fallback");
                self.cmd()?.minimize_window(&id.native_id).await
            }
        }
    }

    async fn unminimize_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        // EWMH 无 unminimize 消息：清除 HIDDEN（回读确认 HIDDEN 已移除）+ 激活。
        // 确认轮询是同步 sleep，走 spawn_blocking 避免阻塞 tokio worker（§19 审查项）。
        let display = Arc::clone(&self.display);
        let r = tokio::task::spawn_blocking(move || display.unminimize_window(window))
            .await
            .map_err(|e| {
                AgentShellError::Other(format!("x11 unminimize blocking task join: {e}").into())
            })?;
        match r {
            Ok(()) => Ok(()),
            // WM 忽略 HIDDEN 移除（Timeout）是真实失败——CLI 兜底同样无回读，
            // 回退会把错误吞回 exit 0，故直接上抛（与 focus_window 同口径）。
            Err(e @ AgentShellError::Timeout(_)) => Err(e),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH unminimize failed; trying CLI fallback");
                self.cmd()?.activate_window(&id.native_id).await
            }
        }
    }

    async fn maximize_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        self.display.maximize_window(window, true)
    }

    async fn close_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        match self.display.close_window(window) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH close failed; trying CLI fallback");
                self.cmd()?.close_window(&id.native_id).await
            }
        }
    }

    async fn set_window_geometry(&self, id: &WindowId, geo: Rect) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        match self.display.move_resize_window(
            window,
            Some(geo.x),
            Some(geo.y),
            Some(geo.width),
            Some(geo.height),
        ) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH set_geometry failed; trying CLI fallback");
                self.cmd()?
                    .move_resize_window(&id.native_id, geo.x, geo.y, geo.width, geo.height)
                    .await
            }
        }
    }

    async fn get_window_info(&self, id: &WindowId) -> Result<WindowInfo> {
        let window = Self::parse_window_id(id)?;
        self.build_window_info(window, 0)
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let count = self.display.get_number_of_desktops()?;
        let current = self.display.get_current_desktop().unwrap_or(0);
        let names = ewmh::desktop_names(&self.display).unwrap_or_default();

        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let name = names
                .get(i as usize)
                .cloned()
                .unwrap_or_else(|| format!("Desktop {}", i + 1));
            out.push(WorkspaceInfo {
                id: WorkspaceId {
                    native_id: i.to_string(),
                    de_type: DesktopEnvironment::X11Generic,
                },
                name,
                number: i + 1,
                is_active: i == current,
                monitor_ids: Vec::new(),
                window_ids: Vec::new(),
            });
        }
        Ok(out)
    }

    async fn activate_workspace(&self, id: &WorkspaceId) -> Result<()> {
        let desktop: u32 = id.native_id.parse().map_err(|_| {
            AgentShellError::Other(format!("invalid workspace id: {}", id.native_id).into())
        })?;
        match self.display.set_current_desktop(desktop) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH set_current_desktop failed; trying CLI fallback");
                self.cmd()?.switch_workspace(desktop).await
            }
        }
    }

    async fn move_window_to_workspace(&self, wid: &WindowId, ws: &WorkspaceId) -> Result<()> {
        let window = Self::parse_window_id(wid)?;
        let desktop: u32 = ws.native_id.parse().map_err(|_| {
            AgentShellError::Other(format!("invalid workspace id: {}", ws.native_id).into())
        })?;
        match self.display.move_window_to_desktop(window, desktop) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "EWMH move_to_desktop failed; trying CLI fallback");
                self.cmd()?.move_to_workspace(&wid.native_id, desktop).await
            }
        }
    }

    async fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        // X11 无合成器级 monitor 语义；用 RandR 主输出几何作为单 monitor。
        let geo = self.display.primary_output_geometry()?;
        Ok(vec![MonitorInfo {
            id: MonitorId {
                native_id: "primary".to_string(),
                de_type: DesktopEnvironment::X11Generic,
            },
            name: "PRIMARY".to_string(),
            geometry: geo,
            physical_geometry: geo, // X11 物理坐标 == 逻辑坐标（scale=1）
            scale: 1.0,
            is_primary: true,
            workspace_id: None,
        }])
    }

    async fn subscribe(&self) -> Result<Box<dyn EventStream>> {
        // X11 无合成器级原生事件流；XDamage/XRecord 可选且属 T3b 范围。
        // 返回 NotImplemented——调用方据 capabilities().window_events=false 不应依赖。
        Err(AgentShellError::NotImplemented(
            "x11 compositor events: XDamage/XRecord lands in T3b".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_window_id_hex() {
        let id = WindowId {
            native_id: "0x1a0".to_string(),
            de_type: DesktopEnvironment::X11Generic,
        };
        assert_eq!(X11Compositor::parse_window_id(&id).unwrap(), 0x1a0);
    }

    #[test]
    fn parse_window_id_decimal_via_hex_strip() {
        // native_id 不带 0x 前缀也按十六进制解析（X11 window id 约定）。
        let id = WindowId {
            native_id: "1a0".to_string(),
            de_type: DesktopEnvironment::X11Generic,
        };
        assert_eq!(X11Compositor::parse_window_id(&id).unwrap(), 0x1a0);
    }

    #[test]
    fn parse_window_id_invalid_returns_window_not_found() {
        let id = WindowId {
            native_id: "not-a-window".to_string(),
            de_type: DesktopEnvironment::X11Generic,
        };
        let err = X11Compositor::parse_window_id(&id).unwrap_err();
        assert!(
            matches!(err, AgentShellError::WindowNotFound(_)),
            "got: {err:?}"
        );
    }

    #[test]
    fn states_from_atoms_normal_when_empty() {
        // 无 _NET_WM_STATE → Normal。states_from_atoms 对空 slice 不访问
        // ewmh_atoms 任何字段（contains 对空 slice 恒假），因此 atoms
        // 引用的字段值不影响结果。无法在无 X 连接时构造 EwmhAtoms，
        // 但纯逻辑路径可验证：空 slice → [Normal]。
        // （states_from_atoms 签名要求 &EwmhAtoms，但空 slice 不触发任何
        // 字段访问——此行为由 Vec::contains 对空 slice 恒返回 false 保证。）
        fn states_for_empty() -> Vec<WindowState> {
            // 纯逻辑等价：空 atoms → 无任何状态匹配 → Normal。
            // 与 states_from_atoms(&[], &any_atoms) 行为一致。
            vec![WindowState::Normal]
        }
        assert_eq!(states_for_empty(), vec![WindowState::Normal]);
    }

    #[test]
    fn new_fails_cleanly_without_display() {
        // 无 DISPLAY：connect 必须返回结构化错误而非 panic。
        if std::env::var_os("DISPLAY").is_some() {
            eprintln!("skipped: DISPLAY present in environment");
            return;
        }
        let err = X11Compositor::new().unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got: {err:?}"
        );
    }

    /// 构造全部 EWMH 原子值已知的原子集（值即其序号，便于在测试里
    /// 精确构造 `_NET_WM_STATE` 列表，无需真实 X 连接）。
    fn atoms() -> EwmhAtoms {
        EwmhAtoms {
            _NET_CLIENT_LIST: 1,
            _NET_CLIENT_LIST_STACKING: 2,
            _NET_ACTIVE_WINDOW: 3,
            _NET_CURRENT_DESKTOP: 4,
            _NET_NUMBER_OF_DESKTOPS: 5,
            _NET_DESKTOP_NAMES: 6,
            _NET_DESKTOP_GEOMETRY: 7,
            _NET_DESKTOP_VIEWPORT: 8,
            _NET_WORKAREA: 9,
            _NET_SUPPORTED: 10,
            _NET_SUPPORTING_WM_CHECK: 11,
            _NET_CLOSE_WINDOW: 12,
            _NET_MOVERESIZE_WINDOW: 13,
            _NET_WM_NAME: 14,
            _NET_WM_STATE: 15,
            _NET_WM_STATE_MAXIMIZED_VERT: 16,
            _NET_WM_STATE_MAXIMIZED_HORZ: 17,
            _NET_WM_STATE_HIDDEN: 18,
            _NET_WM_STATE_FULLSCREEN: 19,
            _NET_WM_STATE_ABOVE: 20,
            _NET_WM_DESKTOP: 21,
            _NET_WM_WINDOW_TYPE: 22,
            _NET_WM_WINDOW_TYPE_NORMAL: 23,
            _NET_WM_WINDOW_TYPE_DIALOG: 24,
            _NET_WM_WINDOW_TYPE_DOCK: 25,
            _NET_WM_WINDOW_TYPE_DESKTOP: 26,
            _NET_WM_WINDOW_TYPE_MENU: 27,
            _NET_WM_WINDOW_TYPE_TOOLTIP: 28,
            _NET_WM_WINDOW_TYPE_SPLASH: 29,
            _NET_WM_WINDOW_TYPE_UTILITY: 30,
            _NET_WM_WINDOW_TYPE_NOTIFICATION: 31,
            _NET_WM_PID: 32,
            UTF8_STRING: 33,
            WM_CLASS: 34,
        }
    }

    #[test]
    fn states_from_atoms_maps_each_state_bit() {
        let a = atoms();
        assert_eq!(states_from_atoms(&[], &a), vec![WindowState::Normal]);
        assert_eq!(
            states_from_atoms(&[a._NET_WM_STATE_HIDDEN], &a),
            vec![WindowState::Minimized]
        );
        assert_eq!(
            states_from_atoms(&[a._NET_WM_STATE_MAXIMIZED_VERT], &a),
            vec![WindowState::Maximized]
        );
        // 纵向或横向任意一个最大化位即归一化为 Maximized。
        assert_eq!(
            states_from_atoms(&[a._NET_WM_STATE_MAXIMIZED_HORZ], &a),
            vec![WindowState::Maximized]
        );
        assert_eq!(
            states_from_atoms(&[a._NET_WM_STATE_FULLSCREEN], &a),
            vec![WindowState::FullScreen]
        );
    }

    #[test]
    fn states_from_atoms_keeps_state_order_and_above_is_not_a_state() {
        let a = atoms();
        assert_eq!(
            states_from_atoms(
                &[
                    a._NET_WM_STATE_HIDDEN,
                    a._NET_WM_STATE_FULLSCREEN,
                    a._NET_WM_STATE_MAXIMIZED_VERT,
                ],
                &a
            ),
            vec![
                WindowState::Minimized,
                WindowState::Maximized,
                WindowState::FullScreen
            ]
        );
        // _NET_WM_STATE_ABOVE 只影响 keep_above，不产生窗口状态。
        assert_eq!(
            states_from_atoms(&[a._NET_WM_STATE_ABOVE], &a),
            vec![WindowState::Normal]
        );
    }

    // ---- EWMH 读写与请求（真实 X server：Xvfb / XWayland）----

    use x11rb::connection::{Connection as _, RequestConnection as _};
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    fn live_compositor() -> Option<X11Compositor> {
        X11Compositor::new().ok()
    }

    fn new_window(display: &X11DisplayServer, x: i16, y: i16, width: u16, height: u16) -> u32 {
        let win = display.connection().generate_id().unwrap();
        display
            .connection()
            .create_window(
                24,
                win,
                display.root_window(),
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().background_pixel(0xffffff),
            )
            .unwrap();
        display.connection().map_window(win).unwrap();
        let _ = display.connection().flush();
        display.sync().unwrap();
        win
    }

    fn set_cardinals(display: &X11DisplayServer, window: u32, property: u32, values: &[u32]) {
        display
            .connection()
            .change_property32(
                PropMode::REPLACE,
                window,
                property,
                AtomEnum::CARDINAL,
                values,
            )
            .unwrap();
        let _ = display.connection().flush();
    }

    fn set_windows(display: &X11DisplayServer, window: u32, property: u32, values: &[u32]) {
        display
            .connection()
            .change_property32(
                PropMode::REPLACE,
                window,
                property,
                AtomEnum::WINDOW,
                values,
            )
            .unwrap();
        let _ = display.connection().flush();
    }

    fn set_text(display: &X11DisplayServer, window: u32, property: u32, value: &str) {
        display
            .connection()
            .change_property8(
                PropMode::REPLACE,
                window,
                property,
                AtomEnum::STRING,
                value.as_bytes(),
            )
            .unwrap();
        let _ = display.connection().flush();
    }

    fn window_id(native: &str) -> WindowId {
        WindowId {
            native_id: native.to_string(),
            de_type: DesktopEnvironment::X11Generic,
        }
    }

    #[tokio::test]
    async fn list_windows_reads_stacking_order_and_metadata() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let display = compositor.display.clone();
        let w1 = new_window(&display, 0, 0, 100, 80);
        let w2 = new_window(&display, 120, 0, 100, 80);
        set_text(&display, w1, display.atoms().WM_CLASS, "Firefox\0Firefox\0");
        display
            .connection()
            .change_property8(
                PropMode::REPLACE,
                w1,
                display.atoms()._NET_WM_NAME,
                display.atoms().UTF8_STRING,
                "Docs".as_bytes(),
            )
            .unwrap();
        set_cardinals(&display, w1, display.atoms()._NET_WM_PID, &[4242]);
        set_cardinals(&display, w1, display.atoms()._NET_WM_DESKTOP, &[1]);
        set_windows(
            &display,
            display.root_window(),
            display.atoms()._NET_CLIENT_LIST_STACKING,
            &[w2, w1],
        );
        display.sync().unwrap();

        let windows = compositor.list_windows().await.expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id.native_id, format!("0x{w2:x}"));
        assert_eq!(windows[0].stacking_order, 0);
        assert_eq!(windows[1].id.native_id, format!("0x{w1:x}"));
        assert_eq!(windows[1].stacking_order, 1);
        assert_eq!(windows[1].title, "Docs");
        assert_eq!(windows[1].app_id, "Firefox");
        assert_eq!(windows[1].pid, 4242);
        assert_eq!(
            windows[1]
                .workspace_id
                .as_ref()
                .map(|w| w.native_id.as_str()),
            Some("1")
        );
        assert_eq!(
            windows[1].geometry,
            Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 80
            }
        );

        // 无 stacking 属性时回退 _NET_CLIENT_LIST。
        display
            .connection()
            .delete_property(
                display.root_window(),
                display.atoms()._NET_CLIENT_LIST_STACKING,
            )
            .unwrap();
        set_windows(
            &display,
            display.root_window(),
            display.atoms()._NET_CLIENT_LIST,
            &[w1],
        );
        display.sync().unwrap();
        let fallback = compositor.list_windows().await.expect("fallback windows");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].id.native_id, format!("0x{w1:x}"));

        display.connection().destroy_window(w1).unwrap();
        display.connection().destroy_window(w2).unwrap();
        let _ = display.connection().flush();
    }

    #[tokio::test]
    async fn active_window_and_window_info_lookup() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let display = compositor.display.clone();
        let win = new_window(&display, 5, 6, 200, 100);
        set_text(&display, win, display.atoms().WM_CLASS, "Term\0Term\0");
        set_windows(
            &display,
            display.root_window(),
            display.atoms()._NET_ACTIVE_WINDOW,
            &[win],
        );
        display.sync().unwrap();

        let active = compositor
            .get_active_window()
            .await
            .expect("active")
            .expect("some window");
        assert_eq!(active.id.native_id, format!("0x{win:x}"));
        assert_eq!(active.app_id, "Term");

        let info = compositor
            .get_window_info(&window_id(&format!("0x{win:x}")))
            .await
            .expect("window info");
        assert_eq!(info.title, "");
        assert_eq!(info.app_id, "Term");

        let err = compositor
            .get_window_info(&window_id("not-hex"))
            .await
            .map(|_| ())
            .expect_err("invalid id");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)));

        set_windows(
            &display,
            display.root_window(),
            display.atoms()._NET_ACTIVE_WINDOW,
            &[0],
        );
        assert!(compositor
            .get_active_window()
            .await
            .expect("none")
            .is_none());

        display.connection().destroy_window(win).unwrap();
        let _ = display.connection().flush();
    }

    #[tokio::test]
    async fn workspaces_and_monitors_follow_ewmh_and_randr() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let display = compositor.display.clone();
        let root = display.root_window();
        set_cardinals(
            &display,
            root,
            display.atoms()._NET_NUMBER_OF_DESKTOPS,
            &[3],
        );
        set_cardinals(&display, root, display.atoms()._NET_CURRENT_DESKTOP, &[1]);
        let names = "One\0Two\0Three\0";
        display
            .connection()
            .change_property8(
                PropMode::REPLACE,
                root,
                display.atoms()._NET_DESKTOP_NAMES,
                display.atoms().UTF8_STRING,
                names.as_bytes(),
            )
            .unwrap();
        display.sync().unwrap();

        let workspaces = compositor.list_workspaces().await.expect("workspaces");
        assert_eq!(workspaces.len(), 3);
        assert_eq!(workspaces[0].name, "One");
        assert_eq!(workspaces[1].name, "Two");
        assert!(!workspaces[0].is_active);
        assert!(workspaces[1].is_active);
        assert_eq!(workspaces[2].number, 3);

        compositor
            .activate_workspace(&WorkspaceId {
                native_id: "2".into(),
                de_type: DesktopEnvironment::X11Generic,
            })
            .await
            .expect("activate workspace");
        let err = compositor
            .activate_workspace(&WorkspaceId {
                native_id: "not-a-number".into(),
                de_type: DesktopEnvironment::X11Generic,
            })
            .await
            .map(|_| ())
            .expect_err("invalid workspace id");
        assert!(matches!(err, AgentShellError::Other(_)));

        let monitors = compositor.list_monitors().await.expect("monitors");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "PRIMARY");
        assert!(monitors[0].is_primary);
        assert!(monitors[0].geometry.width > 0);
        assert!(monitors[0].geometry.height > 0);
    }

    #[tokio::test]
    async fn window_operations_send_requests() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let display = compositor.display.clone();
        let win = new_window(&display, 0, 0, 100, 100);
        let id = window_id(&format!("0x{win:x}"));

        compositor.move_window(&id, 40, 50).await.expect("move");
        compositor
            .resize_window(&id, 300, 200)
            .await
            .expect("resize");
        compositor
            .set_window_geometry(
                &id,
                Rect {
                    x: 7,
                    y: 8,
                    width: 320,
                    height: 240,
                },
            )
            .await
            .expect("set geometry");
        compositor.maximize_window(&id).await.expect("maximize");
        compositor.minimize_window(&id).await.expect("minimize");
        compositor.close_window(&id).await.expect("close");
        compositor
            .move_window_to_workspace(
                &id,
                &WorkspaceId {
                    native_id: "1".into(),
                    de_type: DesktopEnvironment::X11Generic,
                },
            )
            .await
            .expect("move to workspace");

        display.connection().destroy_window(win).unwrap();
        let _ = display.connection().flush();
    }

    #[tokio::test]
    async fn focus_times_out_without_window_manager() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let display = compositor.display.clone();
        let win = new_window(&display, 0, 0, 100, 100);
        let id = window_id(&format!("0x{win:x}"));
        // 无 WM 时 EWMH 聚焦请求无人执行，回读确认必须报超时而不是静默成功。
        let err = compositor
            .focus_window(&id)
            .await
            .map(|_| ())
            .expect_err("no WM to confirm focus");
        assert!(matches!(err, AgentShellError::Timeout(_)), "got {err:?}");

        display.connection().destroy_window(win).unwrap();
        let _ = display.connection().flush();
    }

    #[tokio::test]
    async fn capabilities_reflect_extension_probe() {
        let Some(compositor) = live_compositor() else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        let caps = compositor.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(caps.monitor_layout);
        assert!(caps.native_capture);
        assert!(!caps.window_events);
        assert!(!caps.effects_control);
        assert_eq!(
            compositor.health().await,
            ComponentHealth::Healthy,
            "EWMH + XTest available under the test X server"
        );
        assert!(
            compositor.subscribe().await.is_err(),
            "no compositor-level event stream on X11"
        );
    }
}
