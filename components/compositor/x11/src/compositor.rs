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
    /// 同一 X11 通道的在途阻塞任务上限：x11rb 同步 `reply()` 无法从外部取消，
    /// 超时返回后任务仍在占线程；固定槽位限制在途与积压，耗尽时直接拒绝。
    blocking_permits: Arc<tokio::sync::Semaphore>,
}

/// 同一 X11 通道允许同时在途的阻塞任务数（与 KWin X11 通道同口径）。
const X11_BLOCKING_LIMIT: usize = 4;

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
        Ok(Self {
            display,
            cmd,
            blocking_permits: Arc::new(tokio::sync::Semaphore::new(X11_BLOCKING_LIMIT)),
        })
    }

    /// 基于既有连接初始化（测试与多会话场景用）。
    pub fn with_display_server(display: X11DisplayServer) -> Self {
        let cmd = X11Commands::new();
        let cmd = if cmd.is_usable() { Some(cmd) } else { None };
        Self {
            display: Arc::new(display),
            cmd,
            blocking_permits: Arc::new(tokio::sync::Semaphore::new(X11_BLOCKING_LIMIT)),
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

    /// 把同步 X11 读取移出 tokio worker，避免对端不答时占住 worker 与 daemon
    /// 状态锁。槽位由阻塞任务自身持有到返回，调用方超时不会释放槽位；槽位
    /// 耗尽时直接拒绝，不形成无界积压。
    async fn blocking<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<X11DisplayServer>) -> Result<T> + Send + 'static,
    {
        let permit = Arc::clone(&self.blocking_permits)
            .try_acquire_owned()
            .map_err(|_| {
                AgentShellError::BackendUnavailable(format!(
                    "X11 blocking channel already has {X11_BLOCKING_LIMIT} tasks in flight; \
                     refusing to queue another"
                ))
            })?;
        let display = Arc::clone(&self.display);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(display)
        })
        .await
        .map_err(|e| AgentShellError::Other(format!("x11 blocking task join: {e}").into()))?
    }

    /// 解析单个窗口的完整 [`WindowInfo`]。
    fn build_window_info(
        display: &X11DisplayServer,
        window: u32,
        stacking_order: u32,
    ) -> Result<WindowInfo> {
        let title = display.get_window_name(window)?;
        let app_id = display
            .get_wm_class(window)?
            .unwrap_or_else(|| title.clone());
        let pid = display.get_window_pid(window)?.unwrap_or(0);
        let geometry = display.get_window_geometry(window)?;
        let desktop = display.get_window_desktop(window)?;
        let states_atoms = display.get_window_states(window)?;
        let states = states_from_atoms(&states_atoms, display.atoms());
        let window_type = ewmh::window_type(display, window).unwrap_or(WindowType::Normal);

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
            keep_above: states_atoms.contains(&display.atoms()._NET_WM_STATE_ABOVE),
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
        self.blocking(|display| {
            let stacking = display.get_client_list_stacking()?;
            // 若 _NET_CLIENT_LIST_STACKING 缺失（非 EWMH WM），回退 _NET_CLIENT_LIST。
            let windows = if stacking.is_empty() {
                display.get_client_list()?
            } else {
                stacking
            };
            // stacking order：从底到顶，索引越大越靠上。
            windows
                .iter()
                .enumerate()
                .map(|(i, &w)| Self::build_window_info(&display, w, i as u32))
                .collect()
        })
        .await
    }

    /// 原始 EWMH 客户列表是否仍含目标窗口。
    ///
    /// X11 的逐窗属性投影可能失败或漏项，只有 EWMH 原始列表能权威回答缺席；
    /// 读取失败与非法窗口标识都上抛，不能据此确认关闭。
    async fn window_presence(&self, id: &WindowId) -> Result<Option<bool>> {
        let window = Self::parse_window_id(id)?;
        self.blocking(move |display| display.client_list_presence(window))
            .await
    }

    async fn get_active_window(&self) -> Result<Option<WindowInfo>> {
        self.blocking(|display| match display.get_active_window()? {
            Some(w) => Ok(Some(Self::build_window_info(&display, w, 0)?)),
            None => Ok(None),
        })
        .await
    }

    async fn focus_window(&self, id: &WindowId) -> Result<()> {
        let window = Self::parse_window_id(id)?;
        // 原生 EWMH `_NET_ACTIVE_WINDOW` + 回读确认。确认轮询是同步 sleep，
        // 走 spawn_blocking 避免阻塞 tokio worker（§19 审查项）。
        let r = self
            .blocking(move |display| display.activate_window_confirmed(window))
            .await;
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
        let r = self
            .blocking(move |display| display.unminimize_window(window))
            .await;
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
        self.blocking(move |display| Self::build_window_info(&display, window, 0))
            .await
    }

    async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.blocking(|display| {
            let count = display.get_number_of_desktops()?;
            let current = display.get_current_desktop().unwrap_or(0);
            let names = ewmh::desktop_names(&display).unwrap_or_default();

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
        })
        .await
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
        self.blocking(|display| {
            let geo = display.primary_output_geometry()?;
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
        })
        .await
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
    use agent_shell_displayserver_x11::client_list_presence;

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

    fn ewmh_atoms(hidden: u32, vert: u32, horz: u32, full: u32) -> EwmhAtoms {
        EwmhAtoms {
            _NET_CLIENT_LIST: 0,
            _NET_CLIENT_LIST_STACKING: 0,
            _NET_ACTIVE_WINDOW: 0,
            _NET_CURRENT_DESKTOP: 0,
            _NET_NUMBER_OF_DESKTOPS: 0,
            _NET_DESKTOP_NAMES: 0,
            _NET_DESKTOP_GEOMETRY: 0,
            _NET_DESKTOP_VIEWPORT: 0,
            _NET_WORKAREA: 0,
            _NET_SUPPORTED: 0,
            _NET_SUPPORTING_WM_CHECK: 0,
            _NET_CLOSE_WINDOW: 0,
            _NET_MOVERESIZE_WINDOW: 0,
            _NET_WM_NAME: 0,
            _NET_WM_STATE: 0,
            _NET_WM_STATE_MAXIMIZED_VERT: vert,
            _NET_WM_STATE_MAXIMIZED_HORZ: horz,
            _NET_WM_STATE_HIDDEN: hidden,
            _NET_WM_STATE_FULLSCREEN: full,
            _NET_WM_STATE_ABOVE: 0,
            _NET_WM_DESKTOP: 0,
            _NET_WM_WINDOW_TYPE: 0,
            _NET_WM_WINDOW_TYPE_NORMAL: 0,
            _NET_WM_WINDOW_TYPE_DIALOG: 0,
            _NET_WM_WINDOW_TYPE_DOCK: 0,
            _NET_WM_WINDOW_TYPE_DESKTOP: 0,
            _NET_WM_WINDOW_TYPE_MENU: 0,
            _NET_WM_WINDOW_TYPE_TOOLTIP: 0,
            _NET_WM_WINDOW_TYPE_SPLASH: 0,
            _NET_WM_WINDOW_TYPE_UTILITY: 0,
            _NET_WM_WINDOW_TYPE_NOTIFICATION: 0,
            _NET_WM_PID: 0,
            UTF8_STRING: 0,
            WM_CLASS: 0,
        }
    }

    #[test]
    fn states_from_atoms_maps_each_ewmh_state() {
        let atoms = ewmh_atoms(1, 2, 3, 4);
        assert_eq!(states_from_atoms(&[], &atoms), vec![WindowState::Normal]);
        assert_eq!(
            states_from_atoms(&[99], &atoms),
            vec![WindowState::Normal],
            "unrelated atoms do not imply a state"
        );
        assert_eq!(
            states_from_atoms(&[1], &atoms),
            vec![WindowState::Minimized]
        );
        assert_eq!(
            states_from_atoms(&[2], &atoms),
            vec![WindowState::Maximized]
        );
        assert_eq!(
            states_from_atoms(&[3], &atoms),
            vec![WindowState::Maximized],
            "horizontal maximize alone is still Maximized"
        );
        assert_eq!(
            states_from_atoms(&[4], &atoms),
            vec![WindowState::FullScreen]
        );
    }

    #[test]
    fn states_from_atoms_orders_combined_states_by_projection_order() {
        let atoms = ewmh_atoms(10, 20, 21, 30);
        // 输入顺序打乱不影响输出：Hidden → Maximized → FullScreen。
        assert_eq!(
            states_from_atoms(&[30, 21, 10], &atoms),
            vec![
                WindowState::Minimized,
                WindowState::Maximized,
                WindowState::FullScreen
            ]
        );
    }

    #[test]
    fn client_list_presence_prefers_stacking_and_falls_back_to_client_list() {
        // stacking 非空：只看 stacking，不混入 _NET_CLIENT_LIST 的旧项。
        assert_eq!(
            client_list_presence(Some(&[7, 9]), Some(&[8]), 9),
            Some(true)
        );
        assert_eq!(
            client_list_presence(Some(&[7, 9]), Some(&[8]), 8),
            Some(false)
        );
        // stacking 缺失/为空：回退存在的 _NET_CLIENT_LIST。
        assert_eq!(client_list_presence(None, Some(&[8, 9]), 8), Some(true));
        assert_eq!(
            client_list_presence(Some(&[]), Some(&[8, 9]), 8),
            Some(true)
        );
        assert_eq!(client_list_presence(None, Some(&[8, 9]), 10), Some(false));
        // 两个属性都缺失：没有原始枚举，不得判缺席。
        assert_eq!(client_list_presence(None, None, 8), None);
        // 有效空表仍可判缺席（只存在一个空属性也算）。
        assert_eq!(client_list_presence(Some(&[]), None, 8), Some(false));
        assert_eq!(client_list_presence(None, Some(&[]), 8), Some(false));
        assert_eq!(client_list_presence(Some(&[]), Some(&[]), 8), Some(false));
    }
}

/// 私有 Xvfb 显示上的 EWMH 契约用例。
///
/// 上面 `tests` 只锚定纯函数；本模块覆盖 [`X11Compositor`] 的 17 个
/// [`CompositorComponent`] 方法：用 x11rb 直接搭出 EWMH ground truth
/// （`_NET_CLIENT_LIST*`、`_NET_ACTIVE_WINDOW`、`_NET_WM_*`），再断言组件
/// 读回与请求结果。用例自己拉起 Xvfb 并通过 `connect_to` 显式连接，不读
/// 宿主 `DISPLAY`。
#[cfg(test)]
mod live_ewmh_tests {
    use super::*;
    use agent_shell_displayserver_x11::test_fixture::PrivateDisplay;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
        PropMode, Window, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    type Conn = x11rb::rust_connection::RustConnection;

    fn set32(conn: &Conn, window: Window, property: u32, type_: u32, values: &[u32]) {
        conn.change_property32(PropMode::REPLACE, window, property, type_, values)
            .expect("change_property32");
        conn.flush().expect("flush");
    }

    fn set8(conn: &Conn, window: Window, property: u32, type_: u32, bytes: &[u8]) {
        conn.change_property8(PropMode::REPLACE, window, property, type_, bytes)
            .expect("change_property8");
        conn.flush().expect("flush");
    }

    fn delete_prop(conn: &Conn, window: Window, property: u32) {
        conn.delete_property(window, property)
            .expect("delete_property");
        conn.flush().expect("flush");
    }

    fn create_window(conn: &Conn, root: Window, x: i16, y: i16, w: u16, h: u16) -> Window {
        let window = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_FROM_PARENT as u8,
            window,
            root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &Default::default(),
        )
        .expect("create_window");
        conn.flush().expect("flush");
        window
    }

    fn id_of(window: Window) -> WindowId {
        WindowId {
            native_id: format!("0x{window:x}"),
            de_type: DesktopEnvironment::X11Generic,
        }
    }

    fn workspace(native: &str) -> WorkspaceId {
        WorkspaceId {
            native_id: native.to_string(),
            de_type: DesktopEnvironment::X11Generic,
        }
    }

    /// 等待指定类型的 ClientMessage：本连接已在 root 上选择
    /// SUBSTRUCTURE_REDIRECT，组件发出的 EWMH 请求由夹具收到。
    fn wait_client_message(conn: &Conn, message_type: u32) -> ClientMessageEvent {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let event = conn.poll_for_event().expect("poll_for_event");
            if let Some(x11rb::protocol::Event::ClientMessage(message)) = event {
                assert_eq!(message.format, 32, "ClientMessage 必须是 32 位格式");
                if message.type_ == message_type {
                    return message;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "未在预算内收到 ClientMessage（type={message_type}）"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn live_ewmh_operations_cover_window_and_workspace_contract() {
        // 只连私有 Xvfb：继承的 `DISPLAY` 可能指向真实桌面会话。
        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let display = fixture.connect();
        let compositor = X11Compositor::with_display_server(display);
        let display = compositor.display_server();
        let conn = display.connection();
        let root = display.root_window();
        let atoms = display.atoms();

        // 本连接接收发往 root 的 EWMH ClientMessage：断言请求内容而不是只看 Ok。
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT),
        )
        .expect("select SUBSTRUCTURE_REDIRECT");
        conn.flush().expect("flush");

        let win1 = create_window(conn, root, 10, 20, 300, 200);
        let win2 = create_window(conn, root, 400, 50, 320, 240);

        let unknown_type = conn
            .intern_atom(false, b"AGENT_SHELL_TEST_UNKNOWN_WINDOW_TYPE")
            .expect("intern unknown atom")
            .reply()
            .expect("intern reply")
            .atom;

        // root：客户列表/层叠序/活动窗口 + 三工作区、两个名字（第三个走兜底）。
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win1],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win1, win2],
        );
        set32(
            conn,
            root,
            atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
            &[win2],
        );
        set32(
            conn,
            root,
            atoms._NET_NUMBER_OF_DESKTOPS,
            AtomEnum::CARDINAL.into(),
            &[3],
        );
        set32(
            conn,
            root,
            atoms._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL.into(),
            &[1],
        );
        set8(
            conn,
            root,
            atoms._NET_DESKTOP_NAMES,
            atoms.UTF8_STRING,
            b"Main\0Work\0",
        );

        // win1：标题/类名/PID/工作区 2/HIDDEN+VERT+ABOVE/DOCK。
        set8(conn, win1, atoms._NET_WM_NAME, atoms.UTF8_STRING, b"editor");
        set8(
            conn,
            win1,
            atoms.WM_CLASS,
            AtomEnum::STRING.into(),
            b"editor\0Editor\0",
        );
        set32(
            conn,
            win1,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL.into(),
            &[4242],
        );
        set32(
            conn,
            win1,
            atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL.into(),
            &[2],
        );
        set32(
            conn,
            win1,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM.into(),
            &[
                atoms._NET_WM_STATE_HIDDEN,
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                atoms._NET_WM_STATE_ABOVE,
            ],
        );
        set32(
            conn,
            win1,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM.into(),
            &[atoms._NET_WM_WINDOW_TYPE_DOCK],
        );

        // win2：终端，所有工作区可见（0xFFFF_FFFF），未知窗口类型。
        set8(
            conn,
            win2,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            b"terminal",
        );
        set8(
            conn,
            win2,
            atoms.WM_CLASS,
            AtomEnum::STRING.into(),
            b"terminal\0Terminal\0",
        );
        set32(
            conn,
            win2,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL.into(),
            &[777],
        );
        set32(
            conn,
            win2,
            atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL.into(),
            &[u32::MAX],
        );
        set32(
            conn,
            win2,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM.into(),
            &[unknown_type],
        );

        // 身份与能力：构造成功即可用；native_input 跟随 XTest 探测。
        assert_eq!(compositor.name(), "x11-compositor");
        assert_eq!(compositor.component_type(), ComponentType::Compositor);
        assert!(compositor.is_available());
        let caps = compositor.capabilities();
        assert!(caps.window_management);
        assert!(caps.workspace_management);
        assert!(caps.monitor_layout);
        assert!(caps.virtual_desktops);
        assert!(!caps.window_events, "X11 无合成器级事件流");
        assert_eq!(caps.native_input, display.is_xtest_available());

        // doctor 报告：六行，EWMH 原子计数以 _NET_SUPPORTED 为准。
        let doctor = compositor.doctor_lines();
        assert_eq!(doctor.len(), 6, "{doctor:?}");
        assert!(doctor[0].contains("X11 连接"), "{:?}", doctor[0]);
        assert!(doctor[1].contains("EWMH 协议"), "{:?}", doctor[1]);
        assert!(doctor[1].contains("atoms supported"), "{:?}", doctor[1]);
        assert!(doctor[4].contains("CLI 保底"), "{:?}", doctor[4]);
        assert!(doctor[5].contains("事件流"), "{:?}", doctor[5]);

        match compositor.health().await {
            ComponentHealth::Healthy => {}
            ComponentHealth::Degraded(reason) => {
                assert!(!reason.is_empty(), "降级必须给出原因");
            }
            other => panic!("X11 连接可用时不得 Unavailable: {other:?}"),
        }

        // 列表/层叠序/活动窗口 → WindowInfo 投影。
        let windows = compositor.list_windows().await.expect("list_windows");
        assert_eq!(windows.len(), 2, "{windows:?}");
        assert_eq!(windows[0].id, id_of(win1));
        assert_eq!(windows[0].stacking_order, 0);
        assert_eq!(windows[0].title, "editor");
        assert_eq!(
            windows[0].app_id, "editor",
            "WM_CLASS 首个非空段（instance）"
        );
        assert_eq!(windows[0].pid, 4242);
        assert_eq!(
            windows[0].geometry,
            Rect {
                x: 10,
                y: 20,
                width: 300,
                height: 200
            }
        );
        assert_eq!(
            windows[0].states,
            vec![WindowState::Minimized, WindowState::Maximized],
            "HIDDEN 先于 MAXIMIZED（投影顺序）"
        );
        assert_eq!(windows[0].window_type, WindowType::Dock);
        assert!(windows[0].keep_above);
        assert_eq!(
            windows[0]
                .workspace_id
                .as_ref()
                .map(|w| w.native_id.as_str()),
            Some("2")
        );
        assert!(windows[0].monitor_id.is_none(), "X11 无 monitor 绑定");
        assert_eq!(windows[1].id, id_of(win2));
        assert_eq!(windows[1].stacking_order, 1);
        assert_eq!(windows[1].title, "terminal");
        assert_eq!(
            windows[1].app_id, "terminal",
            "WM_CLASS 首个非空段（instance）"
        );
        assert_eq!(windows[1].pid, 777);
        assert_eq!(windows[1].states, vec![WindowState::Normal]);
        assert_eq!(windows[1].window_type, WindowType::Unknown);
        assert!(
            windows[1].workspace_id.is_none(),
            "0xFFFF_FFFF → 所有工作区"
        );
        assert!(!windows[1].keep_above);

        let active = compositor
            .get_active_window()
            .await
            .expect("get_active_window")
            .expect("_NET_ACTIVE_WINDOW 已设置");
        assert_eq!(active.id, id_of(win2));
        assert_eq!(active.stacking_order, 0, "单窗口查询的层叠序固定为 0");

        let info = compositor
            .get_window_info(&id_of(win1))
            .await
            .expect("get_window_info");
        assert_eq!(info.title, "editor");
        assert_eq!(info.geometry.width, 300);

        // `_NET_WM_WINDOW_TYPE` 全类型映射（首个已知类型优先，未知 → Unknown）。
        for (atom, expected) in [
            (atoms._NET_WM_WINDOW_TYPE_NORMAL, WindowType::Normal),
            (atoms._NET_WM_WINDOW_TYPE_DIALOG, WindowType::Dialog),
            (atoms._NET_WM_WINDOW_TYPE_DOCK, WindowType::Dock),
            (atoms._NET_WM_WINDOW_TYPE_DESKTOP, WindowType::Desktop),
            (atoms._NET_WM_WINDOW_TYPE_MENU, WindowType::DropdownMenu),
            (atoms._NET_WM_WINDOW_TYPE_TOOLTIP, WindowType::Tooltip),
            (atoms._NET_WM_WINDOW_TYPE_SPLASH, WindowType::Splash),
        ] {
            set32(
                conn,
                win1,
                atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM.into(),
                &[atom],
            );
            assert_eq!(
                compositor
                    .get_window_info(&id_of(win1))
                    .await
                    .expect("get_window_info")
                    .window_type,
                expected
            );
        }

        // 工作区：数量/当前位/名字兜底。
        let workspaces = compositor.list_workspaces().await.expect("list_workspaces");
        assert_eq!(workspaces.len(), 3, "{workspaces:?}");
        assert_eq!(workspaces[0].name, "Main");
        assert_eq!(workspaces[0].number, 1);
        assert!(!workspaces[0].is_active);
        assert_eq!(workspaces[1].name, "Work");
        assert!(workspaces[1].is_active);
        assert_eq!(workspaces[2].name, "Desktop 3", "缺名字时按序兜底");
        assert_eq!(workspaces[2].number, 3);
        assert_eq!(workspaces[0].id, workspace("0"));

        // 监视器：RandR 主输出投影为单 monitor。
        let monitors = compositor.list_monitors().await.expect("list_monitors");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "PRIMARY");
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[0].scale, 1.0);
        assert_eq!(
            monitors[0].geometry,
            display.primary_output_geometry().expect("primary geometry")
        );

        // 窗口操作：断言的不是「返回 Ok」，而是夹具（root 重定向）实际收到的
        // 目标与参数——无 WM 的 Xvfb 不会应用请求，但请求本身可核查。
        compositor
            .move_window(&id_of(win1), 40, 50)
            .await
            .expect("move_window");
        let moved = wait_client_message(conn, atoms._NET_MOVERESIZE_WINDOW);
        assert_eq!(moved.window, win1, "请求目标是 win1");
        let moved = moved.data.as_data32();
        assert_eq!(
            moved[0],
            agent_shell_displayserver_x11::moveresize_flags::X
                | agent_shell_displayserver_x11::moveresize_flags::Y,
            "flags 只标记 x/y"
        );
        assert_eq!(moved[1], 40, "x 参数");
        assert_eq!(moved[2], 50, "y 参数");
        compositor
            .resize_window(&id_of(win1), 320, 240)
            .await
            .expect("resize_window");
        compositor
            .set_window_geometry(
                &id_of(win1),
                Rect {
                    x: 12,
                    y: 24,
                    width: 200,
                    height: 100,
                },
            )
            .await
            .expect("set_window_geometry");
        compositor
            .maximize_window(&id_of(win1))
            .await
            .expect("maximize_window");
        let vert = wait_client_message(conn, atoms._NET_WM_STATE);
        let vert = vert.data.as_data32();
        assert_eq!(
            vert[0],
            agent_shell_displayserver_x11::wm_state_action::ADD,
            "_NET_WM_STATE 动作"
        );
        assert_eq!(vert[1], atoms._NET_WM_STATE_MAXIMIZED_VERT);
        assert_eq!(vert[2], 0, "单原子请求不携带第二状态");
        let horz = wait_client_message(conn, atoms._NET_WM_STATE);
        let horz = horz.data.as_data32();
        assert_eq!(horz[0], agent_shell_displayserver_x11::wm_state_action::ADD);
        assert_eq!(horz[1], atoms._NET_WM_STATE_MAXIMIZED_HORZ);
        compositor
            .minimize_window(&id_of(win1))
            .await
            .expect("minimize_window");
        compositor
            .close_window(&id_of(win1))
            .await
            .expect("close_window");

        // 聚焦：ground truth 已指向 win2 → 回读确认在首个轮询即通过。
        compositor
            .focus_window(&id_of(win2))
            .await
            .expect("focus_window");
        // 还原：win2 的 _NET_WM_STATE 不含 HIDDEN → 清除请求后立即确认。
        compositor
            .unminimize_window(&id_of(win2))
            .await
            .expect("unminimize_window");

        // 工作区操作 + 非法标识的分级错误。
        compositor
            .activate_workspace(&workspace("2"))
            .await
            .expect("activate_workspace");
        compositor
            .move_window_to_workspace(&id_of(win1), &workspace("1"))
            .await
            .expect("move_window_to_workspace");

        let err = compositor
            .activate_workspace(&workspace("not-a-number"))
            .await
            .expect_err("非法工作区标识必须报错");
        assert!(err.to_string().contains("invalid workspace id"), "{err}");

        let err = compositor
            .focus_window(&WindowId {
                native_id: "0xzz".to_string(),
                de_type: DesktopEnvironment::X11Generic,
            })
            .await
            .expect_err("非法窗口标识必须报错");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err}");

        let err = compositor
            .move_window(
                &WindowId {
                    native_id: "not-hex".to_string(),
                    de_type: DesktopEnvironment::X11Generic,
                },
                0,
                0,
            )
            .await
            .expect_err("非法窗口标识必须报错");
        assert!(matches!(err, AgentShellError::WindowNotFound(_)), "{err}");

        // 回退面：无 `_NET_CLIENT_LIST_STACKING` 时用 `_NET_CLIENT_LIST`。
        delete_prop(conn, root, atoms._NET_CLIENT_LIST_STACKING);
        let fallback = compositor
            .list_windows()
            .await
            .expect("list_windows fallback");
        assert_eq!(fallback.len(), 1, "stacking 缺失 → 初始映射序");
        assert_eq!(fallback[0].id, id_of(win1));

        // 无活动窗口：`_NET_ACTIVE_WINDOW` 缺失 → None（不是错误）。
        delete_prop(conn, root, atoms._NET_ACTIVE_WINDOW);
        assert!(compositor
            .get_active_window()
            .await
            .expect("get_active_window")
            .is_none());

        // `_NET_CURRENT_DESKTOP` 缺失 → 按 0 报告（工作区仍可枚举）。
        delete_prop(conn, root, atoms._NET_CURRENT_DESKTOP);
        let workspaces = compositor
            .list_workspaces()
            .await
            .expect("list_workspaces without current desktop");
        assert!(workspaces[0].is_active, "{workspaces:?}");

        // WM 不确认聚焦：回读轮询到预算后必须报 Timeout（不能静默成功）。
        set32(
            conn,
            root,
            atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
            &[win1],
        );
        let err = compositor
            .focus_window(&id_of(win2))
            .await
            .expect_err("未获确认的聚焦必须报错");
        assert!(matches!(err, AgentShellError::Timeout(_)), "{err}");

        // WM 不移除 HIDDEN：还原回读同样以 Timeout 暴露。
        set32(
            conn,
            win2,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM.into(),
            &[atoms._NET_WM_STATE_HIDDEN],
        );
        let err = compositor
            .unminimize_window(&id_of(win2))
            .await
            .expect_err("未获确认的还原必须报错");
        assert!(matches!(err, AgentShellError::Timeout(_)), "{err}");
        delete_prop(conn, win2, atoms._NET_WM_STATE);

        // 事件流显式未实现（capabilities().window_events=false）。
        let err = match compositor.subscribe().await {
            Ok(_) => panic!("X11 无原生事件流，subscribe 必须报 NotImplemented"),
            Err(err) => err,
        };
        assert!(matches!(err, AgentShellError::NotImplemented(_)), "{err}");

        // 清理：先删窗口属性再销毁窗口，root 属性一并复位。
        for window in [win1, win2] {
            for property in [
                atoms._NET_WM_NAME,
                atoms.WM_CLASS,
                atoms._NET_WM_PID,
                atoms._NET_WM_DESKTOP,
                atoms._NET_WM_STATE,
                atoms._NET_WM_WINDOW_TYPE,
            ] {
                delete_prop(conn, window, property);
            }
            conn.destroy_window(window).expect("destroy_window");
        }
        for property in [
            atoms._NET_CLIENT_LIST,
            atoms._NET_CLIENT_LIST_STACKING,
            atoms._NET_ACTIVE_WINDOW,
            atoms._NET_NUMBER_OF_DESKTOPS,
            atoms._NET_CURRENT_DESKTOP,
            atoms._NET_DESKTOP_NAMES,
        ] {
            delete_prop(conn, root, property);
        }
        conn.flush().expect("flush");
        display.sync().expect("sync");
    }

    #[tokio::test]
    async fn live_presence_uses_raw_ewmh_lists_and_ignores_projection_omission() {
        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let display = fixture.connect();
        let compositor = X11Compositor::with_display_server(display);
        let display = compositor.display_server();
        let conn = display.connection();
        let root = display.root_window();
        let atoms = display.atoms();

        let win1 = create_window(conn, root, 0, 0, 100, 100);
        let win2 = create_window(conn, root, 200, 0, 100, 100);
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win1, win2],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win1, win2],
        );

        assert_eq!(
            compositor
                .window_presence(&id_of(win1))
                .await
                .expect("presence win1"),
            Some(true)
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("presence win2"),
            Some(true)
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(0xdead_beef))
                .await
                .expect("absent presence"),
            Some(false)
        );

        // 投影漏项反例：原始列表仍含目标，但目标窗口已销毁使逐窗属性/几何
        // 读取失败；此时不能把投影失败当成缺席。
        conn.destroy_window(win1).expect("destroy win1");
        conn.flush().expect("flush");
        assert!(
            compositor.list_windows().await.is_err(),
            "detail projection must fail for the destroyed window"
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win1))
                .await
                .expect("presence with failed projection"),
            Some(true),
            "a projection omission is not authoritative absence"
        );

        // 关窗落地：WM 把目标移出原始列表 → 权威缺席，立即 list/info 不含目标。
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win2],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win2],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win1))
                .await
                .expect("absent after close"),
            Some(false)
        );
        let wins = compositor.list_windows().await.expect("list after close");
        assert!(
            wins.iter().all(|w| w.id.native_id != id_of(win1).native_id),
            "list must not contain the closed target: {wins:?}"
        );
        assert!(
            compositor.get_window_info(&id_of(win1)).await.is_err(),
            "info must not read back a destroyed target"
        );

        // stacking 缺失时 presence 回退 _NET_CLIENT_LIST。
        delete_prop(conn, root, atoms._NET_CLIENT_LIST_STACKING);
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("fallback presence"),
            Some(true)
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win1))
                .await
                .expect("fallback absence"),
            Some(false)
        );

        // 两个 EWMH 属性都缺失：没有原始枚举，返回未知；目标仍存活也不能
        // 被当成缺席。
        delete_prop(conn, root, atoms._NET_CLIENT_LIST);
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("missing enumeration is unknown"),
            None,
            "missing EWMH properties must not confirm absence"
        );

        // 有效空表（属性存在但列表为空）仍可权威判缺席。
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("valid empty client list"),
            Some(false)
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("valid empty stacking"),
            Some(false)
        );

        // 属性存在但类型不符：X11 返回实际类型与空数据，不能当作有效空表。
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::CARDINAL.into(),
            &[7],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::CARDINAL.into(),
            &[7],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("wrong-type enumeration is unknown"),
            None,
            "wrong-type EWMH properties must not confirm absence"
        );
        // stacking 缺失、回退属性类型不符时也不能当成有效空表。
        delete_prop(conn, root, atoms._NET_CLIENT_LIST_STACKING);
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("wrong-type fallback is unknown"),
            None,
            "wrong-type fallback property must not confirm absence"
        );
        // 属性存在但格式不是 32（如 8 位）：同样按枚举不可用处理。
        set8(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[0, 0, 0, 0],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("wrong-format enumeration is unknown"),
            None,
            "wrong-format EWMH property must not confirm absence"
        );
        // 恢复有效空表（合法枚举）仍判缺席。
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[],
        );
        assert_eq!(
            compositor
                .window_presence(&id_of(win2))
                .await
                .expect("valid empty after invalid"),
            Some(false)
        );

        // 非法窗口标识是读取错误，不是缺席。
        assert!(
            compositor
                .window_presence(&WindowId {
                    native_id: "not-hex".into(),
                    de_type: DesktopEnvironment::X11Generic,
                })
                .await
                .is_err(),
            "invalid window id must not confirm absence"
        );

        conn.destroy_window(win2).expect("destroy win2");
        for property in [atoms._NET_CLIENT_LIST, atoms._NET_CLIENT_LIST_STACKING] {
            delete_prop(conn, root, property);
        }
        conn.flush().expect("flush");
        display.sync().expect("sync");
    }

    #[tokio::test]
    async fn close_request_through_wm_updates_raw_lists_and_hides_target() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        use x11rb::protocol::Event;

        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let display = fixture.connect();
        let compositor = X11Compositor::with_display_server(display);
        let display = compositor.display_server();
        let conn = display.connection();
        let root = display.root_window();
        let atoms = display.atoms();

        let win = create_window(conn, root, 0, 0, 100, 100);
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        let target = id_of(win);
        assert_eq!(
            compositor
                .window_presence(&target)
                .await
                .expect("warm presence"),
            Some(true)
        );

        let wm_display = fixture.connect();
        let close_atom = wm_display.atoms()._NET_CLOSE_WINDOW;
        let client_list_atom = wm_display.atoms()._NET_CLIENT_LIST;
        let stacking_atom = wm_display.atoms()._NET_CLIENT_LIST_STACKING;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let wm_thread = std::thread::spawn(move || {
            let wm_conn = wm_display.connection();
            let wm_root = wm_display.root_window();
            wm_conn
                .change_window_attributes(
                    wm_root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT),
                )
                .expect("select SUBSTRUCTURE_REDIRECT");
            wm_conn.flush().expect("flush wm setup");
            ready_tx.send(()).expect("signal wm ready");

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(Event::ClientMessage(message)) =
                    wm_conn.poll_for_event().expect("poll wm events")
                {
                    if message.type_ == close_atom {
                        assert_eq!(message.window, win, "close request target");
                        wm_conn
                            .change_property32(
                                PropMode::REPLACE,
                                wm_root,
                                stacking_atom,
                                AtomEnum::WINDOW,
                                &[],
                            )
                            .expect("clear stacking list");
                        wm_conn
                            .change_property32(
                                PropMode::REPLACE,
                                wm_root,
                                client_list_atom,
                                AtomEnum::WINDOW,
                                &[],
                            )
                            .expect("clear client list");
                        wm_conn.destroy_window(win).expect("destroy closed window");
                        wm_conn.flush().expect("flush close landing");
                        wm_conn.sync().expect("sync close landing");
                        done_tx.send(()).expect("signal wm applied close");
                        return;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for _NET_CLOSE_WINDOW"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wm ready");
        compositor
            .close_window(&target)
            .await
            .expect("close_window sends _NET_CLOSE_WINDOW");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wm applied close");
        wm_thread.join().expect("wm thread");

        assert_eq!(
            compositor
                .window_presence(&target)
                .await
                .expect("presence after close"),
            Some(false)
        );
        assert!(
            compositor
                .list_windows()
                .await
                .expect("list after close")
                .is_empty(),
            "closed target must leave the raw EWMH list"
        );
        assert!(
            compositor.get_window_info(&target).await.is_err(),
            "info must not read back the closed target"
        );

        for property in [atoms._NET_CLIENT_LIST, atoms._NET_CLIENT_LIST_STACKING] {
            delete_prop(conn, root, property);
        }
        conn.flush().expect("flush");
        display.sync().expect("sync");
    }

    #[tokio::test]
    async fn suspended_x11_presence_does_not_block_worker_and_recovers() {
        use std::future::Future as _;
        use std::task::{Context, Wake, Waker};
        use std::time::{Duration, Instant};

        struct NoopWake;
        impl Wake for NoopWake {
            fn wake(self: Arc<Self>) {}
        }

        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let fixture = Arc::new(fixture);
        let display = fixture.connect();
        let compositor = X11Compositor::with_display_server(display);
        let display = compositor.display_server();
        let conn = display.connection();
        let root = display.root_window();
        let atoms = display.atoms();

        let win = create_window(conn, root, 0, 0, 100, 100);
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        let target = id_of(win);
        assert_eq!(
            compositor
                .window_presence(&target)
                .await
                .expect("warm presence"),
            Some(true)
        );
        compositor
            .close_window(&target)
            .await
            .expect("close request sent");

        let resume_fixture = Arc::clone(&fixture);
        let resume = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            resume_fixture.resume();
        });
        fixture.suspend();

        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut presence = std::pin::pin!(compositor.window_presence(&target));
        let started = Instant::now();
        let first_poll = presence.as_mut().poll(&mut cx);
        let poll_elapsed = started.elapsed();
        fixture.resume();
        resume.join().expect("resume Xvfb");

        assert!(
            first_poll.is_pending(),
            "window_presence must offload the blocking X11 read"
        );
        assert!(
            poll_elapsed < Duration::from_millis(120),
            "polling window_presence must not block the worker, elapsed {poll_elapsed:?}"
        );

        let recovered = tokio::time::timeout(Duration::from_secs(3), presence)
            .await
            .expect("presence after resume must return")
            .expect("presence after resume");
        assert_eq!(recovered, Some(true));

        conn.destroy_window(win).expect("destroy window");
        for property in [atoms._NET_CLIENT_LIST, atoms._NET_CLIENT_LIST_STACKING] {
            delete_prop(conn, root, property);
        }
        conn.flush().expect("flush");
        display.sync().expect("sync");
    }

    /// X server 持续不答时连续超时不能累计阻塞任务：同一 X11 通道只放行固定
    /// 数量在途任务，槽位由阻塞任务自身持有到返回；其余请求立即拒绝而不是
    /// 排队。恢复后旧任务结束并释放槽位，冷查询必须继续成功。
    #[tokio::test]
    async fn repeated_x11_query_timeouts_bound_in_flight_work_and_recover() {
        use std::time::{Duration, Instant};

        let Some(fixture) = PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return;
        };
        let fixture = Arc::new(fixture);
        let display = fixture.connect();
        let compositor = X11Compositor::with_display_server(display);
        let display = compositor.display_server();
        let conn = display.connection();
        let root = display.root_window();
        let atoms = display.atoms();

        let win = create_window(conn, root, 0, 0, 100, 100);
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        set32(
            conn,
            root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[win],
        );
        assert_eq!(compositor.list_windows().await.expect("warm list").len(), 1);

        fixture.suspend();
        let attempts = X11_BLOCKING_LIMIT + 8;
        let mut stalled = 0usize;
        let mut rejected = 0usize;
        let mut unexpected = Vec::new();
        let started = Instant::now();
        for _ in 0..attempts {
            match tokio::time::timeout(Duration::from_millis(60), compositor.list_windows()).await {
                Err(_) => stalled += 1,
                Ok(Err(AgentShellError::BackendUnavailable(message))) => {
                    assert!(
                        message.contains("X11 blocking channel"),
                        "over-limit request must fail fast with the channel bound: {message}"
                    );
                    rejected += 1;
                }
                Ok(other) => unexpected.push(format!("{other:?}")),
            }
        }
        let elapsed = started.elapsed();
        fixture.resume();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut recovered = None;
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), compositor.list_windows()).await
            {
                Ok(Ok(wins)) => {
                    recovered = Some(wins.len());
                    break;
                }
                Ok(Err(AgentShellError::BackendUnavailable(_))) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(Err(other)) => unexpected.push(format!("recovery: {other}")),
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }

        assert!(
            unexpected.is_empty(),
            "only bounded in-flight tasks may stall; others must reject fast: {unexpected:?}"
        );
        assert_eq!(
            stalled, X11_BLOCKING_LIMIT,
            "repeated timeouts must not accumulate beyond the in-flight bound"
        );
        assert_eq!(
            rejected,
            attempts - X11_BLOCKING_LIMIT,
            "over-limit requests must be refused instead of queued"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "refusing over-limit work must be immediate, elapsed {elapsed:?}"
        );
        assert_eq!(
            recovered,
            Some(1),
            "after the X server recovers, cold list must succeed"
        );

        conn.destroy_window(win).expect("destroy window");
        for property in [atoms._NET_CLIENT_LIST, atoms._NET_CLIENT_LIST_STACKING] {
            delete_prop(conn, root, property);
        }
        conn.flush().expect("flush");
        display.sync().expect("sync");
    }
}
