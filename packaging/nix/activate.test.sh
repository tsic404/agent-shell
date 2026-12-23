#!/bin/bash
# activate.test.sh — 验证 NixOS 激活脚本的 uinput 建立与失败阶段。
#
# 与 postinst/pkgbuild.test.sh 同口径：以沙箱副本（宿主路径换夹具）+ stub PATH
# 执行，不触碰真实模块、udev 或 logind。
#
# 用法：bash packaging/nix/activate.test.sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ACTIVATE="$SCRIPT_DIR/agent-shell-uinput-activate.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

pass=0
fail=0
check() {
    if [ "$2" = "$3" ]; then
        pass=$((pass + 1))
        echo "ok   - $1"
    else
        fail=$((fail + 1))
        echo "FAIL - $1: got '$2', want '$3'" >&2
    fi
}

STUB_BIN="$WORK/bin"
mkdir -p "$STUB_BIN"
for cmd in modprobe udevadm loginctl id setpriv; do
    cat > "$STUB_BIN/$cmd" <<'EOF'
#!/bin/sh
printf '%s %s\n' "${0##*/}" "$*" >> "${CALL_LOG:?}"
EOF
    chmod +x "$STUB_BIN/$cmd"
done
cat >> "$STUB_BIN/modprobe" <<'EOF'
exit "${STUB_MODPROBE_RC:-0}"
EOF
cat >> "$STUB_BIN/udevadm" <<'EOF'
if [ "$1" = "info" ]; then
    echo "ID_SEAT=seat0"
fi
exit "${STUB_UDEVADM_RC:-0}"
EOF
cat >> "$STUB_BIN/setpriv" <<'EOF'
exit "${STUB_SETPRIV_RC:-0}"
EOF
cat >> "$STUB_BIN/id" <<'EOF'
echo "${STUB_GID:-1000}"
EOF
cat >> "$STUB_BIN/loginctl" <<'EOF'
if [ "$1" = "show-seat" ]; then
    if [ "${STUB_SHOW_SEAT_RC:-0}" -ne 0 ]; then
        echo "Failed to get seat" >&2
        exit "$STUB_SHOW_SEAT_RC"
    fi
    if [ "${STUB_SEAT_SESSION+set}" = "set" ]; then
        printf 'ActiveSession=%s\n' "$STUB_SEAT_SESSION"
    else
        echo "ActiveSession=c1"
    fi
elif [ "$1" = "show-session" ]; then
    if [ "${STUB_SHOW_SESSION_RC:-0}" -ne 0 ]; then
        echo "Failed to get session" >&2
        exit "$STUB_SHOW_SESSION_RC"
    fi
    case "$*" in
        *--property=User*)
            if [ "${STUB_OMIT_USER:-0}" != "1" ]; then
                echo "User=${STUB_SESSION_UID:-1000}"
            fi
            ;;
    esac
    case "$*" in
        *--property=Active*) echo "Active=${STUB_ACTIVE:-yes}" ;;
    esac
    case "$*" in
        *--property=Remote*) echo "Remote=${STUB_REMOTE:-no}" ;;
    esac
    case "$*" in
        *--property=Seat*) echo "Seat=${STUB_SESSION_SEAT:-seat0}" ;;
    esac
fi
exit 0
EOF
chmod +x "$STUB_BIN/"*

CALL_LOG="$WORK/calls.log"
export CALL_LOG

activate_copy() {
    mode=$1
    fixture_dir="$WORK/systemd-$mode"
    if [ "$mode" = "present" ]; then
        mkdir -p "$fixture_dir"
    fi
    fixture_dev="$WORK/uinput-$mode"
    : > "$fixture_dev"
    copy="$WORK/activate-$mode"
    sed -e "s#/run/systemd/system#$fixture_dir#g" \
        -e "s#/dev/uinput#$fixture_dev#g" \
        "$ACTIVATE" > "$copy"
    chmod +x "$copy"
    printf '%s' "$copy"
}

run_activate() {
    script=$1
    shift
    env PATH="$STUB_BIN" "$@" /bin/bash "$script"
}

PRESENT="$(activate_copy present)"
ABSENT="$(activate_copy absent)"

# ── 1. 在线激活且有活动本地会话：建立并核对 ACL ──
: > "$CALL_LOG"
if run_activate "$PRESENT" > "$WORK/out1" 2>&1; then
    rc=0
else
    rc=$?
fi
check "在线激活退出 0" "$rc" "0"
check "激活加载 uinput 并应用 udev 规则" \
    "$(grep -c -- 'modprobe uinput' "$CALL_LOG")/$(grep -c -- 'udevadm control --reload-rules' "$CALL_LOG")/$(grep -c -- 'udevadm settle' "$CALL_LOG")" "1/1/1"
check "激活经 logind 取活动 seat UID 并打开设备" \
    "$(grep -c -- 'loginctl show-seat seat0 --property=ActiveSession' "$CALL_LOG")/$(grep -c -- 'loginctl show-session c1 --property=User --property=Active --property=Remote --property=Seat' "$CALL_LOG")/$(grep -c -- 'setpriv --reuid=1000 --regid=1000 --clear-groups' "$CALL_LOG")" "1/1/1"

# ── 2. 离线激活：成功且不触碰模块/设备 ──
: > "$CALL_LOG"
if run_activate "$ABSENT" > "$WORK/out2" 2>&1; then
    rc=0
else
    rc=$?
fi
check "离线激活退出 0" "$rc" "0"
check "离线激活不调用模块/udev/设备打开" \
    "$(grep -cE 'modprobe|udevadm|loginctl|setpriv' "$CALL_LOG")" "0"

# ── 3. 无活动会话：成功，不核对设备打开 ──
: > "$CALL_LOG"
if run_activate "$PRESENT" STUB_SEAT_SESSION= > "$WORK/out3" 2>&1; then
    rc=0
else
    rc=$?
fi
check "无活动会话激活退出 0" "$rc" "0"
check "无活动会话不调用 setpriv" "$(grep -c -- 'setpriv' "$CALL_LOG")" "0"

# ── 4. 失败阶段：模块加载、udev、ACL ──
if run_activate "$PRESENT" STUB_MODPROBE_RC=1 > "$WORK/out4" 2>&1; then
    rc=0
else
    rc=$?
fi
check "模块加载失败使激活非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "模块加载失败指出 module-load 阶段" \
    "$(grep -c 'module-load stage' "$WORK/out4")" "1"

if run_activate "$PRESENT" STUB_UDEVADM_RC=1 > "$WORK/out5" 2>&1; then
    rc=0
else
    rc=$?
fi
check "udev 应用失败使激活非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "udev 应用失败指出 udev 阶段" \
    "$(grep -c 'udev stage' "$WORK/out5")" "1"

if run_activate "$PRESENT" STUB_SETPRIV_RC=1 > "$WORK/out6" 2>&1; then
    rc=0
else
    rc=$?
fi
check "ACL 无效使激活非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "ACL 无效指出 acl 阶段" "$(grep -c 'acl stage' "$WORK/out6")" "1"

# ── 5. 安装者与桌面用户不同：受权身份来自 logind ──
: > "$CALL_LOG"
if run_activate "$PRESENT" SUDO_USER=installer STUB_SESSION_UID=1001 STUB_GID=1001 \
    > "$WORK/out7" 2>&1; then
    rc=0
else
    rc=$?
fi
check "异 UID 管理员激活退出 0" "$rc" "0"
check "受权身份来自活动 seat UID 而非安装者" \
    "$(grep -c -- 'setpriv --reuid=1001 --regid=1001' "$CALL_LOG")" "1"

# ── 6. 在线 logind 查询失败：非零并指出 session 阶段 ──
for case_name in show_seat show_session missing_user; do
    if [ "$case_name" = "show_seat" ]; then
        if run_activate "$PRESENT" STUB_SHOW_SEAT_RC=1 > "$WORK/out6-$case_name" 2>&1; then rc=0; else rc=$?; fi
    elif [ "$case_name" = "show_session" ]; then
        if run_activate "$PRESENT" STUB_SHOW_SESSION_RC=1 > "$WORK/out6-$case_name" 2>&1; then rc=0; else rc=$?; fi
    else
        if run_activate "$PRESENT" STUB_OMIT_USER=1 > "$WORK/out6-$case_name" 2>&1; then rc=0; else rc=$?; fi
    fi
    check "logind 查询失败（$case_name）使激活非零" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "logind 查询失败（$case_name）指出 session 阶段" \
        "$(grep -c 'session stage' "$WORK/out6-$case_name")" "1"
done

# ── 7. Nix 模块求值形状：激活依赖可解析、用户入口与失败传播 ──
CHECK="$SCRIPT_DIR/../check.sh"
copy_packaging() {
    rm -rf "$WORK/packaging"
    cp -R "$SCRIPT_DIR/.." "$WORK/packaging"
}

copy_packaging
if bash "$CHECK" --mode static --channel nix --packaging-dir "$WORK/packaging" \
    > "$WORK/nix-legal.out" 2>&1; then rc=0; else rc=$?; fi
check "合法 Nix 模块静态检查退出 0" "$rc" "0"
check "合法 Nix 模块激活依赖为 udevd" \
    "$(grep -c 'assertion=activation-order result=PASS' "$WORK/nix-legal.out")" "1"
check "合法 Nix 模块交付用户入口" \
    "$(grep -c 'assertion=nix-user-entry result=PASS' "$WORK/nix-legal.out")" "1"

copy_packaging
sed -i 's/"udevd" "etc"/"udev" "etc"/' \
    "$WORK/packaging/nix/flake.nix"
if bash "$CHECK" --mode static --channel nix --packaging-dir "$WORK/packaging" \
    > "$WORK/nix-bad-dep.out" 2>&1; then rc=0; else rc=$?; fi
check "不可解析的 udev 激活依赖非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "不可解析的 udev 激活依赖指出 activation-order" \
    "$(grep -c 'assertion=activation-order result=FAIL' "$WORK/nix-bad-dep.out")" "1"

copy_packaging
sed -i '/environment\.systemPackages = \[ pkg \];/d' "$WORK/packaging/nix/flake.nix"
if bash "$CHECK" --mode static --channel nix --packaging-dir "$WORK/packaging" \
    > "$WORK/nix-no-entry.out" 2>&1; then rc=0; else rc=$?; fi
check "Nix 模块缺 CLI 入口非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 模块缺 CLI 入口指出 nix-user-entry" \
    "$(grep -c 'assertion=nix-user-entry result=FAIL' "$WORK/nix-no-entry.out")" "1"

copy_packaging
sed -i 's/ || exit 1//' "$WORK/packaging/nix/flake.nix"
if bash "$CHECK" --mode static --channel nix --packaging-dir "$WORK/packaging" \
    > "$WORK/nix-no-fail.out" 2>&1; then rc=0; else rc=$?; fi
check "Nix 激活不传播失败非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 激活不传播失败指出 activation-failure" \
    "$(grep -c 'assertion=activation-failure result=FAIL' "$WORK/nix-no-fail.out")" "1"

echo
echo "activate.test.sh: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
