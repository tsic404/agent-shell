#!/bin/sh
# 覆盖率入口在报告目录 / 工具安装 / 并发 / 必需报告 / 阈值裁决上的可复算自检：
#   1. `--install-tool` 不触碰报告目录；
#   2. `--prepare` 只清理本入口产物，无关文件与报告锁保留；
#   3. 同一 target 的并发运行由 target 锁串行化；
#   4. 不同 target 共用同一 COVERAGE_DIR 时由报告锁串行化；
#   5. 缺一份必需 Rust 报告即判缺证（退出 2），即使其余报告算术过线；
#      缺证 summary 与正常报告同一字段集，无法计算的指标写 null；
#   6. 固定 80% 下仅因行覆盖率不足而失败（退出 1，非单测失败）；
#   7. 单测失败与缺证同时存在时，入口退出码与报告写入的 exit_code 一致
#      （缺证 2 优先于单测失败 1）。
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail=0
check() {
  label=$1 expected=$2 actual=$3
  if [ "$expected" = "$actual" ]; then
    echo "PASS $label (exit=$actual)"
  else
    echo "FAIL $label: expected $expected, got $actual" >&2
    fail=1
  fi
}

expect_file() {
  label=$1 path=$2
  if [ -f "$path" ]; then
    echo "PASS $label（保留 $path）"
  else
    echo "FAIL $label: 缺少 $path" >&2
    fail=1
  fi
}

expect_missing() {
  label=$1 path=$2
  if [ -e "$path" ]; then
    echo "FAIL $label: $path 不应存在" >&2
    fail=1
  else
    echo "PASS $label（已移除 $path）"
  fi
}

# 假 cargo：记录参数，不真的安装工具。
mkdir -p "$work/bin"
cat > "$work/bin/cargo" <<EOF
#!/bin/sh
printf '%s\\n' "\$*" >> "$work/cargo.log"
EOF
chmod +x "$work/bin/cargo"

export CARGO_TARGET_DIR="$work/target"
report="$work/report"
mkdir -p "$report"
printf 'keep\n' > "$report/keep.txt"
printf 'stale\n' > "$report/report.txt"

# 1. 工具安装不触碰报告：旧产物与无关文件都在，且不写任何新产物。
set +e
(cd "$root" && PATH="$work/bin:$PATH" COVERAGE_DIR="$report" \
  sh scripts/coverage.sh --install-tool >/dev/null 2>&1)
check "工具安装成功" 0 $?
set -e
if grep -qx 'install cargo-llvm-cov --locked --version 0.9.4' "$work/cargo.log"; then
  echo "PASS 工具安装命令与版本由入口唯一维护"
else
  echo "FAIL 工具安装命令不符：$(cat "$work/cargo.log")" >&2
  fail=1
fi
expect_file "工具安装不动报告" "$report/report.txt"
expect_file "工具安装保留无关文件" "$report/keep.txt"

# 2. 准备报告目录：只删本入口产物，无关文件与报告锁保留。
rm -f "$work/cargo.log"
printf 'stale\n' > "$report/lcov.default.info"
mkdir -p "$report/js-coverage"
printf 'stale\n' > "$report/js-coverage/junk.json"
set +e
(cd "$root" && COVERAGE_DIR="$report" sh scripts/coverage.sh --prepare >/dev/null)
check "准备报告目录" 0 $?
set -e
expect_missing "清理上一轮文本报告" "$report/report.txt"
expect_missing "清理上一轮 lcov" "$report/lcov.default.info"
expect_missing "清理上一轮 JS 数据" "$report/js-coverage"
expect_file "保留无关文件" "$report/keep.txt"
expect_file "保留报告锁文件" "$report/.coverage.lock"

# 3. target 锁：同一 CARGO_TARGET_DIR 的第二个运行等待。
target_lock="$CARGO_TARGET_DIR/coverage.lock"
mkdir -p "$CARGO_TARGET_DIR"
flock "$target_lock" sleep 3 &
holder=$!
sleep 0.3
set +e
(cd "$root" && COVERAGE_DIR="$report" timeout 1 sh scripts/coverage.sh --prepare >/dev/null 2>&1)
check "target 锁被占用时等待（超时未完成）" 124 $?
set -e
wait "$holder"
set +e
(cd "$root" && COVERAGE_DIR="$report" sh scripts/coverage.sh --prepare >/dev/null)
check "target 锁释放后可取得互斥" 0 $?
set -e

# 4. 报告锁：不同 target、同一 COVERAGE_DIR 的第二个运行同样等待。
report_lock="$report/.coverage.lock"
flock "$report_lock" sleep 3 &
holder=$!
sleep 0.3
set +e
(cd "$root" && CARGO_TARGET_DIR="$work/target-other" COVERAGE_DIR="$report" \
  timeout 1 sh scripts/coverage.sh --prepare >/dev/null 2>&1)
check "报告锁被占用时等待（超时未完成）" 124 $?
set -e
wait "$holder"
set +e
(cd "$root" && CARGO_TARGET_DIR="$work/target-other" COVERAGE_DIR="$report" \
  sh scripts/coverage.sh --prepare >/dev/null)
check "报告锁释放后可取得互斥" 0 $?
set -e

# 5/6. 用一份最小的真实仓（脚本取自本仓）验证必需报告与固定门槛裁决：
# 生产清单由 coverage_manifest.py 从实际源文件生成，未加载文件按 0 计入分母。
mini="$work/mini"
mkdir -p "$mini/scripts" "$mini/out"
cp "$root/scripts/coverage.sh" "$root/scripts/coverage_report.py" \
  "$root/scripts/coverage_manifest.py" "$root/scripts/coverage-exclusions.txt" \
  "$mini/scripts/"
python3 - "$mini" <<'PY'
import sys
path = sys.argv[1]
with open(path + "/reported.rs", "w") as handle:
    for i in range(100):
        handle.write(f"let reported_{i} = {i};\n")
with open(path + "/unloaded.rs", "w") as handle:
    for i in range(20):
        handle.write(f"let unloaded_{i} = {i};\n")
PY
mkdir -p "$mini/out"
printf '# empty\n' > "$mini/scripts/coverage-exclusions.txt"
(cd "$mini" && git init -q . && git add reported.rs unloaded.rs)

write_lcov() {
  # $1 = 命中行数（其余为 0），$2 = 输出路径
  python3 - "$1" "$2" <<'PY'
import sys
hits = int(sys.argv[1])
with open(sys.argv[2], "w") as handle:
    handle.write("SF:reported.rs\n")
    for line in range(1, 101):
        handle.write(f"DA:{line},{1 if line <= hits else 0}\n")
    handle.write("end_of_record\n")
PY
}

run_finalize() {
  # $1 = 注入的单测状态（缺省 0）
  (cd "$mini" && COVERAGE_TEST_STATUS="${1:-0}" COVERAGE_DIR="$mini/out" \
    CARGO_TARGET_DIR="$mini/target" sh scripts/coverage.sh --finalize >/dev/null 2>&1)
}

# 断言入口退出码与报告写入的 exit_code 一致。
expect_exit_matches_report() {
  label=$1 actual=$2
  python3 - "$mini/out/summary.json" "$actual" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["exit_code"] == int(sys.argv[2]), (summary, sys.argv[2])
PY
  check "$label" 0 $?
}


# 正常统计、仅缺证、缺证 + 单测失败三种场景共用同一套 summary 字段。
expect_schema() {
  label=$1
  python3 - "$mini/out/summary.json" <<'PY'
import json, sys
required = {
    "min_percent",
    "n",
    "d",
    "percent",
    "integer_check",
    "integer_check_pass",
    "threshold_pass",
    "pass",
    "verdict",
    "exit_code",
    "test_status_failed",
    "unmeasured",
    "exclusions",
    "files",
    "missing_reports",
}
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert set(summary) == required, (
    sorted(set(required) - set(summary)),
    sorted(set(summary) - set(required)),
)
PY
  check "$label" 0 $?
}

# 5a. 两份报告都在且算术过线（100/120 = 83.33%）：入口通过。
write_lcov 100 "$mini/out/lcov.default.info"
write_lcov 0 "$mini/out/lcov.nodflt.info"
set +e
run_finalize
check "两组合齐全且过线" 0 $?
set -e
python3 - "$mini/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert (summary["n"], summary["d"]) == (100, 120), summary
assert summary["verdict"] == "达标", summary
PY
check "过线裁决写进机器报告" 0 $?
expect_schema "达标报告字段集完整"

# 5b. 删掉一份必需报告：余下算术仍过线，入口必须判缺证（退出 2），且不留下达标文本。
rm -f "$mini/out/lcov.nodflt.info"
set +e
run_finalize
check "缺必需 Rust 报告判缺证" 2 $?
set -e
python3 - "$mini/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["pass"] is False, summary
assert summary["verdict"] == "缺证：不可判定", summary
assert summary["exit_code"] == 2, summary
assert summary["test_status_failed"] is False, summary
# 缺证分支不是独立 schema：无法计算的指标写 null，集合类为空。
assert summary["n"] is None and summary["d"] is None, summary
assert summary["percent"] is None, summary
assert summary["integer_check"] is None, summary
assert summary["integer_check_pass"] is False, summary
assert summary["threshold_pass"] is False, summary
assert summary["files"] == [], summary
assert summary["missing_reports"] == ["lcov.nodflt.info"], summary
assert summary["unmeasured"] == ["lcov.nodflt.info (缺少必需覆盖率报告)"], summary
PY
check "缺证裁决写进机器报告" 0 $?
expect_schema "缺证报告字段集与正常报告一致"
if grep -q "达标" "$mini/out/report.txt"; then
  echo "FAIL 缺证报告不应出现达标文本" >&2
  fail=1
else
  echo "PASS 缺证报告不含达标文本"
fi

# 6. 固定 80% 下仅因行覆盖率不足而失败：单测未失败，算术 80/120 < 80%。
write_lcov 80 "$mini/out/lcov.default.info"
write_lcov 0 "$mini/out/lcov.nodflt.info"
set +e
run_finalize
check "固定 80% 下仅覆盖率不足失败" 1 $?
set -e
python3 - "$mini/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["test_status_failed"] is False, summary
assert summary["verdict"] == "不达标", summary
assert summary["exit_code"] == 1, summary
assert (summary["n"], summary["d"]) == (80, 120), summary
PY
check "仅覆盖率不足的裁决写进机器报告" 0 $?

# 7. 混合失败：入口退出码必须等于报告写入的裁决。缺证（2）优先于单测失败（1），
#    否则报告写 2、入口却返回 1。
write_lcov 100 "$mini/out/lcov.default.info"
write_lcov 0 "$mini/out/lcov.nodflt.info"
set +e
run_finalize 101
check "仅单测失败 exit 1" 1 $?
set -e
python3 - "$mini/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["verdict"] == "单测失败：不标通过", summary
assert summary["exit_code"] == 1, summary
assert summary["test_status_failed"] is True, summary
PY
check "仅单测失败裁决写进机器报告" 0 $?
expect_schema "仅单测失败报告字段集完整"
expect_exit_matches_report "仅单测失败：入口退出码与报告一致" 1

rm -f "$mini/out/lcov.nodflt.info"
set +e
run_finalize 101
check "缺证 + 单测失败按缺证退出" 2 $?
set -e
python3 - "$mini/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["verdict"] == "缺证：不可判定", summary
assert summary["exit_code"] == 2, summary
assert summary["test_status_failed"] is True, summary
PY
check "混合失败裁决写进机器报告" 0 $?
expect_schema "缺证 + 单测失败报告字段集完整"
expect_exit_matches_report "混合失败：入口退出码与报告一致" 2

exit "$fail"
