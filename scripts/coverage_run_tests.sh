#!/bin/sh
# 覆盖率测试腿：只跑 workspace 的 lib/bin 单测，不生成报告（供两次运行合并）。
#
# 进程级契约用例（lib/bin 测试内启动子进程）在 scripts/coverage-skips.txt 中
# 逐条列出并 `--skip`：它们仍在 CI 正常 job 的 `cargo test --all-targets` 里
# 执行，但不向 AC-123 命中贡献（子进程里的执行不是隔离单测）。
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

skip_args=""
while IFS= read -r name; do
  case "$name" in
    ''|'#'*) continue ;;
  esac
  skip_args="$skip_args --skip $name"
done < scripts/coverage-skips.txt

# shellcheck disable=SC2086 # 清单内的测试名不含空白/通配符
exec cargo llvm-cov \
  --workspace \
  --exclude agent-shell-acceptance \
  --lib --bins \
  --no-fail-fast \
  --no-report \
  "$@" \
  -- $skip_args
