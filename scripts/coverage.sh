#!/bin/sh
# AC-123 覆盖率入口：单测（lib/bin 目标）→ lcov → 整数阈值裁决。
# 本地与 CI 使用同一命令；低于门槛或单测失败时以非零退出。
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

# 单测并行度固定为 1：X11/EWMH 用例通过 root 的 SubstructureRedirect 观察
# ClientMessage，同一 X server 上的并发用例会互相消费对方的请求事件。
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-1}"

min=${COVERAGE_MIN:-80}
out=${COVERAGE_DIR:-target/coverage}
mkdir -p "$out"

if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
  tool_version=$(sed -n '1p' scripts/coverage-tool-version.txt 2>/dev/null || true)
  echo "缺少 cargo-llvm-cov：cargo install cargo-llvm-cov --locked --version ${tool_version:-latest}" >&2
  exit 2
fi

test_status=0
cargo llvm-cov \
  --workspace \
  --exclude agent-shell-acceptance \
  --lib --bins \
  --no-fail-fast \
  --lcov --output-path "$out/lcov.info" || test_status=$?

report_status=0
python3 scripts/coverage_report.py \
  --lcov "$out/lcov.info" \
  --min "$min" \
  --json "$out/summary.json" \
  --text "$out/report.txt" || report_status=$?

if [ "$test_status" -ne 0 ]; then
  echo "单测失败：覆盖率作业按 AC-123 判失败（cargo test exit=$test_status）" >&2
fi
if [ "$test_status" -ne 0 ] || [ "$report_status" -ne 0 ]; then
  exit 1
fi
