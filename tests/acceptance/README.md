# 验收用例目录

本目录的 `TC-<id>.rs` 是设计仓 `03-acceptance.md` 契约用例的可执行形式：一个
TC 一个测试目标（`TC-<id>.rs` + `Cargo.toml` 的 `[[test]]`），执行
`cargo test -p agent-shell-acceptance --test <TC-id>`。夹具与隔离约束见 `src/lib.rs`。

本清单不关闭自动测试发现（`autotests = true`，TC-tech-03 判据）；测试目标的启用
状态由构建元数据确认（`cargo metadata` 的 `targets[].test == true`），TC-tech-01、
TC-tech-03、TC-tech-04 据此取证。

## 用例类型与执行入口

| 类型 | 用例 | 执行入口 |
|---|---|---|
| 可隔离自动化测试 | 本目录全部 `TC-*.rs`、`a11y-click-fallback`、`mcp-projection`、`mcp-session-multiplex`、`input-pending-authorization`、`input-key-and-portal-session`、`input-coordinate-click`、`health-report-slots`、`area-capture-crops-exact-region`、`output-encoding-follows-backend` | CI 的 `cargo test --all-targets`；四个 `required-features` 目标由 `pr-check.yml` 按特性逐目标执行 |
| 真实桌面运行验收 | 设计仓 `TC-uat-01` ~ `TC-uat-08` | 部署后从真实 UI／CLI／API 入口逐项取证；不要求实现仓载体 |

`a11y-click-fallback` 不是任何设计用例的执行形式：它承载 AC-54／AC-55 的点按
降级契约分支（C-074／C-103），属于可隔离集成测试，不得被当作 `TC-uat-04` 的
证据。`TC-uat-*` 依赖真实桌面会话、输入、截图与读屏，只由运行验收承载，不用
夹具或假环境替代。

MCP 会话的两个目标按职责命名：`mcp-projection`（设计用例 TC-mcp-01）与
`mcp-session-multiplex`（设计用例 TC-mcp-02）。编号只保留在文件头的追溯注释与
`docs/dev/feature-map.md` 的引用里，目标名与运行命令不再承载编号。

输入授权待确认的目标也按行为命名：`input-pending-authorization` 承载设计用例
TC-input-09（AC-122，ADR-018 选项 B）。编号只保留在文件头注释与
`docs/dev/feature-map.md` 的引用里，目标名与运行命令不再承载编号。

后端组件槽与健康/执行一致性的目标同样按行为命名：`health-report-slots` 承载
设计用例 TC-doctor-08（AC-110）。编号只保留在文件头注释与
`docs/dev/feature-map.md` 的引用里。

截图区域裁剪与输出编码两个目标也按行为命名：`area-capture-crops-exact-region`
承载设计用例 TC-capture-03（AC-42），`output-encoding-follows-backend` 承载
设计用例 TC-capture-04（AC-43）。编号只保留在文件头注释与
`docs/dev/feature-map.md` 的引用里。

输入按键／portal 会话与坐标点击两个目标同样按行为命名：
`input-key-and-portal-session` 承载设计用例 TC-input-01（AC-30／C-161），
`input-coordinate-click` 承载设计用例 TC-input-03（AC-32）。编号只保留在文件头
注释与 `docs/dev/feature-map.md` 的引用里。

测试函数命名：新增或修改的测试用不带编号的逻辑名，前段写场景、后段写可观察的
预期结果，断言必须证明命名承诺的结果。分段用单下划线连接——Rust 的
`non_snake_case`（`clippy -D warnings`）不接受标识符中的双下划线。

判据落在验收流程本身的两条用例（TC-journey-01 签发门禁裁决、TC-journey-02 报告
格式）由 `src/journey.rs` 提供可执行形式：旅程记录器与报告渲染器实现流程判据，
两个测试目标分别驱动真实 `dispatch` 旅程与实测环境记录。

AC-111 的判据分支与反证入口集中在 `src/apparatus.rs`：TC-tech-02/03/04/05 用它
取证，TC-tech-07/08 把分支结局单点折叠为恒定通过／跳过、以同一反证重跑，验证
兜底与不可判定分支确有判别力（AC-112）。

## 无执行形式的用例（豁免声明）

缺陷提交判据（AC-94）落在验收协作流程，被测产品无从提供可执行面，在本目录以本
声明代替执行形式；该用例不得因缺少 `TC-<id>.rs` 被记作缺测试证据。

| 用例 | 归属 | 无可执行面的判据 |
|---|---|---|
| TC-journey-03 内的 AC-94 | AC-94 | 缺陷报告按模板提交；声明见 `TC-journey-03.rs` 顶部文档块，与本表同口径 |

豁免既不计通过也不计失败：逐次裁决仍按 `03-acceptance.md` 的「验收范围与裁决」
执行，本声明不改动用例语义与判据。
