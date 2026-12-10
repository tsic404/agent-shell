#!/bin/sh
# 覆盖率裁决器的可复算自检，覆盖 AC-123「技术验证场景」：
#   1. 80/100 达标；
#   2. 7999/10000 显示 80% 但整数比较不达标；
#   3. 分母漏掉含可执行代码的未加载生产文件时判不可判定；
#   4. `#[cfg(test)]` 测试范围不计入分子分母。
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

exit "$fail"
