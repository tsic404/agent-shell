#!/bin/sh
# 覆盖率裁决器的可复算自检，覆盖 AC-123「技术验证场景」：
#   1. 80/100 达标；
#   2. 7999/10000 显示 80% 但整数比较不达标；
#   3. 分母漏掉含可执行代码的未加载生产文件时判不可判定；
#   4. `#[cfg(test)]` 测试范围不计入分子分母；
#   5. 随包扩展（.js）缺少覆盖数据时判不可判定；
#   6. 扩展的 JS 行计入分子分母；
#   7. 多份 lcov 按行取并集：缺报行留在分母，80/120 不达标；
#   8. 同一行在多份 lcov 取最大命中；
#   9. JS 模板字面量数据行不计入 D；
#  10. 独立清单补分母（80/100 + 未加载 20 行 → 80/120 失败）；
#  11. 外层单测失败不标通过；
#  12. 真实两文件：清单由生成器从实际源文件生成，缺整文件 LCOV 按 0 计入分母；
#  13. 人读/机器报告的最终裁决与退出码一致（未达阈值、单测失败、缺证）。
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
    echo "FAIL $label: expected exit $expected, got $actual" >&2
    fail=1
  fi
}

# 1. 80/100，恰好 80%：5*80 = 4*100。
mkdir -p "$work/pass"
cat > "$work/pass/a.rs" <<'EOF'
fn a() {}
fn b() {}
fn c() {}
fn d() {}
fn e() {}
fn f() {}
fn g() {}
fn h() {}
fn i() {}
fn j() {}
EOF
{
  echo "SF:a.rs"
  i=1
  while [ "$i" -le 8 ]; do echo "DA:$i,1"; i=$((i + 1)); done
  echo "DA:9,0"; echo "DA:10,0"; echo "end_of_record"
} > "$work/pass/lcov.info"
set +e
(cd "$work/pass" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "80/100 达标" 0 $?
set -e

# 2. 7999/10000：显示 79.99%，整数比较不达标。
mkdir -p "$work/fail"
python3 - "$work/fail" <<'PY'
import sys
path = sys.argv[1]
with open(f"{path}/big.rs", "w") as source:
    source.write("fn x() {}\n" * 10000)
with open(f"{path}/lcov.info", "w") as lcov:
    lcov.write("SF:big.rs\n")
    for line in range(1, 10001):
        lcov.write(f"DA:{line},{1 if line <= 7999 else 0}\n")
    lcov.write("end_of_record\n")
PY
set +e
(cd "$work/fail" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "7999/10000 低于门槛" 1 $?
set -e

# 3. 未加载生产文件含可执行代码：不可判定。
mkdir -p "$work/unmeasured"
cp "$work/pass/a.rs" "$work/unmeasured/a.rs"
cp "$work/pass/lcov.info" "$work/unmeasured/lcov.info"
cat > "$work/unmeasured/cold.rs" <<'EOF'
fn never_loaded() {}
EOF
set +e
(cd "$work/unmeasured" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "未加载生产文件判不可判定" 2 $?
set -e

# 4. 测试专用范围不计入分母：5 行生产 + 测试模块，全部命中仍按 5/5。
mkdir -p "$work/testonly"
cat > "$work/testonly/d.rs" <<'EOF'
fn one() {}
fn two() {}
fn three() {}
fn four() {}
fn five() {}
#[cfg(test)]
mod tests {
    #[test]
    fn covers_everything() {
        assert!(true);
    }
}
EOF
{
  echo "SF:d.rs"
  i=1
  while [ "$i" -le 15 ]; do echo "DA:$i,1"; i=$((i + 1)); done
  echo "end_of_record"
} > "$work/testonly/lcov.info"
set +e
(cd "$work/testonly" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "测试范围排除后 5/5 达标" 0 $?
set -e

# 5. 随包扩展未产出覆盖数据：不可判定（不报达标）。
mkdir -p "$work/jsmissing"
cp "$work/pass/a.rs" "$work/jsmissing/a.rs"
cp "$work/pass/lcov.info" "$work/jsmissing/lcov.info"
printf 'function f() {\n  return 1;\n}\n' > "$work/jsmissing/extension.js"
set +e
(cd "$work/jsmissing" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "扩展缺少覆盖数据判不可判定" 2 $?
set -e

# 6a. 扩展的 JS 行进入分母：Rust 8/10 单独达标，加上 0/5 的扩展行后不达标。
mkdir -p "$work/jsdenominator"
cp "$work/pass/a.rs" "$work/jsdenominator/a.rs"
cp "$work/pass/lcov.info" "$work/jsdenominator/lcov.info"
printf 'function f() {\n  return 1;\n}\nfunction g() {\n  return 2;\n}\n' > "$work/jsdenominator/extension.js"
{
  echo "SF:extension.js"
  i=1
  while [ "$i" -le 5 ]; do echo "DA:$i,0"; i=$((i + 1)); done
  echo "end_of_record"
} >> "$work/jsdenominator/lcov.info"
set +e
(cd "$work/jsdenominator" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "扩展未命中行计入分母" 1 $?
set -e

# 6b. 扩展命中行计入分子：8/10 + 5/5 = 13/15 达标。
mkdir -p "$work/jshit"
cp "$work/pass/a.rs" "$work/jshit/a.rs"
cp "$work/pass/lcov.info" "$work/jshit/lcov.info"
printf 'function f() {\n  return 1;\n}\nfunction g() {\n  return 2;\n}\n' > "$work/jshit/extension.js"
{
  echo "SF:extension.js"
  i=1
  while [ "$i" -le 5 ]; do echo "DA:$i,1"; i=$((i + 1)); done
  echo "end_of_record"
} >> "$work/jshit/lcov.info"
set +e
(cd "$work/jshit" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "扩展命中行计入分子" 0 $?
set -e


# 7. 多组合合并：A 80/100 达标，B 新增 20 行未命中 → 80/120 不达标。
mkdir -p "$work/merge"
printf 'fn a() {}\n' > "$work/merge/a.rs"
printf 'fn b() {}\n' > "$work/merge/b.rs"
{
  echo "SF:a.rs"
  i=1
  while [ "$i" -le 100 ]; do
    if [ "$i" -le 80 ]; then echo "DA:$i,1"; else echo "DA:$i,0"; fi
    i=$((i + 1))
  done
  echo "end_of_record"
} > "$work/merge/a.info"
{
  echo "SF:b.rs"
  i=1
  while [ "$i" -le 20 ]; do echo "DA:$i,0"; i=$((i + 1)); done
  echo "end_of_record"
} > "$work/merge/b.info"
set +e
(cd "$work/merge" && python3 "$root/scripts/coverage_report.py" \
  --lcov a.info --lcov b.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "多组合缺报行留在分母（80/120）" 1 $?
set -e

# 8. 同一行在两份 lcov 取最大命中：A 3/5，B 补 4/5 的命中 → 5/5 达标。
mkdir -p "$work/maxhit"
printf 'fn a() {}\n' > "$work/maxhit/a.rs"
{
  echo "SF:a.rs"
  i=1
  while [ "$i" -le 5 ]; do
    if [ "$i" -le 3 ]; then echo "DA:$i,1"; else echo "DA:$i,0"; fi
    i=$((i + 1))
  done
  echo "end_of_record"
} > "$work/maxhit/a.info"
{
  echo "SF:a.rs"
  echo "DA:4,1"; echo "DA:5,1"; echo "end_of_record"
} > "$work/maxhit/b.info"
set +e
(cd "$work/maxhit" && python3 "$root/scripts/coverage_report.py" \
  --lcov a.info --lcov b.info --min 80 --no-git --exclude-file missing.txt >/dev/null)
check "同一行多份 lcov 取最大命中" 0 $?
set -e

# 9. JS 模板字面量数据行不算可执行代码；表达式与普通语句仍保留。
python3 - "$root" <<'PY'
import sys
root = sys.argv[1]
sys.path.insert(0, root + "/scripts")
import js_coverage

fixture = """// comment
const a = `line1
data2
${x + 1}
data3`;
const b = "str";
/*
block
*/
if (a) {
  call();
}
"""
assert js_coverage.executable_lines(fixture) == [2, 4, 6, 10, 11]
source = open(root + "/components/compositor/mutter/src/extension.js", encoding="utf-8").read()
lines = set(js_coverage.executable_lines(source))
assert not (lines & set(range(21, 47))), sorted(lines & set(range(21, 47)))
assert 20 in lines
PY
check "JS 模板数据行不计入 D" 0 $?


# 10. 独立清单补分母：LCOV 80/100 + 清单 20 行未加载 → 80/120 不达标。
mkdir -p "$work/manifest"
printf 'fn a() {}\n' > "$work/manifest/a.rs"
{
  echo "SF:a.rs"
  i=1
  while [ "$i" -le 100 ]; do
    if [ "$i" -le 80 ]; then echo "DA:$i,1"; else echo "DA:$i,0"; fi
    i=$((i + 1))
  done
  echo "end_of_record"
} > "$work/manifest/lcov.info"
python3 - "$work/manifest" <<'PY'
import json, sys
path = sys.argv[1]
with open(path + "/manifest.json", "w") as handle:
    json.dump({"files": {"a.rs": list(range(101, 121))}}, handle)
PY
set +e
(cd "$work/manifest" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --manifest manifest.json --min 80 --no-git \
  --exclude-file missing.txt >/dev/null)
check "独立清单补分母（80/120）" 1 $?
set -e

# 11. 外层单测失败时，即使算术达标也不标通过。
mkdir -p "$work/teststatus"
cp "$work/pass/a.rs" "$work/teststatus/a.rs"
cp "$work/pass/lcov.info" "$work/teststatus/lcov.info"
set +e
(cd "$work/teststatus" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --test-status 101 --no-git \
  --exclude-file missing.txt >/dev/null)
check "单测失败不标通过" 1 $?
set -e
# 12. 真实两文件：清单由 coverage_manifest.py 从实际源文件生成（不是手写行号）。
#     reported.rs 的 lcov 为 80/100；unloaded.rs 的 20 行没有 lcov 记录 → 0/20
#     计入分母，汇总 80/120 不达标，逐文件报告保留两边的行数。
mkdir -p "$work/indep"
python3 - "$work/indep" <<'PY'
import sys
path = sys.argv[1]
with open(path + "/reported.rs", "w") as handle:
    for i in range(100):
        handle.write(f"let reported_{i} = {i};\n")
with open(path + "/unloaded.rs", "w") as handle:
    for i in range(20):
        handle.write(f"let unloaded_{i} = {i};\n")
with open(path + "/lcov.info", "w") as handle:
    handle.write("SF:reported.rs\n")
    for line in range(1, 101):
        handle.write(f"DA:{line},{1 if line <= 80 else 0}\n")
    handle.write("end_of_record\n")
PY
(
  cd "$work/indep"
  git init -q .
  git add reported.rs unloaded.rs
  python3 "$root/scripts/coverage_manifest.py" --json manifest.json \
    --exclude-file missing.txt >/dev/null
)
python3 - "$work/indep/manifest.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    files = json.load(handle)["files"]
assert files["reported.rs"] == list(range(1, 101)), len(files["reported.rs"])
assert files["unloaded.rs"] == list(range(1, 21)), files.get("unloaded.rs")
PY
check "真实源文件生成清单（100 + 20 行）" 0 $?
set +e
(cd "$work/indep" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --manifest manifest.json --min 80 \
  --json summary.json --text report.txt --exclude-file missing.txt >/dev/null)
check "真实两文件：缺整文件 LCOV 按 0 计入分母（80/120）" 1 $?
set -e
python3 - "$work/indep/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert (summary["n"], summary["d"]) == (80, 120), summary
rows = {row["file"]: (row["n"], row["d"]) for row in summary["files"]}
assert rows["reported.rs"] == (80, 100), rows
assert rows["unloaded.rs"] == (0, 20), rows
assert summary["pass"] is False, summary
assert summary["verdict"] == "不达标", summary
PY
check "真实两文件的逐文件报告" 0 $?

# 13. 最终裁决写进人读/机器报告：算术达标但单测失败时不得只显示「达标」。
mkdir -p "$work/verdict"
cp "$work/pass/a.rs" "$work/verdict/a.rs"
cp "$work/pass/lcov.info" "$work/verdict/lcov.info"
set +e
(cd "$work/verdict" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --test-status 101 --no-git \
  --json summary.json --text report.txt --exclude-file missing.txt >/dev/null)
check "单测失败裁决" 1 $?
set -e
grep -q "裁决：单测失败" "$work/verdict/report.txt"
check "单测失败写进人读报告" 0 $?
python3 - "$work/verdict/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as handle:
    summary = json.load(handle)
assert summary["pass"] is False, summary
assert summary["verdict"] == "单测失败：不标通过", summary
assert summary["exit_code"] == 1, summary
PY
check "单测失败写进机器报告" 0 $?

set +e
(cd "$work/fail" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --text report.txt \
  --exclude-file missing.txt >/dev/null)
check "未达阈值裁决" 1 $?
set -e
grep -q "裁决：不达标" "$work/fail/report.txt"
check "未达阈值写进人读报告" 0 $?

set +e
(cd "$work/unmeasured" && python3 "$root/scripts/coverage_report.py" \
  --lcov lcov.info --min 80 --no-git --text report.txt \
  --exclude-file missing.txt >/dev/null)
check "缺证裁决" 2 $?
set -e
grep -q "裁决：缺证" "$work/unmeasured/report.txt"
check "缺证写进人读报告" 0 $?

exit "$fail"
