# agent-shell

Linux desktop agent shell：窗口管理、输入注入、截图捕获与无障碍集成，覆盖
KDE、GNOME、DDE、Hyprland、Sway 与 X11。

## 构建

```sh
cargo build --release --workspace
```

默认构建启用 `portal-screencast`（portal ScreenCast 的 PipeWire 流式截图路径），
需要 PipeWire dev 头（`libpipewire-0.3-dev` >= 0.3.37）。旧发行版——**DDE 20 /
UOS 20（libspa 0.3.15）**、Debian bullseye 0.3.19——自带的头缺
`spa_type_param_bitorder` 等符号，默认特性直编会失败，改用无 portal 路径：

```sh
cargo build --release --workspace --no-default-features
```

该命令关闭 `portal-screencast`，capture 回退到 portal Screenshot 与 X11 降级链
（`modules/capture/Cargo.toml` 的 `portal-screencast` feature）。

## 打包

- `packaging/debian/build-deb.sh` — dpkg-deb（agent-shell + agent-shell-rootd）
- `packaging/arch/PKGBUILD` — Arch Linux
- `packaging/nix/flake.nix` — Nix flakes
- `packaging/check.sh` — 三渠道打包检查入口（静态/完整安装模式，见 `docs/dev/packaging.md`）
- 版本化安装入口与发行说明见 `docs/releases/0.1.0.md`

三个脚本默认走 BE（`--no-default-features`）：`PKGBUILD`（Arch）恒走 BE——
portal-screencast 依赖 libspa-sys 0.10.1 的 `_libspa_rs` shim 符号与 release LTO
交互，在部分 Arch 类机器链接期报 undefined `spa_*_libspa_rs`（pre-existing 上游
问题，与 libpipewire 版本无关），故不启用。`build-deb.sh` 仅在 `libpipewire-0.3`
>= 0.3.37 时启用 `portal-screencast`；arm64（company-04 UOS）头版本上报不可靠，
无视门槛强制 BE。`flake.nix` 不探测 host 头，按 nixpkgs 自带 pipewire 的版本门槛
判定（nixos-unstable 为 1.x，恒启用 `portal-screencast`）。

## 常驻服务

安装包附带 user 单元 `agent-shell-daemon.service`（`graphical-session.target`），
Arch 与 Debian 包在安装/升级时以 `systemctl --global enable` 启用该单元——装完
即随桌面会话启动，无需手工 `systemctl --user enable`。单元以显式套接字形态拉起
常驻 daemon：

- 端点：`$XDG_RUNTIME_DIR/agent-shell.sock`——客户端用 `--socket` 或
  `AGENT_SHELL_SOCKET` 指向它接入常驻实例
- 单实例锁：`$XDG_RUNTIME_DIR/agent-shell-daemon.lock`——独立命名空间，不占用
  会话级锁，未指定端点的 CLI 仍可派生瞬态 daemon
- 停服/启服：`systemctl --user stop|start agent-shell-daemon`。停服（SIGTERM/SIGINT）
  走与空闲退出同一收尾——先按 dev/ino 复核回收端点，再在预算内释放组件，以 0 退出：
  `Restart=on-failure` 不会把一次停服当成崩溃重启。装配期（等待后端探测）与执行中
  的请求都不拖延停服：组件释放最多等 5 秒，超时同样以 0 退出、锁随进程退出释放。
  收尾优先走异步软收尾；由独立看门狗线程兜底——即使同步阻塞（如 KDE Wayland 的
  registry 往返、同步文件读取）占住执行器，信号仍能在期限内触发端点回收与退出，
  `start` 重新绑定同一端点。看门狗线程起不来按启动错误退出，不占用端点
- 空闲 30 分钟无连接即退出（契约行为）；未被接管的致命信号（SIGKILL）与默认处置
  的致命信号（SIGQUIT/SIGABRT 等）跳过析构，留下的端点文件由下次启动的连通性
  探测回收
- 日志进 journal：`journalctl --user -u agent-shell-daemon`

```sh
export AGENT_SHELL_SOCKET="${XDG_RUNTIME_DIR}/agent-shell.sock"
agent-shell daemon status
systemctl --user status agent-shell-daemon
systemctl --user stop agent-shell-daemon
systemctl --user start agent-shell-daemon
```
