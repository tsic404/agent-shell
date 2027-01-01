//! 桌面环境检测与后端装配入口（设计文档 §16.1–§16.3）。
//!
//! 判定顺序（C-030，不可调换）：`XDG_CURRENT_DESKTOP` 环境变量 → 合成器实例签名
//! → 会话总线服务名兜底（SSH 无显示会话也能连 session bus）→ X11
//! `_NET_SUPPORTING_WM_CHECK` → 纯终端（tty 且无 WAYLAND_DISPLAY/DISPLAY）。
//! **DDE 判断必须在 KDE 之前**——deepin-kwin 注册 `org.kde.KWin` 但
//! `XDG_CURRENT_DESKTOP=Deepin`。全部失败兜底返回 [`DesktopEnvironment::Unknown`]。
//! 总线服务可能来自已退出的另一桌面环境（用户级服务残留），原生 X11 会话里
//! 命中须与窗口管理器一致才采信，见 [`dbus_hit_matches_wm`]。

use std::env;
use std::path::Path;

use crate::error::{AgentShellError, Result};
use crate::types::DesktopEnvironment;

/// DE 检测结果 + 诊断信息（供 `agent-shell doctor` 的「DE 检测」行渲染，§16.3）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectionReport {
    /// 判定出的桌面环境。
    pub de: DesktopEnvironment,
    /// 命中的信号来源（如 "XDG_CURRENT_DESKTOP" / "dbus:org.kde.KWin" / "_NET_SUPPORTING_WM_CHECK" / "tty"）。
    pub source: &'static str,
}

impl DetectionReport {
    /// doctor 输出形态：`✓ DE 检测 : DDE (Wayland, dbus:org.deepin.dde.Audio1)` 的数据部分。
    ///
    /// 会话口径经注入上下文判定，与 `report.de` 的信号源一致，doctor 可测。
    fn summary_with(&self, ctx: &dyn DetectionContext) -> String {
        let session = if ctx.wayland_endpoint() {
            "Wayland"
        } else if ctx.env("DISPLAY").is_some() {
            "X11"
        } else if ctx.is_tty() {
            "TTY"
        } else {
            "unknown-session"
        };
        format!("{} ({}, {})", self.de, session, self.source)
    }
}
/// 检测上下文：环境变量读取 + D-Bus 服务探测 + session bus 可达性，均可注入以便单元测试。
trait DetectionContext {
    fn env(&self, key: &str) -> Option<String>;
    fn dbus_service_exists(&self, name: &str) -> bool;
    fn session_bus_reachable(&self) -> bool;
    /// X11 窗口管理器身份；None = 探测不到（xprop 缺失或无 EWMH 窗口管理器）。
    fn x11_wm(&self) -> Option<DesktopEnvironment>;
    fn is_tty(&self) -> bool;
    /// 当前 Wayland 会话是否公告 C-036 共享窗口协议。
    fn wl_shared_window_protocol(&self) -> bool;
    /// 当前会话是否有 Wayland 显示端点（含继承的 `WAYLAND_SOCKET`）。
    fn wayland_endpoint(&self) -> bool {
        self.env("WAYLAND_DISPLAY").is_some() || self.env("WAYLAND_SOCKET").is_some()
    }
}

/// 真实进程环境的检测上下文。
struct SystemContext;

impl DetectionContext for SystemContext {
    fn env(&self, key: &str) -> Option<String> {
        env::var(key).ok().filter(|v| !v.is_empty())
    }

    fn dbus_service_exists(&self, name: &str) -> bool {
        dbus_service_exists(name)
    }

    fn session_bus_reachable(&self) -> bool {
        // `busctl --user` 经 $DBUS_SESSION_BUS_ADDRESS 或 $XDG_RUNTIME_DIR/bus
        // （systemd user bus）解析地址；两者皆缺则连不上 user bus，探测必然
        // 失败——返回 false 跳过探测，避免 TTY/CI 场景无效 fork+exec。
        if self.env("DBUS_SESSION_BUS_ADDRESS").is_some() {
            return true;
        }
        self.env("XDG_RUNTIME_DIR")
            .map(|dir| Path::new(&dir).join("bus").exists())
            .unwrap_or(false)
    }

    fn x11_wm(&self) -> Option<DesktopEnvironment> {
        detect_x11_wm()
    }

    fn is_tty(&self) -> bool {
        is_tty_session()
    }

    fn wl_shared_window_protocol(&self) -> bool {
        if !self.wayland_endpoint() {
            return false;
        }
        crate::wayland_session::shared_window_protocol()
    }

    fn wayland_endpoint(&self) -> bool {
        if env::var_os("WAYLAND_SOCKET").is_some() {
            crate::wayland_session::mark_inherited_socket_seen();
            return true;
        }
        self.env("WAYLAND_DISPLAY").is_some() || crate::wayland_session::inherited_socket_seen()
    }
}

/// 共享窗口协议接口名（C-036）。
const SHARED_WINDOW_PROTOCOL: &str = crate::wayland_session::SHARED_WINDOW_PROTOCOL;

/// 检测桌面环境（设计 §16.1 判定顺序原样落地）。
pub fn detect_desktop_environment() -> DesktopEnvironment {
    detect_report(&SystemContext).de
}

/// 检测并渲染 doctor「DE 检测」行数据部分：`DDE (Wayland, XDG_CURRENT_DESKTOP)`。
pub fn detect_report_for_doctor() -> String {
    detect_report(&SystemContext).summary_with(&SystemContext)
}

/// 按 C-030 判定顺序执行检测，返回带信号来源的报告。
fn detect_report(ctx: &dyn DetectionContext) -> DetectionReport {
    // 1. XDG_CURRENT_DESKTOP 环境变量（首要信号）
    if let Some(current) = ctx.env("XDG_CURRENT_DESKTOP") {
        if let Some(de) = desktop_from_xdg(&current) {
            return DetectionReport {
                de,
                source: "XDG_CURRENT_DESKTOP",
            };
        }
    }

    // 2. 合成器实例签名（Wayland 合成器自报，无需显示连接）。
    if ctx.env("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return DetectionReport {
            de: DesktopEnvironment::Hyprland,
            source: "HYPRLAND_INSTANCE_SIGNATURE",
        };
    }

    // 3. 会话总线服务名兜底（不依赖 WAYLAND_DISPLAY/DISPLAY——SSH 无显示
    //    会话也能连 session bus 探测）。DDE 判断必须在 KDE 之前：
    //    deepin-kwin 注册 org.kde.KWin 但属于 DDE（§16.1 / §10.2）。
    //    session bus 可达才探测——TTY/CI 无 user bus 时零子进程，避免无效
    //    fork+exec（busctl --user 经 $DBUS_SESSION_BUS_ADDRESS /
    //    $XDG_RUNTIME_DIR/bus 解析）。
    let is_native_x11 = ctx.env("DISPLAY").is_some() && !ctx.wayland_endpoint();
    // WM 身份只探测一次：矛盾的总线命中被拒后，X11 分支复用同一结果。
    let mut wm_identity: Option<Option<DesktopEnvironment>> = None;
    if ctx.session_bus_reachable() {
        if let Some((de, source)) = dbus_desktop(ctx) {
            let is_confirmed = !is_native_x11 || {
                let wm = *wm_identity.get_or_insert_with(|| ctx.x11_wm());
                dbus_hit_matches_wm(de, wm)
            };
            if is_confirmed {
                return DetectionReport { de, source };
            }
        }
    }

    // 4. 通用 wlroots（C-030）：全部具名检测未命中后，当前 Wayland 会话公告
    //    C-036 共享窗口协议才命中；仅有 Wayland 端点或无关协议不足以命中。
    let wayland_session = ctx.wayland_endpoint();
    if wayland_session && ctx.wl_shared_window_protocol() {
        return DetectionReport {
            de: DesktopEnvironment::WLRWayland,
            source: SHARED_WINDOW_PROTOCOL,
        };
    }

    // 5. X11 会话：检查 DISPLAY + WM。实际 Wayland 会话同时有 XWayland 的
    //    X11 端点时不判作原生 X11（C-030）。
    if ctx.env("DISPLAY").is_some() && !wayland_session {
        let de = wm_identity
            .unwrap_or_else(|| ctx.x11_wm())
            .unwrap_or(DesktopEnvironment::X11Generic);
        return DetectionReport {
            de,
            source: "_NET_SUPPORTING_WM_CHECK",
        };
    }

    // 6. 纯终端（TTY）：无 Wayland/X11，无 DE
    //    判据：stdin/stdout 是 tty 且无 WAYLAND_DISPLAY/DISPLAY
    //    注：此处 WAYLAND_DISPLAY/DISPLAY 检查相对上方分支冗余（照抄 §16.1
    //    原文），保留以保证本分支独立成立、不依赖上游分支顺序。
    if ctx.is_tty() && !wayland_session && ctx.env("DISPLAY").is_none() {
        return DetectionReport {
            de: DesktopEnvironment::Tty,
            source: "tty",
        };
    }

    DetectionReport {
        de: DesktopEnvironment::Unknown,
        source: "none",
    }
}

/// XDG_CURRENT_DESKTOP 值 → 受支持桌面环境（大小写不敏感子串匹配）。
///
/// 顺序即优先级：deepin/dde 必须先于 kde，deepin-kwin 与 KWin 共享合成器名。
fn desktop_from_xdg(current: &str) -> Option<DesktopEnvironment> {
    let lower = current.to_lowercase();
    [
        ("deepin", DesktopEnvironment::DDE),
        ("dde", DesktopEnvironment::DDE),
        ("kde", DesktopEnvironment::KDE),
        ("plasma", DesktopEnvironment::KDE),
        ("gnome", DesktopEnvironment::GNOME),
        ("hyprland", DesktopEnvironment::Hyprland),
        ("sway", DesktopEnvironment::Sway),
        ("cosmic", DesktopEnvironment::Cosmic),
        ("xfce", DesktopEnvironment::XFCE),
        ("cinnamon", DesktopEnvironment::Cinnamon),
        ("budgie", DesktopEnvironment::Budgie),
        ("lxqt", DesktopEnvironment::LXQt),
        ("mate", DesktopEnvironment::MATE),
    ]
    .into_iter()
    .find(|(needle, _)| lower.contains(needle))
    .map(|(_, de)| de)
}

/// 会话总线服务名 → 桌面环境，按判定优先级返回首个命中。
///
/// DDE 双名服务优先（DDE25 `org.deepin.dde.*`、DDE20 `com.deepin.daemon.*`），
/// 其后 KDE、GNOME；deepin-kwin 同名 `org.kde.KWin` 由 DDE 先判覆盖。
fn dbus_desktop(ctx: &dyn DetectionContext) -> Option<(DesktopEnvironment, &'static str)> {
    [
        (
            "org.deepin.dde.Audio1",
            DesktopEnvironment::DDE,
            "dbus:org.deepin.dde.Audio1",
        ),
        (
            "com.deepin.daemon.Audio",
            DesktopEnvironment::DDE,
            "dbus:com.deepin.daemon.Audio",
        ),
        ("org.kde.KWin", DesktopEnvironment::KDE, "dbus:org.kde.KWin"),
        (
            "org.gnome.Shell",
            DesktopEnvironment::GNOME,
            "dbus:org.gnome.Shell",
        ),
    ]
    .into_iter()
    .find(|(name, _, _)| ctx.dbus_service_exists(name))
    .map(|(_, de, source)| (de, source))
}

/// 原生 X11 会话的总线命中是否被窗口管理器证实。
///
/// 会话总线上的服务可能来自已退出的另一桌面环境（用户级服务残留），单凭服务名
/// 会把非 DDE 会话判成 DDE。原生 X11 会话里 `_NET_SUPPORTING_WM_CHECK` 是当前
/// 会话的直接证据：命中须与 WM 一致才采信；探测不到 WM（无 xprop/无 EWMH）时
/// 保留命中。deepin-kwin 对外报 KWin 的 WM 名，故 DDE 命中允许 KDE 的 WM 名
/// （DDE 先于 KDE 的既有判定规则）。
fn dbus_hit_matches_wm(de: DesktopEnvironment, wm: Option<DesktopEnvironment>) -> bool {
    match wm {
        None => true,
        Some(wm) => wm == de || (de == DesktopEnvironment::DDE && wm == DesktopEnvironment::KDE),
    }
}

/// 对 session bus 做 name-has-owner 探测，判断 D-Bus 服务是否存在。
///
/// core 保持协议无关：不直接依赖 zbus，经 `busctl --user status <name>` 探测
/// （服务存在 exit 0 / 不存在或 busctl 缺失 exit 非 0，一律按不存在处理，
/// 检测失败兜底 Unknown）。注意必须带 `status` 子命令——busctl 把首个
/// 非选项参数当命令动词，缺子命令会报 `Unknown command verb`。
pub fn dbus_service_exists(name: &str) -> bool {
    std::process::Command::new("busctl")
        .args(["--user", "status", name])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}
/// 读 `_NET_SUPPORTING_WM_CHECK` 原子属性识别 X11 窗口管理器。
///
/// 经 `xprop -root` 读取 `_NET_SUPPORTING_WM_CHECK` → 子窗口 `_NET_WM_NAME`；
/// 无法识别时返回 None（调用方按 [`DesktopEnvironment::X11Generic`] 兜底）。
pub fn detect_x11_wm() -> Option<DesktopEnvironment> {
    let wm_name = || -> Option<String> {
        // 第一步：root 窗口属性给出 WM 所属的管理窗口 ID。
        // 不能带 `-id ""`（xprop 报 Invalid window id format 恒失败）。
        let out = std::process::Command::new("xprop")
            .args(["-root", "-notype", "_NET_SUPPORTING_WM_CHECK"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let win_id = parse_wm_check_window(&String::from_utf8_lossy(&out.stdout))?;

        let out = std::process::Command::new("xprop")
            .args(["-notype", "-id", &win_id, "_NET_WM_NAME"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_wm_name(&String::from_utf8_lossy(&out.stdout))
    }();

    wm_name.as_deref().map(classify_wm_name)
}

/// 从 `xprop -root -notype _NET_SUPPORTING_WM_CHECK` 输出取窗口 ID。
///
/// 输出形如 `_NET_SUPPORTING_WM_CHECK: window id # 0x400021`。
/// 异常输出（无 `window id #` 标记）返回 None——防御性解析，
/// 不假设 `#` 必然存在（`rsplit('#').next()` 对无 `#` 文本会返回整行）。
fn parse_wm_check_window(output: &str) -> Option<String> {
    let marker = "window id #";
    let idx = output.find(marker)?;
    let id = output[idx + marker.len()..].trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// 从 `xprop -id <win> _NET_WM_NAME` 输出取 WM 名（小写）。
///
/// 输出形如 `_NET_WM_NAME(UTF8_STRING) = "KWin"`；`= ` 缺失或值为空
/// 返回 None。
fn parse_wm_name(output: &str) -> Option<String> {
    let value = output.split("= ").nth(1)?.trim();
    let name = value.trim_matches('"').to_lowercase();
    (!name.is_empty()).then_some(name)
}
/// WM 名 → DE 分类。deepin/dde 分支必须在 kwin 之前：
/// deepin-kwin 的 `_NET_WM_NAME` 同样含 "kwin"（§16.1 DDE 先于 KDE）。
fn classify_wm_name(name: &str) -> DesktopEnvironment {
    let lower = name.to_lowercase();
    match lower.as_str() {
        n if n.contains("deepin") || n.contains("dde") => DesktopEnvironment::DDE,
        n if n.contains("kwin") => DesktopEnvironment::KDE,
        n if n.contains("gnome shell") || n.contains("mutter") => DesktopEnvironment::GNOME,
        n if n.contains("hyprland") => DesktopEnvironment::Hyprland,
        n if n.contains("sway") => DesktopEnvironment::Sway,
        _ => DesktopEnvironment::X11Generic,
    }
}

/// 基于 std 的纯终端判定（stdin 或 stdout 是 tty 即成立）。
///
/// `std::io::IsTerminal`（Rust 1.70+）内部即 isatty，且无需 unsafe。
pub fn is_tty_session() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() || std::io::stdout().is_terminal()
}

/// 后端装配入口（设计 §16.2）：match 分发到各合成器组件实现。
///
/// 各 `*Compositor` 具体实现由 T1 提供；T3c 阶段合成器 crate 尚未提供
/// `CompositorComponent` 实现，本函数保留 §16.2 match 骨架并以 `assemble`
/// 特性门控：
/// - 未启用（默认）：对全部 DE 返回 [`AgentShellError::UnsupportedDE`]。
/// - 启用：按骨架分发到具体后端；T1 就绪前各装配分支暂返回
///   [`AgentShellError::NotImplemented`]，非装配 DE 仍返回 `UnsupportedDE`。
#[cfg(not(feature = "assemble"))]
pub fn assemble_wm(
    de: DesktopEnvironment,
) -> Result<Box<dyn crate::component::CompositorComponent>> {
    Err(AgentShellError::UnsupportedDE(format!("{de:?}")))
}

#[cfg(feature = "assemble")]
pub fn assemble_wm(
    de: DesktopEnvironment,
) -> Result<Box<dyn crate::component::CompositorComponent>> {
    // §16.2 match 骨架：7 个装配 DE 分发到具体后端（`*Compositor::new()`
    // 由 T1 提供，就绪前暂以 NotImplemented 占位）；其余 DE 返回 UnsupportedDE。
    match de {
        DesktopEnvironment::DDE
        | DesktopEnvironment::KDE
        | DesktopEnvironment::GNOME
        | DesktopEnvironment::Hyprland
        | DesktopEnvironment::Sway
        | DesktopEnvironment::WLRWayland
        | DesktopEnvironment::X11Generic => Err(AgentShellError::NotImplemented(format!(
            "compositor backend for {de:?} lands with T1"
        ))),
        _ => Err(AgentShellError::UnsupportedDE(format!("{de:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 注入式检测上下文：环境变量来自表，D-Bus/X11/tty/session bus 可达性可编程。
    struct FakeCtx {
        envs: HashMap<&'static str, String>,
        dbus: Vec<&'static str>,
        bus_reachable: bool,
        tty: bool,
        x11_wm: Option<DesktopEnvironment>,
        wl_shared: bool,
    }

    impl FakeCtx {
        fn new(envs: &[(&'static str, &str)]) -> Self {
            Self {
                envs: envs.iter().map(|(k, v)| (*k, v.to_string())).collect(),
                dbus: Vec::new(),
                bus_reachable: false,
                tty: false,
                x11_wm: None,
                wl_shared: false,
            }
        }

        /// 注入 D-Bus 服务名，并假设 session bus 可达（探测门槛通过）。
        fn with_dbus(mut self, services: &[&'static str]) -> Self {
            self.dbus = services.to_vec();
            self.bus_reachable = true;
            self
        }
    }

    impl Default for FakeCtx {
        fn default() -> Self {
            Self::new(&[])
        }
    }

    impl DetectionContext for FakeCtx {
        fn env(&self, key: &str) -> Option<String> {
            self.envs.get(key).cloned()
        }

        fn dbus_service_exists(&self, name: &str) -> bool {
            self.dbus.contains(&name)
        }

        fn session_bus_reachable(&self) -> bool {
            self.bus_reachable
        }

        fn x11_wm(&self) -> Option<DesktopEnvironment> {
            self.x11_wm
        }

        fn is_tty(&self) -> bool {
            self.tty
        }

        fn wl_shared_window_protocol(&self) -> bool {
            self.wl_shared
        }
    }

    fn detect(ctx: &FakeCtx) -> DesktopEnvironment {
        detect_report(ctx).de
    }

    #[test]
    fn xdg_deepin_yields_dde_and_beats_kde() {
        // Deepin 会话：deepin-kwin 注册 org.kde.KWin 但 XDG_CURRENT_DESKTOP=Deepin。
        let ctx = FakeCtx::new(&[("XDG_CURRENT_DESKTOP", "Deepin")]).with_dbus(&["org.kde.KWin"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::DDE);
    }

    #[test]
    fn xdg_dde_alias_yields_dde_before_kde() {
        let ctx = FakeCtx::new(&[("XDG_CURRENT_DESKTOP", "DDE")]);
        assert_eq!(detect(&ctx), DesktopEnvironment::DDE);
    }

    #[test]
    fn xdg_kde_yields_kde() {
        let ctx = FakeCtx::new(&[("XDG_CURRENT_DESKTOP", "KDE")]);
        assert_eq!(detect(&ctx), DesktopEnvironment::KDE);

        let ctx = FakeCtx::new(&[("XDG_CURRENT_DESKTOP", "plasma")]);
        assert_eq!(detect(&ctx), DesktopEnvironment::KDE);
    }

    #[test]
    fn wayland_hyprland_signature_wins_without_xdg() {
        let ctx = FakeCtx::new(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("HYPRLAND_INSTANCE_SIGNATURE", "sig_173251"),
        ]);
        assert_eq!(detect(&ctx), DesktopEnvironment::Hyprland);
    }

    #[test]
    fn wayland_dbus_probe_resolves_kde_and_gnome() {
        let ctx = FakeCtx::new(&[("WAYLAND_DISPLAY", "wayland-0")]).with_dbus(&["org.gnome.Shell"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::GNOME);

        let ctx = FakeCtx::new(&[("WAYLAND_DISPLAY", "wayland-0")]).with_dbus(&["org.kde.KWin"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::KDE);
    }

    #[test]
    fn headless_ssh_dbus_probe_resolves_gnome() {
        // SSH 无显示会话：无 WAYLAND_DISPLAY/DISPLAY/XDG，仅 session bus 可达。
        let ctx = FakeCtx::default().with_dbus(&["org.gnome.Shell"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::GNOME);
    }

    #[test]
    fn headless_ssh_dbus_probe_resolves_dde_both_names() {
        // DDE25 主名 org.deepin.dde.Audio1。
        let ctx = FakeCtx::default().with_dbus(&["org.deepin.dde.Audio1"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::DDE);

        // DDE20 旧名 com.deepin.daemon.Audio。
        let ctx = FakeCtx::default().with_dbus(&["com.deepin.daemon.Audio"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::DDE);
    }

    #[test]
    fn dde_dbus_beats_kde_when_deepin_kwin_shares_name() {
        // deepin-kwin 同时注册 org.kde.KWin 与 deepin 音频服务——须判 DDE 而非 KDE。
        let ctx = FakeCtx::default().with_dbus(&["org.kde.KWin", "org.deepin.dde.Audio1"]);
        assert_eq!(detect(&ctx), DesktopEnvironment::DDE);
    }

    #[test]
    fn unreachable_session_bus_skips_dbus_probe() {
        // session bus 不可达时跳过 D-Bus 探测——即便臆造 dbus 名字也不命中，
        // 直接落到 DISPLAY/TTY 判定（SystemContext 靠可达性门槛拦下无效子进程）。
        let ctx = FakeCtx {
            dbus: vec!["org.gnome.Shell"],
            bus_reachable: false,
            ..FakeCtx::new(&[("DISPLAY", ":0")])
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::X11Generic);
    }

    #[test]
    fn x11_gnome_shell_bus_hit_is_confirmed_by_gnome_wm() {
        // X11 会话（DISPLAY=:0）且 WM 同为 GNOME：总线命中被证实，来源仍报总线。
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.gnome.Shell"]);
        ctx.x11_wm = Some(DesktopEnvironment::GNOME);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::GNOME);
        assert_eq!(report.source, "dbus:org.gnome.Shell");
    }

    #[test]
    fn x11_stale_dde_bus_services_do_not_override_wm() {
        // 复现：Xorg + openbox，XDG_CURRENT_DESKTOP 未设置，同一 user bus 上
        // 残留 DDE 服务。WM 是 openbox（X11Generic）→ 不得判 DDE。
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":2")]).with_dbus(&["org.deepin.dde.Audio1"]);
        ctx.x11_wm = Some(DesktopEnvironment::X11Generic);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::X11Generic);
        assert_eq!(report.source, "_NET_SUPPORTING_WM_CHECK");
    }

    #[test]
    fn x11_stale_gnome_bus_service_does_not_override_wm() {
        // 同类残留对非 DDE 服务同样成立：WM 判 KDE 时不得报 GNOME。
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.gnome.Shell"]);
        ctx.x11_wm = Some(DesktopEnvironment::KDE);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::KDE);
        assert_eq!(report.source, "_NET_SUPPORTING_WM_CHECK");
    }

    #[test]
    fn x11_deepin_wm_confirms_dde_bus_hit() {
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.deepin.dde.Audio1"]);
        ctx.x11_wm = Some(DesktopEnvironment::DDE);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(report.source, "dbus:org.deepin.dde.Audio1");
    }

    #[test]
    fn x11_deepin_kwin_wm_name_keeps_dde_bus_hit() {
        // deepin-kwin 对外报 KWin 的 WM 名：DDE 命中允许 KDE 的 WM 名。
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.deepin.dde.Audio1"]);
        ctx.x11_wm = Some(DesktopEnvironment::KDE);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(report.source, "dbus:org.deepin.dde.Audio1");
    }

    #[test]
    fn x11_unreadable_wm_keeps_dde_bus_hit() {
        // 无 xprop / 无 EWMH 的 X11 会话只能靠总线兜底，命中不得被丢弃。
        let ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.deepin.dde.Audio1"]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(report.source, "dbus:org.deepin.dde.Audio1");
    }

    #[test]
    fn three_no_env_plus_tty_yields_tty() {
        let ctx = FakeCtx {
            tty: true,
            ..FakeCtx::default()
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::Tty);
    }

    #[test]
    fn fully_empty_context_yields_unknown() {
        // 非 tty 且无任何显示服务器信号 → Unknown。
        assert_eq!(detect(&FakeCtx::default()), DesktopEnvironment::Unknown);
    }

    #[test]
    fn x11_display_uses_wm_check_result() {
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]);
        ctx.x11_wm = Some(DesktopEnvironment::KDE);
        assert_eq!(detect(&ctx), DesktopEnvironment::KDE);
    }

    #[test]
    fn detection_report_summary_formats_for_doctor() {
        let ctx = FakeCtx::new(&[
            ("XDG_CURRENT_DESKTOP", "Deepin"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(report.source, "XDG_CURRENT_DESKTOP");
        assert!(
            report.summary_with(&ctx).starts_with("DDE (Wayland,"),
            "{}",
            report.summary_with(&ctx)
        );
    }

    #[test]
    fn assemble_wm_rejects_non_assemblable_des() {
        // 验收：8 个非装配 DE 返回 AgentShellError::UnsupportedDE。
        for de in [
            DesktopEnvironment::Budgie,
            DesktopEnvironment::XFCE,
            DesktopEnvironment::Cinnamon,
            DesktopEnvironment::Cosmic,
            DesktopEnvironment::LXQt,
            DesktopEnvironment::MATE,
            DesktopEnvironment::Tty,
            DesktopEnvironment::Unknown,
        ] {
            let err = match assemble_wm(de) {
                Err(e) => e,
                Ok(_) => panic!("{de:?}: expected UnsupportedDE, got backend"),
            };
            assert!(
                matches!(&err, AgentShellError::UnsupportedDE(_)),
                "{de:?}: unexpected error {err:?}"
            );
        }
    }

    #[cfg(feature = "assemble")]
    #[test]
    fn assemble_wm_placeholder_for_assemblable_des() {
        // 7 个装配 DE：T1 就绪前返回 NotImplemented 占位（两种 feature 配置一致）。
        for de in [
            DesktopEnvironment::DDE,
            DesktopEnvironment::KDE,
            DesktopEnvironment::GNOME,
            DesktopEnvironment::Hyprland,
            DesktopEnvironment::Sway,
            DesktopEnvironment::WLRWayland,
            DesktopEnvironment::X11Generic,
        ] {
            let err = match assemble_wm(de) {
                Err(e) => e,
                Ok(_) => panic!("{de:?}: expected placeholder error, got backend"),
            };
            assert!(
                matches!(&err, AgentShellError::NotImplemented(_)),
                "{de:?}: unexpected error {err:?}"
            );
        }
    }

    #[test]
    fn parse_wm_check_window_extracts_id() {
        let out = "_NET_SUPPORTING_WM_CHECK: window id # 0x400021\n";
        assert_eq!(parse_wm_check_window(out), Some("0x400021".to_string()));
    }

    #[test]
    fn parse_wm_check_window_rejects_malformed_output() {
        // 无 `window id #` 标记 → None（防御 rsplit 对无 # 文本返回整行）。
        assert_eq!(
            parse_wm_check_window("_NET_SUPPORTING_WM_CHECK: not found"),
            None
        );
        // 标记后为空 → None。
        assert_eq!(parse_wm_check_window("window id #   "), None);
        assert_eq!(parse_wm_check_window(""), None);
    }

    #[test]
    fn parse_wm_name_extracts_lowercase_name() {
        let out = "_NET_WM_NAME(UTF8_STRING) = \"KWin\"\n";
        assert_eq!(parse_wm_name(out), Some("kwin".to_string()));
    }

    #[test]
    fn parse_wm_name_rejects_missing_or_empty_value() {
        assert_eq!(parse_wm_name("_NET_WM_NAME(UTF8_STRING) = "), None);
        // 无 `= ` 分隔符（如属性缺失时的 `_NET_WM_NAME: not found.`）→ None。
        assert_eq!(parse_wm_name("_NET_WM_NAME: not found."), None);
        assert_eq!(parse_wm_name(""), None);
    }

    #[test]
    fn classify_wm_name_prefers_deepin_over_kwin() {
        // deepin-kwin 的 _NET_WM_NAME 含 "kwin"——DDE 判断必须先于 KDE（§16.1）。
        assert_eq!(classify_wm_name("deepin-kwin"), DesktopEnvironment::DDE);
        assert_eq!(classify_wm_name("dde-desktop"), DesktopEnvironment::DDE);
        assert_eq!(classify_wm_name("kwin"), DesktopEnvironment::KDE);
        assert_eq!(classify_wm_name("GNOME Shell"), DesktopEnvironment::GNOME);
        assert_eq!(classify_wm_name("mutter"), DesktopEnvironment::GNOME);
        assert_eq!(classify_wm_name("Hyprland"), DesktopEnvironment::Hyprland);
        assert_eq!(classify_wm_name("sway"), DesktopEnvironment::Sway);
        // 未知名兜底 X11Generic。
        assert_eq!(classify_wm_name("icewm"), DesktopEnvironment::X11Generic);
    }

    #[test]
    fn dde_x11_with_kde_declaration_still_reports_dde_x11() {
        let ctx = FakeCtx::new(&[("XDG_CURRENT_DESKTOP", "Deepin:KDE"), ("DISPLAY", ":0")]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(report.source, "XDG_CURRENT_DESKTOP");
        assert_eq!(report.summary_with(&ctx), "DDE (X11, XDG_CURRENT_DESKTOP)");
    }

    #[test]
    fn dde_bus_hit_with_kde_wm_name_stays_dde_x11() {
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]).with_dbus(&["org.deepin.dde.Audio1"]);
        ctx.x11_wm = Some(DesktopEnvironment::KDE);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(
            report.summary_with(&ctx),
            "DDE (X11, dbus:org.deepin.dde.Audio1)"
        );
    }

    #[test]
    fn dde_wayland_with_xwayland_endpoint_reports_dde_wayland() {
        let ctx = FakeCtx::new(&[
            ("XDG_CURRENT_DESKTOP", "Deepin"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
        ]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::DDE);
        assert_eq!(
            report.summary_with(&ctx),
            "DDE (Wayland, XDG_CURRENT_DESKTOP)"
        );
    }

    #[test]
    fn bus_only_dde_wayland_reports_dde_from_session_bus() {
        // 无桌面变量与签名，仅会话总线双服务名；两条服务名都必须判 DDE/Wayland。
        for name in ["org.deepin.dde.Audio1", "com.deepin.daemon.Audio"] {
            let ctx = FakeCtx::new(&[("WAYLAND_DISPLAY", "wayland-0")]).with_dbus(&[name]);
            let report = detect_report(&ctx);
            assert_eq!(report.de, DesktopEnvironment::DDE, "{name}");
            let source = format!("dbus:{name}");
            assert_eq!(report.source, source.as_str(), "{name}");
            assert_eq!(
                report.summary_with(&ctx),
                format!("DDE (Wayland, {source})"),
                "{name}"
            );
        }
    }

    #[test]
    fn named_wayland_sessions_report_own_name_and_wayland() {
        let ctx = FakeCtx::new(&[
            ("HYPRLAND_INSTANCE_SIGNATURE", "sig_1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::Hyprland);
        assert_eq!(
            report.summary_with(&ctx),
            "Hyprland (Wayland, HYPRLAND_INSTANCE_SIGNATURE)"
        );

        let ctx = FakeCtx::new(&[
            ("XDG_CURRENT_DESKTOP", "sway"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::Sway);
        assert_eq!(
            report.summary_with(&ctx),
            "Sway (Wayland, XDG_CURRENT_DESKTOP)"
        );
    }

    #[test]
    fn x11_named_wm_and_generic_fallback_report_expected_summaries() {
        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]);
        ctx.x11_wm = Some(DesktopEnvironment::KDE);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::KDE);
        assert_eq!(
            report.summary_with(&ctx),
            "KDE (X11, _NET_SUPPORTING_WM_CHECK)"
        );

        let mut ctx = FakeCtx::new(&[("DISPLAY", ":0")]);
        ctx.x11_wm = Some(DesktopEnvironment::GNOME);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::GNOME);
        assert_eq!(
            report.summary_with(&ctx),
            "GNOME (X11, _NET_SUPPORTING_WM_CHECK)"
        );

        let ctx = FakeCtx::new(&[("DISPLAY", ":0")]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::X11Generic);
        assert_eq!(
            report.summary_with(&ctx),
            "X11Generic (X11, _NET_SUPPORTING_WM_CHECK)"
        );
    }

    #[test]
    fn tty_without_display_reports_tty_summary() {
        let ctx = FakeCtx {
            tty: true,
            ..Default::default()
        };
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::Tty);
        assert_eq!(report.summary_with(&ctx), "Tty (TTY, tty)");
    }

    #[test]
    fn wayland_shared_protocol_yields_generic_wlroots_summary() {
        // C-030：具名检测全部未命中后，当前 Wayland 会话公告共享窗口协议
        // 才判通用 wlroots，源码标明协议名，展示名固定为 wlroots。
        let ctx = FakeCtx {
            wl_shared: true,
            ..FakeCtx::new(&[("WAYLAND_DISPLAY", "wayland-0")])
        };
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::WLRWayland);
        assert_eq!(report.source, SHARED_WINDOW_PROTOCOL);
        assert_eq!(
            report.summary_with(&ctx),
            "wlroots (Wayland, zwlr_foreign_toplevel_manager_v1)"
        );
    }

    #[test]
    fn named_detection_wins_over_shared_window_protocol() {
        // 具名桌面（XDG/签名/D-Bus）优先于通用协议兜底，共享协议不改变
        // 具名会话结果。
        let ctx = FakeCtx {
            wl_shared: true,
            ..FakeCtx::new(&[
                ("XDG_CURRENT_DESKTOP", "sway"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ])
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::Sway);

        let ctx = FakeCtx {
            wl_shared: true,
            ..FakeCtx::new(&[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("HYPRLAND_INSTANCE_SIGNATURE", "sig_1"),
            ])
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::Hyprland);
    }

    #[test]
    fn wayland_without_shared_protocol_is_not_generic_x11() {
        // XWayland 会话同时有 DISPLAY 与 WAYLAND_DISPLAY：无共享协议、无具名
        // 命中时既不得判原生 X11，也不得判 wlroots（C-030）。
        let ctx = FakeCtx::new(&[("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")]);
        assert_eq!(detect(&ctx), DesktopEnvironment::Unknown);
    }

    #[test]
    fn wayland_socket_without_shared_protocol_is_not_generic_x11() {
        // WAYLAND_SOCKET 同样是 Wayland 端点：即使有 XWayland DISPLAY，无命名
        // 命中且无共享协议时也不得判成原生/通用 X11（C-030）。
        let ctx = FakeCtx::new(&[("WAYLAND_SOCKET", "3"), ("DISPLAY", ":0")]);
        assert_eq!(detect(&ctx), DesktopEnvironment::Unknown);
    }

    #[test]
    fn wayland_socket_with_shared_protocol_yields_wlroots() {
        let ctx = FakeCtx {
            wl_shared: true,
            ..FakeCtx::new(&[("WAYLAND_SOCKET", "3")])
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::WLRWayland);
    }

    #[test]
    fn wayland_socket_with_xwayland_display_keeps_named_dbus_priority() {
        // 继承端点 + XWayland DISPLAY 仍是 Wayland 会话：具名 D-Bus 命中不被
        // 当成原生 X11 而要求 WM 证实，摘要也报 Wayland。WM 故意回报冲突的
        // X11 身份，确保旧的原生 X11 判定会让本断言失败。
        let mut ctx = FakeCtx::new(&[("WAYLAND_SOCKET", "3"), ("DISPLAY", ":0")])
            .with_dbus(&["org.gnome.Shell"]);
        ctx.x11_wm = Some(DesktopEnvironment::X11Generic);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::GNOME);
        assert_eq!(report.source, "dbus:org.gnome.Shell");
        assert_eq!(
            report.summary_with(&ctx),
            "GNOME (Wayland, dbus:org.gnome.Shell)"
        );
    }

    #[test]
    fn wayland_socket_without_shared_protocol_reports_wayland_summary() {
        let ctx = FakeCtx::new(&[("WAYLAND_SOCKET", "3"), ("DISPLAY", ":0")]);
        let report = detect_report(&ctx);
        assert_eq!(report.de, DesktopEnvironment::Unknown);
        assert_eq!(report.summary_with(&ctx), "Unknown (Wayland, none)");
    }

    #[test]
    fn shared_protocol_probe_outside_wayland_session_is_ignored() {
        // 没有 Wayland 端点时即便探测到协议声明也不判 wlroots。
        let ctx = FakeCtx {
            wl_shared: true,
            ..FakeCtx::new(&[("DISPLAY", ":0")])
        };
        assert_eq!(detect(&ctx), DesktopEnvironment::X11Generic);
    }
}
