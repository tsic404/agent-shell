#!/usr/bin/env bash
# agent-shell — NixOS system activation: establish /dev/uinput access (C-163)
#
# 加载 uinput、重载并应用 udev uaccess 规则、等待设备事件处理结束，再以活动
# 本地 seat 的 UID 核对有效打开权限。身份来自 logind；不建组、不改 ACL。
# 无运行中的 logind（nixos-install / chroot）留给首次本地桌面登录；失败按阶段
# 非零退出，使系统配置激活失败。
set -eu

if [ ! -d /run/systemd/system ]; then
    echo "agent-shell: offline activation; uinput access activates on first local desktop login" >&2
    exit 0
fi

if ! command -v modprobe >/dev/null 2>&1 || ! modprobe uinput; then
    echo "agent-shell: uinput setup failed at module-load stage" >&2
    exit 1
fi

if ! command -v udevadm >/dev/null 2>&1; then
    echo "agent-shell: uinput setup failed at udev stage: udevadm not found" >&2
    exit 1
fi
udevadm control --reload-rules || {
    echo "agent-shell: uinput setup failed at udev stage: reload-rules" >&2
    exit 1
}
udevadm trigger --subsystem-match=misc --sysname-match=uinput || {
    echo "agent-shell: uinput setup failed at udev stage: trigger" >&2
    exit 1
}
udevadm settle || {
    echo "agent-shell: uinput setup failed at udev stage: settle" >&2
    exit 1
}
if [ ! -e /dev/uinput ]; then
    echo "agent-shell: uinput setup failed at udev stage: /dev/uinput missing" >&2
    exit 1
fi

if ! command -v loginctl >/dev/null 2>&1; then
    echo "agent-shell: uinput setup failed at session stage: loginctl not found" >&2
    exit 1
fi
if ! udev_info=$(udevadm info --query=property --name=/dev/uinput 2>&1); then
    echo "agent-shell: uinput setup failed at udev stage: udevadm info failed: $udev_info" >&2
    exit 1
fi
seat=
while IFS='=' read -r key value; do
    if [ "$key" = "ID_SEAT" ] && [ -n "$value" ]; then
        seat=$value
    fi
done <<EOF
$udev_info
EOF
[ -n "$seat" ] || seat=seat0

if ! seat_info=$(loginctl show-seat "$seat" --property=ActiveSession 2>&1); then
    echo "agent-shell: uinput setup failed at session stage: loginctl show-seat $seat: $seat_info" >&2
    exit 1
fi
case "$seat_info" in
    *ActiveSession=*) ;;
    *)
        echo "agent-shell: uinput setup failed at session stage: unexpected loginctl show-seat output: $seat_info" >&2
        exit 1
        ;;
esac
session=
while IFS='=' read -r key value; do
    if [ "$key" = "ActiveSession" ]; then
        session=$value
    fi
done <<EOF
$seat_info
EOF
if [ -z "$session" ]; then
    echo "agent-shell: no active local session on seat $seat; uinput access activates on next local desktop login" >&2
    exit 0
fi

if ! session_info=$(loginctl show-session "$session" \
    --property=User --property=Active --property=Remote --property=Seat 2>&1); then
    echo "agent-shell: uinput setup failed at session stage: loginctl show-session $session: $session_info" >&2
    exit 1
fi
uid=
active=
remote=
session_seat=
while IFS='=' read -r key value; do
    case "$key" in
        User) uid=$value ;;
        Active) active=$value ;;
        Remote) remote=$value ;;
        Seat) session_seat=$value ;;
    esac
done <<EOF
$session_info
EOF
case "$uid" in
    ''|*[!0-9]*)
        echo "agent-shell: uinput setup failed at session stage: session $session has no valid User property" >&2
        exit 1
        ;;
esac
if [ -z "$active" ] || [ -z "$remote" ] || [ -z "$session_seat" ]; then
    echo "agent-shell: uinput setup failed at session stage: session $session is missing Active/Remote/Seat properties" >&2
    exit 1
fi
if [ "$active" != "yes" ] || [ "$remote" != "no" ] || [ "$session_seat" != "$seat" ]; then
    echo "agent-shell: no active local session on seat $seat; uinput access activates on next local desktop login" >&2
    exit 0
fi

if ! command -v setpriv >/dev/null 2>&1; then
    echo "agent-shell: uinput setup failed at acl stage: setpriv not found" >&2
    exit 1
fi
if ! gid=$(id -g "$uid" 2>/dev/null) || [ -z "$gid" ]; then
    echo "agent-shell: uinput setup failed at acl stage: no primary group for active seat UID $uid" >&2
    exit 1
fi
if ! setpriv --reuid="$uid" --regid="$gid" --clear-groups bash -c 'exec 3<>/dev/uinput' 2>/dev/null; then
    echo "agent-shell: uinput setup failed at acl stage: active seat UID $uid cannot open /dev/uinput" >&2
    exit 1
fi
echo "agent-shell: uinput access verified for active seat $seat UID $uid" >&2
