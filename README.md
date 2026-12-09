# agent-shell

Linux 桌面 agent shell：让 agent 像用户一样操作桌面——窗口管理、输入注入、截图捕获与
无障碍查询，覆盖 KDE、GNOME、DDE、Hyprland、Sway 与原生 X11。

面向在本机执行桌面自动化的使用者与集成方：脚本、agent 运行时或编排层通过
`agent-shell` 命令（或 JSON-RPC）驱动图形会话。仓库分三块：

| 组件 | 职责 |
| --- | --- |
| `cli/` → `agent-shell` | 无状态 JSON-RPC 客户端入口；每条命令连接一次 daemon，不直接访问 D-Bus、Wayland、X11 或 portal |
| `daemon/` → `agent-shell-daemon` | 常驻执行者；持有合成器、portal 与 AT-SPI 的持久连接和状态缓存 |
| `backends/`、`components/`、`modules/` | 运行时桌面适配：DE 检测、合成器通道、输入与截图降级链 |

能力按会话与桌面环境分级，不要按发行版名称推断；先跑 `doctor` 确认本会话实际可用项。

主要限制：

- 窗口截图仅支持原生 X11；Wayland 会话的窗口没有 X11 标识，`screenshot --window`
  会报「无效窗口标识」。
- GNOME 47+ 的窗口语义只经 Shell 扩展提供，需先 `agent-shell extension install`
  并在本会话启用。
- 特权操作（`service`、`fs`、`log`、`hostname`、`kill`、`pkg`、`sysctl`）要求 rootd
  在线，见「[常驻服务](#常驻服务)」。

## 前置条件

- 真实的图形会话（Wayland 或 X11）。`doctor` 与 `--version` 在无桌面的 TTY 也能运行，
  报告的是该会话的实际状态（可同时出现 `✓`、`⚠`、`✗`），不代表桌面能力可用。
- `rustup` 安装 Rust 工具链；版本由 [`rust-toolchain.toml`](rust-toolchain.toml) 固定
  （当前 1.99.0）。
- `pkg-config`。
- `libclang`（Arch 包 `clang`）：默认特性的 `libspa-sys` / `pipewire-sys` 经 bindgen
  生成绑定；关闭 ScreenCast 的构建不编译该路径，无需它。
- 默认特性需要 `libpipewire-0.3-dev >= 0.3.37`。旧发行版（DDE 20 / UOS 20 的 libspa
  0.3.15、Debian bullseye 0.3.19）需改关 ScreenCast 构建，见
  [`docs/build.md`](docs/build.md#源码构建)。

## 安装与最短验证

本仓目前没有发布安装包：GitHub 上没有 Releases，也没有发行版仓库。`packaging/`
下是打包配方（deb / Arch / Nix），不是现成包；要装包需自行按
[`docs/build.md`](docs/build.md) 构建。可直接照做的是从源码构建并原位运行二进制：

```sh
git clone https://github.com/tsic404/agent-shell.git
cd agent-shell
cargo build --release --workspace
./target/release/agent-shell --version
./target/release/agent-shell doctor
```

`cargo build` 不会把二进制装进 `PATH`；本页命令都按 `./target/release/agent-shell`
调用，或先把该目录加进 `PATH`。

成功判据：

- `--version` 打印 `agent-shell <版本> (<git 提交>)`，退出码 0。
- `doctor` 打印逐行健康报告，按下面的判法解读；图形会话可用项为 `✓` 或 `⚠`，
  没有 `✗` 时退出码 0。

### `doctor` 怎么看

`doctor` 连接一次 daemon 再取报告：未指定端点时先复用随包常驻实例，不可达才派生
瞬态实例（判据见「[常驻服务](#常驻服务)」）。报告顶层行顺序固定，GNOME 会话另有
Shell 扩展行：

| 行 | 代表性字段 |
| --- | --- |
| DE 检测 | 桌面环境名、会话类型（Wayland / X11 / TTY / 未知）、信号来源 |
| 合成器 | 合成器通道是否可用；KDE 另有协议、服务、D-Bus 桥接、输入注入、事件脚本子行 |
| AT-SPI | a11y bus 与 Registry 是否可达，失败时给出分级原因 |
| 截图捕获 | 候选后端链（`portal-screencast → portal-screenshot → x11`）与本次探测选中项 |
| 输入后端 | 候选链（libei → ydotool → uinput → XTest）与选中项；降级时同时给出待恢复候选 |

行首前缀就是判据：

- `✓` 就绪。
- `⚠` 降级或候选：例如首选后端待授权、实际由降级后端承担，或懒启动能力尚未建立。
- `✗` 不可用。

退出码：

- `0`：报告里没有任何 `✗` 行。仍可能有 `⚠` 行，即部分能力降级，不等于全部能力就绪。
- `2`：至少一行 `✗`；报告其余行照常输出。
- `1`：连接 daemon 或 RPC 失败，没有报告（例如端点被占用、对端 uid 校验拒绝）。

无桌面的 TTY 下 `doctor` 通常以 `2` 退出，但行值取决于探测结果，不是固定全 `✗`：
截图行在存在候选但非交互探测未就绪时是 `⚠`，AT-SPI 行也可能 `✓`。下面是一份无图形会话容器的
实际报告（exit 2），仅作示例，不承诺所有 TTY 的行值：

```sh
✓ DE 检测        : Unknown (unknown-session, none)
✗ 合成器         : unavailable in this session
✓ AT-SPI         : enabled (a11y bus up, Registry reachable; AT-SPI off (a11y query enables it on demand), 0 nodes registered)
⚠ 截图捕获        : 候选 portal-screencast → portal-screenshot（非交互探测未就绪，需 portal 交互授权）
✗ 输入后端        : 不可用（TTY 或无注入后端）
```
要看能力位与具体后端名用 `agent-shell info`。

平台差异与排障入口（无需额外权限）：

- 构建、PipeWire 门槛与打包配方差异：本仓 [`docs/build.md`](docs/build.md)。
- 截图与输入降级链、DE 检测规则：本仓
  [`docs/agent-shell-design.md`](docs/agent-shell-design.md) 第 12、13、16 节。
- 设计仓（Gitea）的 `docs/usage/` 与 `docs/verification/` 给出用户场景和验收判据，
  但该仓经权限控制，匿名访问仓库及 Issues 都会跳转登录页；没有 Gitea 账号的读者以
  上面两个本仓文档为准。

## 常见操作

| 命令族 | 用途 | 边界 |
| --- | --- | --- |
| `doctor` / `info` | 健康体检、DE 与能力位 | 见上节判法 |
| `windows` | 列出、查询、聚焦、移动、缩放、等待窗口 | GNOME 47+ 依赖 Shell 扩展 |
| `workspaces` | 工作区查询与切换 | 按合成器能力 |
| `input` | 键鼠注入 | 候选按会话装配，XTest 只在原生 X11 会话入链、XWayland 不候选，其余候选（Wayland 原生通道、libei、ydotool、uinput）按会话装配。候选可只支持部分操作——例如能注入键盘但没有绝对坐标能力；某操作找不到可服务的候选时返回 `BackendUnavailable`，并在消息里列出能力缺口 |
| `screenshot` | 屏幕、区域或窗口截图 | `--window` 仅原生 X11 |
| `events` | 事件订阅与回放 | 窗口/工作区事件首次订阅才建立 |
| `a11y` | AT-SPI 语义查询与点按 | 需 a11y bus 与 Registry 可达 |
| `security` | 授权级别与审计 | `grant` / `revoke` 仅接受本地调用方 |

其余命令（`daemon`、`ime`、`brightness`、`file`、`mime`、`bluetooth`、`software`、
`touchpad`、`kbd`、`secret`、`shortcut`、`timer`、`extension`，以及 rootd 链路的
`service`、`fs`、`log`、`hostname`、`kill`、`job`、`pkg`、`sysctl`）用
`agent-shell <命令> --help` 查看参数。

## 常驻服务

安装包附带 user 单元 `agent-shell-daemon.service`，以显式套接字形态拉起常驻 daemon：

- 端点：`$XDG_RUNTIME_DIR/agent-shell.sock`；客户端用 `--socket` 或
  `AGENT_SHELL_SOCKET` 显式指向它。
- 未指定端点的命令先接入该端点：连得上且一次 `daemon.ping` 短探测有应答，就复用
  常驻实例；不可达或不应答才派生瞬态 daemon。端点对端 uid 校验不通过是硬错误，
  直接报错，不回退到瞬态实例。
- 单实例锁：`$XDG_RUNTIME_DIR/agent-shell-daemon.lock`，只约束常驻实例，不占用
  会话级锁。
- 空闲 30 分钟无连接即退出；`systemctl --user restart agent-shell-daemon` 会回收
  上次残留的端点文件。
- 日志进 journal：`journalctl --user -u agent-shell-daemon`。

**启用不等于当前会话立即启动。** Arch 的安装钩子与 Debian 的 postinst 都只执行
`systemctl --global enable agent-shell-daemon.service`，为所有用户建立
`graphical-session.target.wants` 链接；装完要在当前会话马上可用，需要手动启动，
否则等下次登录图形会话：

```sh
systemctl --user start agent-shell-daemon    # 当前会话立即启动
export AGENT_SHELL_SOCKET="${XDG_RUNTIME_DIR}/agent-shell.sock"
agent-shell daemon status                    # 显式端点成功 = 常驻实例可连且应答
```

源码构建未装进 `PATH` 时，把 `agent-shell` 换成 `./target/release/agent-shell`。

单元状态不等于端点是通的：单元是 `Type=simple`，`active` 只说明进程在位；默认入口仍
要求端点可连且一次 `daemon.ping` 有应答，否则回退瞬态或报错。要确认命令真的接上了
常驻实例，用显式端点跑 `daemon status` 并确认它成功返回；`running` 只表示对端在应答。

rootd 是独立的特权代理（`agent-shell-rootd` 包，系统单元）。安装时是否启用取决于打包
配方：Debian 的 `postinst` 在 systemd 环境为 rootd 包执行
`systemctl enable agent-shell-rootd.service`，不 start；Arch 的 `PKGBUILD` 与 Nix
配方只安装单元，不 enable。daemon 用 D-Bus `NameHasOwner` 探测在线实例，缺席时特权
命令返回 `rootd not installed — privileged operation unavailable`，其余用户级命令
不受影响。该探测不区分「未安装」与「未启动」，所以用特权命令前先确认：

```sh
systemctl status agent-shell-rootd
sudo systemctl start agent-shell-rootd        # 需要时由管理员启动
```

## 文档与验证

- [`docs/build.md`](docs/build.md)：构建、PipeWire 门槛、三种打包配方的差异、安装后行为与开发自检。
- [`docs/agent-shell-design.md`](docs/agent-shell-design.md)：架构与设计（命令行面、输入与截图降级链、DE 检测、进程与提权模型）。
- [`tests/acceptance/README.md`](tests/acceptance/README.md)：验收用例目录、执行入口与豁免声明。
- CI：[`.github/workflows/pr-check.yml`](.github/workflows/pr-check.yml) 在 PR 上跑
  `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test --all-targets`、
  `--no-default-features` 构建与打包配方测试。

## 反馈

- 缺陷与功能请求：[实现仓 Issues](https://github.com/tsic404/agent-shell/issues)。
- 设计问题（对外契约、使用场景、验收判据）：[设计仓 Issues](https://gitea.tsic.top/tsic/agent-shell-design/issues)。
  该仓经权限控制，匿名访问仓库及 Issues 都会跳转登录页，需要 Gitea 账号与仓权限。
- 本仓未设独立的安全报告渠道。

## 许可证

Cargo 包元数据（`Cargo.toml` 的 `license = "MIT"`）、`packaging/arch/PKGBUILD` 的
`license=('MIT')` 与 `packaging/nix/flake.nix` 的 `meta.license` 均声明 MIT。仓库根
目前未附 `LICENSE` 文本文件；本页不构成新的许可决定。
