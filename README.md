# agent-shell

让 agent 像用户一样操作 Linux 桌面：提供窗口管理、输入注入、截图捕获与无障碍集成的命令行外壳，
含 `agent-shell` CLI、MCP 服务与随桌面会话启动的用户级常驻 daemon。

支持 KDE、DDE、GNOME、Hyprland、Sway、X11 通用、wlroots Wayland 与 TTY 会话；
其余桌面环境一律显式返回「不支持」。DDE 的原生通道为 X11（不区分发行版本，不做运行时
版本检查）与 25 版的 Treeland Wayland（按主机 `/etc/os-release` 的 `ID=deepin`、
`VERSION_ID=25` 准入）；其余 DDE Wayland 版本在装配前显式拒绝并报
「DDE Wayland 版本不受支持或无法确认」。合成器装配覆盖 KDE、DDE（X11 与 Treeland
Wayland）、GNOME，其余会话的合成器槽为空，健康体检报「本会话不可用」。

重要限制：源码默认构建需 PipeWire 开发头 `>= 0.3.37`（旧头用 `--no-default-features`）；
Arch `PKGBUILD` 恒走 `--no-default-features`；`/dev/uinput` 访问由系统级安装建立，
直接运行源码时需当前用户可读写 `/dev/uinput`。

## 前置条件

- Rust `1.99.0`（`rust-toolchain.toml`；`Cargo.toml` 的 `rust-version` 同值）。
- 默认构建启用 `portal-screencast`，需要 PipeWire 开发头 `>= 0.3.37`；旧头改用
  `--no-default-features`（原因见 [`docs/dev/packaging.md`](docs/dev/packaging.md)）。
- `/dev/uinput` 访问：Arch/deb/Nix 系统级安装会交付 udev `uaccess` 规则，为活动本地
  桌面会话建立读写 ACL，无需重新登录；直接运行源码时需当前用户已可读写 `/dev/uinput`。
- 特权链路 `agent-shell-rootd` 需要 `polkit`（Arch `makedepends`，deb 由
  `agent-shell-rootd` 的 `polkitd | policykit-1` 依赖提供）。

## 快速开始

发布输入与完整说明见 [`docs/releases/0.1.0.md`](docs/releases/0.1.0.md)。先把源码
固定到发布提交（`RELEASE_REF` 为发布记录中的完整 40 位提交或 `v0.1.0` 标签）：

```sh
RELEASE_REF=<发布记录中的完整 40 位提交或 v0.1.0 标签>
git clone https://github.com/tsic404/agent-shell.git
cd agent-shell
git checkout --detach "$RELEASE_REF"
git rev-parse HEAD
```

按渠道安装其一：

- **Arch**：`./packaging/arch/install.sh`（root 或 `sudo` 运行；构建并安装
  `agent-shell` 与 `agent-shell-rootd`，安装后应用并核对 uinput 访问）。
- **Debian / Ubuntu**：`./packaging/debian/build-deb.sh` 生成
  `target/agent-shell_0.1.0_<arch>.deb`（以及特权链路 `agent-shell-rootd` 的 deb），再
  `sudo apt install --reinstall "./target/agent-shell_0.1.0_$(dpkg --print-architecture).deb"`。
- **NixOS**：在系统配置中引入 `packaging/nix` 的 flake 系统模块后
  `sudo nixos-rebuild switch --flake .#<host>`，配置片段见
  [`docs/releases/0.1.0.md`](docs/releases/0.1.0.md)。

安装后（已有活动本地桌面会话无需重新登录），检查这些可观察结果：

```sh
agent-shell --version
agent-shell doctor
systemctl --user status agent-shell-daemon
agent-shell daemon status
```

- `agent-shell --version` 输出 `agent-shell 0.1.0 (<构建提交短标识>)`。
- `agent-shell doctor` 逐项输出诊断（每项以 `✓` 就绪、`⚠` 降级/待确认或 `✗`
  不可用开头）：无 `✗` 行时退出 0，有 `✗` 行时以退出码 2 结束并给出原因。
- `systemctl --user status agent-shell-daemon` 显示 `active (running)`；若未随会话
  自动启动，执行 `systemctl --user start agent-shell-daemon` 后再查。
- `agent-shell daemon status` 输出 JSON，含 `"running": true`。

## 从源码构建

```sh
cargo build --release --workspace
```

默认启用 `portal-screencast`（portal ScreenCast 的 PipeWire 流式截图路径），需要
PipeWire 开发头 `>= 0.3.37`。旧发行版（libspa 0.3.15 / 0.3.19）的头缺所需符号，
改用无 portal 流式路径的构建（细节见
[`docs/dev/packaging.md`](docs/dev/packaging.md)）：

```sh
cargo build --release --workspace --no-default-features
```

该命令关闭 `portal-screencast`，capture 回退到 portal Screenshot 与 X11 降级链
（`modules/capture/Cargo.toml` 的 `portal-screencast` feature）。

## 打包

- `packaging/arch/install.sh` — Arch 唯一受支持的安装/升级入口（`packaging/arch/PKGBUILD`）
- `packaging/debian/build-deb.sh` — 生成 dpkg-deb 包（`agent-shell` + `agent-shell-rootd`）
- `packaging/nix/flake.nix` — Nix flakes 系统模块
- `packaging/check.sh` — 三渠道打包检查入口（静态/完整安装模式）
- 版本化安装入口与发行说明见 [`docs/releases/0.1.0.md`](docs/releases/0.1.0.md)；
  各渠道默认特性（BE）与检查细节见 [`docs/dev/packaging.md`](docs/dev/packaging.md)

## 常驻服务

安装包附带用户单元 `agent-shell-daemon.service`，安装时以
`systemctl --global enable` 启用并随 `graphical-session.target` 启动。端点、启停与
日志：

```sh
export AGENT_SHELL_SOCKET="${XDG_RUNTIME_DIR}/agent-shell.sock"
systemctl --user status agent-shell-daemon
systemctl --user stop agent-shell-daemon
systemctl --user start agent-shell-daemon
journalctl --user -u agent-shell-daemon
```

看门狗、空闲 30 分钟退出、SIGKILL 后端点回收与单实例锁语义见
[`docs/dev/daemon.md`](docs/dev/daemon.md)。

## 文档导航

- 用户场景与设计（设计仓 `tsic/agent-shell-design`，需该仓访问权限）：
  `docs/usage/health.md`（SCN-1 健康体检）、`docs/usage/desktop.md`（SCN-3 桌面操作）、
  `docs/design/contracts.md`（架构契约）。
- 实现仓文档：[`docs/agent-shell-design.md`](docs/agent-shell-design.md)（架构设计）、
  [`docs/dev/packaging.md`](docs/dev/packaging.md)（打包与构建特性）、
  [`docs/dev/daemon.md`](docs/dev/daemon.md)（常驻服务）、
  [`docs/dev/coverage.md`](docs/dev/coverage.md)（单测覆盖率）、
  [`tests/acceptance/README.md`](tests/acceptance/README.md)（验收用例目录）、
  [`docs/releases/0.1.0.md`](docs/releases/0.1.0.md)（发行说明）。
- 问题反馈：<https://github.com/tsic404/agent-shell/issues>。

## 许可证

MIT（`Cargo.toml` 的 `[workspace.package].license`）。
