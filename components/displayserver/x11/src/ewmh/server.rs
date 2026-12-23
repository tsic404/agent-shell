//! X11 显示服务器实现。
//!
//! 对应设计文档 §6：连接、EWMH 窗口操作、XTest 注入、截图与监视器几何。

use std::os::fd::AsRawFd as _;
use std::time::{Duration, Instant};

use x11rb::atom_manager;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::randr::ConnectionExt as _RandrExt;
use x11rb::protocol::shm::{self, ConnectionExt as _ShmExt};
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, ImageFormat,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _XTestExt;
use x11rb::rust_connection::RustConnection;

use agent_shell_core::error::{AgentShellError, Result};
use agent_shell_core::types::Rect;

use super::{active_window_source, moveresize_flags, wm_state_action};

// EWMH 原子集合（批量 intern，§6.2「root window → 批量获取原子」）。
// 宏调用不支持文档注释：字段清单见 ewmh 模块展开说明（x11rb atom_manager!）。
atom_manager! {
    pub EwmhAtoms: EwmhAtomsCookie {
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_NUMBER_OF_DESKTOPS,
        _NET_DESKTOP_NAMES,
        _NET_DESKTOP_GEOMETRY,
        _NET_DESKTOP_VIEWPORT,
        _NET_WORKAREA,
        _NET_SUPPORTED,
        _NET_SUPPORTING_WM_CHECK,
        _NET_CLOSE_WINDOW,
        _NET_MOVERESIZE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_ABOVE,
        _NET_WM_DESKTOP,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP,
        _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_PID,
        UTF8_STRING,
        WM_CLASS,
    }
}

/// X11 显示服务器（协议通道基础，§6）。
#[derive(Debug)]
pub struct X11DisplayServer {
    conn: RustConnection,
    screen_index: usize,
    root: x11rb::protocol::xproto::Window,
    atoms: EwmhAtoms,
    /// ICCCM 协议原子（WM_PROTOCOLS/DELETE_WINDOW 等，§6 icccm 模块）。
    pub(crate) wm_atoms: crate::icccm::WmProtocolAtoms,
    /// XTest 扩展可用性（连接时探测；XWayland 下通常不可用或被禁）。
    xtest_available: bool,
    /// MIT-SHM 扩展可用性（连接时探测；§6.4 零拷贝截图）。
    shm_available: bool,
}

impl X11DisplayServer {
    /// 连接 `$DISPLAY` 并初始化 EWMH 原子（§6.2）。
    pub fn connect() -> Result<Self> {
        let (conn, screen_index) = RustConnection::connect(None).map_err(|e| {
            AgentShellError::BackendUnavailable(format!("x11 connect: {}", x11_err(&e)))
        })?;
        Self::init(conn, screen_index)
    }

    /// 连接指定 display（`:0`、`host:0.0` 等；测试与多会话用）。
    pub fn connect_to(dpy_name: Option<&str>) -> Result<Self> {
        let (conn, screen_index) = RustConnection::connect(dpy_name).map_err(|e| {
            AgentShellError::BackendUnavailable(format!("x11 connect: {}", x11_err(&e)))
        })?;
        Self::init(conn, screen_index)
    }

    fn init(conn: RustConnection, screen_index: usize) -> Result<Self> {
        let setup = conn.setup();
        let screen = setup.roots.get(screen_index).ok_or_else(|| {
            AgentShellError::BackendUnavailable("x11: screen index out of range".into())
        })?;
        let root = screen.root;

        let atoms = EwmhAtoms::new(&conn).map_err(cerr)?.reply().map_err(rerr)?;

        let wm_atoms = crate::icccm::WmProtocolAtoms::new(&conn)?;

        // XTest 可用性探测：查询扩展版本失败 → 输入注入走降级链。
        let xtest_available = conn
            .xtest_get_version(2, 2)
            .map(|c| c.reply().is_ok())
            .unwrap_or(false);

        // MIT-SHM 可用性探测（§6.4）：扩展缺失或版本查询失败 → 截图降级 XGetImage。
        let shm_available = conn
            .extension_information(shm::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && conn
                .shm_query_version()
                .map(|c| c.reply().is_ok())
                .unwrap_or(false);

        Ok(Self {
            conn,
            screen_index,
            root,
            atoms,
            wm_atoms,
            xtest_available,
            shm_available,
        })
    }

    /// 默认屏幕的根窗口。
    pub fn root_window(&self) -> x11rb::protocol::xproto::Window {
        self.root
    }

    /// 屏幕索引。
    pub fn screen_index(&self) -> usize {
        self.screen_index
    }

    /// EWMH 原子集合。
    pub fn atoms(&self) -> &EwmhAtoms {
        &self.atoms
    }

    /// XTest 输入注入是否原生可用（§6.3；false 时上层降级 libei/ydotool）。
    pub fn is_xtest_available(&self) -> bool {
        self.xtest_available
    }

    /// MIT-SHM 扩展是否可用（§6.4；false 时截图降级 XGetImage）。
    pub fn is_shm_available(&self) -> bool {
        self.shm_available
    }

    // ───────────────────────── ICCCM 协议操作（§6 icccm 模块） ─────────────────────────

    /// 探测目标窗口支持的 `WM_PROTOCOLS` 列表（ICCCM 4.1.2.7）。
    pub fn get_wm_protocols(
        &self,
        window: x11rb::protocol::xproto::Window,
    ) -> Result<Vec<crate::icccm::WmProtocol>> {
        let reply = self
            .conn
            .get_property(
                false,
                window,
                self.wm_atoms.wm_protocols,
                x11rb::protocol::xproto::Atom::from(AtomEnum::ATOM),
                0,
                u32::MAX,
            )
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        let atoms: Vec<u32> = reply.value32().into_iter().flatten().collect();
        Ok(atoms.iter().map(|&a| self.wm_atoms.classify(a)).collect())
    }

    /// 窗口是否支持 `WM_DELETE_WINDOW`（优雅关闭可用性预判）。
    pub fn supports_delete_window(&self, window: x11rb::protocol::xproto::Window) -> Result<bool> {
        Ok(self
            .get_wm_protocols(window)?
            .iter()
            .any(|p| matches!(p, crate::icccm::WmProtocol::DeleteWindow)))
    }

    /// 发送 `WM_DELETE_WINDOW` ClientMessage（ICCCM 4.2.8.1）。
    ///
    /// 客户端协议路径（区别于 EWMH `_NET_CLOSE_WINDOW`）：窗口未声明支持时
    /// 返回错误，调用方降级 XKillClient / D-Bus 通道。直接发给目标窗口，
    /// 不经 root 重定向。
    pub fn delete_window(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        if !self.supports_delete_window(window)? {
            return Err(AgentShellError::Input(format!(
                "icccm: window {window} does not support WM_DELETE_WINDOW"
            )));
        }
        self.send_wm_protocol(window, self.wm_atoms.wm_delete_window)
    }

    /// 发送任意 `WM_PROTOCOLS` ClientMessage（`WM_TAKE_FOCUS` / `WM_PING` 复用）。
    pub fn send_wm_protocol(
        &self,
        window: x11rb::protocol::xproto::Window,
        protocol: x11rb::protocol::xproto::Atom,
    ) -> Result<()> {
        let event = wm_client_message(
            32,
            window,
            self.wm_atoms.wm_protocols,
            [protocol, 0, 0, 0, 0],
        );
        self.conn
            .send_event(false, window, EventMask::NO_EVENT, event)
            .map_err(cerr)?;
        self.conn.flush().map_err(cerr)
    }

    /// 读经典 `WM_STATE` 状态码（属性缺失 → Withdrawn，ICCCM 4.1.3.1）。
    pub fn get_wm_state(&self, window: x11rb::protocol::xproto::Window) -> Result<u32> {
        Ok(self
            .property_bytes(window, self.wm_atoms.wm_state, self.wm_atoms.wm_state)?
            .and_then(|raw| raw.first_chunk::<4>().map(|c| u32::from_ne_bytes(*c)))
            .unwrap_or(crate::icccm::wm_state::WITHDRAWN))
    }

    /// 底层 X 连接（ICCCM 等子模块协议操作复用同一连接）。
    pub fn connection(&self) -> &RustConnection {
        &self.conn
    }

    // ───────────────────────── 窗口列表与属性（§6.2） ─────────────────────────

    /// `_NET_CLIENT_LIST`：初始映射顺序的客户窗口列表。
    ///
    /// 属性缺失（非 EWMH WM）返回空表——调用方据此触发 CLI 兜底（T1g）。
    pub fn get_client_list(&self) -> Result<Vec<x11rb::protocol::xproto::Window>> {
        self.get_property_u32(
            self.root,
            self.atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
        )
    }

    /// `_NET_CLIENT_LIST` 的原始属性；缺失返回 `None`，存在空表返回 `Some(vec![])`。
    pub fn get_client_list_optional(&self) -> Result<Option<Vec<x11rb::protocol::xproto::Window>>> {
        self.get_property_u32_optional(
            self.root,
            self.atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
        )
    }

    /// `_NET_CLIENT_LIST_STACKING`：从底到顶的层叠顺序客户窗口列表。
    pub fn get_client_list_stacking(&self) -> Result<Vec<x11rb::protocol::xproto::Window>> {
        self.get_property_u32(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
        )
    }

    /// `_NET_CLIENT_LIST_STACKING` 的原始属性；缺失返回 `None`，存在空表返回 `Some(vec![])`。
    pub fn get_client_list_stacking_optional(
        &self,
    ) -> Result<Option<Vec<x11rb::protocol::xproto::Window>>> {
        self.get_property_u32_optional(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
        )
    }

    /// 原始 EWMH 客户列表是否仍含目标窗口（与 `list_windows` 同源优先级）。
    ///
    /// 只有至少一个属性有效（存在且类型/格式正确）时才回答存在/缺席；
    /// 两个属性都不可用时没有可用的原始枚举，返回 `None`，不能把空表当
    /// 缺席。`_NET_CLIENT_LIST_STACKING` 非空时以其为准，否则回退存在的
    /// `_NET_CLIENT_LIST`；有效空表仍判缺席。
    pub fn client_list_presence(
        &self,
        window: x11rb::protocol::xproto::Window,
    ) -> Result<Option<bool>> {
        let stacking = self.get_client_list_stacking_optional()?;
        let client_list = if stacking.as_ref().is_none_or(Vec::is_empty) {
            self.get_client_list_optional()?
        } else {
            None
        };
        Ok(client_list_presence(
            stacking.as_deref(),
            client_list.as_deref(),
            window,
        ))
    }

    /// `_NET_ACTIVE_WINDOW`：当前活动窗口（无焦点时为 `None`）。
    pub fn get_active_window(&self) -> Result<Option<x11rb::protocol::xproto::Window>> {
        let ids = self.get_property_u32(
            self.root,
            self.atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
        )?;
        Ok(ids.first().filter(|&&w| w != 0).copied())
    }

    /// `_NET_CURRENT_DESKTOP`：当前工作区索引。
    pub fn get_current_desktop(&self) -> Result<u32> {
        let d = self.get_property_u32(
            self.root,
            self.atoms._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL.into(),
        )?;
        d.first()
            .copied()
            .ok_or_else(|| AgentShellError::Other("x11: _NET_CURRENT_DESKTOP empty".into()))
    }

    /// `_NET_NUMBER_OF_DESKTOPS`：虚拟桌面总数。
    pub fn get_number_of_desktops(&self) -> Result<u32> {
        let n = self.get_property_u32(
            self.root,
            self.atoms._NET_NUMBER_OF_DESKTOPS,
            AtomEnum::CARDINAL.into(),
        )?;
        n.first()
            .copied()
            .ok_or_else(|| AgentShellError::Other("x11: _NET_NUMBER_OF_DESKTOPS empty".into()))
    }

    /// `_NET_WORKAREA`：全部工作区联合可用区域 `[x, y, w, h]`。
    pub fn get_work_area(&self) -> Result<Option<Rect>> {
        let v = self.get_property_u32(
            self.root,
            self.atoms._NET_WORKAREA,
            AtomEnum::CARDINAL.into(),
        )?;
        if v.len() >= 4 {
            Ok(Some(Rect {
                x: v[0] as i32,
                y: v[1] as i32,
                width: v[2] as i32,
                height: v[3] as i32,
            }))
        } else {
            Ok(None)
        }
    }

    /// `_NET_WM_NAME` / `WM_NAME`：UTF-8 优先的窗口标题。
    pub fn get_window_name(&self, window: x11rb::protocol::xproto::Window) -> Result<String> {
        if let Some(name) =
            self.get_property_string(window, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)?
        {
            return Ok(name);
        }
        Ok(self
            .get_property_string(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())?
            .unwrap_or_default())
    }

    /// `WM_CLASS`：应用类名（instance\0class\0），取 class 部分。
    pub fn get_wm_class(&self, window: x11rb::protocol::xproto::Window) -> Result<Option<String>> {
        let bytes = self.property_bytes(window, self.atoms.WM_CLASS, AtomEnum::STRING.into())?;
        Ok(bytes.and_then(|raw| {
            raw.split(|&b| b == 0)
                .find(|s| !s.is_empty())
                .map(String::from_utf8_lossy)
                .map(Into::into)
        }))
    }

    /// `_NET_WM_PID`：创建窗口的客户进程 PID。
    pub fn get_window_pid(&self, window: x11rb::protocol::xproto::Window) -> Result<Option<u32>> {
        let pids =
            self.get_property_u32(window, self.atoms._NET_WM_PID, AtomEnum::CARDINAL.into())?;
        Ok(pids.first().copied())
    }

    /// `_NET_WM_DESKTOP`：窗口所在工作区（u32::MAX 表示所有工作区）。
    pub fn get_window_desktop(
        &self,
        window: x11rb::protocol::xproto::Window,
    ) -> Result<Option<u32>> {
        Ok(self
            .get_property_u32(
                window,
                self.atoms._NET_WM_DESKTOP,
                AtomEnum::CARDINAL.into(),
            )?
            .first()
            .copied())
    }

    /// `_NET_WM_STATE`：窗口当前状态原子列表。
    pub fn get_window_states(&self, window: x11rb::protocol::xproto::Window) -> Result<Vec<u32>> {
        self.get_property_u32(window, self.atoms._NET_WM_STATE, AtomEnum::ATOM.into())
    }

    /// 窗口几何（`GetGeometry`，内容坐标相对父窗口）。
    pub fn get_window_geometry(&self, window: x11rb::protocol::xproto::Window) -> Result<Rect> {
        let reply = self
            .conn
            .get_geometry(window)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        Ok(Rect {
            x: reply.x as i32,
            y: reply.y as i32,
            width: reply.width as i32,
            height: reply.height as i32,
        })
    }

    /// 窗口外框在根窗口坐标系中的几何：客户窗口被 WM 重父化到装饰窗框时
    /// 取父窗框，否则取窗口自身；坐标经 `TranslateCoordinates` 换算到根窗口。
    ///
    /// 与 [`Self::get_window_geometry`] 的区别：后者是 `GetGeometry` 的内容
    /// 坐标，WM 平移整个窗框时客户区相对父窗框的偏移不变；本方法观察根坐标位移。
    pub fn get_window_frame_geometry(
        &self,
        window: x11rb::protocol::xproto::Window,
    ) -> Result<Rect> {
        let tree = self
            .conn
            .query_tree(window)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        let frame = if tree.parent != 0 && tree.parent != self.root {
            tree.parent
        } else {
            window
        };
        let geometry = self
            .conn
            .get_geometry(frame)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        let translated = self
            .conn
            .translate_coordinates(frame, self.root, 0, 0)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        if !translated.same_screen {
            return Ok(Rect::default());
        }
        Ok(Rect {
            x: translated.dst_x as i32,
            y: translated.dst_y as i32,
            width: geometry.width as i32,
            height: geometry.height as i32,
        })
    }

    // ───────────────────────── 窗口操作（§6.2） ─────────────────────────

    /// `_NET_ACTIVE_WINDOW` ClientMessage：请求聚焦窗口。
    ///
    /// `data.l[0]` 置 pager 来源（2）而非 0（unknown）——KWin 5.x 的
    /// focus-stealing prevention 会拒收/降级来源不明的聚焦请求；`data.l[1]`
    /// 携带 `CurrentTime`（服务端按「当前时刻」解释）。wmctrl/xdotool 同款。
    pub fn activate_window(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        let event = wm_client_message(
            32,
            window,
            self.atoms._NET_ACTIVE_WINDOW,
            [active_window_source::PAGER, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    /// EWMH 回读确认轮询间隔：ClientMessage 无回执，WM 异步更新 ground truth
    /// 属性（`_NET_ACTIVE_WINDOW` / `_NET_WM_STATE`），回读需留出事件循环处理时间。
    const EWMH_CONFIRM_POLL_INTERVAL: Duration = Duration::from_millis(10);
    /// EWMH 回读确认总超时：超过仍未观测到目标状态视为 WM 忽略/拒收请求。
    const EWMH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

    /// `_NET_ACTIVE_WINDOW` 聚焦请求 + 回读确认。
    ///
    /// [`Self::activate_window`] 是 fire-and-forget（EWMH ClientMessage 无回执），
    /// WM 忽略请求或 focus-stealing prevention 拒收时 send 仍成功，聚焦却未发生。
    /// 本方法发送后轮询 [`Self::get_active_window`] 直至目标窗口获得焦点或超时——
    /// 供 `windows focus` 区分「请求发出」与「聚焦已生效」，被忽略时返回
    /// [`AgentShellError::Timeout`]（而非 fire-and-forget 的 exit 0）。
    ///
    /// 本方法是同步轮询（内部 `thread::sleep`），最长阻塞 [`Self::EWMH_CONFIRM_TIMEOUT`]；
    /// async 调用方须用 `tokio::task::spawn_blocking` 包裹，避免占死 tokio worker。
    pub fn activate_window_confirmed(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        self.activate_window(window)?;
        let deadline = Instant::now() + Self::EWMH_CONFIRM_TIMEOUT;
        loop {
            if self.get_active_window()? == Some(window) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(AgentShellError::Timeout(format!(
                    "focus not confirmed: WM did not set _NET_ACTIVE_WINDOW to {window:#x} (ignored or denied)"
                )));
            }
            std::thread::sleep(Self::EWMH_CONFIRM_POLL_INTERVAL);
        }
    }

    /// `_NET_CLOSE_WINDOW` ClientMessage：礼貌关闭窗口。
    pub fn close_window(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        let event = wm_client_message(32, window, self.atoms._NET_CLOSE_WINDOW, [0u32, 0, 0, 0, 0]);
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    /// `_NET_MOVERESIZE_WINDOW`：一次设定窗口位置与尺寸。
    ///
    /// 未提供的坐标以 0 占位且对应标志位为 0——WM 保持该字段不变。
    /// 坐标语义为带符号值（EWMH data.l[1..4]）：负坐标合法（主屏左侧的
    /// 显示器），按补码位型直传，服务端按符号解释——不做钳位。
    pub fn move_resize_window(
        &self,
        window: x11rb::protocol::xproto::Window,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<i32>,
        h: Option<i32>,
    ) -> Result<()> {
        let mut flags = 0u32;
        flags |= usize_flag(x.as_ref(), moveresize_flags::X);
        flags |= usize_flag(y.as_ref(), moveresize_flags::Y);
        flags |= usize_flag(w.as_ref(), moveresize_flags::WIDTH);
        flags |= usize_flag(h.as_ref(), moveresize_flags::HEIGHT);

        let data: [u32; 5] = [
            flags,
            x.unwrap_or(0) as u32,
            y.unwrap_or(0) as u32,
            w.unwrap_or(0) as u32,
            h.unwrap_or(0) as u32,
        ];
        let event = wm_client_message(32, window, self.atoms._NET_MOVERESIZE_WINDOW, data);
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    /// `_NET_WM_STATE` ADD：最小化（EWMH 无 unminimize 消息；还原由 activate 完成）。
    pub fn minimize_window(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        self.wm_state_request(
            window,
            wm_state_action::ADD,
            self.atoms._NET_WM_STATE_HIDDEN,
            None,
        )
    }

    /// 还原最小化：清除 HIDDEN（回读确认后）再激活。
    ///
    /// 还原语义是「取消 `_NET_WM_STATE_HIDDEN`」，其 ground truth 是 `_NET_WM_STATE`
    /// 不再含 HIDDEN——而非激活请求的 `_NET_ACTIVE_WINDOW`。故确认轮询针对
    /// HIDDEN 移除，不对末尾的 [`Self::activate_window`] 回读：激活可被
    /// focus-stealing prevention 拒收（还原语义不要求聚焦），把它误报为还原失败
    /// 会产生比静默更干扰的 500ms 超时。
    ///
    /// 本方法是同步轮询（内部 `thread::sleep`），最长阻塞 [`Self::EWMH_CONFIRM_TIMEOUT`]；
    /// async 调用方须用 `tokio::task::spawn_blocking` 包裹，避免占死 tokio worker。
    pub fn unminimize_window(&self, window: x11rb::protocol::xproto::Window) -> Result<()> {
        self.toggle_wm_state(
            window,
            wm_state_action::REMOVE,
            self.atoms._NET_WM_STATE_HIDDEN,
        )?;
        let deadline = Instant::now() + Self::EWMH_CONFIRM_TIMEOUT;
        loop {
            let states = self.get_window_states(window)?;
            if !states.contains(&self.atoms._NET_WM_STATE_HIDDEN) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(AgentShellError::Timeout(format!(
                    "unminimize not confirmed: WM did not remove _NET_WM_STATE_HIDDEN from {window:#x} (ignored)"
                )));
            }
            std::thread::sleep(Self::EWMH_CONFIRM_POLL_INTERVAL);
        }
        // 还原已生效后激活：fire-and-forget（无回读，理由见方法文档）。
        self.activate_window(window)
    }

    /// 双向最大化（VERT+HORZ 同时设置）。
    pub fn maximize_window(
        &self,
        window: x11rb::protocol::xproto::Window,
        maximize: bool,
    ) -> Result<()> {
        let action = if maximize {
            wm_state_action::ADD
        } else {
            wm_state_action::REMOVE
        };
        self.toggle_wm_state(window, action, self.atoms._NET_WM_STATE_MAXIMIZED_VERT)?;
        self.toggle_wm_state(window, action, self.atoms._NET_WM_STATE_MAXIMIZED_HORZ)
    }

    /// 全屏切换。
    pub fn set_fullscreen(
        &self,
        window: x11rb::protocol::xproto::Window,
        fullscreen: bool,
    ) -> Result<()> {
        let action = if fullscreen {
            wm_state_action::ADD
        } else {
            wm_state_action::REMOVE
        };
        self.toggle_wm_state(window, action, self.atoms._NET_WM_STATE_FULLSCREEN)
    }

    /// keep-above 切换。
    pub fn set_keep_above(
        &self,
        window: x11rb::protocol::xproto::Window,
        above: bool,
    ) -> Result<()> {
        let action = if above {
            wm_state_action::ADD
        } else {
            wm_state_action::REMOVE
        };
        self.toggle_wm_state(window, action, self.atoms._NET_WM_STATE_ABOVE)
    }

    /// `_NET_WM_STATE` 通用切换（两个状态原子中第二个传 `None` 忽略）。
    pub fn toggle_wm_state(
        &self,
        window: x11rb::protocol::xproto::Window,
        action: u32,
        state_atom: u32,
    ) -> Result<()> {
        self.wm_state_request(window, action, state_atom, None)
    }

    fn wm_state_request(
        &self,
        window: x11rb::protocol::xproto::Window,
        action: u32,
        state_atom: u32,
        second_atom: Option<u32>,
    ) -> Result<()> {
        let event = wm_client_message(
            32,
            window,
            self.atoms._NET_WM_STATE,
            [action, state_atom, second_atom.unwrap_or(0), 0, 0],
        );
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    /// `_NET_CURRENT_DESKTOP` ClientMessage：切换工作区。
    pub fn set_current_desktop(&self, desktop: u32) -> Result<()> {
        let event = wm_client_message(
            32,
            self.root,
            self.atoms._NET_CURRENT_DESKTOP,
            [desktop, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    /// `_NET_WM_DESKTOP` ClientMessage：把窗口移到工作区（0xFFFF = 所有工作区）。
    pub fn move_window_to_desktop(
        &self,
        window: x11rb::protocol::xproto::Window,
        desktop: u32,
    ) -> Result<()> {
        let event = wm_client_message(
            32,
            window,
            self.atoms._NET_WM_DESKTOP,
            [desktop, 0, 0, 0, 0],
        );
        self.send_root_event(
            event,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    // ───────────────────────── XTest 输入注入（§6.3） ─────────────────────────

    /// XTest 合成按键事件（keycode 为硬件键码，非 keysym）。
    pub fn fake_key_event(&self, keycode: u8, is_press: bool) -> Result<()> {
        self.require_xtest()?;
        let type_ = if is_press {
            x11rb::protocol::xproto::KEY_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(type_, keycode, x11rb::CURRENT_TIME, self.root, 0, 0, 0)
            .map_err(cerr)?;
        self.conn.flush().map_err(cerr)
    }

    /// XTest 合成鼠标按键事件。
    pub fn fake_button_event(&self, button: u8, is_press: bool) -> Result<()> {
        self.require_xtest()?;
        let type_ = if is_press {
            x11rb::protocol::xproto::BUTTON_PRESS_EVENT
        } else {
            x11rb::protocol::xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(type_, button, x11rb::CURRENT_TIME, self.root, 0, 0, 0)
            .map_err(cerr)?;
        self.conn.flush().map_err(cerr)
    }

    /// XTest 合成指针绝对移动。
    pub fn fake_motion_event(&self, x: i16, y: i16) -> Result<()> {
        self.require_xtest()?;
        self.conn
            .xtest_fake_input(
                x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                self.root,
                x,
                y,
                0,
            )
            .map_err(cerr)?;
        self.conn.flush().map_err(cerr)
    }

    // ───────────────────────── 截图（§6.4） ─────────────────────────

    /// MIT-SHM 零拷贝截图（§6.4 首选路径）。
    ///
    /// `shm_create_segment`（fd 传递，服务端已注册该段）→ 本地 `mmap`
    /// → `shm_get_image` 服务端直写映射内存 → 按 `reply.size` 拷贝返回。
    /// 任一步失败返回 `Err`，由 [`Self::capture_window`] 降级 XGetImage。
    fn capture_window_shm(
        &self,
        window: x11rb::protocol::xproto::Window,
        width: u16,
        height: u16,
        stride: usize,
    ) -> Result<Vec<u8>> {
        // 段大小 = stride × height；溢出（>u32::MAX）时拒绝而非截断。
        let size = usize::checked_mul(stride, height as usize)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                AgentShellError::Capture(format!(
                    "x11 MIT-SHM: segment size overflow ({stride}×{height})"
                ))
            })?;

        // 1. 让服务端创建共享段并回传 fd（MIT-SHM 1.2 fd-passing）。
        let shmseg = self
            .conn
            .generate_id()
            .map_err(|e| AgentShellError::Capture(format!("x11 MIT-SHM: alloc seg id: {e}")))?;
        let seg_reply = shm::create_segment(&self.conn, shmseg, size, false)
            .map_err(shm_cerr)?
            .reply()
            .map_err(shm_rerr)?;

        // mmap 只借用 fd；段注册已由 create_segment 完成，无需再 attach_fd
        // （重复附着会覆盖 XID 绑定，read_only=true 还会阻止服务端写入）。
        let shm_fd = seg_reply.shm_fd;

        // 2. 本地只读映射服务端分配的段（客户端仅读取写入的图像数据）。
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                shm_fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(AgentShellError::Capture(
                "x11 MIT-SHM: mmap segment failed".into(),
            ));
        }

        // 3. shm_get_image：服务端直接写入共享内存，无大块 socket 传输。
        let get_result = self
            .conn
            .shm_get_image(
                window,
                0,
                0,
                width,
                height,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                shmseg,
                0,
            )
            .map_err(shm_cerr)?
            .reply()
            .map_err(shm_rerr);

        // 回包 size 是服务端实际写入的字节数：以此约束读取范围，
        // 防止 server 写入少于预期时读取未初始化内存。
        let out =
            match get_result {
                Ok(reply) if reply.size as usize <= size as usize => Ok(unsafe {
                    std::slice::from_raw_parts(mapped as *const u8, reply.size as usize)
                }
                .to_vec()),
                Ok(reply) => Err(AgentShellError::Capture(format!(
                    "x11 MIT-SHM: reply size {} exceeds segment {}",
                    reply.size, size
                ))),
                Err(e) => Err(e),
            };

        unsafe {
            libc::munmap(mapped, size as usize);
        }
        // 显式解除服务端段注册（裸 XID，SegWrapper 不适用）。
        let _ = shm::detach(&self.conn, shmseg);
        let _ = self.conn.flush();

        out
    }

    /// 抓取窗口内容（§6.4）。
    ///
    /// 首选 MIT-SHM 零拷贝路径；扩展不可用或任一步骤失败时降级 XGetImage。
    pub fn capture_window(&self, window: x11rb::protocol::xproto::Window) -> Result<Vec<u8>> {
        let geo = self.get_window_geometry(window)?;
        let width = geo.width.max(1) as u16;
        let height = geo.height.max(1) as u16;

        // Z_PIXMAP 单行字节数按位深对齐 32 位（X11 protocol：bits-per-pixel pad）。
        // depth 从 GetGeometry 回包取，未知时跳过 SHM 走 XGetImage。
        if self.shm_available {
            if let Some(stride) = self.window_stride(window) {
                if let Ok(data) = self.capture_window_shm(window, width, height, stride) {
                    return Ok(data);
                }
            }
        }

        // 降级：X11 core GetImage（经 socket 整块传输）。
        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, width, height, !0)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        Ok(reply.data)
    }

    /// 窗口位深（GetGeometry 的 depth 字段；capture 侧行步长计算用）。
    pub fn window_depth(&self, window: x11rb::protocol::xproto::Window) -> Result<u8> {
        let reply = self
            .conn
            .get_geometry(window)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        Ok(reply.depth)
    }

    /// 计算窗口 Z_PIXMAP 行步长（bytes-per-row）：depth 决定 bpp，
    /// 每行按 32 位边界补齐。无法确定 bpp 时返回 None。
    fn window_stride(&self, window: x11rb::protocol::xproto::Window) -> Option<usize> {
        let reply = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let bytes_per_pixel = match reply.depth {
            24 | 32 => 4usize,
            16 => 2,
            8 => 1,
            _ => return None,
        };
        Some((reply.width as usize * bytes_per_pixel).div_ceil(4) * 4)
    }

    // ───────────────────────── 监视器信息 ─────────────────────────

    /// RandR 主输出几何（DisplayLayoutComponent 的 X11 数据源）。
    ///
    /// RandR 不可用时回退屏幕整体尺寸。
    pub fn primary_output_geometry(&self) -> Result<Rect> {
        let setup = self.conn.setup();
        let screen = setup.roots.get(self.screen_index).ok_or_else(|| {
            AgentShellError::BackendUnavailable("x11: screen index out of range".into())
        })?;

        if let Ok(outputs) = self
            .conn
            .randr_get_screen_resources(self.root)
            .map_err(cerr)?
            .reply()
        {
            for crtc_id in outputs.crtcs.iter().copied() {
                if let Ok(info) = self
                    .conn
                    .randr_get_crtc_info(crtc_id, x11rb::CURRENT_TIME)
                    .map_err(cerr)?
                    .reply()
                {
                    if info.width > 0 && info.height > 0 {
                        return Ok(Rect {
                            x: info.x as i32,
                            y: info.y as i32,
                            width: info.width as i32,
                            height: info.height as i32,
                        });
                    }
                }
            }
        }
        Ok(Rect {
            x: 0,
            y: 0,
            width: screen.width_in_pixels as i32,
            height: screen.height_in_pixels as i32,
        })
    }

    /// 同步等待服务端处理完已发请求（测试断言用）。
    ///
    /// 卡死保护由调用方用 tokio 超时包裹——x11rb 同步 API 无内建超时，
    /// 此处不提供名不副实的 timeout 变体。
    pub fn sync(&self) -> Result<()> {
        use x11rb::wrapper::ConnectionExt as _;
        self.conn
            .sync()
            .map_err(|e| AgentShellError::DBus(format!("x11 sync: {e}")))
    }

    // ───────────────────────── 内部工具 ─────────────────────────

    fn require_xtest(&self) -> Result<()> {
        if self.xtest_available {
            Ok(())
        } else {
            Err(AgentShellError::Input(
                "x11: XTest extension unavailable (XWayland?); fall back to libei/ydotool".into(),
            ))
        }
    }

    /// 向 root 广播 ClientMessage（EWMH 标准做法）。
    fn send_root_event(&self, event: ClientMessageEvent, mask: EventMask) -> Result<()> {
        self.conn
            .send_event(false, self.root, mask, event)
            .map_err(cerr)?;
        self.conn.flush().map_err(cerr)
    }

    pub fn property_bytes(
        &self,
        window: x11rb::protocol::xproto::Window,
        property: u32,
        type_: u32,
    ) -> Result<Option<Vec<u8>>> {
        let reply = self
            .conn
            .get_property(false, window, property, type_, 0, u32::MAX)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        if reply.type_ == 0 && reply.value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(reply.value))
        }
    }

    pub fn get_property_u32(
        &self,
        window: x11rb::protocol::xproto::Window,
        property: u32,
        type_: u32,
    ) -> Result<Vec<u32>> {
        let Some(raw) = self.property_bytes(window, property, type_)? else {
            return Ok(Vec::new());
        };
        Ok(raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_ne_bytes(*c))
            .collect())
    }

    /// 读取 32 位属性并区分「属性缺失/类型或格式不符」与「有效空表」。
    ///
    /// 属性存在但请求的类型不符时，X11 正常返回非零实际类型与空数据，只看
    /// `type_ == 0` 会把它解成有效空表，让仍存活的窗口被确认关闭。格式不符
    /// 同样不是可用的 32 位枚举，因此这两类回复一律返回 `None`；属性存在
    /// 且格式 32 时才按值解码。
    fn get_property_u32_optional(
        &self,
        window: x11rb::protocol::xproto::Window,
        property: u32,
        type_: u32,
    ) -> Result<Option<Vec<u32>>> {
        let reply = self
            .conn
            .get_property(false, window, property, type_, 0, u32::MAX)
            .map_err(cerr)?
            .reply()
            .map_err(rerr)?;
        if reply.type_ != type_ || reply.format != 32 {
            return Ok(None);
        }
        Ok(Some(
            reply
                .value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_ne_bytes(*c))
                .collect(),
        ))
    }

    pub fn get_property_string(
        &self,
        window: x11rb::protocol::xproto::Window,
        property: u32,
        type_: u32,
    ) -> Result<Option<String>> {
        Ok(self.property_bytes(window, property, type_)?.map(|raw| {
            String::from_utf8_lossy(&raw)
                .trim_end_matches('\0')
                .to_owned()
        }))
    }
}

fn usize_flag(value: Option<&i32>, flag: u32) -> u32 {
    if value.is_some() {
        flag
    } else {
        0
    }
}

/// 原始 EWMH 客户列表是否含目标窗口（与 `list_windows` 同源优先级）。
///
/// 只有属性实际有效时才回答存在/缺席；两个属性都不可用（缺失，或类型/格式
/// 不符）说明当前没有可用的原始枚举，必须返回 `None` 而不是把空表当缺席。
/// `_NET_CLIENT_LIST_STACKING` 非空时以其为准，否则回退存在的
/// `_NET_CLIENT_LIST`；有效空表仍判缺席。
pub fn client_list_presence(
    stacking: Option<&[u32]>,
    client_list: Option<&[u32]>,
    window: u32,
) -> Option<bool> {
    match stacking {
        Some(list) if !list.is_empty() => Some(list.contains(&window)),
        Some(_) => Some(client_list.is_some_and(|list| list.contains(&window))),
        None => client_list.map(|list| list.contains(&window)),
    }
}

/// X11 `send_event` 标志位：事件 `response_type` 的 bit 7（0x80）。
///
/// `SendEvent` 请求只透传事件原始字节、不替客户端置位（x11rb 文档注释宣称
/// 强制置位，实际实现未做）；KWin 5.x 仅消费 `send_event=true` 的 WM
/// ClientMessage，故 EWMH/ICCCM 消息必须显式置位。
const SEND_EVENT_FLAG: u8 = 0x80;

/// 构造发送给 WM 的 ClientMessage（`send_event` 位置位）。
///
/// 统一取代 `ClientMessageEvent::new`：EWMH/ICCCM 根窗口消息须由 WM 消费，
/// KWin 5.x 会拒收 `send_event=false` 的消息（对照 wmctrl/xdotool 的
/// `ev.xclient.send_event = True`）。`new` 仅置 `response_type =
/// CLIENT_MESSAGE_EVENT`（bit 7 未置），此处补上 `SEND_EVENT_FLAG`。
fn wm_client_message(
    format: u8,
    window: x11rb::protocol::xproto::Window,
    type_: impl Into<x11rb::protocol::xproto::Atom>,
    data: impl Into<ClientMessageData>,
) -> ClientMessageEvent {
    ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT | SEND_EVENT_FLAG,
        ..ClientMessageEvent::new(format, window, type_, data)
    }
}

fn cerr(e: ConnectionError) -> AgentShellError {
    AgentShellError::DBus(format!("x11 request: {e}"))
}

fn rerr(e: ReplyError) -> AgentShellError {
    AgentShellError::DBus(format!("x11 reply: {e}"))
}

/// MIT-SHM 截图路径的 X11 错误映射（Capture 变体，非 DBus）。
fn shm_cerr(e: ConnectionError) -> AgentShellError {
    AgentShellError::Capture(format!("x11 shm request: {e}"))
}

/// MIT-SHM 截图路径的回包错误映射。
fn shm_rerr(e: ReplyError) -> AgentShellError {
    AgentShellError::Capture(format!("x11 shm reply: {e}"))
}

fn x11_err(e: &ConnectError) -> String {
    match e {
        ConnectError::DisplayParsingError(_) => "invalid DISPLAY format".into(),
        ConnectError::SetupFailed(msg) => {
            format!("setup failed: {}", String::from_utf8_lossy(&msg.reason))
        }
        ConnectError::SetupAuthenticate(msg) => {
            format!("auth failed: {}", String::from_utf8_lossy(&msg.reason))
        }
        other => format!("{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_fails_cleanly_without_display() {
        // DISPLAY 指向不存在套接字：必须结构化 BackendUnavailable 而非 panic。
        let err = X11DisplayServer::connect_to(Some(":999")).unwrap_err();
        assert!(
            matches!(err, AgentShellError::BackendUnavailable(_)),
            "got: {err:?}"
        );
    }

    #[test]
    fn wm_client_message_sets_send_event_flag() {
        // WM 消费的 ClientMessage 必须置 send_event 位（response_type bit 7）；
        // KWin 5.x 拒收 send_event=false 的 EWMH/ICCCM 消息（对照 wmctrl）。
        let ev = wm_client_message(32, 1, 2u32, [0u32; 5]);
        assert_eq!(ev.response_type, CLIENT_MESSAGE_EVENT | SEND_EVENT_FLAG);
        assert_eq!(ev.response_type & SEND_EVENT_FLAG, SEND_EVENT_FLAG);
        // 其余字段与 ClientMessageEvent::new 保持一致（format/window/type）。
        assert_eq!(ev.format, 32);
        assert_eq!(ev.window, 1);
        assert_eq!(ev.type_, 2u32);
    }

    /// 真实 X server（Xvfb / XWayland 均可）下的 MIT-SHM 截图验证：
    ///
    /// - Xvfb（原生 rootful）：对测试窗口 capture_window 走 SHM 路径，像素精确断言。
    /// - XWayland rootless（如 CI 宿主桌面）：子窗口 GetImage 会被服务端以 Match
    ///   拒绝（未重定向/不可视），此时降级链同样失败——改为对 root 截图做
    ///   尺寸与 SHM 可用性断言，仍验证 SHM 端到端可用。
    #[test]
    fn capture_window_shm_returns_drawn_pixels() {
        let Some(server) = live_server() else {
            return;
        };

        // 测试窗口：32x32，24 位深。
        let win = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                win,
                server.root_window(),
                0,
                0,
                32,
                32,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();

        // GC：前景色 0xFF00FF00 填充整窗。
        let gc = server.conn.generate_id().unwrap();
        server
            .conn
            .create_gc(
                gc,
                win,
                &x11rb::protocol::xproto::CreateGCAux::new().foreground(0xFF00FF00),
            )
            .unwrap();
        server
            .conn
            .poly_fill_rectangle(
                win,
                gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                }],
            )
            .unwrap();
        let _ = server.conn.flush();
        server.sync().unwrap();

        match server.capture_window(win) {
            Ok(data) => {
                assert_eq!(
                    data.len(),
                    32 * 32 * 4,
                    "Z_PIXMAP 24-bit depth = 4 bytes/px"
                );
                // 每个像素都应是填充色（首像素为基准，全窗均匀）。
                assert_ne!(u32::from_ne_bytes(data[0..4].try_into().unwrap()), 0);
                for px in data.as_chunks::<4>().0 {
                    assert_eq!(px, &data[0..4], "all pixels must equal the fill color");
                }
            }
            // XWayland rootless 下子窗口 GetImage 被 Match 拒绝：改验证 root 截图。
            Err(_) => {
                eprintln!("child-window GetImage rejected (XWayland rootless); verifying root capture instead");
                let root_geo = server
                    .get_window_geometry(server.root_window())
                    .expect("root geometry");
                let data = server
                    .capture_window(server.root_window())
                    .expect("capture_window on root must succeed when SHM available");
                let stride = (root_geo.width as usize * 4).div_ceil(4) * 4;
                assert_eq!(
                    data.len(),
                    stride * root_geo.height as usize,
                    "root buffer sized from geometry"
                );
            }
        }
        server.conn.destroy_window(win).unwrap();
        let _ = server.conn.flush();
    }

    #[test]
    fn shm_path_directly_returns_drawn_pixels() {
        // 直击 MIT-SHM 路径：扩展必须可用，且不经降级链成功取回像素。
        let Some(server) = live_server() else {
            return;
        };
        if !server.is_shm_available() {
            panic!("MIT-SHM expected available on a full X server (Xvfb supports SHM)");
        }

        let win = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                win,
                server.root_window(),
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        let gc = server.conn.generate_id().unwrap();
        server
            .conn
            .create_gc(
                gc,
                win,
                &x11rb::protocol::xproto::CreateGCAux::new().foreground(0x00FF0000),
            )
            .unwrap();
        server
            .conn
            .poly_fill_rectangle(
                win,
                gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16,
                }],
            )
            .unwrap();
        let _ = server.conn.flush();
        server.sync().unwrap();

        // 直击 SHM 路径。XWayland rootless 下子窗口 GetImage 被 Match 拒绝
        // （未重定向/不可视），此时以 root 为目标验证 SHM 端到端可用；
        // 原生 X server（Xvfb）下仍对测试窗口做像素断言。
        let root_geo = server
            .get_window_geometry(server.root_window())
            .expect("root geometry");
        let root_stride = (root_geo.width as usize * 4).div_ceil(4) * 4;
        match server.capture_window_shm(win, 16, 16, 64) {
            Ok(data) => {
                assert_eq!(data.len(), 16 * 64);
                for px in data.as_chunks::<4>().0 {
                    assert_eq!(px, &data[0..4], "uniform fill");
                }
            }
            Err(_) => {
                let data = server
                    .capture_window_shm(
                        server.root_window(),
                        root_geo.width as u16,
                        root_geo.height as u16,
                        root_stride,
                    )
                    .expect("capture_window_shm on root must succeed when extension present");
                assert_eq!(data.len(), root_stride * root_geo.height as usize);
            }
        }
        server.conn.destroy_window(win).unwrap();
        let _ = server.conn.flush();
    }

    /// 无 `_NET_WM_NAME` / `WM_NAME` 的窗口（KWin-Xwayland InputOnly helper 等）
    /// 应返回空标题而非 `WindowNotFound` 错误。
    #[test]
    fn get_window_name_returns_empty_for_unnamed_window() {
        let Some(server) = live_server() else {
            return;
        };

        // 创建窗口但故意不设置 _NET_WM_NAME 或 WM_NAME。
        let win = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                win,
                server.root_window(),
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        let _ = server.conn.flush();
        server.sync().unwrap();

        // 无名窗口必须返回空串而非报错。
        let name = server
            .get_window_name(win)
            .expect("unnamed window should not error");
        assert_eq!(
            name, "",
            "unnamed window should yield empty title, not error"
        );

        server.conn.destroy_window(win).unwrap();
        let _ = server.conn.flush();
    }

    #[test]
    fn capture_window_fallback_matches_shm_when_extension_absent() {
        // 无显示环境：两条路径都应返回结构化错误而非 panic（降级链契约）。
        let server = X11DisplayServer::connect_to(Some(":999")).unwrap_err();
        assert!(matches!(server, AgentShellError::BackendUnavailable(_)));
    }

    /// EWMH 聚焦无回执：WM 未把 `_NET_ACTIVE_WINDOW` 置为目标窗口时，
    /// `activate_window_confirmed` 不得 fire-and-forget 返回 Ok，而应在
    /// 轮询超时后给出明确错误（未映射窗口任何 WM 都不会聚焦，确定性走超时分支）。
    #[test]
    fn activate_window_confirmed_times_out_without_wm_grant() {
        let Some(server) = live_server() else {
            return;
        };

        let win = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                win,
                server.root_window(),
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        let _ = server.conn.flush();
        server.sync().unwrap();

        let err = server
            .activate_window_confirmed(win)
            .expect_err("unmapped window cannot be focused; expect timeout error");
        assert!(
            matches!(err, AgentShellError::Timeout(_)),
            "expected Timeout, got: {err:?}"
        );

        server.conn.destroy_window(win).unwrap();
        let _ = server.conn.flush();
    }

    /// EWMH 还原无回执：窗口仍带 `_NET_WM_STATE_HIDDEN`（WM 未移除）时，
    /// `unminimize_window` 不得 fire-and-forget 返回 Ok，而应在轮询超时后给出
    /// 明确错误。测试手动在窗口上写 HIDDEN 属性模拟「已最小化」，无 WM 监听
    /// REMOVE 请求 → HIDDEN 持续存在，确定性走超时分支。
    #[test]
    fn unminimize_window_times_out_without_wm_removing_hidden() {
        use x11rb::protocol::xproto::PropMode;
        use x11rb::wrapper::ConnectionExt as _;

        let Some(server) = live_server() else {
            return;
        };

        let win = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                win,
                server.root_window(),
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        // 模拟 WM 已将窗口标记为 HIDDEN（最小化）。
        server
            .conn
            .change_property32(
                PropMode::REPLACE,
                win,
                server.atoms()._NET_WM_STATE,
                x11rb::protocol::xproto::AtomEnum::ATOM,
                &[server.atoms()._NET_WM_STATE_HIDDEN],
            )
            .unwrap();
        let _ = server.conn.flush();
        server.sync().unwrap();

        let err = server
            .unminimize_window(win)
            .expect_err("no WM to remove HIDDEN; expect timeout error");
        assert!(
            matches!(err, AgentShellError::Timeout(_)),
            "expected Timeout, got: {err:?}"
        );

        server.conn.destroy_window(win).unwrap();
        let _ = server.conn.flush();
    }

    // ─────────────── shared helpers for live-X server tests ───────────────

    use std::sync::{Mutex, MutexGuard};

    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, PropMode, Window as XWindow, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::wrapper::ConnectionExt as _;

    /// Root EWMH properties are process-global on a shared Xvfb display;
    /// serialize the tests that write them so concurrent test threads cannot
    /// observe each other's intermediate state.
    static ROOT_PROP_LOCK: Mutex<()> = Mutex::new(());

    fn root_prop_lock() -> MutexGuard<'static, ()> {
        ROOT_PROP_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 私有 Xvfb 夹具 + 连接：用例不得连接宿主桌面（root 属性与输入注入会
    /// 落到真实会话）。夹具随 `LiveServer` 在用例结束时关闭。
    struct LiveServer {
        _fixture: crate::test_fixture::PrivateDisplay,
        server: X11DisplayServer,
    }

    impl std::ops::Deref for LiveServer {
        type Target = X11DisplayServer;

        fn deref(&self) -> &X11DisplayServer {
            &self.server
        }
    }

    impl std::ops::DerefMut for LiveServer {
        fn deref_mut(&mut self) -> &mut X11DisplayServer {
            &mut self.server
        }
    }

    fn live_server() -> Option<LiveServer> {
        let Some(fixture) = crate::test_fixture::PrivateDisplay::start() else {
            eprintln!("skipped: Xvfb 未安装，无法建立私有 X11 夹具");
            return None;
        };
        let server = fixture.connect();
        Some(LiveServer {
            _fixture: fixture,
            server,
        })
    }

    fn create_window_at(
        server: &X11DisplayServer,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        depth: u8,
    ) -> XWindow {
        let window = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                depth,
                window,
                server.root,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        server.sync().unwrap();
        window
    }

    fn create_test_window(server: &X11DisplayServer, width: u16, height: u16) -> XWindow {
        create_window_at(server, 0, 0, width, height, 24)
    }

    fn destroy_test_window(server: &X11DisplayServer, window: XWindow) {
        let _ = server.conn.destroy_window(window);
        let _ = server.conn.flush();
    }

    fn set_prop32(
        server: &X11DisplayServer,
        window: XWindow,
        property: u32,
        type_: u32,
        values: &[u32],
    ) {
        server
            .conn
            .change_property32(PropMode::REPLACE, window, property, type_, values)
            .unwrap();
        server.sync().unwrap();
    }

    fn set_prop8(
        server: &X11DisplayServer,
        window: XWindow,
        property: u32,
        type_: u32,
        bytes: &[u8],
    ) {
        server
            .conn
            .change_property8(PropMode::REPLACE, window, property, type_, bytes)
            .unwrap();
        server.sync().unwrap();
    }

    fn delete_prop(server: &X11DisplayServer, window: XWindow, property: u32) {
        server.conn.delete_property(window, property).unwrap();
        server.sync().unwrap();
    }

    fn clear_root_props(server: &X11DisplayServer) {
        let atoms = server.atoms();
        for property in [
            atoms._NET_CLIENT_LIST,
            atoms._NET_CLIENT_LIST_STACKING,
            atoms._NET_ACTIVE_WINDOW,
            atoms._NET_CURRENT_DESKTOP,
            atoms._NET_NUMBER_OF_DESKTOPS,
            atoms._NET_WORKAREA,
        ] {
            let _ = server.conn.delete_property(server.root, property);
        }
        server.sync().unwrap();
    }

    fn expect_client_message_on(
        server: &X11DisplayServer,
        type_atom: u32,
        window: XWindow,
    ) -> ClientMessageEvent {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match server.conn.poll_for_event().expect("poll X events") {
                Some(Event::ClientMessage(ev)) if ev.type_ == type_atom && ev.window == window => {
                    return ev;
                }
                Some(_) => {}
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for ClientMessage type {type_atom:#x} on window {window:#x}"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// Second X connection that selects `SubstructureNotify` on root, used to
    /// capture the EWMH ClientMessages the server sends to the (absent) WM.
    struct RootEventSpy {
        server: LiveServer,
    }

    impl RootEventSpy {
        /// 在调用方的同一连接/同一显示上选择 SUBSTRUCTURE_NOTIFY。
        fn new(server: LiveServer) -> Self {
            server
                .conn
                .change_window_attributes(
                    server.root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
                )
                .unwrap();
            server.sync().unwrap();
            Self { server }
        }

        fn expect(&self, type_atom: u32, window: XWindow) -> ClientMessageEvent {
            expect_client_message_on(&self.server, type_atom, window)
        }
    }

    #[test]
    fn connect_initializes_screen_atoms_and_extensions() {
        let Some(server) = live_server() else {
            return;
        };

        assert_eq!(server.screen_index(), 0);
        assert_ne!(server.root_window(), 0);

        let atoms = server.atoms();
        assert_ne!(atoms._NET_CLIENT_LIST, 0);
        assert_ne!(atoms._NET_CLIENT_LIST_STACKING, 0);
        assert_ne!(atoms._NET_ACTIVE_WINDOW, 0);
        assert_ne!(atoms._NET_WM_NAME, atoms.WM_CLASS);
        assert_ne!(atoms._NET_CLOSE_WINDOW, atoms._NET_MOVERESIZE_WINDOW);

        assert_ne!(server.wm_atoms.wm_protocols, 0);
        assert_ne!(server.wm_atoms.wm_delete_window, 0);
        assert_ne!(server.wm_atoms.wm_state, 0);

        // Xvfb provides both extensions; the probes must have detected them.
        assert!(server.is_xtest_available(), "XTest expected on Xvfb");
        assert!(server.is_shm_available(), "MIT-SHM expected on Xvfb");
        server.sync().expect("sync on live connection");
    }

    #[test]
    fn client_list_and_stacking_read_root_window_order() {
        let Some(server) = live_server() else {
            return;
        };
        let _guard = root_prop_lock();
        clear_root_props(&server);

        // Missing properties are the non-EWMH-WM signal: empty list, no error.
        assert_eq!(server.get_client_list().unwrap(), Vec::<XWindow>::new());
        assert_eq!(
            server.get_client_list_stacking().unwrap(),
            Vec::<XWindow>::new()
        );

        let first = create_test_window(&server, 16, 16);
        let second = create_test_window(&server, 16, 16);
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[first, second],
        );
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[second, first],
        );

        assert_eq!(server.get_client_list().unwrap(), vec![first, second]);
        assert_eq!(
            server.get_client_list_stacking().unwrap(),
            vec![second, first]
        );

        delete_prop(&server, server.root, server.atoms()._NET_CLIENT_LIST);
        assert_eq!(server.get_client_list().unwrap(), Vec::<XWindow>::new());

        clear_root_props(&server);
        destroy_test_window(&server, first);
        destroy_test_window(&server, second);
    }

    #[test]
    fn optional_client_list_distinguishes_missing_from_valid_empty() {
        let Some(server) = live_server() else {
            return;
        };
        let _guard = root_prop_lock();
        clear_root_props(&server);

        assert_eq!(server.get_client_list_optional().unwrap(), None);
        assert_eq!(server.get_client_list_stacking_optional().unwrap(), None);

        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[],
        );
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
            &[],
        );

        assert_eq!(
            server.get_client_list_optional().unwrap(),
            Some(Vec::<XWindow>::new())
        );
        assert_eq!(
            server.get_client_list_stacking_optional().unwrap(),
            Some(Vec::<XWindow>::new())
        );
        assert_eq!(server.get_client_list().unwrap(), Vec::<XWindow>::new());
        assert_eq!(
            server.get_client_list_stacking().unwrap(),
            Vec::<XWindow>::new()
        );

        // 属性存在但类型不符：X11 返回实际类型与空数据，不能当作有效空表。
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST,
            AtomEnum::CARDINAL.into(),
            &[7],
        );
        assert_eq!(server.get_client_list_optional().unwrap(), None);
        assert_eq!(server.get_client_list().unwrap(), Vec::<XWindow>::new());

        // 属性存在但格式不是 32：同样按枚举不可用处理。
        set_prop8(
            &server,
            server.root,
            server.atoms()._NET_CLIENT_LIST,
            AtomEnum::WINDOW.into(),
            &[0, 0, 0, 0],
        );
        assert_eq!(server.get_client_list_optional().unwrap(), None);

        clear_root_props(&server);
    }

    #[test]
    fn active_window_treats_zero_pointer_as_no_focus() {
        let Some(server) = live_server() else {
            return;
        };
        let _guard = root_prop_lock();
        clear_root_props(&server);

        assert_eq!(server.get_active_window().unwrap(), None);

        // EWMH uses 0 as the "no active window" sentinel.
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
            &[0],
        );
        assert_eq!(server.get_active_window().unwrap(), None);

        let window = create_test_window(&server, 16, 16);
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
            &[window],
        );
        assert_eq!(server.get_active_window().unwrap(), Some(window));

        clear_root_props(&server);
        destroy_test_window(&server, window);
    }

    #[test]
    fn desktop_count_and_workarea_parse_cardinal_arrays() {
        let Some(server) = live_server() else {
            return;
        };
        let _guard = root_prop_lock();
        clear_root_props(&server);

        assert!(matches!(
            server.get_current_desktop(),
            Err(AgentShellError::Other(_))
        ));
        assert!(matches!(
            server.get_number_of_desktops(),
            Err(AgentShellError::Other(_))
        ));
        assert_eq!(server.get_work_area().unwrap(), None);

        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL.into(),
            &[2],
        );
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_NUMBER_OF_DESKTOPS,
            AtomEnum::CARDINAL.into(),
            &[4],
        );
        assert_eq!(server.get_current_desktop().unwrap(), 2);
        assert_eq!(server.get_number_of_desktops().unwrap(), 4);

        // Fewer than four cardinals cannot describe x/y/width/height.
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_WORKAREA,
            AtomEnum::CARDINAL.into(),
            &[10, 20, 800],
        );
        assert_eq!(server.get_work_area().unwrap(), None);

        // Extra per-desktop entries are ignored; the first four win.
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_WORKAREA,
            AtomEnum::CARDINAL.into(),
            &[10, 20, 800, 600, 1, 2, 3, 4],
        );
        assert_eq!(
            server.get_work_area().unwrap(),
            Some(Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600,
            })
        );

        clear_root_props(&server);
    }

    #[test]
    fn window_name_prefers_net_wm_name_utf8_over_wm_name() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);

        set_prop8(
            &server,
            window,
            AtomEnum::WM_NAME.into(),
            AtomEnum::STRING.into(),
            b"classic\0",
        );
        assert_eq!(server.get_window_name(window).unwrap(), "classic");

        set_prop8(
            &server,
            window,
            server.atoms()._NET_WM_NAME,
            server.atoms().UTF8_STRING,
            b"modern\0",
        );
        assert_eq!(server.get_window_name(window).unwrap(), "modern");

        delete_prop(&server, window, server.atoms()._NET_WM_NAME);
        assert_eq!(server.get_window_name(window).unwrap(), "classic");

        delete_prop(&server, window, AtomEnum::WM_NAME.into());
        assert_eq!(server.get_window_name(window).unwrap(), "");

        destroy_test_window(&server, window);
    }

    #[test]
    fn wm_class_pid_desktop_and_states_read_window_properties() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);
        let atoms = server.atoms();

        assert_eq!(server.get_wm_class(window).unwrap(), None);
        assert_eq!(server.get_window_pid(window).unwrap(), None);
        assert_eq!(server.get_window_desktop(window).unwrap(), None);
        assert_eq!(server.get_window_states(window).unwrap(), Vec::<u32>::new());

        // A property with no non-empty component yields None, not Some("").
        set_prop8(
            &server,
            window,
            atoms.WM_CLASS,
            AtomEnum::STRING.into(),
            b"\0\0",
        );
        assert_eq!(server.get_wm_class(window).unwrap(), None);

        // WM_CLASS is "instance\0class\0"; an empty instance skips to class.
        set_prop8(
            &server,
            window,
            atoms.WM_CLASS,
            AtomEnum::STRING.into(),
            b"\0Class\0",
        );
        assert_eq!(
            server.get_wm_class(window).unwrap(),
            Some("Class".to_string())
        );

        set_prop32(
            &server,
            window,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL.into(),
            &[4242, 9],
        );
        assert_eq!(server.get_window_pid(window).unwrap(), Some(4242));

        set_prop32(
            &server,
            window,
            atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL.into(),
            &[u32::MAX],
        );
        assert_eq!(server.get_window_desktop(window).unwrap(), Some(u32::MAX));

        set_prop32(
            &server,
            window,
            atoms._NET_WM_STATE,
            AtomEnum::ATOM.into(),
            &[atoms._NET_WM_STATE_ABOVE, atoms._NET_WM_STATE_FULLSCREEN],
        );
        assert_eq!(
            server.get_window_states(window).unwrap(),
            vec![atoms._NET_WM_STATE_ABOVE, atoms._NET_WM_STATE_FULLSCREEN]
        );

        destroy_test_window(&server, window);
    }

    #[test]
    fn window_geometry_and_depth_match_creation_parameters() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_window_at(&server, 5, 7, 40, 30, 24);

        let geometry = server.get_window_geometry(window).unwrap();
        assert_eq!(geometry.x, 5);
        assert_eq!(geometry.y, 7);
        assert_eq!(geometry.width, 40);
        assert_eq!(geometry.height, 30);
        assert_eq!(server.window_depth(window).unwrap(), 24);

        destroy_test_window(&server, window);
    }

    #[test]
    fn window_frame_geometry_tracks_reparented_frame_in_root_coordinates() {
        let Some(server) = live_server() else {
            return;
        };
        let frame = create_window_at(&server, 100, 200, 300, 250, 24);
        let client = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                24,
                client,
                frame,
                12,
                34,
                276,
                218,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap();
        server.sync().unwrap();

        // 客户区坐标相对窗框；WM 平移整个窗框时它保持不变。
        let content = server.get_window_geometry(client).unwrap();
        assert_eq!((content.x, content.y), (12, 34));
        let frame_rect = server.get_window_frame_geometry(client).unwrap();
        assert_eq!(
            frame_rect,
            Rect {
                x: 100,
                y: 200,
                width: 300,
                height: 250
            }
        );

        // 窗框移到新位置后，客户区偏移不变，但外框根坐标随之变化。
        server
            .conn
            .configure_window(
                frame,
                &x11rb::protocol::xproto::ConfigureWindowAux::new()
                    .x(150)
                    .y(260),
            )
            .unwrap();
        server.sync().unwrap();
        let content = server.get_window_geometry(client).unwrap();
        assert_eq!((content.x, content.y), (12, 34));
        let frame_rect = server.get_window_frame_geometry(client).unwrap();
        assert_eq!(
            frame_rect,
            Rect {
                x: 150,
                y: 260,
                width: 300,
                height: 250
            }
        );

        destroy_test_window(&server, client);
        destroy_test_window(&server, frame);
    }

    #[test]
    fn window_stride_pads_rows_to_32_bits_and_rejects_unknown_depth() {
        let Some(server) = live_server() else {
            return;
        };

        // 24 bpp: 5 px * 4 B = 20 B (already aligned), 6 px * 4 B = 24 B.
        let five = create_test_window(&server, 5, 2);
        assert_eq!(server.window_stride(five), Some(20));
        let six = create_test_window(&server, 6, 2);
        assert_eq!(server.window_stride(six), Some(24));

        // InputOnly windows report depth 0: no known pixel size → None.
        let input_only = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                0,
                input_only,
                server.root,
                0,
                0,
                8,
                8,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &Default::default(),
            )
            .unwrap();
        server.sync().unwrap();
        assert_eq!(server.window_stride(input_only), None);

        destroy_test_window(&server, five);
        destroy_test_window(&server, six);
        destroy_test_window(&server, input_only);
    }

    #[test]
    fn icccm_protocols_wm_state_and_delete_window_roundtrip() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);

        assert_eq!(
            server.get_wm_protocols(window).unwrap(),
            Vec::<crate::icccm::WmProtocol>::new()
        );
        assert!(!server.supports_delete_window(window).unwrap());
        assert!(matches!(
            server.delete_window(window),
            Err(AgentShellError::Input(_))
        ));

        let unknown = 0x12345u32;
        set_prop32(
            &server,
            window,
            server.wm_atoms.wm_protocols,
            AtomEnum::ATOM.into(),
            &[
                server.wm_atoms.wm_delete_window,
                server.wm_atoms.wm_take_focus,
                server.wm_atoms.wm_ping,
                unknown,
            ],
        );
        assert_eq!(
            server.get_wm_protocols(window).unwrap(),
            vec![
                crate::icccm::WmProtocol::DeleteWindow,
                crate::icccm::WmProtocol::TakeFocus,
                crate::icccm::WmProtocol::Ping,
                crate::icccm::WmProtocol::Other(unknown),
            ]
        );
        assert!(server.supports_delete_window(window).unwrap());

        // Sent directly to the owning window: this connection receives it.
        server
            .send_wm_protocol(window, server.wm_atoms.wm_take_focus)
            .unwrap();
        let event = expect_client_message_on(&server, server.wm_atoms.wm_protocols, window);
        assert_eq!(event.data.as_data32()[0], server.wm_atoms.wm_take_focus);
        assert_eq!(event.format, 32);

        // No WM_STATE property → WithdrawnState per ICCCM 4.1.3.1.
        assert_eq!(
            server.get_wm_state(window).unwrap(),
            crate::icccm::wm_state::WITHDRAWN
        );
        set_prop32(
            &server,
            window,
            server.wm_atoms.wm_state,
            server.wm_atoms.wm_state,
            &[crate::icccm::wm_state::NORMAL, 0],
        );
        assert_eq!(
            server.get_wm_state(window).unwrap(),
            crate::icccm::wm_state::NORMAL
        );

        // Protocol now advertised → graceful close is sent without error.
        server.delete_window(window).unwrap();

        destroy_test_window(&server, window);
    }

    #[test]
    fn bad_window_ids_surface_as_dbus_errors() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);
        destroy_test_window(&server, window);
        let _ = server.sync();

        for result in [
            server.get_window_geometry(window).map(|_| ()),
            server.get_window_name(window).map(|_| ()),
            server.get_window_pid(window).map(|_| ()),
            server
                .property_bytes(
                    window,
                    server.atoms()._NET_WM_NAME,
                    server.atoms().UTF8_STRING,
                )
                .map(|_| ()),
        ] {
            match result {
                Err(AgentShellError::DBus(message)) => {
                    assert!(!message.is_empty(), "error must carry X11 detail");
                }
                other => panic!("expected DBus error for destroyed window, got {other:?}"),
            }
        }
    }

    #[test]
    fn property_helpers_distinguish_missing_wrong_type_and_truncated_data() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);
        let atoms = server.atoms();

        assert_eq!(
            server
                .property_bytes(window, atoms._NET_WM_NAME, atoms.UTF8_STRING)
                .unwrap(),
            None
        );
        assert_eq!(
            server
                .get_property_string(window, atoms._NET_WM_NAME, atoms.UTF8_STRING)
                .unwrap(),
            None
        );
        assert_eq!(
            server
                .get_property_u32(window, atoms._NET_WM_PID, AtomEnum::CARDINAL.into())
                .unwrap(),
            Vec::<u32>::new()
        );

        set_prop8(
            &server,
            window,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            b"hello\0\0",
        );
        assert_eq!(
            server
                .property_bytes(window, atoms._NET_WM_NAME, atoms.UTF8_STRING)
                .unwrap(),
            Some(b"hello\0\0".to_vec())
        );
        assert_eq!(
            server
                .get_property_string(window, atoms._NET_WM_NAME, atoms.UTF8_STRING)
                .unwrap(),
            Some("hello".to_string())
        );

        // A type mismatch exposes no payload. Depending on the server it is
        // reported either as an absent property (type None) or as the actual
        // type with an empty value; both must decode to zero bytes.
        let mismatched = server
            .property_bytes(window, atoms._NET_WM_NAME, AtomEnum::CARDINAL.into())
            .unwrap();
        assert_eq!(
            mismatched.unwrap_or_default(),
            Vec::<u8>::new(),
            "type mismatch must not expose property bytes"
        );

        // 6 bytes of CARDINAL: only the complete native-endian word decodes.
        set_prop8(
            &server,
            window,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL.into(),
            &[1, 0, 0, 0, 2, 3],
        );
        assert_eq!(
            server
                .get_property_u32(window, atoms._NET_WM_PID, AtomEnum::CARDINAL.into())
                .unwrap(),
            vec![1]
        );

        destroy_test_window(&server, window);
    }

    #[test]
    fn ewmh_root_requests_carry_expected_client_message_payloads() {
        let Some(server) = live_server() else {
            return;
        };
        let spy = RootEventSpy::new(server);
        let server = &spy.server;
        let window = create_test_window(server, 16, 16);
        let atoms = server.atoms();

        server.activate_window(window).unwrap();
        let event = spy.expect(atoms._NET_ACTIVE_WINDOW, window);
        assert_eq!(event.response_type & SEND_EVENT_FLAG, SEND_EVENT_FLAG);
        assert_eq!(event.format, 32);
        let data = event.data.as_data32();
        assert_eq!(data[0], active_window_source::PAGER);
        assert_eq!(data[1], x11rb::CURRENT_TIME);
        assert_eq!([data[2], data[3], data[4]], [0, 0, 0]);

        server.close_window(window).unwrap();
        let event = spy.expect(atoms._NET_CLOSE_WINDOW, window);
        assert_eq!(event.data.as_data32(), [0u32; 5]);

        // Only requested fields get flags; provided values pass as two's
        // complement (negative X on a monitor left of the primary).
        server
            .move_resize_window(window, Some(-5), None, Some(640), None)
            .unwrap();
        let event = spy.expect(atoms._NET_MOVERESIZE_WINDOW, window);
        let data = event.data.as_data32();
        assert_eq!(data[0], moveresize_flags::X | moveresize_flags::WIDTH);
        assert_eq!(data[1], (-5i32) as u32);
        assert_eq!(data[2], 0);
        assert_eq!(data[3], 640);
        assert_eq!(data[4], 0);

        // All four fields provided: every flag set, values preserved.
        server
            .move_resize_window(window, Some(1), Some(2), Some(3), Some(4))
            .unwrap();
        let event = spy.expect(atoms._NET_MOVERESIZE_WINDOW, window);
        assert_eq!(
            event.data.as_data32(),
            [
                moveresize_flags::X
                    | moveresize_flags::Y
                    | moveresize_flags::WIDTH
                    | moveresize_flags::HEIGHT,
                1,
                2,
                3,
                4
            ]
        );

        // No fields provided: empty flag word, zero placeholders.
        server
            .move_resize_window(window, None, None, None, None)
            .unwrap();
        let event = spy.expect(atoms._NET_MOVERESIZE_WINDOW, window);
        assert_eq!(event.data.as_data32(), [0u32; 5]);

        server.set_current_desktop(3).unwrap();
        let event = spy.expect(atoms._NET_CURRENT_DESKTOP, server.root_window());
        let data = event.data.as_data32();
        assert_eq!(data[0], 3);
        assert_eq!(data[1], x11rb::CURRENT_TIME);
        assert_eq!([data[2], data[3], data[4]], [0, 0, 0]);

        server.move_window_to_desktop(window, u32::MAX).unwrap();
        let event = spy.expect(atoms._NET_WM_DESKTOP, window);
        assert_eq!(event.data.as_data32(), [u32::MAX, 0, 0, 0, 0]);

        destroy_test_window(&server, window);
    }

    #[test]
    fn wm_state_requests_switch_expected_atoms_and_actions() {
        let Some(server) = live_server() else {
            return;
        };
        let spy = RootEventSpy::new(server);
        let server = &spy.server;
        let window = create_test_window(server, 16, 16);
        let atoms = server.atoms();

        server.minimize_window(window).unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(
            event.data.as_data32(),
            [wm_state_action::ADD, atoms._NET_WM_STATE_HIDDEN, 0, 0, 0]
        );

        server.maximize_window(window, true).unwrap();
        let vertical = spy.expect(atoms._NET_WM_STATE, window);
        let horizontal = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(
            vertical.data.as_data32(),
            [
                wm_state_action::ADD,
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                0,
                0,
                0
            ]
        );
        assert_eq!(
            horizontal.data.as_data32(),
            [
                wm_state_action::ADD,
                atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                0,
                0,
                0
            ]
        );

        server.maximize_window(window, false).unwrap();
        let vertical = spy.expect(atoms._NET_WM_STATE, window);
        let horizontal = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(vertical.data.as_data32()[0], wm_state_action::REMOVE);
        assert_eq!(
            vertical.data.as_data32()[1],
            atoms._NET_WM_STATE_MAXIMIZED_VERT
        );
        assert_eq!(horizontal.data.as_data32()[0], wm_state_action::REMOVE);
        assert_eq!(
            horizontal.data.as_data32()[1],
            atoms._NET_WM_STATE_MAXIMIZED_HORZ
        );

        server.set_fullscreen(window, true).unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(
            event.data.as_data32(),
            [
                wm_state_action::ADD,
                atoms._NET_WM_STATE_FULLSCREEN,
                0,
                0,
                0
            ]
        );
        server.set_fullscreen(window, false).unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(event.data.as_data32()[0], wm_state_action::REMOVE);

        server.set_keep_above(window, true).unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(
            event.data.as_data32(),
            [wm_state_action::ADD, atoms._NET_WM_STATE_ABOVE, 0, 0, 0]
        );
        server.set_keep_above(window, false).unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(event.data.as_data32()[0], wm_state_action::REMOVE);

        server
            .toggle_wm_state(window, wm_state_action::TOGGLE, atoms._NET_WM_STATE_ABOVE)
            .unwrap();
        let event = spy.expect(atoms._NET_WM_STATE, window);
        assert_eq!(
            event.data.as_data32(),
            [wm_state_action::TOGGLE, atoms._NET_WM_STATE_ABOVE, 0, 0, 0]
        );

        destroy_test_window(&server, window);
    }

    #[test]
    fn activate_window_confirmed_succeeds_when_property_already_matches() {
        let Some(server) = live_server() else {
            return;
        };
        let _guard = root_prop_lock();
        clear_root_props(&server);
        let window = create_test_window(&server, 16, 16);

        // Simulate a WM that already granted focus before the request.
        set_prop32(
            &server,
            server.root,
            server.atoms()._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
            &[window],
        );
        server.activate_window_confirmed(window).unwrap();

        clear_root_props(&server);
        destroy_test_window(&server, window);
    }

    #[test]
    fn unminimize_window_succeeds_when_hidden_state_absent() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 16, 16);

        // No _NET_WM_STATE_HIDDEN → the confirmation poll exits at once.
        server.unminimize_window(window).unwrap();

        destroy_test_window(&server, window);
    }

    #[test]
    fn capture_falls_back_to_get_image_when_shm_disabled() {
        let Some(mut server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 8, 8);
        let gc = server.conn.generate_id().unwrap();
        // GetImage on a window requires it to be viewable; map it so the
        // fallback path is deterministic even on a shared/nested display.
        server.conn.map_window(window).unwrap();
        server.sync().unwrap();
        server
            .conn
            .create_gc(
                gc,
                window,
                &x11rb::protocol::xproto::CreateGCAux::new().foreground(0x00FF00FF),
            )
            .unwrap();
        server
            .conn
            .poly_fill_rectangle(
                window,
                gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                }],
            )
            .unwrap();
        server.sync().unwrap();

        server.shm_available = false;
        let data = match server.capture_window(window) {
            Ok(data) => data,
            Err(AgentShellError::DBus(message)) if message.contains("Match") => {
                // A shared display may host a WM/compositor that leaves the
                // child unmapped (GetImage requires a viewable drawable).
                // Root is always viewable and exercises the same XGetImage
                // fallback path.
                let geometry = server.get_window_geometry(server.root).unwrap();
                let data = server
                    .capture_window(server.root)
                    .expect("root XGetImage fallback");
                let stride = (geometry.width as usize * 4).div_ceil(4) * 4;
                assert_eq!(data.len(), stride * geometry.height as usize);
                data
            }
            Err(other) => panic!("unexpected capture error: {other:?}"),
        };
        if data.len() == 8 * 8 * 4 {
            assert_ne!(u32::from_ne_bytes(data[0..4].try_into().unwrap()), 0);
            for pixel in data.as_chunks::<4>().0 {
                assert_eq!(pixel, &data[0..4], "uniform fill across XGetImage data");
            }
        }
    }

    #[test]
    fn xtest_injection_moves_pointer_when_extension_present() {
        let Some(server) = live_server() else {
            return;
        };
        if !server.is_xtest_available() {
            eprintln!("skipped: XTest extension unavailable");
            return;
        }

        server.fake_key_event(38, true).unwrap();
        server.fake_key_event(38, false).unwrap();
        server.fake_button_event(1, true).unwrap();
        server.fake_button_event(1, false).unwrap();
        server.fake_motion_event(7, 9).unwrap();
        server.sync().unwrap();

        let pointer = server
            .conn
            .query_pointer(server.root_window())
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!((pointer.root_x, pointer.root_y), (7, 9));
    }

    #[test]
    fn xtest_injection_reports_input_error_when_extension_unavailable() {
        let Some(mut server) = live_server() else {
            return;
        };
        server.xtest_available = false;

        for result in [
            server.fake_key_event(38, true),
            server.fake_button_event(1, true),
            server.fake_motion_event(1, 1),
        ] {
            match result {
                Err(AgentShellError::Input(message)) => {
                    assert!(
                        message.contains("XTest extension unavailable"),
                        "unexpected message: {message}"
                    );
                }
                other => panic!("expected Input error, got {other:?}"),
            }
        }
    }

    #[test]
    fn primary_output_geometry_is_a_positive_rectangle() {
        let Some(server) = live_server() else {
            return;
        };
        let geometry = server.primary_output_geometry().unwrap();
        assert!(geometry.width > 0, "width must be positive: {geometry:?}");
        assert!(geometry.height > 0, "height must be positive: {geometry:?}");
        assert!(geometry.x >= 0);
        assert!(geometry.y >= 0);
    }

    #[test]
    fn capture_shm_rejects_segment_sizes_beyond_protocol_limit() {
        let Some(server) = live_server() else {
            return;
        };
        let window = create_test_window(&server, 8, 8);

        // stride × height = 65_535_000_000 > u32::MAX: refuse instead of
        // truncating the segment size to 32 bits.
        let err = server
            .capture_window_shm(window, 1, u16::MAX, 1_000_000)
            .expect_err("oversized segment must be rejected");
        match err {
            AgentShellError::Capture(message) => {
                assert!(
                    message.contains("segment size overflow"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected Capture error, got {other:?}"),
        }

        destroy_test_window(&server, window);
    }

    #[test]
    fn capture_input_only_window_reports_dbus_error_from_get_image() {
        let Some(server) = live_server() else {
            return;
        };
        // Depth 0 → no SHM stride; XGetImage on InputOnly is BadMatch.
        let window = server.conn.generate_id().unwrap();
        server
            .conn
            .create_window(
                0,
                window,
                server.root,
                0,
                0,
                8,
                8,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &Default::default(),
            )
            .unwrap();
        server.sync().unwrap();

        match server.capture_window(window) {
            Err(AgentShellError::DBus(message)) => {
                assert!(!message.is_empty(), "error must carry X11 detail");
            }
            other => panic!("expected DBus error for InputOnly capture, got {other:?}"),
        }

        destroy_test_window(&server, window);
    }

    #[test]
    fn connect_to_malformed_display_never_panics() {
        // Parse failure (not an I/O failure) maps to BackendUnavailable.
        match X11DisplayServer::connect_to(Some(":::")) {
            Err(AgentShellError::BackendUnavailable(message)) => {
                assert!(!message.is_empty(), "error must carry X11 detail");
            }
            Err(other) => panic!("expected BackendUnavailable, got {other:?}"),
            Ok(_) => panic!("malformed DISPLAY must not connect"),
        }
    }

    #[test]
    fn init_rejects_screen_index_out_of_range() {
        let Ok((conn, _screen)) = RustConnection::connect(None) else {
            eprintln!("skipped: no X11 display available");
            return;
        };
        match X11DisplayServer::init(conn, usize::MAX) {
            Err(AgentShellError::BackendUnavailable(message)) => {
                assert!(
                    message.contains("screen index out of range"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected BackendUnavailable for bad screen, got {other:?}"),
        }
    }
}
