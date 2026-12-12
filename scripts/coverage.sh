#!/bin/sh
# AC-123 覆盖率入口：单测（lib/bin 目标 + 随包扩展 + 随包脚本）→ lcov → 整数阈值裁决。
# 本地与 CI 使用同一命令；低于门槛、单测失败或数据不可判定时以非零退出。
#
# 数据组合（每种组合都从干净的 profile 开始，避免上一次执行的命中混入）：
# 1. 默认特性：无显示 + Xvfb 两轮（Xvfb 是测试专用虚拟显示，非真实桌面会话）；
# 2. `--no-default-features`：无显示一轮，把仅在关闭 PipeWire 特性时编译的
#    生产行纳入分母（AC-123 要求已支持特性的未加载分支仍计入 D）。
# 两份 lcov 由 coverage_report.py 按 (文件, 行) 取并集、命中取最大值。
#
# 随包 GNOME 扩展由 Rust 单测通过 node 驱动，`NODE_V8_COVERAGE` 收集后由
# scripts/js_coverage.py 转成同一行口径；随包安装/启动脚本由
# scripts/shell_coverage.py 用 `bash -x` 在 stub PATH 下执行收集。
#
# 共享资源互斥（固定顺序：目标目录 → 报告目录）：
# - 目标目录锁保护构建产物与 profile；
# - 报告目录锁保护 COVERAGE_DIR：不同 `CARGO_TARGET_DIR` 共用同一输出目录时，
#   清理与写入也必须互斥，否则一次运行会删掉另一次的产物。
# 报告目录只清理本脚本自己的产物，无关文件保留。
#
# 缺少任一必需 Rust 组合报告时入口判不可判定（退出 2），不写成功裁决；
# 退出码与报告一致：0 达标、1 不达标或单测失败、2 缺证。
#
# 自检用（不运行测试）：
#   --prepare   只准备报告目录并取得两把锁；
#   --finalize  就现有报告目录里的 lcov 复核裁决与退出码。
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

mode=${1:-}

if [ "$mode" = "--install-tool" ]; then
  # 版本只在这里维护：工作流不得出现 semver 字面量（工具链真源在
  # rust-toolchain.toml；该约束同时覆盖辅助工具版本）。
  # 安装工具不触碰报告目录：先于任何报告目录操作返回。
  cargo install cargo-llvm-cov --locked --version 0.9.4
  exit 0
fi

min=${COVERAGE_MIN:-80}
out=${COVERAGE_DIR:-target/coverage}
target_dir=${CARGO_TARGET_DIR:-target}

# 缺 flock 时不能假装隔离。
if ! command -v flock >/dev/null 2>&1; then
  echo "缺少 flock：无法串行化并发的覆盖率运行" >&2
  exit 2
fi

mkdir -p "$target_dir"
lock_target="$target_dir/coverage.lock"
exec 9>"$lock_target"
flock 9

mkdir -p "$out"
out_abs=$(CDPATH= cd -- "$out" && pwd)
lock_report="$out_abs/.coverage.lock"
exec 8>"$lock_report"
flock 8

# `--finalize` 自检需要注入单测状态；正式流程在跑测试前会重置为 0。
test_status=${COVERAGE_TEST_STATUS:-0}
js_status=0
shell_status=0

clean_artifacts() {
  # 只删除本入口的产物：不删整个目录，避免误删自定义输出目录里的无关文件。
  rm -f "$out/lcov.default.info" "$out/lcov.nodflt.info" "$out/js.lcov" \
    "$out/shell.lcov" "$out/summary.json" "$out/report.txt" "$out/manifest.json"
  rm -rf "$out_abs/js-coverage"
}

finalize() {
  # 上一次的裁决先清掉：缺证时不能让旧的「达标」文本留在目录里。
  rm -f "$out/summary.json" "$out/report.txt"

  set --
  if [ -f "$out/lcov.default.info" ]; then
    set -- "$@" --lcov "$out/lcov.default.info"
  fi
  if [ -f "$out/lcov.nodflt.info" ]; then
    set -- "$@" --lcov "$out/lcov.nodflt.info"
  fi
  if [ "$js_status" -eq 0 ] && [ -f "$out/js.lcov" ]; then
    set -- "$@" --lcov "$out/js.lcov"
  fi
  if [ "$shell_status" -eq 0 ] && [ -f "$out/shell.lcov" ]; then
    set -- "$@" --lcov "$out/shell.lcov"
  fi

  # 两个 Rust 组合都是必需输入：缺一份就让分母失去一侧的并集，不能继续
  # 用另一份算出「达标」。入口与报告状态一致地判缺证（退出 2）。
  missing=""
  if [ ! -f "$out/lcov.default.info" ]; then
    missing="$missing lcov.default.info"
  fi
  if [ ! -f "$out/lcov.nodflt.info" ]; then
    missing="$missing lcov.nodflt.info"
  fi
  if [ -n "$missing" ]; then
    # 缺证与正常统计共用 coverage_report.py 的一套 summary schema：无法计算
    # 的指标写 null、files 为空，入口退出码取报告写入的 exit_code。
    set --
    for entry in $missing; do
      set -- "$@" --missing-report "$entry"
    done
    report_status=0
    python3 scripts/coverage_report.py "$@" \
      --test-status "$test_status" \
      --min "$min" \
      --json "$out/summary.json" \
      --text "$out/report.txt" || report_status=$?
    if [ "$test_status" -ne 0 ]; then
      echo "缺必需覆盖报告（单测同时失败）：$missing" >&2
    else
      echo "缺必需覆盖报告：$missing" >&2
    fi
    exit "$report_status"
  fi

  python3 scripts/coverage_manifest.py \
    --json "$out/manifest.json" \
    --exclude-file scripts/coverage-exclusions.txt

  report_status=0
  python3 scripts/coverage_report.py \
    "$@" \
    --manifest "$out/manifest.json" \
    --test-status "$test_status" \
    --min "$min" \
    --json "$out/summary.json" \
    --text "$out/report.txt" || report_status=$?

  # 入口退出码必须等于报告写入的 exit_code：缺证（2）优先于单测失败（1），
  # 否则「缺证 + 单测失败」会出现报告写 2、入口返回 1 的分歧。
  if [ "$report_status" -eq 2 ]; then
    if [ "$test_status" -ne 0 ]; then
      echo "单测失败且缺证：入口按缺证退出（cargo test exit=$test_status）" >&2
    fi
    echo "缺证：覆盖率报告不可判定" >&2
    exit 2
  fi
  if [ "$test_status" -ne 0 ]; then
    echo "单测失败：覆盖率作业按 AC-123 判失败（cargo test exit=$test_status）" >&2
    exit 1
  fi
  exit "$report_status"
}

if [ "$mode" = "--finalize" ]; then
  # 就现有 lcov 复核裁决：不清理输入、不安装工具、不跑测试。
  finalize
fi

clean_artifacts

if [ "$mode" = "--prepare" ]; then
  # 只准备报告目录并取得互斥（自检与诊断用）：不安装工具、不跑测试。
  echo "报告目录已准备：$out_abs"
  exit 0
fi

if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
  echo "缺少 cargo-llvm-cov：运行 sh scripts/coverage.sh --install-tool" >&2
  exit 2
fi

# 明确绑定本次覆盖率拥有的 profile 目录；清理只在该目录内进行，失败即停。
llvm_dir="$target_dir/llvm-cov-target"
export CARGO_LLVM_COV_TARGET_DIR="$llvm_dir"
clean_profraw() {
  # cargo-llvm-cov 0.9.4 的 `--no-report` 关闭自动清理，report 会合并 target
  # 下所有 profraw；不清理就会把上一轮（甚至上一次执行）的命中算进来。
  # 只删除本目录内的 *.profraw；路径不存在或删除失败都按失败处理。
  if [ -d "$llvm_dir" ]; then
    stale=$(find "$llvm_dir" -name '*.profraw' | wc -l | tr -d ' ')
    if ! find "$llvm_dir" -name '*.profraw' -delete; then
      echo "清理 profraw 失败：$llvm_dir" >&2
      exit 2
    fi
    # 被中断的构建会留下写了一半的临时对象（`*.tmpXXXX`）；llvm-cov 会把它
    # 当作输入并报 "truncated coverage data"。它不属于 cargo 指纹，先清掉。
    partial=$(find "$llvm_dir" -name '*.tmp*' | wc -l | tr -d ' ')
    if ! find "$llvm_dir" -name '*.tmp*' -delete; then
      echo "清理临时对象失败：$llvm_dir" >&2
      exit 2
    fi
  else
    stale=0
    partial=0
  fi
  echo "已清理旧 profraw：$stale 个；残留临时对象：$partial 个"
}

# 扩展的覆盖 JSON 放在本次报告目录下，随本次产物清理重建。
js_dir="$out_abs/js-coverage"
mkdir -p "$js_dir"
export NODE_V8_COVERAGE="$js_dir"

clean_profraw
sh scripts/coverage_run_tests.sh || test_status=$?

if command -v xvfb-run >/dev/null 2>&1; then
  xvfb-run -a sh scripts/coverage_run_tests.sh || test_status=$?
else
  echo "未找到 xvfb-run：只统计无显示单测，覆盖率会低于 CI 结果" >&2
fi

cargo llvm-cov report --lcov --output-path "$out/lcov.default.info"

clean_profraw
sh scripts/coverage_run_tests.sh --no-default-features || test_status=$?
cargo llvm-cov report --lcov --output-path "$out/lcov.nodflt.info"

python3 scripts/js_coverage.py \
  --coverage-dir "$js_dir" \
  --source components/compositor/mutter/src/extension.js \
  --lcov "$out/js.lcov" || js_status=$?

python3 scripts/shell_coverage.py --lcov "$out/shell.lcov" --root . || shell_status=$?

if [ "$js_status" -ne 0 ]; then
  echo "扩展覆盖不可判定：GNOME 扩展未产出 V8 覆盖数据" >&2
fi
if [ "$shell_status" -ne 0 ]; then
  echo "随包脚本覆盖不可判定：shell 行数据未生成" >&2
fi

finalize
