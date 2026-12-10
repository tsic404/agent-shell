# 单测行覆盖率（AC-123）

本页记录覆盖率入口、统计口径、当前基线与 CI 门禁。判据正文在设计仓
`docs/verification/criteria-integration.md#AC-123`，本页只写实现仓如何复算。

## 入口

```sh
cargo install cargo-llvm-cov --locked --version 0.9.4   # 一次性
sh scripts/coverage.sh                                  # 与 CI 同一命令
```

`scripts/coverage.sh` 依次执行：

1. `cargo llvm-cov --workspace --exclude agent-shell-acceptance --lib --bins
   --no-fail-fast --lcov --output-path target/coverage/lcov.info`；
2. `scripts/coverage_report.py` 按整数判据 `5*N >= 4*D` 裁决；
3. 产物：`target/coverage/lcov.info`、`summary.json`、`report.txt`。

单测失败或低于门槛时脚本非零退出。`scripts/coverage_report_selftest.sh`
用合成报告验证裁决的两条路径，CI 在正式统计前先跑它。

## 口径

- **分子 N / 分母 D**：lcov 中生产可执行行的命中数与总数。`#[cfg(test)]`
  覆盖的文件内范围从两边同时剔除。
- **分母清单**：`git ls-files '*.rs'` 扣除
  `scripts/coverage-exclusions.txt` 的逐项申报，不从报告反推。清单内但未
  被报告的文件若仍含可执行代码，判不可判定（退出 2）。
- **排除项**（类别与理由见排除清单）：workspace 验收/集成测试、仅由
  `#[cfg(test)] mod tests;` 装载的用例文件、可执行示例、`build/` 构建脚本、
  `wayland-scanner` 生成的 `protocol_gen.rs`。测试、生成、第三方之外的生产
  文件一律计入分母，未加载也计入。
- **只计单测**：`--lib --bins` 目标；`tests/acceptance` 的契约/端到端用例
  不贡献命中。

## 基线（本轮测得）

在 `8a4b358346ce32e21d06d5bd5ce1965fc837b85a` 上，标准入口（无 X 夹具）：

| 项 | 值 |
| --- | --- |
| N | 12001 |
| D | 26086 |
| 5×N | 60005 |
| 4×D | 104344 |
| 显示百分比 | 46.01% |
| 达标所需 N | 20869（须再命中 8868 行） |

`xvfb-run -a` 下同一命令为 12325/26086 = 47.25%。X11 夹具单测只多覆盖
324 行，且属于显示夹具，未并入标准入口。

未覆盖集中在适配层；按模块（未命中/可执行）：

| 模块 | 未命中/可执行 |
| --- | --- |
| `components/compositor` | 3763/6305 |
| `components/input` | 1246/2089 |
| `modules/capture` | 1185/1997 |
| `daemon` | 1121/3314 |
| `cli` | 993/1572 |
| `backends/dde` | 803/919 |
| `components/displayserver` | 680/732 |
| `components/a11y` | 646/1109 |

缺口主要来自需要桥接/总线/协议夹具的分支（KWin 桥接、libei、X11 EWMH、
portal ScreenCast、MCP 映射、rootd D-Bus 包装）。达到 80% 需要为这些边界
补隔离单测，属于独立测试工程；本分支先固化可复算入口、映射与门禁。

## CI 门禁
`pr-check.yml` 的 `coverage` job 复用上述命令：先跑裁决器自检，再统计当前
提交；单测失败或 `5*N < 4*D` 时 job 失败，`target/coverage/` 作为构建产物
上传。门槛默认 80，可用 `COVERAGE_MIN` 覆盖（仅本地诊断用）。

当前基线 46.01%，该 job 在本分支上按设计失败；只有在覆盖率达标后才会转绿。

## 清理核对

两仓检索范围与结果：

| 检索 | 实现仓 | 设计仓 |
| --- | --- | --- |
| `**/acceptance/` 目录 | 仅 `tests/acceptance`（当前原生测试 crate，86 个 `[[test]]` 目标，CI 逐条执行） | 无 |
| 旧 Markdown TC 用例表（`\| TC… \|` 形式） | 无；仅 `tests/acceptance/README.md` 的 AC-94 豁免声明表 | 无 |
| `TC*.sh` 等配套脚本 | 无 | 无 |
| `*.sh` 脚本 | 3 个：`packaging/debian/build-deb.sh`、`packaging/debian/build-deb-arch.test.sh`、`packaging/arch/pkgbuild.test.sh`（打包/安装构建与测试，不是验收脚本） | 无 |

没有可删除的旧验收目录、表项或脚本。`tests/acceptance` 与 AC-94 声明按
设计保留：前者承载契约/集成证据，后者是协作流程的豁免声明，均不是旧
验收残留。
