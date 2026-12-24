#!/bin/sh
# postinst.test.sh — 验证 deb postinst 的 uinput 建立、失败阶段与离线行为。
#
# 覆盖 C-163 第 4/6 项与 AC-113 补充判据：
#   - agent-shell 安装：加载 uinput、重载/触发 udev、经 logind 取活动本地
#     seat UID 并实际打开 /dev/uinput；rootd 包不触碰 uinput；
#   - 离线（chroot/debootstrap）安装成功，不要求活动会话；
#   - 模块加载/udev/ACL 失败使安装非零并指出阶段；
#   - 安装者 UID 不决定受权身份。
#
# 用法：sh packaging/debian/postinst.test.sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
POSTINST="$SCRIPT_DIR/postinst"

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
for cmd in systemctl pkaction modprobe udevadm loginctl id setpriv; do
    cat > "$STUB_BIN/$cmd" <<'EOF'
#!/bin/sh
printf '%s %s\n' "${0##*/}" "$*" >> "${CALL_LOG:?}"
EOF
    chmod +x "$STUB_BIN/$cmd"
done
cat >> "$STUB_BIN/systemctl" <<'EOF'
exit "${STUB_SYSTEMCTL_RC:-0}"
EOF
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

postinst_copy() {
    mode=$1
    fixture_dir="$WORK/systemd-$mode"
    if [ "$mode" = "present" ]; then
        mkdir -p "$fixture_dir"
    fi
    fixture_dev="$WORK/uinput-$mode"
    : > "$fixture_dev"
    copy="$WORK/postinst-$mode"
    sed -e "s#/run/systemd/system#$fixture_dir#g" \
        -e "s#/dev/uinput#$fixture_dev#g" \
        "$POSTINST" > "$copy"
    chmod +x "$copy"
    printf '%s' "$copy"
}

run_postinst() {
    script=$1
    package=$2
    shift 2
    env PATH="$STUB_BIN" DPKG_MAINTSCRIPT_PACKAGE="$package" "$@" \
        /bin/sh "$script" configure
}

POSTINST_PRESENT="$(postinst_copy present)"
POSTINST_ABSENT="$(postinst_copy absent)"

# ── 1. agent-shell 在线安装：建立并核对 uinput 访问 ──
: > "$CALL_LOG"
if run_postinst "$POSTINST_PRESENT" agent-shell > "$WORK/out1" 2>&1; then
    rc=0
else
    rc=$?
fi
check "agent-shell 在线安装退出 0" "$rc" "0"
check "加载 uinput 模块" "$(grep -c -- 'modprobe uinput' "$CALL_LOG")" "1"
check "重载并应用 udev 规则" \
    "$(grep -c -- 'udevadm control --reload-rules' "$CALL_LOG")/$(grep -c -- 'udevadm trigger --subsystem-match=misc --sysname-match=uinput' "$CALL_LOG")/$(grep -c -- 'udevadm settle' "$CALL_LOG")" "1/1/1"
check "经 logind 取活动本地 seat 会话" \
    "$(grep -c -- 'loginctl show-seat seat0 --property=ActiveSession' "$CALL_LOG")" "1"
check "经 logind 读取真实 User 属性" \
    "$(grep -c -- 'loginctl show-session c1 --property=User --property=Active --property=Remote --property=Seat' "$CALL_LOG")" "1"
check "以活动 seat UID 实际打开设备" \
    "$(grep -c -- 'setpriv --reuid=1000 --regid=1000 --clear-groups' "$CALL_LOG")" "1"
check "启用 user daemon 单元" \
    "$(grep -c -- 'systemctl --global enable agent-shell-daemon.service' "$CALL_LOG")" "1"

# ── 2. rootd 包不触碰 uinput ──
: > "$CALL_LOG"
if run_postinst "$POSTINST_PRESENT" agent-shell-rootd > "$WORK/out2" 2>&1; then
    rc=0
else
    rc=$?
fi
check "rootd 安装退出 0" "$rc" "0"
check "rootd 不调用 uinput 相关命令" \
    "$(grep -cE 'modprobe|udevadm|loginctl|setpriv' "$CALL_LOG")" "0"
check "rootd 启用系统单元" \
    "$(grep -c -- 'systemctl enable agent-shell-rootd.service' "$CALL_LOG")" "1"

# ── 3. 离线安装：无 logind 时成功，不要求活动会话 ──
: > "$CALL_LOG"
if run_postinst "$POSTINST_ABSENT" agent-shell > "$WORK/out3" 2>&1; then
    rc=0
else
    rc=$?
fi
check "离线安装退出 0" "$rc" "0"
check "离线安装不调用模块/udev/设备打开" \
    "$(grep -cE 'modprobe|udevadm|loginctl|setpriv' "$CALL_LOG")" "0"

# ── 4. 无活动本地会话：成功，不核对设备打开 ──
: > "$CALL_LOG"
if run_postinst "$POSTINST_PRESENT" agent-shell STUB_SEAT_SESSION= > "$WORK/out4" 2>&1; then
    rc=0
else
    rc=$?
fi
check "无活动会话安装退出 0" "$rc" "0"
check "无活动会话不调用 setpriv" "$(grep -c -- 'setpriv' "$CALL_LOG")" "0"

# ── 5. 模块加载失败：非零并指出阶段 ──
if run_postinst "$POSTINST_PRESENT" agent-shell STUB_MODPROBE_RC=1 > "$WORK/out5" 2>&1; then
    rc=0
else
    rc=$?
fi
check "模块加载失败使安装非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "模块加载失败指出 module-load 阶段" \
    "$(grep -c 'module-load stage' "$WORK/out5")" "1"

# ── 6. udev 规则应用失败：非零并指出阶段 ──
if run_postinst "$POSTINST_PRESENT" agent-shell STUB_UDEVADM_RC=1 > "$WORK/out6" 2>&1; then
    rc=0
else
    rc=$?
fi
check "udev 应用失败使安装非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "udev 应用失败指出 udev 阶段" \
    "$(grep -c 'udev stage' "$WORK/out6")" "1"

# ── 7. ACL 无效：非零并指出阶段 ──
if run_postinst "$POSTINST_PRESENT" agent-shell STUB_SETPRIV_RC=1 > "$WORK/out7" 2>&1; then
    rc=0
else
    rc=$?
fi
check "ACL 无效使安装非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "ACL 无效指出 acl 阶段" "$(grep -c 'acl stage' "$WORK/out7")" "1"

# ── 8. 安装者与桌面用户不同：受权身份来自 logind ──
: > "$CALL_LOG"
if run_postinst "$POSTINST_PRESENT" agent-shell \
    SUDO_USER=installer STUB_SESSION_UID=1001 STUB_GID=1001 > "$WORK/out8" 2>&1; then
    rc=0
else
    rc=$?
fi
check "异 UID 管理员安装退出 0" "$rc" "0"
check "受权身份来自活动 seat UID 而非安装者" \
    "$(grep -c -- 'setpriv --reuid=1001 --regid=1001' "$CALL_LOG")" "1"

# ── 9. 在线 logind 查询失败：不得当作合法无会话，非零并指出 session 阶段 ──
for case_name in show_seat show_session missing_user; do
    if [ "$case_name" = "show_seat" ]; then
        if run_postinst "$POSTINST_PRESENT" agent-shell STUB_SHOW_SEAT_RC=1 \
            > "$WORK/out9-$case_name" 2>&1; then rc=0; else rc=$?; fi
        expect='session stage'
    elif [ "$case_name" = "show_session" ]; then
        if run_postinst "$POSTINST_PRESENT" agent-shell STUB_SHOW_SESSION_RC=1 \
            > "$WORK/out9-$case_name" 2>&1; then rc=0; else rc=$?; fi
        expect='session stage'
    else
        if run_postinst "$POSTINST_PRESENT" agent-shell STUB_OMIT_USER=1 \
            > "$WORK/out9-$case_name" 2>&1; then rc=0; else rc=$?; fi
        expect='session stage'
    fi
    check "logind 查询失败（$case_name）使安装非零" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "logind 查询失败（$case_name）指出 session 阶段" \
        "$(grep -c "$expect" "$WORK/out9-$case_name")" "1"
done

echo
echo "postinst.test.sh: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
