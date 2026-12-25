# 打包与安装检查（C-163 / TC-package-01）

本页登记 Arch、deb、Nix 三渠道的构建入口、安装入口与打包检查入口。判据正文
在设计仓 `docs/verification/criteria.md#tc-package-01` 与
`docs/design/contracts.md#c-163`，本页只写实现仓如何复算。

## 构建与安装入口

| 渠道 | 构建入口 | 完整安装入口（版本化发行说明） |
| --- | --- | --- |
| Arch | `packaging/arch/PKGBUILD`（源码固定到外层 checkout 提交） | `docs/releases/0.1.0.md` 的 Arch 入口（`packaging/arch/install.sh` 隔离临时 `PKGDEST`、为降权构建者在临时工作区准备可写 `HOME`/`CARGO_HOME`/`XDG_CACHE_HOME`/`RUSTUP_HOME`、经外部 `/usr/bin/env id` 解析身份、在 root 下经 `runuser` 降权跑 `makepkg -f`、以 root 装包并传播验权退出码；构建前置 `base-devel`/`git`/`cargo`/`makedepends` 在构建阶段核对） |
| deb | `packaging/debian/build-deb.sh` | `docs/releases/0.1.0.md` 的 deb 入口（`apt install --reinstall` 支持同版重装） |
| Nix | `packaging/nix/flake.nix`（`?dir=packaging/nix`） | `docs/releases/0.1.0.md` 的 Nix 入口（模块交付 CLI、用户服务与系统配置激活；先解析候选系统闭包与该配置内包，再 `nixos-rebuild switch`） |

三个渠道交付同一权限语义（C-163）：编号 `60-agent-shell-uinput.rules` 的 udev
`uaccess` 规则（早于 `73-seat-late.rules`）、启动加载 `uinput` 的配置（Arch/deb
为 `/usr/lib/modules-load.d/agent-shell-uinput.conf`，Nix 为
`boot.kernelModules`）、Nix 经 `services.udev.packages` 交付规则（不用落在
`99-local.rules` 的 `services.udev.extraRules`）。安装/激活时加载模块、重载并
应用规则、等待设备事件结束，再以 logind 活动本地 seat 的 UID 实际打开
`/dev/uinput` 核对有效权限；失败按阶段非零退出。不建专用组、不改属组与基础
mode、不改写管理员 ACL 策略。无运行中的 logind（chroot / debootstrap /
`nixos-install`）时安装成功，首次本地桌面登录后自动获权。

## 构建特性与 PipeWire 门槛

默认构建启用 `portal-screencast`（portal ScreenCast 的 PipeWire 流式截图路径），
需要 PipeWire 开发头 `>= 0.3.37`（`libpipewire-0.3-dev`）。`libspa-sys` 0.10.1 的
`type-info.c` 无条件引用 `spa_type_param_bitorder` 等 0.3.37 才引入的符号，旧头
发行版——DDE 20 / UOS 20（libspa 0.3.15）、Debian bullseye（0.3.19）——默认特性
直编会失败，须用 `cargo build --release --workspace --no-default-features`：关闭
`portal-screencast`，capture 回退到 portal Screenshot 与 X11 降级链
（`modules/capture/Cargo.toml` 的 `portal-screencast` feature）。

三个渠道脚本的默认特性：

- `PKGBUILD`（Arch）恒走 BE（`--no-default-features`）：`portal-screencast` 依赖
  `libspa-sys` 0.10.1 的 `_libspa_rs` shim 符号与 release LTO 交互，在部分 Arch 类
  机器链接期报 undefined `spa_*_libspa_rs`（pre-existing 上游问题，与 libpipewire
  版本无关），故不启用。
- `build-deb.sh` 仅在 `libpipewire-0.3 >= 0.3.37` 时启用 `portal-screencast`；
  arm64（company-04 UOS）头版本上报不可靠，无视门槛强制 BE。
- `flake.nix` 不探测 host 头，按 nixpkgs 自带 pipewire 的版本门槛判定
  （nixos-unstable 为 1.x，恒启用 `portal-screencast`）。

## 打包检查入口

```sh
bash packaging/check.sh --mode static --channel all
bash packaging/check.test.sh
```

完整安装检查（需要真实内核 uinput、udev、logind 与 GNOME Wayland 桌面会话，
由 QA 在代表环境执行）：

```sh
sudo bash packaging/check.sh --mode full --channel arch \
  --expected-commit '<7 位或完整构建提交>' \
  --click-coordinates 'X,Y' \
  --evidence-dir target/package-check-evidence \
  --report target/package-check-report.txt

# deb：对候选归档调用 apt --reinstall
sudo bash packaging/check.sh --mode full --channel deb \
  --deb-archive ./target/agent-shell_0.1.0_$(dpkg --print-architecture).deb \
  --expected-commit '<7 位或完整构建提交>' \
  --click-coordinates 'X,Y' --evidence-dir target/package-check-evidence

# Nix：固定 flake#host，先解析候选闭包再 switch
sudo bash packaging/check.sh --mode full --channel nix \
  --nix-flake "$PWD#<host>" \
  --expected-commit '<7 位或完整构建提交>' \
  --click-coordinates 'X,Y' --evidence-dir target/package-check-evidence
```

### 参数

| 参数 | 说明 |
| --- | --- |
| `--mode static\|full` | 必填。静态一致性检查或完整安装检查 |
| `--channel arch\|deb\|nix\|all` | 渠道，静态模式默认 `all`；完整模式一次限定一个渠道（不接受 `all`） |
| `--packaging-dir DIR` | 静态模式检查的打包目录，默认 `packaging/`；用于负向夹具 |
| `--release-doc FILE` | 静态模式核对的版本化发行说明，默认 `docs/releases/0.1.0.md`；用于负向夹具 |
| `--deb-archive FILE` | deb 完整模式的候选 .deb 归档；检查器解析输入绝对路径后复制到本次独立暂存目录（目录 0755、文件 0644），以同一暂存路径执行 `dpkg-deb`、成员摘要、`apt-get install --reinstall -y` 与安装后复算，并绑定归档整体摘要、成员与已安装状态（与 `--channel deb` 配套） |
| `--nix-flake PATH#HOST` | Nix 完整模式的固定 flake 路径与 NixOS 配置名；检查器先 `nix eval` 候选 `system.build.toplevel` 与 `environment.systemPackages` 内的 agent-shell 包，再 `nixos-rebuild switch --flake PATH#HOST` |
| `--click-coordinates X,Y` | 完整模式真实入口 `agent-shell input click --at X,Y` 的坐标 |
| `--agent-shell PATH` | 可选；解析后必须与已安装产物解析出的 CLI 为同一路径（不接受外部同版二进制） |
| `--expected-commit SHA` | 完整模式校验候选 CLI `--version` 的期望构建提交（默认取当前 git `HEAD` 前 7 位） |
| `--evidence-dir DIR` | 完整模式逐渠道原始证据输出目录；完整通过必须留存原件 |
| `--report FILE` | 把裁决与断言输出同时写入文件 |

### 环境前提

- 静态模式：仅需 bash、`grep`/`sed`/`find`；不访问内核、udev、logind 或桌面。
- 完整模式：可复位的真实 GNOME Wayland 桌面（活动本地 seat 会话）、内核
  uinput 能力、udev、logind；安装入口需要管理员权限；`--click-coordinates`
  指向可观察点击的普通应用位置；安装只执行从已核对安装解析出的 CLI
  （Arch/deb `/usr/bin/agent-shell`、Nix `/run/current-system/sw/bin/agent-shell`），
  `--version` 须匹配 `Cargo.toml` 版本与期望构建 commit；渠道包/系统状态须
  证实候选归档成员/闭包与已安装文件摘要一致、规则归候选包所有，
  `--evidence-dir` 须可写。
  缺任一前提时对应断言报
  `NOT_RUN`，不输出完整检查通过；在线 logind 查询失败报 `FAIL`，不与合法
  无活动会话混淆。注意：本入口的 `click` 断言只验证真实 `agent-shell input
  click --at X,Y` 命令执行退出 0，目标应用的一次命中由独立运行验收（U）
  核实，不得从 `complete=true` 推定。
- 桌面会话判定：活动本地 seat 会话须为 Wayland（取 logind `Type`，缺失时取
  `XDG_SESSION_TYPE`），桌面由 logind `Desktop` 或活动会话环境的
  `XDG_CURRENT_DESKTOP` / `XDG_SESSION_DESKTOP` 确认包含 GNOME。GDM 不向
  `pam_systemd` 传 `desktop=`，
  `Desktop` 可能为空，此时从会话领导者、同 logind 会话进程、活动用户的
  systemd 用户管理器或同 UID 进程的环境读取 `XDG_*`；未找到活动本地会话或
  非 GNOME Wayland 时 `desktop-session` 报 `NOT_RUN`，不进入安装。

### 静态断言

`--mode static` 逐渠道检查：

- 规则文件与生效顺序：以 `cd -- "$packaging_dir" && pwd -P` 固定物理根；
  共享 `debian/60-agent-shell-uinput.rules` 必须是非链接普通文件，`debian`
  源目录不得是链接；`find -P` 以 NUL 分隔枚举全部名称为 `*.rules` 的目录项
  （含符号链接、悬空链接与同名目录），与共享规则物理绝对路径精确比较；指向
  目录的符号链接不跟随并拒绝。投递动作直接核对实际安装语句：按渠道精确保留
  现有引号写法，匹配整条逻辑命令、恰好四个参数词（含命令名），保留引号、
  反斜杠、`$` 与 CR 原字节；不做 Shell 求值、不删除引号后重拼。扫描分两阶段：
  先按非空、非整行注释物理行的 LF 前最后一个字节是否为 `0x5c` 归并逻辑行，
  不提前在边界上截断记录；再在许可阶段要求每个续行边界是末尾单个反斜杠，
  且其前紧邻引号外未转义的空格或 Tab，去掉该反斜杠与 LF、保留两侧原空白、
  不补字符；不满足边界的整条记录判为无效。行尾反斜杠后有空白、未闭合引号、
  跨注释续行与 EOF 悬空续行不得成为有效投递；空白与整行注释只在命令之间
  跳过，不跨注释拼接。CR 不算空格/Tab/LF，含显式 `.rules` 或 `rules.d` 的
  投递记录携带 CR 即报 `CR byte in rule delivery`，诊断显示 `<CR>`；不额外
  检查无关脚本记录的 CR。确切接受集（每渠道恰好一条，引号属于匹配内容）：
  Arch `install -Dm644 packaging/debian/60-agent-shell-uinput.rules "$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"`；
  deb `install -Dm644 "$SCRIPT_DIR/60-agent-shell-uinput.rules" "$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"`；
  Nix `postInstall` 中
  `install -Dm644 packaging/debian/60-agent-shell-uinput.rules $out/lib/udev/rules.d/60-agent-shell-uinput.rules`。
  不额外接受裸 deb 源路径、Nix 双引号目标、单引号、转义 `$`、`${VAR}` 或
  拼接词；其他涉及 `.rules` 或 `rules.d` 的动作默认拒绝（仅放行 deb 既有
  六个双引号参数的 `mkdir -p` 目的目录准备）。错装目录报
  `rule-destination FAIL` 并给出带原样引号的实际与期望完整路径；语法不符报
  `unexpected udev rule install syntax` 并给出带原样引号的 `got …, want …`
  完整命令，同时 `rule-installed` 失败；Nix 不得使用
  `services.udev.extraRules`。
  边界不许可的记录报 `unexpected udev rule install syntax: non-word-boundary
  continuation`，带物理行号与 `got …, want …`，不能被截断后让下一行重新作为
  独立 `install` 或 `mkdir` 参与匹配。
- 规则内容（许可格式白名单）：共享 `60-agent-shell-uinput.rules` 去掉空行与
  整行注释后必须恰好一条有效规则行，且整行匹配
  `KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"`
  （仅允许行首尾空白；不允许续行、额外条件、替换赋值 `TAG=`/`TAG:=`、赋值项
  内空白、间接展开、静态节点改动或第二条规则）。不检查或改写系统与管理员
  自有规则；项目交付树内不得出现第二份 `*.rules` 目录项（`rule-delivery`）。
- 模块加载：Arch/deb 交付并安装 modules-load.d 的 `uinput`；Nix 模块设置
  `boot.kernelModules = [ "uinput" ]`。
- ACL 与安装依赖：Arch 包依赖含 `systemd`、`acl`、`kmod`、`util-linux`；deb
  `Depends` 含 `systemd`、`acl`、`kmod`、`udev`、`util-linux`；Nix 经
  `services.udev.packages` 交付规则，并将包加入 `environment.systemPackages`
  与 `systemd.packages`、启用 `graphical-session.target` 下的用户服务。
- sysusers/tmpfiles/udev 一致性：不交付引用 `uinput` 的 sysusers/tmpfiles
  或冲突设备处理。
- 安装/激活脚本：包含模块加载、规则重载与触发、`udevadm settle`、logind
  活动 seat 的真实 `User` 属性查询与 `setpriv` 实际打开；不得
  `groupadd`/`usermod`/`setfacl` 或直接改设备权限。
- Arch 入口：`packaging/arch/install.sh` 隔离临时 `PKGDEST`（不复用同名
  旧包）、为降权构建者准备私有可写 `HOME`/`CARGO_HOME`/`XDG_CACHE_HOME`/
  `RUSTUP_HOME`、构建阶段核对系统工具链与前置（缺项非零并指出缺项）、root
  下经 `runuser` 降权执行 `makepkg -f`、以 `pacman -U` 安装并经
  `post_install` 传播验权退出码；身份查询经外部 `/usr/bin/env id` 走 PATH
  （不使用 shell 内建或 `command id`）；PKGBUILD 的 git 源固定到外层
  checkout `HEAD`。
- Nix 激活：`system.activationScripts.agent-shell-uinput` 的
  `lib.stringAfter` 依赖解析为 nixpkgs 的 `udevd`（不是不存在的 `udev`），
  激活失败以 `exit 1` 传播；规则经 `services.udev.packages` 交付并包含
  CLI 与用户服务入口。`packaging/nix/eval-module.sh` 用锁定的 `flake.lock`
  对真实 nixpkgs 执行 `nixosSystem` 求值，核对生成的激活脚本中 `udevd` 与
  `etc` 先于 `agent-shell-uinput`。
- 发行入口：版本化发行说明以显式发布输入 `RELEASE_REF`（完整提交或版本
  标签，禁用 `git log -1` 追踪文档）固定源码，保留产物摘要，使用受支持
  Arch 安装入口、按 `dpkg --print-architecture` 选择 deb、并以
  `?dir=packaging/nix` 引用 Nix flake 的系统模块。

负向输入（`packaging/check.test.sh` / `activate.test.sh` 逐项验证非零失败）：
悬空组引用、缺模块加载配置、缺 ACL 依赖（缺 `uaccess` 标签、缺 `acl`/
`systemd`/`kmod`/`udev`/`util-linux`）、整行注释或范围/标签分离的规则、
晚于 seat 授权执行的规则（编号 `>= 73` 或 Nix `extraRules`）、冲突
sysusers、未固定的 Arch 源码、缺少验权传播的 Arch 入口、不可解析的 Nix
激活依赖、Nix 缺用户入口或不传播失败、以及不完整或写死架构的发行入口。
规则交付另覆盖：路径包含共享源子串的额外规则目录项、指向共享规则的
`*.rules` 链接与悬空链接、共享规则本身为链接、`debian` 源目录为链接、
三渠道装错规则目录、单引号/裸路径/转义 `$`/`${VAR}`/Nix 双引号等不符合
接受集的投递语句，以及未闭合引号、行尾反斜杠带空白、跨注释续行和悬空续行。
另覆盖非词边界续行（如在规则安装行前插入 `: prefix\`）与规则投递记录中的
CR（目标闭合引号后插入 `0x0d`，或整份文件改 CRLF）。

### 完整模式的产物核对

- Arch：候选成员用 `LC_ALL=C pacman -Qplq -- "$candidate_archive"`，实装成员用
  `LC_ALL=C pacman -Qlq -- agent-shell`，两份列表均以绝对路径整行精确匹配
  `/usr/bin/agent-shell` 与 `/usr/lib/udev/rules.d/60-agent-shell-uinput.rules`
  （目录项与同名前缀不能补足）；传给 `bsdtar` 的成员名去掉开头 `/`，解出
  文件与磁盘安装文件都必须是普通非链接文件，再分别比对 SHA256。保留
  `pacman -Qp` / `pacman -Q` 的包名与版本比对；逻辑路径与磁盘读写路径在
  夹具中分开映射。
- deb：暂存副本、`dpkg-deb` 成员提取、整包 SHA256、`apt-get install
  --reinstall -y` 与安装后复算使用同一暂存绝对路径；安装返回后复算的摘要
  必须不为空且与安装前相同，否则报 `candidate deb archive digest changed
  during install`，保持 `installation=RUN`、`complete=false`。证据保留
  `candidate_deb`（规范化输入）、`candidate_deb_install_path`（实际传给 apt
  的暂存路径）、`candidate_deb_sha256`（完整 64 位十六进制摘要）、包与版本、
  现有 CLI/规则成员摘要与安装原文。

### 证据字段与退出语义

输出为逐行 `key=value`：

- 渠道裁决：`channel=<arch|deb|nix> mode=<static|full> scope=<static-only|full-install> installation=<NOT_RUN|RUN> complete=<false|true> verdict=<PASS|FAIL|NOT_RUN>`
- 断言明细：`assertion=<id> result=<PASS|FAIL|NOT_RUN> detail=<...>`
- 总裁决：`overall mode=... scope=... installation=... complete=... verdict=...`
- 完整模式原始证据另含 `session-env`（会话领导者 PID 与读到的 `XDG_*` 值）
  与 `logind`（含 `Type`/`Desktop`/`Leader`），用于复核 `desktop-session` 判定。

退出码：

- 静态模式：全部适用断言通过 → `0`，且报告 `scope=static-only`、
  `installation=NOT_RUN`、`complete=false`；任一断言失败 → 非零。静态模式的
  `0` 只表示静态断言通过，不能充当完整检查通过。
- 完整模式：仅当静态断言、安装、ACL 核对与真实入口全部完成且通过 →
  `0` 且 `complete=true`（`installation` 只有在安装入口实际执行后才是
  `RUN`）。缺桌面会话、未执行安装、未执行真实入口、或存在未通过项 → 非零
  且 `complete=false`：未执行项报 `NOT_RUN`，已执行失败项报 `FAIL`（含在线
  logind 查询失败、安装失败、入口版本不符、ACL 拒绝、点击失败与证据写入
  失败）；失败汇总保留 `installation=RUN`。

CI：`.github/workflows/pr-check.yml` 的 `package-check` job 运行
`packaging/check.sh --mode static --channel all`、`packaging/check.test.sh`、
`packaging/nix/activate.test.sh` 与 `packaging/nix/eval-module.sh`（真实锁定
nixpkgs 的 NixOS 模块求值）；
`check` job 的 `Test (Packaging)` 步骤运行 Arch/deb 构建与安装钩子测试。
