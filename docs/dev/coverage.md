# 单测行覆盖率（AC-123）

本页记录覆盖率入口、统计口径、当前基线与 CI 门禁。判据正文在设计仓
`docs/verification/criteria-integration.md#AC-123`，本页只写实现仓如何复算。

## 入口

```sh
cargo install cargo-llvm-cov --locked --version 0.9.4   # 一次性
sh scripts/coverage.sh                                  # 与 CI 同一命令
```

`scripts/coverage.sh` 依次执行：

1. 按固定顺序取得两把锁（目标目录 → 报告目录）：目标锁保护构建产物与
   profile，报告锁保护 `COVERAGE_DIR`，不同 `CARGO_TARGET_DIR` 共用同一输出
   目录时也不交叉；然后只清理本入口上一次的产物（自定义目录里的无关文件与
   锁文件保留）、清空本次 profile 目录的 `*.profraw`；
2. 默认特性：`sh scripts/coverage_run_tests.sh`（无显示）再
   `xvfb-run -a sh scripts/coverage_run_tests.sh`（Xvfb 是测试专用虚拟显示，
   不是真实桌面会话），然后 `cargo llvm-cov report` 导出 `lcov.default.info`；
3. `--no-default-features` 再跑一轮无显示单测并导出 `lcov.nodflt.info`，把只在
   关闭 PipeWire 特性时编译的生产行纳入分母；
4. 测试期间导出 `NODE_V8_COVERAGE`，`scripts/js_coverage.py` 把随包 GNOME 扩展
   `components/compositor/mutter/src/extension.js` 的 V8 覆盖转成同一行口径的
   lcov；`scripts/shell_coverage.py` 用 `bash -x` 在 stub PATH 下执行随包
   安装/启动脚本并收集行覆盖；
5. `scripts/coverage_report.py` 把多份 lcov 按 `(文件, 行)` 取并集、命中取最大，
   按整数判据 `5*N >= 4*D` 裁决，并把最终裁决（达标／不达标／缺证／单测失败）
   在打印与写文件之前定下来；
6. 产物：`lcov.default.info`、`lcov.nodflt.info`、`js.lcov`、`shell.lcov`、
   `manifest.json`、`summary.json`、`report.txt`。

退出码与报告一致：0 达标、1 不达标或单测失败、2 缺证；缺证优先于单测失败，
入口退出码必须等于 `summary.json` 的 `exit_code`（同一场景两种失败不会出现
报告写 2、入口返回 1）。两个 Rust 组合报告都是必需输入：缺任一份时入口直接
判不可判定（退出 2），并覆盖旧裁决，不写成功文本。

`summary.json` 只有一套 schema，正常统计与缺证分支字段相同：
`min_percent`、`n`、`d`、`percent`、`integer_check`、`integer_check_pass`、
`threshold_pass`、`pass`、`verdict`、`exit_code`、`test_status_failed`、
`unmeasured`、`exclusions`、`files`、`missing_reports`。缺证分支由
`coverage_report.py --missing-report <报告名>` 写出：无法计算的 `n`/`d`/
`percent`/`integer_check` 为 `null`，`integer_check_pass`/`threshold_pass`
为 `false`，`files` 为空数组，`missing_reports` 列出缺失的必需报告，
`unmeasured` 同步列出对应条目；`report.txt` 与退出码取同一裁决。

正式统计前先跑两个自检：`scripts/coverage_report_selftest.sh` 用合成报告验证
裁决路径（真实两文件清单、整文件缺 lcov、单测失败/缺证的人读与机器裁决），
`scripts/coverage_harness_selftest.sh` 验证入口的报告目录保留、工具安装、两把锁
互斥、缺必需报告判缺证、固定 80% 下仅覆盖率不足的失败路径，以及「缺证 + 单测
失败」时入口与报告退出码一致；字段集在达标、仅缺证、缺证 + 单测失败三种场景
逐一断言，缺证分支的完整字段值也在自检中固定。
测试腿 `scripts/coverage_run_tests.sh` 按 `scripts/coverage-skips.txt` 逐条
`--skip` 进程级契约用例（断言依赖另一个进程完成的用例，含 audit 的多进程
写者两条）：它们仍在 CI 正常 job 的 `cargo test --all-targets` 执行，但不向
AC-123 贡献命中。新增同类用例时同步登记。

## 口径

- **分子 N / 分母 D**：lcov 中生产可执行行的命中数与总数。`#[cfg(test)]`
  覆盖的文件内范围从两边同时剔除。
- **分母清单**：`git ls-files '*.rs' '*.js'` 加上随正式包执行的
  `packaging/debian/postinst`、`packaging/debian/prerm`、
  `packaging/arch/agent-shell.install`、`packaging/rootd-pkexec`，再扣除
  `scripts/coverage-exclusions.txt` 的逐项申报，不从报告反推。
- **可执行行集合**：`scripts/coverage_manifest.py` 独立生成语句级清单：逐文件
  去除注释、字符串与模板数据后，保留含执行关键字（`let`/`match`/`if`/`for`/
  `while`/`loop`/`return`/`=>` 与断言、panic 宏）的行；函数/`impl`/`struct`/
  `enum`/`trait`/`type`/`const`/`static` 声明、属性、`use`/`mod` 声明与
  `#[cfg(test)]` 范围剔除。清单与 lcov 按 `(文件, 行)` 取并集：工具未报告
  （未编译/未加载）的生产语句仍留在分母，未命中计 0。整文件没有 lcov 记录
  但清单列出可执行行时，按 0 命中计入分母（缺整个记录不让分母缩水）；只有
  清单也给不出行、文件仍有生产可执行代码时才判不可判定（退出 2）。
- **排除项**（类别与理由见排除清单）：workspace 验收/集成测试、仅由
  `#[cfg(test)]` / 测试专用特性装载的用例文件与夹具（`*test_support.rs`、
  `*testsupport.rs`、`fork_guard.rs`、私有 Xvfb 夹具 `test_fixture.rs`）、
  可执行示例、`build/` 构建脚本、`wayland-scanner` 生成的 `protocol_gen.rs`。
  测试、生成、第三方之外的生产文件一律计入分母，未加载也计入。
- **只计隔离单测**：`--lib --bins` 目标；`tests/` 的契约/端到端用例不贡献
  命中。断言依赖另一个进程完成的用例（mcp/cli 的子进程契约、rootd 的作业与
  信号生命周期）按 `scripts/coverage-skips.txt` 逐条排除；测试自带的私有
  `dbus-daemon`/socketpair 属隔离夹具（被测代码在本进程内运行）仍计入。
  Xvfb 只提供虚拟显示夹具，测试仍是同一批 lib/bin 单测。
- **特性组合**：默认特性（无显示 + Xvfb）与 `--no-default-features`（无显示）
  各产出一份 lcov；同一路径行号取并集，命中取各组合最大值。只在某个组合里
  编译的分支仍留在 D（未命中计 0），不因同文件在另一组合有命中而消失。
- **JS 行口径**：可执行行由 JS 词法确定：注释、字符串和模板字面量的文本
  数据（如 `extension.js` 里的 XML）不计入；模板 `${...}` 表达式与普通语句
  仍计入。命中看该行内任一 V8 range 起点 count>0，否则看包含行首的最内层
  range。扩展由 Rust 单测通过 node 驱动，未执行函数仍在函数表中计 0；缺少
  coverage 数据时 `js_coverage.py` 退出 2，gate 失败，不报达标。
- **随包脚本行口径**：可执行行排除空行、注释、纯结构行（`{`/`}`/`fi`/`done`/
  `esac`/`then`/`else`/`;;`）、函数定义头与 case 模式行；`bash -x` 的
  `PS4='+${LINENO}: '` trace 给出命中行。systemctl/pkaction/udevadm/pkexec/
  modprobe/loginctl/setpriv/id 由 stub 顶替并记录收到的命令与参数（udevadm
  info、loginctl、id 返回固定活动 seat 夹具值）；钩子里的
  `/run/systemd/system` 与 `/dev/uinput` 在沙箱副本中改写为固定夹具，有/无
  systemd 两轮分别断言调用的命令，Arch 三个钩子逐个执行、逐个断言，任一钩子
  失败或缺采样都判不可判定。
- **每次新鲜数据**：只删除本入口上一次的产物（`lcov.*.info`、`js.lcov`、
  `shell.lcov`、`summary.json`、`report.txt`、`manifest.json`、
  `js-coverage/`），自定义 `COVERAGE_DIR` 里的无关文件与锁文件保留；每轮测试
  前删除 profile 目录下 `*.profraw`（cargo-llvm-cov 0.9.4 的 `--no-report`
  关闭自动清理）；JS/shell lcov 只在本次成功生成时并入。并发运行由 `flock`
  串行化：同一 `CARGO_TARGET_DIR` 由目标锁、同一 `COVERAGE_DIR` 由报告锁，
  两次取证不会交叉复用 profile 或互相清掉报告。

## 整改前后

基线与整改后使用同一可复现入口：同一 `scripts/`（本提交版本，含
`coverage-exclusions.txt`、`coverage-skips.txt` 与语句级清单）、
cargo-llvm-cov 0.9.4、rust 1.99.0、`--lib --bins`、默认特性两轮 +
`--no-default-features` 一轮。基线 `8a4b358` 在该提交的 worktree 上用本提交
的 `scripts/` 重新采样（干净 profile、同一清单与排除项）：N=12523，D=27475，
45.58%，`5*N=62615 < 4*D=109900`，不达标。该次采样为规避旧树并行 `fork`
继承监听 fd 造成的既有偶发失败（`serve::tests::bind_reclaims_stale_socket_file`
在旧树并行腿失败、单独执行通过、本分支同用例在完整并行腿通过），用
`RUST_TEST_THREADS=1` 串行执行单测；入口、scripts、清单与排除项不变，因此
该次运行是「单测全过、仅覆盖率不足」的失败取证。入口摘要、执行日志、清单、
各组合原始 lcov 与逐文件报告见附件 `tsi-5131-baseline-7th.tgz`，供复算比对。

本分支本机实测（同一入口，独立于基线运行的目标目录与报告目录；该次采样即本
提交的工作树）：

| 项 | 值 |
| --- | --- |
| N | 22222 |
| D | 27478 |
| 5×N | 111110 |
| 4×D | 109912 |
| 显示百分比 | 80.87% |
| 裁决 | 达标（全部单测腿 0 失败） |

两侧分母只差 3 行，逐文件比对全部落在 `components/compositor/mutter/src/
install.rs`（本分支新增的生产语句），其余文件的行数一致。差异集中在命中行：
`5*N` 从 62615 增至 111110，来自后端适配层、CLI/daemon 分派、KWin/X11
合成器、portal ScreenCast、rootd D-Bus 与 a11y 桥接的隔离单测。随包扩展
两侧同为 171/217，随包脚本两侧同为 26/26。

清单生成器此前有一处行号错位缺陷：词法扫描在字符串/原始字符串/生命周期态的
换行处不落行，导致后续行号整体前移，注释与花括号被误当成可执行行计入分母
（多计 1199 行，显示为 76.12%）。修正后逐文件断言“清单行数 = 源码行数”，
注释、空白与数据行不再进入分母；`coverage_manifest.py` 对不齐即退出 2。

分母仍由“工具报告的已编译行 ∪ 独立清单的语句行”组成：工具未报告（未编译/
未加载）的生产语句留在 D，未命中计 0。这是 AC-123 判据正文的直接实现——
判据要求“按设计已支持但本次未加载的分支仍计入分母”，所以清单不是从工具
报表反推，而是逐文件独立生成的语句级列表，再与 lcov 取并集。

因此本页的百分比**故意低于**工具只统计已编译行时的算术结果（约 83%）：
差额就是这些工具未计量/未加载的生产语句。把它们从分母移除会让报表更接近
工具算术，却偏离判据意图；只有“非可执行行”（注释、花括号、纯声明）才剔除，
“未加载/未被工具计量”仍留在分母。两类判断由 `coverage_manifest.py` 的语句
级清单分别承担，且逐文件断言“清单行数 = 源码行数”。

新增的 X11 用例**自己拉起私有 Xvfb**（`components/displayserver/x11/src/
test_fixture.rs`）并通过 `PrivateDisplay::connect` 显式连接，不读宿主
`DISPLAY`：创建窗口、设置 EWMH 属性，并断言组件发出的 ClientMessage 目标与
参数（移动的 x/y、最大化的两个状态原子），覆盖列表/活动窗口/聚焦/移动/缩放/
最小化/最大化/关闭/工作区/监视器及列表回退；截图与 XTest 封装同腿验证。
跨进程取号由 Xvfb 自己的 `/tmp/.X<n>-lock`（内容为 server PID）裁决：夹具只在
lock 的 PID 等于自己拉起的子进程时才认为显示属于自己，输了竞争就换号，只清理
自己拥有的 lock/socket；候选被占用时不连接、不改写、不清理别人的显示。机器
没有 `Xvfb` 时用例跳过并说明，夹具起不来或连不上则报错，不静默退化到宿主显示。


单测：默认特性两轮与 no-PipeWire 腿本轮均 0 失败。本机负载极高时
`event::tests::desktop_event_serde_round_trip_keeps_relative_instant`（相对
时刻 100ms 阈值）与 libei 的 portal 建立预算用例曾单次失败，重跑通过。

私有总线的测试夹具在 `EnvSandbox` 清空 `PATH` 期间 spawn `dbus-daemon`
会拿到缺失的 `PATH` 并静默返回 `None`（用例随即 SKIP，测试仍“通过”）。
夹具改为在环境锁内 spawn，SKIP 只用于机器确实没有 `dbus-daemon` 的场合。
mutter 组件内写桩脚本与所有 `fork` 共用一把 crate 级闸门，避免并行用例
继承写 fd 后触发 `ETXTBSY`。

新增单测覆盖桥接/总线/协议边界：KWin 私有 session bus 与脚本桥接、libei
的 EIS/portal 会话、X11 EWMH 请求与属性、portal ScreenCast/Screenshot、
MCP 映射、rootd D-Bus/作业、daemon 分派、CLI 进程内假 daemon 等；隔离
夹具用私有总线、socketpair、临时目录或假 CLI，不依赖真实桌面/系统服务。

## CI 门禁
`pr-check.yml` 的 `coverage` job 复用上述命令：先跑裁决器与入口两个自检，
再统计当前提交；单测失败、缺证或 `5*N < 4*D` 时 job 失败，
`target/coverage/` 作为构建产物上传。门槛默认 80，可用 `COVERAGE_MIN`
覆盖（仅本地诊断用）。job 安装 `xvfb`/`xauth` 以执行显示夹具腿。

## 清理核对

两仓检索范围与结果：

| 检索 | 实现仓 | 设计仓 |
| --- | --- | --- |
| `**/acceptance/` 目录 | 仅 `tests/acceptance`（当前原生测试 crate，86 个 `[[test]]` 目标，CI 逐条执行） | 无 |
| 旧 Markdown TC 用例表（`\| TC… \|` 形式） | 无；仅 `tests/acceptance/README.md` 的 AC-94 豁免声明表 | 无 |
| `TC*.sh` 等配套脚本 | 无 | 无 |
| `*.sh` 脚本 | `scripts/` 下 4 个覆盖率入口/自检脚本（门禁工具，不是验收脚本）；`packaging/` 下 3 个打包/安装脚本 | 无 |

没有可删除的旧验收目录、表项或脚本。`tests/acceptance` 与 AC-94 声明按
设计保留：前者承载契约/集成证据，后者是协作流程的豁免声明，均不是旧
验收残留。
