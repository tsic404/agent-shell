//! agent-shell core crate.
//!
//! 提供所有模块共享的统一类型系统、组件 trait 契约、组件注册表与错误类型。
//! 本 crate 不包含任何具体 DE 后端实现，仅定义接口与数据结构。

#![forbid(unsafe_code)]
#![allow(missing_docs)]

pub mod audit;
pub mod component;
pub mod de_detection;
pub mod error;
pub mod event;
pub mod fallback;
pub mod registry;
pub mod security;
pub mod services;
pub mod time;
pub mod types;
pub mod wayland_session;

pub use component::{
    A11yComponent, AppearanceComponent, AudioServerComponent, BackendCapabilities,
    CaptureComponent, ClipboardComponent, ComponentHealth, ComponentType, CompositorComponent,
    DesktopComponent, DisplayLayoutComponent, InputComponent, LauncherComponent, NetworkComponent,
    NotificationComponent, PowerComponent, SessionManagerComponent, SystemComponent,
    WindowListProjection,
};
pub use error::AgentShellError;
pub use event::{
    DesktopEvent, EventFilter, EventHub, EventPriority, EventStream, EventSubscription,
    RawEventSource,
};
pub use registry::{BackendKind, ComponentRegistry};
pub use services::{
    AccessibilityChange, AppInfo, AppTarget, AudioDevice, AudioDeviceType, AudioState,
    BatteryState, BrightnessState, BtDevice, ColorScheme, Connectivity, DefaultAppResolution,
    FlatpakApp, KeyboardLayout, KeyboardLayouts, MonitorConfig, MonitorTransform, NetworkState,
    NotificationSpec, NotificationUrgency, PowerState, ShortcutBinding, SystemdTimer, SystemdUnit,
    TouchpadDevice, TouchpadStatus, WifiNetwork,
};
pub use types::{
    CaptureTarget, DesktopEnvironment, DesktopLayout, Key, KeyCombo, KeyName, LayoutError,
    LayoutMode, MonitorId, MonitorInfo, MouseButton, Rect, ScrollDelta, SemanticTarget,
    SessionInfo, TitleMatchMode, TitleMatcher, UnitStatus, WindowId, WindowInfo, WindowState,
    WindowType, WorkspaceId, WorkspaceInfo,
};
