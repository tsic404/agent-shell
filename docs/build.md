# 构建与打包

面向从源码构建、或给本仓打发行包的人。使用者安装与首次验证见
[`../README.md`](../README.md)。

## 前置条件

| 项 | 要求 |
| --- | --- |
| 工具链 | `rustup`；版本由 [`../rust-toolchain.toml`](../rust-toolchain.toml) 固定（当前 1.99.0） |
| `pkg-config` | 编译期系统库探测 |
| `libpipewire-0.3-dev` | **默认特性**要求 `libpipewire-0.3 >= 0.3.37` |
| `libclang` | 默认特性的 `libspa-sys` / `pipewire-sys` 经 bindgen 生成绑定，需要它（Arch 包 `clang`）；关闭 ScreenCast 时不编译该路径 |
| 图形会话 | 仅运行时需要，构建不需要 |

默认特性含 `portal-screencast`（`modules/capture/Cargo.toml` 的默认特性），它编译
ScreenCast 的 PipeWire 流式路径，需要 PipeWire 开发头。

## 源码构建

```sh
cargo build --release --workspace
```

产物在 `target/release/`：`agent-shell`、`agent-shell-daemon`、`agent-shell-mcp`、
`agent-shell-rootd`。cargo 不安装到 `PATH`，直接
`./target/release/agent-shell` 运行，或把该目录加进 `PATH`。

### 关闭 ScreenCast

`libpipewire-0.3` 低于 `0.3.37`，或机器上没有 PipeWire 开发头时，用无默认特性构建：

```sh
cargo build --release --workspace --no-default-features
```

这个开关作用于**所选成员**，不只是截图链。对截图链，它关闭 `portal-screencast`（即
ScreenCast 的 PipeWire 流式路径），capture 仍保留 portal Screenshot 与原生 X11 两条
路径；**原生 X11 兜底不适用于 Wayland 会话**——Wayland 下 portal 是唯一授权闸门，
不会降级去抓 XWayland root，未授权时报权限错误。只有原生 X11 会话才走 X11 后端。

同一开关也会关闭其它成员的默认特性：`agent-shell-shell`（`shell/Cargo.toml`）默认的
`kde`、`dde`、`gnome`、`hyprland`、`sway` 后端特性会一起关闭，对应桌面环境的装配
返回「不支持」（`shell/src/lib.rs` 的 `assemble_for`）。不要把它当成「只影响截图链」
的工作区级承诺；使用前先确认目标成员及各自默认特性。

旧发行版的自带头缺符号，`pkg-config --exists libpipewire-0.3` 探测不到：DDE 20 /
UOS 20（libspa 0.3.15）与 Debian bullseye（0.3.19）缺少 `spa_type_param_bitorder`
等 0.3.37 才引入的符号，默认特性直编会在编译期失败。打包脚本按 `.pc` 版本门槛
判定，而不是按「头文件能否找到」判定。

## 打包配方

三个配方产出不同形态，**都不发布到任何包仓库**；本仓没有现成安装包。

| 配方 | 产物 | 是否自编 | `portal-screencast` 判定 |
| --- | --- | --- | --- |
| `packaging/debian/build-deb.sh` | `agent-shell_<version>_<arch>.deb`、`agent-shell-rootd_<version>_<arch>.deb` | 仅当 `$TARGET_DIR/release` 下缺任一目标，或目标不可执行时自编；四个目标都**可执行**（脚本按 `-x` 判定，含交叉编译预构建产物）则**复用产物、跳过编译** | 自编时：`arm64`/`aarch64` 恒关闭；其他架构在 `pkg-config --atleast-version=0.3.37 libpipewire-0.3` 通过时启用 |
| `packaging/arch/PKGBUILD` | `agent-shell`、`agent-shell-rootd` 两个 pacman 包 | 总是自编 | 恒关闭：`cargo build --release --no-default-features` |
| `packaging/nix/flake.nix` | `agent-shell`、`agent-shell-rootd` 两个 Nix 包 | 总是自编（`buildRustPackage`） | 按 nixpkgs 自带 `pipewire.version >= 0.3.37` 判定；nixos-unstable 为 1.x，启用 |

几点取舍：

- Arch 恒关闭是因为 `portal-screencast` 依赖 libspa-sys 0.10.1 的 `_libspa_rs` shim
  符号，与 release LTO 在部分 Arch 类机器链接期报 undefined `spa_*_libspa_rs`，
  与 libpipewire 版本无关。因此 `PKGBUILD` 的 `makedepends` 不列 pipewire 开发头，
  但 `package_agent-shell` 的运行时 `depends` 仍含 `pipewire`。
- `build-deb.sh` 的 arm64 强制关闭，是因为 company-04（UOS arm64）系统头版本上报
  不可靠；门槛只用于需要自编且非 arm64 的分支。
- 复用已有 release 产物的路径意味着包里的能力取决于产物构建时的特性，不是打包
  脚本本次探测的结果。

## 安装后行为

| 包 | 安装时执行 | 不执行 |
| --- | --- | --- |
| user daemon（deb `postinst`、Arch `agent-shell.install`） | `systemctl --global enable agent-shell-daemon.service`：为所有用户在 `graphical-session.target.wants` 建链接 | `start`：当前会话不会立刻出现常驻实例，需 `systemctl --user start agent-shell-daemon` 或下次登录 |
| rootd（deb `postinst`，仅 systemd 环境） | `systemctl enable agent-shell-rootd.service` | `start`：需管理员按需启动 |

daemon 用 D-Bus `NameHasOwner` 探测 rootd 是否在线；缺席时特权命令返回
`rootd not installed — privileged operation unavailable`，其余命令不受影响。首次
polkit 授权不会拉起 rootd：授权发生在 rootd 已在线的实例内。

## 开发自检

与 CI（[`../.github/workflows/pr-check.yml`](../.github/workflows/pr-check.yml)）同口径：

```sh
cargo fmt --check
cargo clippy -- -D warnings
cargo build -p agent-shell-daemon --bin agent-shell-daemon
cargo test --all-targets
sh packaging/debian/build-deb-arch.test.sh
bash packaging/arch/pkgbuild.test.sh
```

`--no-default-features` 腿（无 PipeWire 开发头）：`cargo build --release --workspace
--no-default-features`。`required-features` 的截图用例由 CI 按特性逐目标执行，见
`pr-check.yml` 的 Test 步骤与 [`../tests/acceptance/README.md`](../tests/acceptance/README.md)。
