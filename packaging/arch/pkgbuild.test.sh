#!/bin/bash
# pkgbuild.test.sh — 验证 PKGBUILD build() 恒走 BE（--no-default-features）
#
# PKGBUILD 由 makepkg 以 bash source（顶层含数组语法），故本测试须 bash 运行，
# 不能像 build-deb-arch.test.sh 那样用 dash。覆盖契约：
#   1) 任意 CARCH（x86_64 / aarch64）build() 均带 --no-default-features（恒 BE）
#   2) build() 不探测 pkg-config（无 libpipewire 版本门槛）——portal-screencast
#      依赖 libspa-sys 0.10.1 的 `_libspa_rs` shim（wrap_static_fns 生成）与
#      release LTO 交互，在部分 Arch 类机器链接期报 undefined `spa_*_libspa_rs`，
#     为 pre-existing 上游链接问题；Arch 一律不启用 portal-screencast。
#
# 用法：bash packaging/arch/pkgbuild.test.sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
PKGBUILD_FILE="$SCRIPT_DIR/PKGBUILD"

# /tmp 挂 noexec 时（如 company-04 的 tmpfs），mktemp -d 仍会成功，但下面的
# stub 二进制无法执行（EACCES）。按优先级探测候选临时目录（默认位置、$HOME、
# $PWD、$SCRIPT_DIR），取首个「可写且可执行」者作 WORK 基座；全部不可用则明确
# 失败。正常主机首选默认位置，行为不回退。
exec_probe() {
    _p="$1/.exec-probe.$$"
    if (printf '#!/bin/sh\n' > "$_p" && chmod +x "$_p" && "$_p") 2>/dev/null; then
        rm -f "$_p"
        return 0
    fi
    rm -f "$_p"
    return 1
}

_workbase=""
for _cand in "${TMPDIR:-/tmp}" "${HOME:-}" "${PWD:-}" "$SCRIPT_DIR"; do
    if [ -d "$_cand" ] && exec_probe "$_cand"; then
        _workbase="$_cand"
        break
    fi
done
if [ -z "$_workbase" ]; then
    echo "pkgbuild.test.sh: 无可用临时目录（/tmp、\$HOME、\$PWD、\$SCRIPT_DIR 均不可写或不可执行）" >&2
    exit 1
fi
WORK="$(TMPDIR="$_workbase" mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
unset _cand _workbase _p

# 假 srcdir：build() 会 cd "$srcdir/agent-shell"
mkdir -p "$WORK/srcdir/agent-shell"

STUB="$WORK/stub"
mkdir -p "$STUB"

# stub cargo：跳过真实构建，捕获参数供断言
cat > "$STUB/cargo" <<'EOF'
#!/bin/sh
printf '%s\n' "$@" >> "${CARGO_ARGS_FILE:?}"
exit 0
EOF
chmod +x "$STUB/cargo"

# stub pkg-config：仅记录调用。build() 恒走 BE，不得探测 libpipewire 版本门槛；
# 用例 3 断言其从未被调用，回归「重新引入门槛」时失败。
PKGCONFIG_CALLED_FILE="$WORK/pkgconfig_called"
export PKGCONFIG_CALLED_FILE
: > "$PKGCONFIG_CALLED_FILE"
cat > "$STUB/pkg-config" <<'EOF'
#!/bin/sh
printf 'called\n' >> "${PKGCONFIG_CALLED_FILE:?}"
exit 0
EOF
chmod +x "$STUB/pkg-config"

# source 真实 PKGBUILD（bash），暴露 build()
. "$PKGBUILD_FILE"

PATH="$STUB:$PATH"
srcdir="$WORK/srcdir"
export PATH srcdir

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

# ── 用例 1：x86_64 → 恒走 BE ──
CARGO_ARGS_FILE="$WORK/cargo_args1"
export CARGO_ARGS_FILE
: > "$CARGO_ARGS_FILE"
export CARCH=x86_64
build > "$WORK/out1" 2>&1
check "x86_64 build() 带 --no-default-features（恒 BE）" \
    "$(grep -c -- '--no-default-features' "$CARGO_ARGS_FILE")" "1"

# ── 用例 2：aarch64 → 恒走 BE ──
CARGO_ARGS_FILE="$WORK/cargo_args2"
export CARGO_ARGS_FILE
: > "$CARGO_ARGS_FILE"
export CARCH=aarch64
build > "$WORK/out2" 2>&1
check "aarch64 build() 带 --no-default-features（恒 BE）" \
    "$(grep -c -- '--no-default-features' "$CARGO_ARGS_FILE")" "1"

# ── 用例 3：build() 不探测 pkg-config（无 libpipewire 版本门槛）──
check "build() 不调用 pkg-config（门槛已移除）" \
    "$(grep -c 'called' "$PKGCONFIG_CALLED_FILE")" "0"

# ── 用例 4：agent-shell 包声明 .install 钩子，且文件与 PKGBUILD 同目录 ──
# makepkg 只从 PKGBUILD 所在目录取 $install，缺失即打包失败。以空 install
# 命令替代真实文件安装，驱动真实 package_agent-shell 读取它设置的 install 变量。
install() { :; }
pkgdir="$WORK/pkgdir"
package_agent-shell > "$WORK/out4" 2>&1
check "agent-shell 包声明 install 钩子" "${install:-}" "agent-shell.install"
check "install 钩子与 PKGBUILD 同目录" \
    "$([ -f "$SCRIPT_DIR/$install" ] && echo present)" "present"
unset -f install

# ── 用例 5：钩子全局启用/禁用 user 单元并建立 uinput 访问 ──
# 钩子里的 /run/systemd/system 与 /dev/uinput 在沙箱副本中改写为固定夹具，
# 分支不再由宿主决定；stub 记录命令与参数，不起真实服务、不碰宿主设备。
HOOK_BIN="$WORK/hook-bin"
mkdir -p "$HOOK_BIN"
for cmd in systemctl modprobe udevadm loginctl id setpriv; do
    cat > "$HOOK_BIN/$cmd" <<'EOF'
#!/bin/sh
printf '%s %s\n' "${0##*/}" "$*" >> "${CALL_LOG:?}"
EOF
    chmod +x "$HOOK_BIN/$cmd"
done
cat >> "$HOOK_BIN/systemctl" <<'EOF'
exit "${STUB_SYSTEMCTL_RC:-0}"
EOF
cat >> "$HOOK_BIN/modprobe" <<'EOF'
exit "${STUB_MODPROBE_RC:-0}"
EOF
cat >> "$HOOK_BIN/setpriv" <<'EOF'
exit "${STUB_SETPRIV_RC:-0}"
EOF
cat >> "$HOOK_BIN/id" <<'EOF'
echo "${STUB_GID:-1000}"
EOF
cat >> "$HOOK_BIN/udevadm" <<'EOF'
if [ "$1" = "info" ]; then
    echo "ID_SEAT=seat0"
fi
exit "${STUB_UDEVADM_RC:-0}"
EOF
cat >> "$HOOK_BIN/loginctl" <<'EOF'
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
chmod +x "$HOOK_BIN/"*

CALL_LOG="$WORK/calls.log"
export CALL_LOG

# 复制钩子并把宿主路径换成夹具；present 夹具目录存在，absent 不存在。
hook_copy() {
    mode=$1
    fixture_dir="$WORK/systemd-$mode"
    if [ "$mode" = "present" ]; then
        mkdir -p "$fixture_dir"
    fi
    fixture_dev="$WORK/uinput-$mode"
    : > "$fixture_dev"
    copy="$WORK/agent-shell.install-$mode"
    sed -e "s#/run/systemd/system#$fixture_dir#g" \
        -e "s#/dev/uinput#$fixture_dev#g" \
        "$SCRIPT_DIR/agent-shell.install" > "$copy"
    printf '%s' "$copy"
}

run_hook() {
    hook_file=$1
    hook_name=$2
    shift 2
    (
        PATH="$HOOK_BIN"
        export PATH
        . "$hook_file"
        "$hook_name"
    )
}

# 用例 5a：有活动本地会话时，post_install/post_upgrade 启用单元并核对 ACL
HOOK_PRESENT="$(hook_copy present)"
: > "$CALL_LOG"
if run_hook "$HOOK_PRESENT" post_install > "$WORK/hook5a.out" 2>&1; then
    rc5a=0
else
    rc5a=$?
fi
if run_hook "$HOOK_PRESENT" post_upgrade >> "$WORK/hook5a.out" 2>&1; then
    rc5a2=0
else
    rc5a2=$?
fi
if run_hook "$HOOK_PRESENT" pre_remove >> "$WORK/hook5a.out" 2>&1; then
    rc5a3=0
else
    rc5a3=$?
fi
check "post_install/post_upgrade 退出 0" "$rc5a/$rc5a2" "0/0"
check "pre_remove 退出 0" "$rc5a3" "0"
check "post_install/post_upgrade 全局启用 user 单元" \
    "$(grep -c -- 'systemctl --global enable agent-shell-daemon.service' "$CALL_LOG")" "2"
check "pre_remove 全局禁用 user 单元" \
    "$(grep -c -- 'systemctl --global disable agent-shell-daemon.service' "$CALL_LOG")" "1"
check "钩子加载 uinput 模块" \
    "$(grep -c -- 'modprobe uinput' "$CALL_LOG")" "2"
check "钩子重载并应用 udev 规则" \
    "$(grep -c -- 'udevadm control --reload-rules' "$CALL_LOG")" "2"
check "钩子触发 uinput 并等待事件结束" \
    "$(grep -c -- 'udevadm trigger --subsystem-match=misc --sysname-match=uinput' "$CALL_LOG")/$(grep -c -- 'udevadm settle' "$CALL_LOG")" "2/2"
check "钩子经 logind 取活动本地 seat 会话" \
    "$(grep -c -- 'loginctl show-seat seat0 --property=ActiveSession' "$CALL_LOG")" "2"
check "钩子读取真实 logind User 属性" \
    "$(grep -c -- 'loginctl show-session c1 --property=User --property=Active --property=Remote --property=Seat' "$CALL_LOG")" "2"
check "钩子以活动 seat UID 实际打开设备" \
    "$(grep -c -- 'setpriv --reuid=1000 --regid=1000 --clear-groups' "$CALL_LOG")" "2"
check "成功路径报告已核对 ACL" \
    "$(grep -c 'uinput access verified' "$WORK/hook5a.out")" "2"

# 用例 5b：安装者 UID 与环境不同，受权身份仍取 logind 的活动 seat UID
: > "$CALL_LOG"
if SUDO_USER=installer STUB_SESSION_UID=1001 STUB_GID=1001 \
    run_hook "$HOOK_PRESENT" post_install > "$WORK/hook5b.out" 2>&1; then
    rc5b=0
else
    rc5b=$?
fi
check "异 UID 管理员安装仍退出 0" "$rc5b" "0"
check "受权身份来自活动 seat UID 而非安装者" \
    "$(grep -c -- 'setpriv --reuid=1001 --regid=1001' "$CALL_LOG")" "1"

# 用例 5c：离线（无运行中的 logind）安装成功，留给首次本地登录
HOOK_ABSENT="$(hook_copy absent)"
: > "$CALL_LOG"
if run_hook "$HOOK_ABSENT" post_install > "$WORK/hook5c.out" 2>&1; then
    rc5c=0
else
    rc5c=$?
fi
check "离线安装退出 0" "$rc5c" "0"
check "离线安装不尝试加载模块/触发 udev" \
    "$(grep -cE 'modprobe|udevadm|setpriv' "$CALL_LOG")" "0"

# 用例 5d：无活动本地会话时安装成功，不核对设备打开
: > "$CALL_LOG"
if STUB_SEAT_SESSION="" run_hook "$HOOK_PRESENT" post_install > "$WORK/hook5d.out" 2>&1; then
    rc5d=0
else
    rc5d=$?
fi
check "无活动会话安装退出 0" "$rc5d" "0"
check "无活动会话不调用 setpriv" \
    "$(grep -c -- 'setpriv' "$CALL_LOG")" "0"

# 用例 5e：模块加载失败 → 非零并指出阶段
if STUB_MODPROBE_RC=1 run_hook "$HOOK_PRESENT" post_install > "$WORK/hook5e.out" 2>&1; then
    rc5e=0
else
    rc5e=$?
fi
check "模块加载失败使安装非零" "$([ "$rc5e" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "模块加载失败指出 module-load 阶段" \
    "$(grep -c 'module-load stage' "$WORK/hook5e.out")" "1"

# 用例 5f：活动会话存在但设备打开失败 → 非零并指出 acl 阶段
if STUB_SETPRIV_RC=1 run_hook "$HOOK_PRESENT" post_install > "$WORK/hook5f.out" 2>&1; then
    rc5f=0
else
    rc5f=$?
fi
check "ACL 无效使安装非零" "$([ "$rc5f" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "ACL 无效指出 acl 阶段" \
    "$(grep -c 'acl stage' "$WORK/hook5f.out")" "1"

# 用例 5g：在线 logind 查询失败非零并指出 session 阶段；合法无会话仍为 0
for case_name in show_seat show_session missing_user; do
    if [ "$case_name" = "show_seat" ]; then
        if STUB_SHOW_SEAT_RC=1 run_hook "$HOOK_PRESENT" post_install \
            > "$WORK/hook5g-$case_name.out" 2>&1; then rc=0; else rc=$?; fi
    elif [ "$case_name" = "show_session" ]; then
        if STUB_SHOW_SESSION_RC=1 run_hook "$HOOK_PRESENT" post_install \
            > "$WORK/hook5g-$case_name.out" 2>&1; then rc=0; else rc=$?; fi
    else
        if STUB_OMIT_USER=1 run_hook "$HOOK_PRESENT" post_install \
            > "$WORK/hook5g-$case_name.out" 2>&1; then rc=0; else rc=$?; fi
    fi
    check "logind 查询失败（$case_name）使钩子非零" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "logind 查询失败（$case_name）指出 session 阶段" \
        "$(grep -c 'session stage' "$WORK/hook5g-$case_name.out")" "1"
done

# 用例 5h：支持的安装入口分离构建与安装身份，覆盖 root / 异 UID 管理员、
# 防旧包复用、故障传播与幂等重试
INSTALL_REPO="$WORK/arch-install-repo"
INSTALL_SH="$INSTALL_REPO/packaging/arch"
mkdir -p "$INSTALL_SH"
cp "$SCRIPT_DIR/install.sh" "$INSTALL_SH/install.sh"
cp "$SCRIPT_DIR/PKGBUILD" "$INSTALL_SH/PKGBUILD"
sed -e "s#/run/systemd/system#$WORK/systemd-present#g" \
    -e "s#/dev/uinput#$WORK/uinput-present#g" \
    "$SCRIPT_DIR/agent-shell.install" > "$INSTALL_SH/agent-shell.install"

INSTALL_BIN="$WORK/install-bin"
mkdir -p "$INSTALL_BIN"
for cmd in systemctl modprobe udevadm loginctl setpriv; do
    cp "$HOOK_BIN/$cmd" "$INSTALL_BIN/$cmd"
done
cat > "$INSTALL_BIN/id" <<'EOF'
#!/bin/sh
printf 'id %s\n' "$*" >> "${CALL_LOG:?}"
if [ "${1:-}" = "-u" ]; then
    if [ $# -eq 1 ]; then
        echo "${STUB_EUID:-1001}"
        exit 0
    fi
    case "$2" in
        root) echo 0 ;;
        builder) echo 1002 ;;
        nobody) echo 65534 ;;
        *) echo 1001 ;;
    esac
    exit 0
fi
if [ "${1:-}" = "-g" ]; then
    echo "${STUB_GID:-1000}"
    exit 0
fi
echo "${STUB_EUID:-1001}"
EOF
for tool in git cargo pkg-config; do
    cat > "$INSTALL_BIN/$tool" <<'EOF'
#!/bin/sh
printf '%s %s\n' "${0##*/}" "$*" >> "${CALL_LOG:?}"
exit 0
EOF
    chmod +x "$INSTALL_BIN/$tool"
done
# makepkg 替身复刻 pacman v7.0.0 的 EUID=0 拒绝行为，并把产物写进 $PKGDEST
cat > "$INSTALL_BIN/makepkg" <<'EOF'
#!/bin/sh
home_ok=no
cargo_ok=no
if [ -n "${HOME:-}" ] && [ -d "$HOME" ] && [ -w "$HOME" ]; then home_ok=yes; fi
if [ -n "${CARGO_HOME:-}" ] && [ -d "$CARGO_HOME" ] && [ -w "$CARGO_HOME" ]; then cargo_ok=yes; fi
printf 'makepkg euid=%s pkgdest=%s commit=%s home=%s home_ok=%s cargo_home=%s cargo_ok=%s args=%s\n' \
    "${STUB_EUID:-1001}" "${PKGDEST:-}" "${AGENT_SHELL_SOURCE_COMMIT:-}" "${HOME:-unset}" "$home_ok" "${CARGO_HOME:-unset}" "$cargo_ok" "$*" >> "${CALL_LOG:?}"
if [ "${STUB_EUID:-1001}" -eq 0 ]; then
    echo "ERROR: Running makepkg as root is not allowed" >&2
    exit 1
fi
if [ "$home_ok" != yes ] || [ "$cargo_ok" != yes ]; then
    echo "ERROR: build HOME/CARGO_HOME missing or not writable (HOME=${HOME:-unset} CARGO_HOME=${CARGO_HOME:-unset})" >&2
    exit 1
fi
if [ "${STUB_MAKEPKG_RC:-0}" -ne 0 ]; then
    exit "$STUB_MAKEPKG_RC"
fi
dest="${PKGDEST:-$PWD}"
printf 'fresh-pkg-%s\n' "${AGENT_SHELL_SOURCE_COMMIT:-none}" \
    > "$dest/agent-shell-0.1.0-1-x86_64.pkg.tar.zst"
exit 0
EOF
cat > "$INSTALL_BIN/runuser" <<'EOF'
#!/bin/sh
printf 'runuser %s\n' "$*" >> "${CALL_LOG:?}"
target_user=
if [ "${1:-}" = "-u" ]; then
    target_user=$2
    shift 2
fi
if [ "${1:-}" = "--" ]; then
    shift
fi
case "$target_user" in
    builder) target_uid=1002 ;;
    nobody) target_uid=65534 ;;
    root|"") target_uid=0 ;;
    *) target_uid=1001 ;;
esac
STUB_EUID="$target_uid" exec "$@"
EOF
cat > "$INSTALL_BIN/sudo" <<'EOF'
#!/bin/sh
printf 'sudo %s\n' "$*" >> "${CALL_LOG:?}"
STUB_EUID=0 exec "$@"
EOF
cat > "$INSTALL_BIN/pacman" <<'EOF'
#!/bin/sh
printf 'pacman euid=%s args=%s\n' "${STUB_EUID:-1001}" "$*" >> "${CALL_LOG:?}"
for arg in "$@"; do
    case "$arg" in
        *.pkg.tar.*)
            printf 'pacman-pkg-content=%s\n' "$(cat "$arg")" >> "${CALL_LOG:?}"
            ;;
    esac
done
exit "${STUB_PACMAN_RC:-0}"
EOF
cat > "$INSTALL_BIN/chown" <<'EOF'
#!/bin/sh
printf 'chown %s\n' "$*" >> "${CALL_LOG:?}"
exit 0
EOF
chmod +x "$INSTALL_BIN/"*

# 冒烟检查：身份查询经 /usr/bin/env id 必须命中受控 PATH 中的 id 替身，
# 不得因 shell 内建 id 而绕过替身退回宿主 UID。
: > "$CALL_LOG"
smoke_euid=$(PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" STUB_EUID=4242 /usr/bin/env id -u 2>/dev/null || true)
if [ "$smoke_euid" = "4242" ]; then
    pass=$((pass + 1))
    echo "ok   - 身份夹具冒烟：/usr/bin/env id 命中 PATH 中的 id 替身"
else
    fail=$((fail + 1))
    echo "FAIL - 身份夹具冒烟：/usr/bin/env id 未命中 PATH 替身（得到 '$smoke_euid'，期望 4242）" >&2
fi

# 5h-1：非 root 管理员（异 UID=1001，活动桌面 UID=1000）故障传播与幂等重试
STALE_PKGDEST="$WORK/stale-pkgdest"
mkdir -p "$STALE_PKGDEST"
printf 'stale-old-pkg\n' > "$STALE_PKGDEST/agent-shell-0.1.0-1-x86_64.pkg.tar.zst"

: > "$CALL_LOG"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=1001 STUB_SESSION_UID=1000 STUB_GID=1000 STUB_MODPROBE_RC=1 \
    PKGDEST="$STALE_PKGDEST" AGENT_SHELL_SOURCE_COMMIT=1111111111111111111111111111111111111111 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-fail.out" 2>&1; then rc=0; else rc=$?; fi
check "Arch 安装入口（非 root）验权失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 安装入口（非 root）指向 module-load 阶段" \
    "$(grep -c 'module-load stage' "$WORK/install-fail.out")" "1"
check "Arch 安装入口（非 root）不复用环境 PKGDEST 旧包" \
    "$(grep -c 'pacman-pkg-content=fresh-pkg-1111111111111111111111111111111111111111' "$CALL_LOG")/$(grep -c 'stale-old-pkg' "$CALL_LOG")" "1/0"
check "Arch 安装入口（非 root）经外部 env id 注入身份" \
    "$([ "$(grep -c '^id -u$' "$CALL_LOG")" -ge 1 ] && echo present || echo missing)" "present"

: > "$CALL_LOG"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=1001 STUB_SESSION_UID=1000 STUB_GID=1000 STUB_MODPROBE_RC=0 \
    PKGDEST="$STALE_PKGDEST" AGENT_SHELL_SOURCE_COMMIT=2222222222222222222222222222222222222222 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-ok.out" 2>&1; then rc=0; else rc=$?; fi
check "解除故障后非 root 管理员同入口成功" "$rc" "0"
check "非 root 管理员经 sudo 执行 pacman -U 与验权" \
    "$(grep -c '^sudo pacman -U --noconfirm ' "$CALL_LOG")/$(grep -c 'pacman euid=0 ' "$CALL_LOG")" "1/1"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=1001 STUB_SESSION_UID=1000 STUB_GID=1000 STUB_MODPROBE_RC=0 \
    PKGDEST="$STALE_PKGDEST" AGENT_SHELL_SOURCE_COMMIT=2222222222222222222222222222222222222222 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-ok2.out" 2>&1; then rc=0; else rc=$?; fi
check "非 root 管理员重复执行幂等" "$rc" "0"
check "非 root 管理员重复执行均完成验权" \
    "$(grep -c 'uinput access verified' "$WORK/install-ok2.out")" "1"
check "非 root 管理员构建者获得可写 HOME 与 CARGO_HOME" \
    "$([ "$(grep -cE 'makepkg euid=1001 .*home_ok=yes cargo_home=[^ ]+ cargo_ok=yes' "$CALL_LOG")" -ge 1 ] && echo present || echo missing)/$([ "$(grep -c 'makepkg euid=1001 .*home=[^ ]*/home ' "$CALL_LOG")" -ge 1 ] && echo present || echo missing)" "present/present"

# 5h-2：root 发起安装（直接 root 与 sudo 场景）——降权跑 makepkg，root 装包并验权
: > "$CALL_LOG"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=0 SUDO_USER=builder STUB_SESSION_UID=1000 STUB_GID=1000 STUB_MODPROBE_RC=0 \
    AGENT_SHELL_SOURCE_COMMIT=3333333333333333333333333333333333333333 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-root-sudo.out" 2>&1; then rc=0; else rc=$?; fi
check "root（带 SUDO_USER）安装成功" "$rc" "0"
check "root 通过 runuser 降权调用 makepkg（不以 EUID=0）" \
    "$(grep -c '^runuser -u builder ' "$CALL_LOG")/$(grep -c 'makepkg euid=1002 ' "$CALL_LOG")" "1/1"
check "root 直接执行 pacman -U（不嵌套 sudo）" \
    "$(grep -c 'pacman euid=0 ' "$CALL_LOG")/$(grep -c '^sudo ' "$CALL_LOG")" "1/0"
check "root 安装仍按活动桌面 UID 验权" \
    "$(grep -c 'uinput access verified for active seat seat0 UID 1000' "$WORK/install-root-sudo.out")" "1"
check "root（SUDO_USER=builder）构建者获得可写 HOME 与 CARGO_HOME" \
    "$(grep -cE 'makepkg euid=1002 .*home_ok=yes cargo_home=[^ ]+ cargo_ok=yes' "$CALL_LOG")/$(grep -c 'makepkg euid=1002 .*home=[^ ]*/home ' "$CALL_LOG")" "1/1"
check "root 分支经外部 env id 解析 builder" \
    "$([ "$(grep -c '^id -u builder$' "$CALL_LOG")" -ge 1 ] && echo present || echo missing)" "present"

# 纯 root（无 SUDO_USER）退落到 nobody 降权构建，且故障仍非零传播
: > "$CALL_LOG"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=0 SUDO_USER= STUB_SESSION_UID=1000 STUB_GID=1000 STUB_SETPRIV_RC=1 \
    AGENT_SHELL_SOURCE_COMMIT=4444444444444444444444444444444444444444 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-root-fail.out" 2>&1; then rc=0; else rc=$?; fi
check "纯 root 验权失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "纯 root 无 SUDO_USER 时降权到 nobody 跑 makepkg" \
    "$(grep -c '^runuser -u nobody ' "$CALL_LOG")/$(grep -c 'makepkg euid=65534 ' "$CALL_LOG")" "1/1"
check "纯 root 降权到 nobody 时获得可写 HOME 与 CARGO_HOME" \
    "$(grep -cE 'makepkg euid=65534 .*home_ok=yes cargo_home=[^ ]+ cargo_ok=yes' "$CALL_LOG")/$(grep -c 'makepkg euid=65534 .*home=[^ ]*/home ' "$CALL_LOG")" "1/1"
check "纯 root 分支经外部 env id 解析 nobody" \
    "$([ "$(grep -c '^id -u nobody$' "$CALL_LOG")" -ge 1 ] && echo present || echo missing)" "present"
check "纯 root 验权失败指出 acl 阶段" \
    "$(grep -c 'acl stage' "$WORK/install-root-fail.out")" "1"

: > "$CALL_LOG"
if PATH="$INSTALL_BIN:/usr/bin:/bin" CALL_LOG="$CALL_LOG" \
    STUB_EUID=0 SUDO_USER= STUB_SESSION_UID=1000 STUB_GID=1000 STUB_SETPRIV_RC=0 \
    AGENT_SHELL_SOURCE_COMMIT=4444444444444444444444444444444444444444 \
    sh "$INSTALL_SH/install.sh" > "$WORK/install-root-retry.out" 2>&1; then rc=0; else rc=$?; fi
check "纯 root 解除故障后同入口重试成功" "$rc" "0"

# 缺构建工具（cargo）在构建阶段非零并指出缺项，不让降权者提权装依赖
NOCARGO_BIN="$WORK/nocargo-bin"
mkdir -p "$NOCARGO_BIN"
for tool in git pkg-config makepkg; do
    ln -s "$INSTALL_BIN/$tool" "$NOCARGO_BIN/$tool"
done
: > "$CALL_LOG"
if PATH="$NOCARGO_BIN" CALL_LOG="$CALL_LOG" STUB_EUID=1001 \
    AGENT_SHELL_SOURCE_COMMIT=5555555555555555555555555555555555555555 \
    /bin/sh "$INSTALL_SH/install.sh" > "$WORK/install-missing-dep.out" 2>&1; then rc=0; else rc=$?; fi
check "缺构建依赖（cargo）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "缺构建依赖指出 build 阶段与缺失项 cargo" \
    "$(grep -c 'build stage failed: missing required build tools: cargo' "$WORK/install-missing-dep.out")" "1"
check "缺构建依赖时不调用 makepkg" \
    "$(grep -c 'makepkg ' "$CALL_LOG")" "0"

# ── 用例 6：package_agent-shell 实际安装规则与模块加载配置 ──
mkdir -p "$WORK/stage/src/agent-shell" "$WORK/stage/target/release"
for bin in agent-shell-daemon agent-shell agent-shell-mcp agent-shell-rootd; do
    : > "$WORK/stage/target/release/$bin"
done
for entry in "$ROOT_DIR"/*; do
    name=$(basename "$entry")
    [ "$name" = "target" ] && continue
    ln -s "$entry" "$WORK/stage/src/agent-shell/$name"
done
ln -s "$WORK/stage/target" "$WORK/stage/src/agent-shell/target"
srcdir="$WORK/stage/src"
pkgdir="$WORK/stage/pkg"
package_agent-shell > "$WORK/out6" 2>&1
check "包安装 uaccess 规则到 /usr/lib/udev/rules.d" \
    "$([ -f "$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules" ] && echo present)" "present"
check "安装的规则使用 uaccess 且不引用组" \
    "$(grep -c 'TAG+="uaccess"' "$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules")/$(grep -c 'GROUP=' "$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules")" "1/0"
check "包安装 modules-load.d 配置加载 uinput" \
    "$(grep -cx 'uinput' "$pkgdir/usr/lib/modules-load.d/agent-shell-uinput.conf")" "1"
check "depends 含 systemd、acl、kmod 与 util-linux" \
    "$(printf '%s\n' "${depends[@]}" | grep -cx 'systemd')/$(printf '%s\n' "${depends[@]}" | grep -cx 'acl')/$(printf '%s\n' "${depends[@]}" | grep -cx 'kmod')/$(printf '%s\n' "${depends[@]}" | grep -cx 'util-linux')" "1/1/1/1"

echo
echo "pkgbuild.test.sh: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
