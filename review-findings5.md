=== id=4884590144 scripts/shell_coverage.py:125 ===
必改（承接原随包脚本线程）：PATH stub 无法截获 `packaging/rootd-pkexec:14` 的绝对路径 `exec`；宿主装过该二进制时，此入口会运行真实组件。Debian 钩子也直接读取宿主 `/run/systemd/system`，没有固定两侧前提。这里和 `:92` 都丢弃子进程状态，`:143` 只要求四个脚本任一有 trace；某一个脚本没有采样、或 hook 提前失败，也能产出看似完整的 LCOV。当前 26/26 不能作为隔离单测证据。Vulcan：隔离绝对路径和宿主状态、断言各场景的预期行为与退出；复验缺采样/非预期失败被拒绝，已知未命中行仍计入 D。

=== id=4884590152 scripts/coverage_report.py:221 ===
必改（承接原可执行行集合线程）：生产文件清单是独立的，但有报告的文件仍只按 `DA` 记录计 D；若某个分支在所有取证组合都没报，该分支直接消失。未报的整文件只探测是否有 `fn` 并返回不可判定，不能将已独立确认的行计零。`coverage_report_selftest.sh:175` 把那 20 行预先写进第二份 LCOV，所以只证明合并，没验证冻结 AC-123 的缺报 `80/120`。Vulcan：提供可独立核对的生产可执行行集合，再以报告补命中；验证输入 LCOV 只有 `80/100`、已知未加载文件另有 20 行时输出 `80/120` 且失败。确实无法确定行集合的情况单独给不可判定，不给通过。

=== id=4884590168 scripts/coverage_run_tests.sh:7 ===
必改（AC-123 分子）：`--lib --bins` 选的是目标，不是隔离级别。当前 coverage 日志三轮均运行 `core/src/audit.rs:1088` 的 `cross_process_writers_keep_every_record` 和 `:1128` 的 `killed_process_records_stay_readable`；它们启动多个真实写入进程，验证跨进程分段与进程终止后的可读性。默认组合的 LCOV 在只由子进程执行的写入测试循环 `:1059` 记录 360 次命中，证实这些进程的 profile 已合并，排掉测试源码行不会移除它们对生产行的命中。Vulcan：将这类用例从覆盖率采样剥离但保留原 CI 验证；提交实际计量范围和同 head 执行证据，证明非单测不贡献 N。

=== id=4884590174 scripts/coverage.sh:43 ===
必改（承接原新鲜数据线程）：清理只看 `${CARGO_TARGET_DIR:-target}`，且 `find -delete` 错误被忽略，打印的是删除前发现数。固定版本 cargo-llvm-cov 0.9.4 支持独立的 `CARGO_LLVM_COV_TARGET_DIR`（`src/cargo.rs`），`merge_profraw` 读实际目录，因此使用该配置或清理失败时，旧命中仍会计入。`:22` 又递归删除任意 `COVERAGE_DIR`，在 `--install-tool` 安装分支前也执行。Vulcan：将 profile 与报告限制到本次入口控制的目录，或按工具实际解析的目录清理并验证成功；证明重复运行和不同特性不串数据，清理失败时拒绝统计，不触碰自定义路径中的无关数据。

=== id=4884590187 scripts/coverage_report.py:248 ===
必改（承接原新鲜数据线程的报告条件）：`pass_gate` 未包含 `unmeasured`。按当前 CI 产物只去掉缺 profile 的扩展项，剩余 `21552/26069` 仍超过 80%；代码会写 `pass:true` 和文本“达标”，之后才因缺证退出 2。外层 `coverage.sh:98` 同样只在汇总已写完后判单测失败，CI `if: always()` 仍上传该报告。Vulcan：把完整性、测试结果与阈值纳入最终裁决，或明确区分部分算术与最终状态；用剩余命中超过 80% 的缺数据夹具和单测失败夹具断言报告不报通过，再保留正式默认门槛两路产物。

