#!/usr/bin/env bash
# packaging/check.sh — 三渠道打包检查入口（C-163 / TC-package-01）
#
# 用法：
#   packaging/check.sh --mode static [--channel arch|deb|nix|all]
#                                    [--packaging-dir DIR]
#                                    [--release-doc FILE] [--report FILE]
#   packaging/check.sh --mode full   [--channel arch|deb|nix]
#                                    [--deb-archive FILE]
#                                    [--nix-flake PATH#HOST]
#                                    [--click-coordinates X,Y] [--agent-shell PATH]
#                                    [--expected-commit SHA]
#                                    [--evidence-dir DIR] [--report FILE]
#
# 静态模式只检查产物静态一致性（模块加载、规则生效顺序、ACL 依赖、
# sysusers/tmpfiles/udev 一致性）。全部适用断言通过时退出 0，并报告
# `scope=static-only`、`installation=NOT_RUN`、`complete=false`；断言失败
# 退出非零。静态模式的 0 不能当作完整安装检查通过。
#
# 完整安装模式需要真实内核 uinput、udev、logind 与 GNOME Wayland 桌面会话。
# 一次只跑一个渠道，由检查器按渠道调用固定入口（Arch 调 packaging/arch/
# install.sh；deb 对 --deb-archive 指定的候选包调用 apt；Nix 对 --nix-flake
# 指定的 flake#host 先解析候选闭包再执行 nixos-rebuild switch），不再接收任意
# 待执行 Shell 文本。仅当静态断言、渠道安装、候选与已安装产物绑定、ACL 核对、
# 从已核对安装解析出的 CLI 版本/修订校验、`input click --at X,Y` 与原始证据
# 留存全部完成且通过时退出 0 并报告 `complete=true`；未执行项报告 `NOT_RUN`，
# 已执行失败项报告 `FAIL`，`installation` 如实反映安装是否执行，`complete=false`
# 并退出非零。
set -u

script_dir=$(cd "$(dirname "$0")" && pwd)
repo_root=$(cd "$script_dir/.." && pwd)

mode=
channel=all
packaging_dir="$repo_root/packaging"
release_doc="$repo_root/docs/releases/0.1.0.md"
deb_archive=
nix_flake_ref=
click_coordinates=
agent_shell_bin=
expected_commit=
evidence_dir=
report_file=
report_buffer=

usage() {
    sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
    case "$1" in
        --mode) mode=${2:-}; shift 2 ;;
        --channel) channel=${2:-}; shift 2 ;;
        --packaging-dir) packaging_dir=${2:-}; shift 2 ;;
        --release-doc) release_doc=${2:-}; shift 2 ;;
        --deb-archive) deb_archive=${2:-}; shift 2 ;;
        --nix-flake) nix_flake_ref=${2:-}; shift 2 ;;
        --click-coordinates) click_coordinates=${2:-}; shift 2 ;;
        --agent-shell) agent_shell_bin=${2:-}; shift 2 ;;
        --expected-commit) expected_commit=${2:-}; shift 2 ;;
        --evidence-dir) evidence_dir=${2:-}; shift 2 ;;
        --report) report_file=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "check.sh: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

case "$mode" in
    static|full) ;;
    *) echo "check.sh: --mode static|full is required" >&2; exit 2 ;;
esac

case "$channel" in
    arch|deb|nix) channels="$channel" ;;
    all) channels="arch deb nix" ;;
    *) echo "check.sh: --channel arch|deb|nix|all" >&2; exit 2 ;;
esac

if [ "$mode" = "full" ] && [ "$channel" = "all" ]; then
    echo "check.sh: --mode full accepts one --channel per run (arch|deb|nix); each channel has its own install entry" >&2
    exit 2
fi

if [ -d "$packaging_dir" ]; then
    packaging_dir=$(cd -- "$packaging_dir" && pwd -P)
fi

emit() {
    printf '%s\n' "$1"
    report_buffer="$report_buffer$1"$'\n'
}

channel_failed=0
channel_not_run=0
channel_installed=0

reset_channel() {
    channel_failed=0
    channel_not_run=0
    channel_installed=0
}

assert_pass() {
    emit "assertion=$1 result=PASS detail=$2"
}

assert_fail() {
    emit "assertion=$1 result=FAIL detail=$2"
    channel_failed=1
}

assert_not_run() {
    emit "assertion=$1 result=NOT_RUN detail=$2"
    channel_not_run=1
}

active_lines() {
    grep -Ev '^[[:space:]]*(#|$)' "$1" 2>/dev/null || true
}

rule_source() {
    printf '%s/debian/60-agent-shell-uinput.rules' "$packaging_dir"
}

modules_source() {
    printf '%s/modules-load.d/agent-shell-uinput.conf' "$packaging_dir"
}

# 先按 LF 前最后一个字节归并逻辑行，再在许可阶段检查续行边界；保留词内
# 引号、反斜杠、`$` 与 CR 原字节，避免把 Shell 不会展开或不会安装的写法
# 归一化成合法命令。输出记录以 ASCII 0x1f 分隔字段、0x1e 分隔词。
delivery_records() {
    awk '
    BEGIN {
        US = sprintf("%c", 31)
        WS = sprintf("%c", 30)
        sq = sprintf("%c", 39)
        dq = sprintf("%c", 34)
        CR = sprintf("%c", 13)
        nseg = 0
        in_record = 0
        pending = 0
        start_line = 0
    }
    function trim(s) {
        sub(/^[ \t]+/, "", s)
        sub(/[ \t]+$/, "", s)
        return s
    }
    function is_blank_or_comment(line) {
        return (line ~ /^[[:space:]]*$/ || line ~ /^[[:space:]]*#/)
    }
    function has_cr(s) {
        return index(s, CR) > 0
    }
    function without_cr(s) {
        gsub(/\r/, "", s)
        return s
    }
    function record_relevant(s) {
        s = without_cr(s)
        return (s ~ /rules\.d/ || s ~ /\.rules/)
    }
    function quote_closed(s,   n, i, c, q, esc) {
        n = length(s); q = ""; esc = 0
        for (i = 1; i <= n; i++) {
            c = substr(s, i, 1)
            if (q != "") {
                if (q == dq) {
                    if (esc) esc = 0
                    else if (c == "\\") esc = 1
                    else if (c == dq) q = ""
                } else if (c == sq) {
                    q = ""
                }
            } else if (c == dq || c == sq) {
                q = c
            } else if (c == "\\" && i < n) {
                i++
            }
        }
        return (q == "")
    }
    function build_raw(   i, seg, s) {
        s = ""
        for (i = 1; i <= nseg; i++) {
            seg = segs[i]
            if (substr(seg, length(seg), 1) == "\\") {
                seg = substr(seg, 1, length(seg) - 1)
            }
            s = s seg
        }
        return s
    }
    function boundary_invalid(   i, seg, len, prev, prev2) {
        for (i = 1; i < nseg; i++) {
            seg = segs[i]; len = length(seg)
            if (len < 2) return i
            if (substr(seg, len, 1) != "\\") return i
            prev = substr(seg, len - 1, 1)
            if (prev != " " && prev != "\t") return i
            prev2 = (len >= 3 ? substr(seg, len - 2, 1) : "")
            if (prev2 == "\\") return i
            if (!quote_closed(substr(seg, 1, len - 1))) return i
        }
        return 0
    }
    function first_cr_line(   i) {
        for (i = 1; i <= nseg; i++) {
            if (has_cr(segs[i])) return seg_lines[i]
        }
        return start_line
    }
    function reset_record() {
        nseg = 0
        in_record = 0
        pending = 0
        start_line = 0
    }
    function tokenize(s, toks,   n, i, c, cur, inword, q, esc, ntok) {
        n = length(s); cur = ""; inword = 0; q = ""; esc = 0; ntok = 0
        for (i = 1; i <= n; i++) {
            c = substr(s, i, 1)
            if (q != "") {
                cur = cur c
                if (q == dq) {
                    if (esc) esc = 0
                    else if (c == "\\") esc = 1
                    else if (c == dq) q = ""
                } else if (c == sq) {
                    q = ""
                }
            } else if (c == dq || c == sq) {
                inword = 1; q = c; cur = cur c
            } else if (c == "\\") {
                inword = 1
                if (i < n) {
                    cur = cur c substr(s, i + 1, 1)
                    i++
                } else {
                    cur = cur c
                }
            } else if (c == " " || c == "\t") {
                if (inword) {
                    toks[++ntok] = cur
                    cur = ""; inword = 0
                }
            } else {
                inword = 1; cur = cur c
            }
        }
        if (q != "") return -(ntok + 1)
        if (inword) toks[++ntok] = cur
        return ntok
    }
    function emit_record(status, line, reason, relevant, raw,   ntok, i, wlist, toks, out) {
        ntok = 0
        wlist = ""
        if (status == "ok") {
            ntok = tokenize(raw, toks)
            if (ntok < 0) {
                status = "invalid"
                reason = "quote"
                ntok = 0
            } else {
                for (i = 1; i <= ntok; i++) {
                    wlist = (i == 1 ? toks[i] : wlist WS toks[i])
                }
            }
        }
        out = status US line US reason US relevant US raw US wlist
        printf "%s\n", out
    }
    function end_record(mode,   merged, relevant, bi, display) {
        if (nseg == 0) {
            reset_record()
            return
        }
        merged = build_raw()
        relevant = (record_relevant(merged) ? 1 : 0)
        if (relevant && has_cr(merged)) {
            display = trim(merged)
            gsub(/\r/, "<CR>", display)
            emit_record("cr", first_cr_line(), "cr", 1, display)
            reset_record()
            return
        }
        if (mode == "dangling") {
            emit_record("invalid", start_line, "dangling", relevant, trim(merged))
            reset_record()
            return
        }
        bi = boundary_invalid()
        if (bi > 0) {
            emit_record("boundary", seg_lines[bi], "boundary", relevant, trim(merged))
            reset_record()
            return
        }
        emit_record("ok", start_line, "", relevant, trim(merged))
        reset_record()
    }
    {
        line = $0
        if (!in_record) {
            if (is_blank_or_comment(line)) next
            in_record = 1
            start_line = NR
            nseg = 1
            segs[1] = line
            seg_lines[1] = NR
            pending = (substr(line, length(line), 1) == "\\")
            if (!pending) end_record("normal")
            next
        }
        if (is_blank_or_comment(line)) {
            end_record("dangling")
            next
        }
        nseg++
        segs[nseg] = line
        seg_lines[nseg] = NR
        pending = (substr(line, length(line), 1) == "\\")
        if (!pending) end_record("normal")
    }
    END {
        if (in_record) end_record("dangling")
    }
    ' "$1"
}

join_words() {
    joined=
    for word in "$@"; do
        if [ -z "$joined" ]; then joined=$word; else joined="$joined $word"; fi
    done
    printf '%s' "$joined"
}

# 直接核对负责投递规则的实际语句：按渠道精确保留现有引号写法，不做 Shell
# 求值或删除引号重拼；其他涉及 `.rules` 或 rules.d 的动作默认拒绝，仅放行
# deb 既有六参数 mkdir -p 目录准备。
check_rule_delivery_actions() {
    ch=$1
    file=$2
    label=$3
    allowed_dest_prep=0
    allowed_dest_prep_words=()
    case "$ch" in
        arch)
            expected='install -Dm644 packaging/debian/60-agent-shell-uinput.rules "$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"'
            expected_src='packaging/debian/60-agent-shell-uinput.rules'
            expected_dest='"$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"'
            expected_dest_path='$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules'
            dest_prefix='"$pkgdir/'
            dest_basename='60-agent-shell-uinput.rules'
            dest_suffix='"'
            ;;
        deb)
            expected='install -Dm644 "$SCRIPT_DIR/60-agent-shell-uinput.rules" "$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"'
            expected_src='"$SCRIPT_DIR/60-agent-shell-uinput.rules"'
            expected_dest='"$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"'
            expected_dest_path='$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules'
            dest_prefix='"$PKG1/'
            dest_basename='60-agent-shell-uinput.rules'
            dest_suffix='"'
            allowed_dest_prep=1
            allowed_dest_prep_words=(
                mkdir -p
                '"$PKG1/DEBIAN"' '"$PKG1/usr/bin"' '"$PKG1/usr/lib/systemd/user"'
                '"$PKG1/usr/lib/udev/rules.d"' '"$PKG1/usr/lib/modules-load.d"'
                '"$PKG1/usr/share/applications"'
            )
            ;;
        nix)
            expected='install -Dm644 packaging/debian/60-agent-shell-uinput.rules $out/lib/udev/rules.d/60-agent-shell-uinput.rules'
            expected_src='packaging/debian/60-agent-shell-uinput.rules'
            expected_dest='$out/lib/udev/rules.d/60-agent-shell-uinput.rules'
            expected_dest_path='$out/lib/udev/rules.d/60-agent-shell-uinput.rules'
            dest_prefix='$out/'
            dest_basename='60-agent-shell-uinput.rules'
            dest_suffix=
            ;;
    esac
    expected_dest_quoted=0
    case "$ch" in
        arch|deb) expected_dest_quoted=1 ;;
    esac
    matched=0
    problems=
    while IFS=$'\x1f' read -r status line reason relevant raw wlist; do
        [ "$relevant" = "1" ] || continue
        case "$status" in
            cr)
                problems="$problems; unexpected udev rule install syntax: CR byte in rule delivery (line $line): got ${raw:-<unparsed>}, want $expected"
                continue
                ;;
            boundary)
                problems="$problems; unexpected udev rule install syntax: non-word-boundary continuation (line $line): got ${raw:-<unparsed>}, want $expected"
                continue
                ;;
            ok) ;;
            *)
                problems="$problems; unexpected udev rule install syntax: got ${raw:-<unparsed>}, want $expected"
                continue
                ;;
        esac
        words=()
        if [ -n "$wlist" ]; then
            IFS=$'\x1e' read -r -a words <<< "$wlist"
        fi
        if [ "${#words[@]}" -eq 4 ] && \
           [ "${words[0]}" = "install" ] && [ "${words[1]}" = "-Dm644" ] && \
           [ "${words[2]}" = "$expected_src" ] && [ "${words[3]}" = "$expected_dest" ]; then
            matched=$((matched + 1))
            continue
        fi
        if [ "$allowed_dest_prep" -eq 1 ] && [ "${#words[@]}" -eq "${#allowed_dest_prep_words[@]}" ]; then
            prep_ok=1
            for i in "${!allowed_dest_prep_words[@]}"; do
                if [ "${words[$i]}" != "${allowed_dest_prep_words[$i]}" ]; then
                    prep_ok=0
                    break
                fi
            done
            if [ "$prep_ok" -eq 1 ]; then
                continue
            fi
        fi
        if [ "${words[0]:-}" = "install" ] && [ "${#words[@]}" -eq 4 ] && \
           [ "${words[1]:-}" = "-Dm644" ] && [ "${words[2]:-}" = "$expected_src" ]; then
            dest_word=${words[3]:-}
            dest_style_ok=1
            if [ "$expected_dest_quoted" -eq 1 ]; then
                [[ "$dest_word" == \"*\" ]] || dest_style_ok=0
                inner=${dest_word#\"}
                inner=${inner%\"}
                case "$inner" in
                    *\"*|*\\*|*"'"*) dest_style_ok=0 ;;
                esac
            else
                case "$dest_word" in
                    *\"*|*\'*|*\\*) dest_style_ok=0 ;;
                esac
            fi
            if [ "$dest_style_ok" -eq 1 ] && [[ "$dest_word" == "$dest_prefix"* ]] && \
               [[ "$dest_word" == *"$dest_basename$dest_suffix" ]]; then
                problems="$problems; unexpected udev rule destination: got $dest_word, want $expected_dest"
            else
                actual=$(join_words "${words[@]}")
                problems="$problems; unexpected udev rule install syntax: got $actual, want $expected"
            fi
        elif [ "${words[0]:-}" = "install" ]; then
            actual=$(join_words "${words[@]}")
            problems="$problems; unexpected udev rule install syntax: got $actual, want $expected"
        else
            actual=$(join_words "${words[@]}")
            problems="$problems; unexpected udev rule action: $actual"
        fi
    done < <(delivery_records "$file")
    if [ "$matched" -eq 0 ]; then
        problems="$problems; missing expected udev rule install: want $expected"
    elif [ "$matched" -gt 1 ]; then
        problems="$problems; expected exactly one udev rule install, found $matched"
    fi
    if [ -n "$problems" ]; then
        assert_fail rule-destination "$label rule delivery: ${problems#; }"
        assert_fail rule-installed "$label does not install the shared rule with one explicit install -Dm644 statement"
    else
        assert_pass rule-destination "$label installs the shared rule to $expected_dest_path before 73-seat-late.rules"
        assert_pass rule-installed "$label installs packaging/debian/60-agent-shell-uinput.rules"
    fi
}

# 本包交付的共享 udev 规则只接受这一条许可格式（仅允许行首尾空白）。不在
# 此处推演 udev 的全部合法赋值语法：任何额外条件、续行、替换赋值、间接展开
# 或第二条规则都不在许可清单内；需要新规则时显式修改许可清单并走审查。
PERMITTED_UINPUT_RULE='KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"'

# 三个渠道共用的规则内容断言：仅 uinput 字符设备、`uaccess` 标签、不建组、
# 不改属组与基础 mode、编号早于 seat 规则、无冲突 sysusers/tmpfiles。
static_rule_common() {
    rule=$1
    if [ -L "$rule" ]; then
        assert_fail rule-file "shared udev rule must be a regular file, not a symlink: $rule"
    elif [ ! -f "$rule" ]; then
        assert_fail rule-file "missing $rule"
        return
    else
        assert_pass rule-file "found $rule"
    fi

    effective=$(active_lines "$rule")
    normalized=$(printf '%s\n' "$effective" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')
    if [ -z "$effective" ]; then
        line_count=0
    else
        line_count=$(printf '%s\n' "$normalized" | grep -c . || true)
    fi

    if [ "$line_count" -eq 1 ] && [ "$normalized" = "$PERMITTED_UINPUT_RULE" ]; then
        assert_pass rule-scope "effective rule matches the permitted uinput misc uaccess rule"
        assert_pass acl-tag "permitted rule marks a uaccess TAG on the uinput misc device"
    else
        if [ "$line_count" -ne 1 ]; then
            assert_fail rule-scope "expected exactly one effective rule line, found $line_count; shared rule must match the permitted single-line format"
            assert_fail acl-tag "effective rule set does not contain exactly one permitted uaccess TAG line"
        else
            assert_fail rule-scope "effective rule deviates from the permitted single-line format: $normalized"
            case "$normalized" in
                *'TAG+="uaccess"'*)
                    assert_fail acl-tag "uaccess TAG appears outside the permitted uinput/misc rule format"
                    ;;
                *)
                    assert_fail acl-tag 'effective rule lacks TAG+="uaccess" on the permitted uinput/misc rule'
                    ;;
            esac
        fi
    fi

    group_refs=$(printf '%s\n' "$effective" | grep -Eo 'GROUP\+?="[^"]+"' 2>/dev/null || true)
    if [ -n "$group_refs" ]; then
        dangling=0
        for ref in $group_refs; do
            grp=${ref#*\"}
            grp=${grp%\"}
            if ! grep -RqsE "^[[:space:]]*g[[:space:]]+${grp}([[:space:]]|$)" "$packaging_dir" 2>/dev/null; then
                dangling=1
            fi
        done
        if [ "$dangling" -eq 1 ]; then
            assert_fail dangling-group "rule references a group with no delivered sysusers definition: $group_refs"
        else
            assert_pass dangling-group "group references resolve to delivered sysusers"
        fi
        assert_fail rule-group "rule sets GROUP=; C-163 requires ACL without a dedicated group"
    else
        assert_pass dangling-group "rule has no group reference"
        assert_pass rule-group "rule does not set GROUP="
    fi

    if printf '%s\n' "$effective" | grep -Eq 'MODE='; then
        assert_fail rule-mode "rule sets MODE=; C-163 keeps base mode and uses ACL only"
    else
        assert_pass rule-mode "rule does not override base mode"
    fi

    base=$(basename "$rule")
    case "$base" in
        [0-9]*-*) num=${base%%-*} ;;
        *) num= ;;
    esac
    if [ -z "$num" ]; then
        assert_fail rule-order "rule filename $base lacks a numeric prefix"
    elif [ "$num" -lt 73 ]; then
        assert_pass rule-order "rule $base sorts before 73-seat-late.rules"
    else
        assert_fail rule-order "rule $base sorts at/after 73-seat-late.rules; uaccess is consumed at 73"
    fi

    # 打包目录中只允许存在这一份项目 udev 规则目录项（60-agent-shell-uinput.rules）。
    # 枚举全部 *.rules 目录项（含链接、悬空链接和同名目录），按物理绝对路径精确比较；
    # 拒绝指向目录的符号链接，避免未检查的目录被算作无额外规则。
    expected_rule=$(rule_source)
    inventory_problems=
    if [ -L "$packaging_dir/debian" ]; then
        inventory_problems="$inventory_problems; udev rule source directory symlink not permitted: $packaging_dir/debian"
    fi
    rule_entries_file=$(mktemp)
    if ! find -P "$packaging_dir" -name '*.rules' -print0 > "$rule_entries_file" 2>/dev/null; then
        inventory_problems="$inventory_problems; find failed while enumerating udev rules under $packaging_dir"
    else
        while IFS= read -r -d '' entry; do
            if [ -L "$entry" ]; then
                inventory_problems="$inventory_problems; udev rule symlink not permitted: $entry"
            elif [[ "$entry" != "$expected_rule" ]]; then
                inventory_problems="$inventory_problems; unexpected extra udev rule path: $entry"
            fi
        done < "$rule_entries_file"
    fi
    rm -f "$rule_entries_file"
    link_entries_file=$(mktemp)
    if find -P "$packaging_dir" -type l -print0 > "$link_entries_file" 2>/dev/null; then
        while IFS= read -r -d '' entry; do
            case "$entry" in
                *.rules) ;;
                *)
                    if [ -d "$entry" ]; then
                        inventory_problems="$inventory_problems; symlinked directory not permitted in packaging tree: $entry"
                    fi
                    ;;
            esac
        done < "$link_entries_file"
    else
        inventory_problems="$inventory_problems; find failed while enumerating symlinks under $packaging_dir"
    fi
    rm -f "$link_entries_file"
    if [ -n "$inventory_problems" ]; then
        assert_fail rule-delivery "${inventory_problems#; }"
    else
        assert_pass rule-delivery "packaging tree contains only the shared 60-agent-shell-uinput.rules regular file"
    fi

    sys_consistency=1
    for f in $(find "$packaging_dir" -type f \( -path '*sysusers*' -o -path '*tmpfiles*' \) -print 2>/dev/null); do
        if grep -qs 'uinput' "$f"; then
            sys_consistency=0
            break
        fi
    done
    if [ "$sys_consistency" -eq 1 ]; then
        assert_pass sysusers-tmpfiles "no conflicting sysusers/tmpfiles entry references uinput"
    else
        assert_fail sysusers-tmpfiles "delivered sysusers/tmpfiles references uinput; mechanism needs no group/tmpfiles device handling"
    fi
}

check_hook_steps() {
    hook=$1
    label=$2
    if [ ! -f "$hook" ]; then
        assert_fail install-apply "missing $label"
        assert_fail no-manual-policy "missing $label"
        assert_fail logind-contract "missing $label"
        return
    fi
    content=$(active_lines "$hook")
    if printf '%s\n' "$content" | grep -q 'modprobe uinput' && \
       printf '%s\n' "$content" | grep -q 'udevadm control --reload-rules' && \
       printf '%s\n' "$content" | grep -q 'udevadm trigger' && \
       printf '%s\n' "$content" | grep -q 'udevadm settle' && \
       printf '%s\n' "$content" | grep -q 'loginctl' && \
       printf '%s\n' "$content" | grep -q 'setpriv'; then
        assert_pass install-apply "$label loads uinput, reloads/triggers udev, verifies active seat ACL"
    else
        assert_fail install-apply "$label lacks module/udev/logind/ACL verification steps"
    fi
    if printf '%s\n' "$content" | grep -Eq 'groupadd|usermod|setfacl|chmod[^#]*uinput'; then
        assert_fail no-manual-policy "$label modifies groups or ACL directly instead of relying on uaccess"
    else
        assert_pass no-manual-policy "$label does not create groups or rewrite ACL"
    fi
    if printf '%s\n' "$content" | grep -q -- '--property=User' && \
       ! printf '%s\n' "$content" | grep -q -- '--property=UID'; then
        assert_pass logind-contract "$label reads the real logind session User property"
    else
        assert_fail logind-contract "$label must read logind session User (not UID) and handle query failures"
    fi
}

has_token() {
    token_target=$1
    shift
    for token in "$@"; do
        if [ "$token" = "$token_target" ]; then
            return 0
        fi
    done
    return 1
}

check_release_entry() {
    ch=$1
    if [ ! -f "$release_doc" ]; then
        assert_fail release-entry "missing release document $release_doc"
        return
    fi
    doc_content=$(active_lines "$release_doc")
    if printf '%s\n' "$doc_content" | grep -q 'git log -1'; then
        assert_fail release-entry "release entry must not derive revision from 'git log -1' on a doc file (doc edits drift the source)"
        return
    fi
    case "$ch" in
        arch)
            if printf '%s\n' "$doc_content" | grep -q 'packaging/arch/install.sh' && \
               printf '%s\n' "$doc_content" | grep -q 'RELEASE_REF' && \
               printf '%s\n' "$doc_content" | grep -q 'git checkout --detach "\$RELEASE_REF"' && \
               printf '%s\n' "$doc_content" | grep -q 'git rev-parse HEAD'; then
                assert_pass release-entry "Arch release entry pins an explicit RELEASE_REF and installs via packaging/arch/install.sh"
            else
                assert_fail release-entry "Arch release entry must pin an explicit RELEASE_REF, record HEAD, and use packaging/arch/install.sh"
            fi
            ;;
        deb)
            if printf '%s\n' "$doc_content" | grep -q 'packaging/debian/build-deb.sh' && \
               printf '%s\n' "$doc_content" | grep -q 'RELEASE_REF' && \
               printf '%s\n' "$doc_content" | grep -q 'git checkout --detach "\$RELEASE_REF"' && \
               printf '%s\n' "$doc_content" | grep -q 'sha256sum' && \
               printf '%s\n' "$doc_content" | grep -q 'dpkg --print-architecture' && \
               printf '%s\n' "$doc_content" | grep -q -- '--reinstall'; then
                assert_pass release-entry "deb release entry pins an explicit RELEASE_REF, digests the artifact, selects the built architecture and supports same-version reinstall"
            else
                assert_fail release-entry "deb release entry must pin an explicit RELEASE_REF, digest the built deb, select the built architecture and reinstall the same version via apt"
            fi
            ;;
        nix)
            if printf '%s\n' "$doc_content" | grep -q '?dir=packaging/nix' && \
               printf '%s\n' "$doc_content" | grep -q 'RELEASE_REF' && \
               printf '%s\n' "$doc_content" | grep -q 'nixosModules.default' && \
               printf '%s\n' "$doc_content" | grep -q 'nixos-rebuild switch'; then
                assert_pass release-entry "Nix release entry pins an explicit RELEASE_REF to packaging/nix and activates the system module"
            else
                assert_fail release-entry "Nix release entry must pin an explicit RELEASE_REF to packaging/nix and activate the system module"
            fi
            ;;
    esac
}

static_arch() {
    pkgbuild="$packaging_dir/arch/PKGBUILD"
    hook="$packaging_dir/arch/agent-shell.install"
    installer="$packaging_dir/arch/install.sh"
    if [ ! -f "$pkgbuild" ]; then
        assert_fail artifact "missing $pkgbuild"
        return
    fi
    pkgbuild_active=$(active_lines "$pkgbuild")

    check_rule_delivery_actions arch "$pkgbuild" "PKGBUILD"

    static_rule_common "$(rule_source)"

    if printf '%s\n' "$pkgbuild_active" | grep -q 'modules-load\.d/agent-shell-uinput\.conf' && \
       [ -f "$(modules_source)" ] && \
       grep -Eq '^[[:space:]]*uinput([[:space:]]|$)' "$(modules_source)"; then
        assert_pass module-load "PKGBUILD ships modules-load.d config loading uinput"
    else
        assert_fail module-load "Arch artifact lacks modules-load.d config loading uinput"
    fi

    if printf '%s\n' "$pkgbuild_active" | grep -Eq '^[[:space:]]*source=.*#commit=' && \
       printf '%s\n' "$pkgbuild_active" | grep -q 'rev-parse HEAD'; then
        assert_pass source-pin "PKGBUILD pins its git source to the outer checkout commit"
    else
        assert_fail source-pin "PKGBUILD source must pin #commit= to the outer checkout HEAD"
    fi

    arch_dep_line=$(printf '%s\n' "$pkgbuild_active" | grep -E '^[[:space:]]*depends=\(' | head -n1 || true)
    arch_deps=$(printf '%s\n' "$arch_dep_line" | tr -d "'()" | sed 's/^[[:space:]]*depends=//')
    if has_token systemd $arch_deps && has_token acl $arch_deps && \
       has_token kmod $arch_deps && has_token util-linux $arch_deps; then
        assert_pass acl-dependency "PKGBUILD depends on systemd, acl, kmod and util-linux"
    else
        assert_fail acl-dependency "PKGBUILD depends must include systemd, acl, kmod and util-linux"
    fi

    if [ -f "$installer" ]; then
        installer_content=$(active_lines "$installer")
        if printf '%s\n' "$installer_content" | grep -q 'makepkg' && \
           printf '%s\n' "$installer_content" | grep -q 'runuser' && \
           printf '%s\n' "$installer_content" | grep -q 'PKGDEST=' && \
           printf '%s\n' "$installer_content" | grep -q 'HOME=' && \
           printf '%s\n' "$installer_content" | grep -q 'CARGO_HOME=' && \
           printf '%s\n' "$installer_content" | grep -q 'env id ' && \
           printf '%s\n' "$installer_content" | grep -q 'pacman -U' && \
           printf '%s\n' "$installer_content" | grep -q 'post_install' && \
           printf '%s\n' "$installer_content" | grep -Eq '\|\|[[:space:]]*exit'; then
            assert_pass arch-install-entry "Arch install.sh isolates fresh PKGDEST and writable HOME/CARGO_HOME, drops root for makepkg via env id, installs via pacman -U and propagates post_install status"
        else
            assert_fail arch-install-entry "Arch install.sh must isolate fresh PKGDEST and writable HOME/CARGO_HOME, drop root for makepkg via env id, install via pacman -U and propagate post_install status"
        fi
    else
        assert_fail arch-install-entry "missing $installer supported Arch install/upgrade entry"
    fi

    if [ -f "$hook" ] && grep -q 'env id ' "$hook"; then
        assert_pass identity-external "agent-shell.install resolves identity through external env id"
    else
        assert_fail identity-external "agent-shell.install must resolve identity through external env id (PATH), not a shell builtin"
    fi

    check_hook_steps "$hook" "agent-shell.install"
    check_release_entry arch
}

static_deb() {
    build_script="$packaging_dir/debian/build-deb.sh"
    control_file="$packaging_dir/debian/control"
    hook="$packaging_dir/debian/postinst"
    if [ ! -f "$build_script" ]; then
        assert_fail artifact "missing $build_script"
        return
    fi
    build_content=$(active_lines "$build_script")

    check_rule_delivery_actions deb "$build_script" "build-deb.sh"

    static_rule_common "$(rule_source)"

    if printf '%s\n' "$build_content" | grep -q 'modules-load\.d/agent-shell-uinput\.conf' && \
       [ -f "$(modules_source)" ] && \
       grep -Eq '^[[:space:]]*uinput([[:space:]]|$)' "$(modules_source)"; then
        assert_pass module-load "build-deb.sh ships modules-load.d config loading uinput"
    else
        assert_fail module-load "deb artifact lacks modules-load.d config loading uinput"
    fi

    deb_dep_ok=1
    for dep in systemd acl kmod udev util-linux; do
        build_deps=$(printf '%s\n' "$build_content" | sed -n 's/^Depends:[[:space:]]*//p' | head -n1 | tr ',' ' ')
        if ! has_token "$dep" $build_deps; then
            deb_dep_ok=0
        fi
        if [ -f "$control_file" ]; then
            control_deps=$(active_lines "$control_file" | sed -n 's/^Depends:[[:space:]]*//p' | head -n1 | tr ',' ' ')
            if ! has_token "$dep" $control_deps; then
                deb_dep_ok=0
            fi
        else
            deb_dep_ok=0
        fi
    done
    if [ "$deb_dep_ok" -eq 1 ]; then
        assert_pass acl-dependency "deb Depends include systemd, acl, kmod, udev and util-linux"
    else
        assert_fail acl-dependency "deb Depends must include systemd, acl, kmod, udev and util-linux"
    fi

    check_hook_steps "$hook" "postinst"
    check_release_entry deb
}

static_nix() {
    flake="$packaging_dir/nix/flake.nix"
    hook="$packaging_dir/nix/agent-shell-uinput-activate.sh"
    if [ ! -f "$flake" ]; then
        assert_fail artifact "missing $flake"
        return
    fi
    flake_active=$(active_lines "$flake")

    check_rule_delivery_actions nix "$flake" "flake.nix"

    static_rule_common "$(rule_source)"

    if printf '%s\n' "$flake_active" | grep -Eq '^[[:space:]]*services\.udev\.extraRules[[:space:]]*='; then
        assert_fail rule-destination "flake.nix uses services.udev.extraRules (lands at 99-local.rules, after seat rules)"
    else
        assert_pass no-extra-rules "flake.nix does not use services.udev.extraRules"
    fi

    if printf '%s\n' "$flake_active" | grep -q 'nixosModules' && \
       printf '%s\n' "$flake_active" | grep -Eq '^[[:space:]]*services\.udev\.packages[[:space:]]*='; then
        assert_pass acl-dependency "NixOS module delivers the rule through services.udev.packages"
    else
        assert_fail acl-dependency "NixOS module must deliver the rule through services.udev.packages"
    fi

    if printf '%s\n' "$flake_active" | grep -Eq 'boot\.kernelModules[[:space:]]*=[[:space:]]*\[[^]]*"uinput"'; then
        assert_pass module-load "NixOS module loads uinput via boot.kernelModules"
    else
        assert_fail module-load 'NixOS module lacks boot.kernelModules = [ "uinput" ]'
    fi

    activation_deps=$(printf '%s\n' "$flake_active" | \
        sed -n 's/.*lib\.stringAfter[[:space:]]*\[\([^]]*\)\].*/\1/p' | tr -d '"' | tr ',' ' ')
    activation_ok=1
    activation_detail=
    if [ -z "$activation_deps" ]; then
        activation_ok=0
        activation_detail="no lib.stringAfter dependency list"
    else
        has_udevd=0
        has_etc=0
        for dep in $activation_deps; do
            case "$dep" in
                udevd) has_udevd=1 ;;
                etc) has_etc=1 ;;
                *)
                    activation_ok=0
                    activation_detail="unresolved activation dependency $dep (nixpkgs defines udevd and etc)"
                    ;;
            esac
        done
        if [ "$has_udevd" -ne 1 ] || [ "$has_etc" -ne 1 ]; then
            activation_ok=0
            activation_detail="activation must run after both udevd and etc (new rules deployed before reload/trigger/verify)"
        fi
    fi
    if [ "$activation_ok" -eq 1 ]; then
        assert_pass activation-order "NixOS activation runs after udevd and etc (resolvable dependencies)"
    else
        assert_fail activation-order "NixOS activation dependency invalid: $activation_detail"
    fi
    if printf '%s\n' "$flake_active" | grep -Eq '\|\|[[:space:]]*exit[[:space:]]+1'; then
        assert_pass activation-failure "NixOS activation failure exits non-zero"
    else
        assert_fail activation-failure "NixOS activation must propagate failure with exit 1"
    fi
    if printf '%s\n' "$flake_active" | grep -Eq 'environment\.systemPackages[[:space:]]*=[[:space:]]*\[[^]]*pkg' && \
       printf '%s\n' "$flake_active" | grep -Eq 'systemd\.packages[[:space:]]*=[[:space:]]*\[[^]]*pkg' && \
       printf '%s\n' "$flake_active" | grep -q 'systemd\.user\.services\.agent-shell-daemon' && \
       printf '%s\n' "$flake_active" | grep -q 'graphical-session\.target'; then
        assert_pass nix-user-entry "NixOS module delivers CLI package and enables the user daemon service"
    else
        assert_fail nix-user-entry "NixOS module must add the package to environment.systemPackages and enable the user daemon service"
    fi

    check_hook_steps "$hook" "NixOS activation"
    check_release_entry nix
}

# ── 完整安装模式 ────────────────────────────────────────────────────────────

full_evidence_lines=

full_evidence() {
    label=$1
    text=$2
    full_evidence_lines="$full_evidence_lines[$label]"$'\n'"$text"$'\n'
}

full_proc_root=/proc
full_runtime_root=/run/user

full_merge_session_env() {
    case "$1" in
        XDG_CURRENT_DESKTOP=*)
            if [ -z "$FULL_XDG_CURRENT_DESKTOP" ]; then
                FULL_XDG_CURRENT_DESKTOP=${1#XDG_CURRENT_DESKTOP=}
            fi
            ;;
        XDG_SESSION_DESKTOP=*)
            if [ -z "$FULL_XDG_SESSION_DESKTOP" ]; then
                FULL_XDG_SESSION_DESKTOP=${1#XDG_SESSION_DESKTOP=}
            fi
            ;;
        XDG_SESSION_TYPE=*)
            if [ -z "$FULL_XDG_SESSION_TYPE" ]; then
                FULL_XDG_SESSION_TYPE=${1#XDG_SESSION_TYPE=}
            fi
            ;;
    esac
}

full_merge_proc_environ() {
    env_file=$1
    [ -r "$env_file" ] || return 0
    while IFS= read -r -d '' env_entry; do
        full_merge_session_env "$env_entry"
    done < "$env_file"
}

full_session_env_complete() {
    [ -n "$FULL_XDG_CURRENT_DESKTOP" ] && \
    [ -n "$FULL_XDG_SESSION_DESKTOP" ] && \
    [ -n "$FULL_XDG_SESSION_TYPE" ]
}

# GDM 的 PAM 配置不向 pam_systemd 传 desktop=，logind 的 Desktop 属性因此为空；
# 会话环境里的 XDG_* 变量仍描述实际桌面，依次从会话领导者、同 logind 会话的
# 进程、活动用户的 systemd 用户管理器和同 UID 进程读取，避免把无会话或非 GNOME
# 会话误判为 GNOME Wayland。
full_collect_session_env() {
    FULL_XDG_CURRENT_DESKTOP=
    FULL_XDG_SESSION_DESKTOP=
    FULL_XDG_SESSION_TYPE=
    if [ -n "$FULL_LEADER" ]; then
        case "$FULL_LEADER" in
            *[!0-9]*) ;;
            *) full_merge_proc_environ "$full_proc_root/$FULL_LEADER/environ" ;;
        esac
    fi
    if ! full_session_env_complete && [ -d "$full_proc_root" ]; then
        for proc_dir in "$full_proc_root"/[0-9]*; do
            [ -d "$proc_dir" ] || continue
            [ -r "$proc_dir/sessionid" ] || continue
            proc_session=
            IFS= read -r proc_session < "$proc_dir/sessionid" || true
            [ "$proc_session" = "$FULL_SESSION" ] || continue
            full_merge_proc_environ "$proc_dir/environ"
            full_session_env_complete && break
        done
    fi
    if ! full_session_env_complete && [ -n "$FULL_UID" ] && \
       [ -d "$full_runtime_root/$FULL_UID" ] && command -v setpriv >/dev/null 2>&1; then
        user_gid=$(id -g "$FULL_UID" 2>/dev/null || true)
        if [ -n "$user_gid" ]; then
            user_env_output=$(XDG_RUNTIME_DIR="$full_runtime_root/$FULL_UID" \
                setpriv --reuid="$FULL_UID" --regid="$user_gid" --clear-groups \
                systemctl --user show-environment 2>/dev/null || true)
            while IFS= read -r env_entry; do
                full_merge_session_env "$env_entry"
            done <<EOF
$user_env_output
EOF
        fi
    fi
    if ! full_session_env_complete && [ -d "$full_proc_root" ]; then
        for proc_dir in "$full_proc_root"/[0-9]*; do
            [ -r "$proc_dir/status" ] || continue
            proc_uid=
            while IFS= read -r status_line; do
                case "$status_line" in
                    Uid:*)
                        set -- $status_line
                        proc_uid=${2:-}
                        break
                        ;;
                esac
            done < "$proc_dir/status"
            [ "$proc_uid" = "$FULL_UID" ] || continue
            full_merge_proc_environ "$proc_dir/environ"
            full_session_env_complete && break
        done
    fi
}

full_active_session() {
    FULL_SEAT=seat0
    FULL_SESSION=
    FULL_LEADER=
    FULL_UID=
    FULL_ACTIVE=
    FULL_REMOTE=
    FULL_SESSION_SEAT=
    FULL_TYPE=
    FULL_DESKTOP=
    FULL_XDG_CURRENT_DESKTOP=
    FULL_XDG_SESSION_DESKTOP=
    FULL_XDG_SESSION_TYPE=
    FULL_QUERY_STATE=none
    FULL_QUERY_DETAIL=
    if [ ! -d /run/systemd/system ]; then
        FULL_QUERY_DETAIL="no running systemd/logind"
        return 1
    fi
    if ! command -v loginctl >/dev/null 2>&1; then
        FULL_QUERY_STATE=error
        FULL_QUERY_DETAIL="loginctl unavailable while systemd is running"
        return 1
    fi
    if [ -e /dev/uinput ]; then
        if ! command -v udevadm >/dev/null 2>&1; then
            FULL_QUERY_STATE=error
            FULL_QUERY_DETAIL="udevadm unavailable while /dev/uinput exists"
            return 1
        fi
        if ! udev_info=$(udevadm info --query=property --name=/dev/uinput 2>&1); then
            FULL_QUERY_STATE=error
            FULL_QUERY_DETAIL="udevadm info failed: $udev_info"
            return 1
        fi
        while IFS='=' read -r key value; do
            if [ "$key" = "ID_SEAT" ] && [ -n "$value" ]; then
                FULL_SEAT=$value
            fi
        done <<EOF
$udev_info
EOF
    fi
    if ! seat_info=$(loginctl show-seat "$FULL_SEAT" --property=ActiveSession 2>&1); then
        FULL_QUERY_STATE=error
        FULL_QUERY_DETAIL="loginctl show-seat $FULL_SEAT failed: $seat_info"
        return 1
    fi
    case "$seat_info" in
        *ActiveSession=*) ;;
        *)
            FULL_QUERY_STATE=error
            FULL_QUERY_DETAIL="unexpected loginctl show-seat output: $seat_info"
            return 1
            ;;
    esac
    FULL_SESSION=
    while IFS='=' read -r key value; do
        if [ "$key" = "ActiveSession" ]; then
            FULL_SESSION=$value
        fi
    done <<EOF
$seat_info
EOF
    if [ -z "$FULL_SESSION" ]; then
        FULL_QUERY_STATE=none
        FULL_QUERY_DETAIL="no active local session on seat $FULL_SEAT"
        return 1
    fi
    if ! session_info=$(loginctl show-session "$FULL_SESSION" \
        --property=User --property=Active --property=Remote --property=Seat \
        --property=Type --property=Desktop --property=Leader 2>&1); then
        FULL_QUERY_STATE=error
        FULL_QUERY_DETAIL="loginctl show-session $FULL_SESSION failed: $session_info"
        return 1
    fi
    FULL_LEADER=
    FULL_UID=
    FULL_ACTIVE=
    FULL_REMOTE=
    FULL_SESSION_SEAT=
    FULL_TYPE=
    FULL_DESKTOP=
    while IFS='=' read -r key value; do
        case "$key" in
            Leader) FULL_LEADER=$value ;;
            User) FULL_UID=$value ;;
            Active) FULL_ACTIVE=$value ;;
            Remote) FULL_REMOTE=$value ;;
            Seat) FULL_SESSION_SEAT=$value ;;
            Type) FULL_TYPE=$value ;;
            Desktop) FULL_DESKTOP=$value ;;
        esac
    done <<EOF
$session_info
EOF
    case "$FULL_UID" in
        ''|*[!0-9]*)
            FULL_QUERY_STATE=error
            FULL_QUERY_DETAIL="session $FULL_SESSION has no valid User property"
            return 1
            ;;
    esac
    if [ -z "$FULL_ACTIVE" ] || [ -z "$FULL_REMOTE" ] || [ -z "$FULL_SESSION_SEAT" ]; then
        FULL_QUERY_STATE=error
        FULL_QUERY_DETAIL="session $FULL_SESSION is missing Active/Remote/Seat properties"
        return 1
    fi
    if [ "$FULL_ACTIVE" != yes ] || [ "$FULL_REMOTE" != no ] || [ "$FULL_SESSION_SEAT" != "$FULL_SEAT" ]; then
        FULL_QUERY_STATE=none
        FULL_QUERY_DETAIL="active session $FULL_SESSION is not a local active session on seat $FULL_SEAT"
        return 1
    fi
    full_collect_session_env
    FULL_QUERY_STATE=ok
    return 0
}

# 完整模式不再接收任意 Shell 文本：按渠道接收结构化输入并调用固定入口，
# 再把本次候选产物与安装后的包/系统状态、被调用的 CLI 绑定为同一候选。
run_as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    else
        sudo "$@"
    fi
}

arch_installed_cli=/usr/bin/agent-shell
arch_installed_rule=/usr/lib/udev/rules.d/60-agent-shell-uinput.rules
arch_cli_disk=/usr/bin/agent-shell
arch_rule_disk=/usr/lib/udev/rules.d/60-agent-shell-uinput.rules
deb_installed_cli=/usr/bin/agent-shell
deb_installed_rule=/usr/lib/udev/rules.d/60-agent-shell-uinput.rules
deb_cli_disk=/usr/bin/agent-shell
deb_rule_disk=/usr/lib/udev/rules.d/60-agent-shell-uinput.rules
nix_current_system=/run/current-system

INSTALL_RAN=0
INSTALL_RC=0
INSTALL_OK=0
INSTALL_DETAIL=
INSTALL_EVIDENCE=
INSTALLED_CLI=
INSTALLED_RULE=

reset_install_result() {
    INSTALL_RAN=0
    INSTALL_RC=0
    INSTALL_OK=0
    INSTALL_DETAIL=
    INSTALL_EVIDENCE=
    INSTALLED_CLI=
    INSTALLED_RULE=
}

sha256_file() {
    sha256sum "$1" 2>/dev/null | awk '{print $1}'
}

arch_run_install() {
    reset_install_result
    if [ -n "$deb_archive" ] || [ -n "$nix_flake_ref" ]; then
        INSTALL_DETAIL="channel mismatch: --channel arch does not accept --deb-archive or --nix-flake"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    entry="$repo_root/packaging/arch/install.sh"
    if [ ! -x "$entry" ]; then
        assert_not_run install "missing supported Arch install entry $entry; installation not executed"
        return 0
    fi
    archive_out=$(mktemp -d)
    install_output=$(AGENT_SHELL_ARCHIVE_OUT="$archive_out" "$entry" 2>&1)
    install_rc=$?
    INSTALL_RAN=1
    INSTALL_RC=$install_rc
    full_evidence "install" "entry=$entry"$'\n'"$install_output"
    if [ "$install_rc" -ne 0 ]; then
        INSTALL_DETAIL="install entry $entry exited $install_rc"
        return 0
    fi

    candidate_archive=
    archive_count=0
    for pkg in "$archive_out"/agent-shell-[0-9]*.pkg.tar.*; do
        case "$pkg" in
            *.sig) continue ;;
        esac
        [ -f "$pkg" ] || continue
        candidate_archive=$pkg
        archive_count=$((archive_count + 1))
    done
    if [ "$archive_count" -ne 1 ]; then
        INSTALL_DETAIL="install.sh preserved $archive_count agent-shell package archive(s) in $archive_out; expected exactly 1"
        return 0
    fi
    candidate_sha=$(sha256_file "$candidate_archive")
    if ! candidate_pkg=$(pacman -Qp "$candidate_archive" 2>&1); then
        INSTALL_DETAIL="pacman -Qp failed for candidate archive: $candidate_pkg"
        return 0
    fi
    if [ "$(printf '%s\n' "$candidate_pkg" | awk '{print $1}')" != "agent-shell" ]; then
        INSTALL_DETAIL="candidate archive is not the agent-shell package: $candidate_pkg"
        return 0
    fi
    if ! member_list=$(LC_ALL=C pacman -Qplq -- "$candidate_archive" 2>&1); then
        INSTALL_DETAIL="pacman -Qplq failed for candidate archive: $member_list"
        return 0
    fi
    for member in "$arch_installed_cli" "$arch_installed_rule"; do
        if ! printf '%s\n' "$member_list" | grep -Fqx -- "$member"; then
            INSTALL_DETAIL="candidate archive does not contain $member"
            return 0
        fi
    done
    member_work=$(mktemp -d)
    if ! bsdtar -xf "$candidate_archive" -C "$member_work" \
        "${arch_installed_cli#/}" "${arch_installed_rule#/}" 2>/dev/null; then
        INSTALL_DETAIL="bsdtar could not extract candidate members from $candidate_archive"
        return 0
    fi
    candidate_cli_extracted="$member_work$arch_installed_cli"
    candidate_rule_extracted="$member_work$arch_installed_rule"
    if [ ! -f "$candidate_cli_extracted" ] || [ -L "$candidate_cli_extracted" ] || \
       [ ! -f "$candidate_rule_extracted" ] || [ -L "$candidate_rule_extracted" ]; then
        INSTALL_DETAIL="candidate archive members are missing or not regular non-symlink files"
        return 0
    fi
    candidate_cli_sha=$(sha256_file "$candidate_cli_extracted")
    candidate_rule_sha=$(sha256_file "$candidate_rule_extracted")
    if [ -z "$candidate_cli_sha" ] || [ -z "$candidate_rule_sha" ]; then
        INSTALL_DETAIL="candidate archive member digest unavailable"
        return 0
    fi

    if ! installed_pkg=$(pacman -Q agent-shell 2>&1); then
        INSTALL_DETAIL="pacman -Q agent-shell reports not installed: $installed_pkg"
        return 0
    fi
    if [ "$installed_pkg" != "$candidate_pkg" ]; then
        INSTALL_DETAIL="installed package ($installed_pkg) does not match candidate archive ($candidate_pkg)"
        return 0
    fi
    if ! installed_files=$(LC_ALL=C pacman -Qlq -- agent-shell 2>&1); then
        INSTALL_DETAIL="pacman -Qlq agent-shell failed: $installed_files"
        return 0
    fi
    for member in "$arch_installed_cli" "$arch_installed_rule"; do
        if ! printf '%s\n' "$installed_files" | grep -Fqx -- "$member"; then
            INSTALL_DETAIL="installed agent-shell does not own $member"
            return 0
        fi
    done
    if [ ! -f "$arch_cli_disk" ] || [ -L "$arch_cli_disk" ] || \
       [ ! -f "$arch_rule_disk" ] || [ -L "$arch_rule_disk" ]; then
        INSTALL_DETAIL="installed CLI $arch_cli_disk or rule $arch_rule_disk is missing or not a regular non-symlink file"
        return 0
    fi
    installed_cli_sha=$(sha256_file "$arch_cli_disk")
    installed_rule_sha=$(sha256_file "$arch_rule_disk")
    if [ "$installed_cli_sha" != "$candidate_cli_sha" ]; then
        INSTALL_DETAIL="installed CLI digest $installed_cli_sha does not match candidate archive member $candidate_cli_sha"
        return 0
    fi
    if [ "$installed_rule_sha" != "$candidate_rule_sha" ]; then
        INSTALL_DETAIL="installed rule digest $installed_rule_sha does not match candidate archive member $candidate_rule_sha"
        return 0
    fi
    INSTALL_OK=1
    INSTALLED_CLI=$arch_cli_disk
    INSTALLED_RULE=$arch_rule_disk
    INSTALL_DETAIL="install entry exited 0; candidate archive $candidate_archive (sha256 $candidate_sha) matches installed $installed_pkg, CLI and rule digests"
    INSTALL_EVIDENCE="candidate_archive=$candidate_archive"$'\n'"candidate_sha256=$candidate_sha"$'\n'"package=$installed_pkg"$'\n'"cli_sha256=$installed_cli_sha"$'\n'"rule_sha256=$installed_rule_sha"$'\n'"files=$installed_files"
    return 0
}

deb_run_install() {
    reset_install_result
    if [ -n "$nix_flake_ref" ]; then
        INSTALL_DETAIL="channel mismatch: --channel deb does not accept --nix-flake"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if [ -z "$deb_archive" ]; then
        assert_not_run install "no --deb-archive supplied; installation not executed"
        return 0
    fi
    if [ ! -f "$deb_archive" ]; then
        INSTALL_DETAIL="candidate deb archive not found: $deb_archive"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! command -v dpkg-deb >/dev/null 2>&1; then
        INSTALL_DETAIL="dpkg-deb unavailable; cannot inspect candidate deb archive"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    case "$deb_archive" in
        /*) deb_archive_abs=$deb_archive ;;
        *) deb_archive_abs="$(pwd)/$deb_archive" ;;
    esac
    deb_input_dir=$(cd -- "$(dirname -- "$deb_archive_abs")" 2>/dev/null && pwd -P) || deb_input_dir=$(dirname -- "$deb_archive_abs")
    candidate_deb_input="$deb_input_dir/$(basename -- "$deb_archive_abs")"
    if ! deb_stage_dir=$(mktemp -d 2>/dev/null); then
        INSTALL_DETAIL="failed to create private staging directory for candidate deb $deb_archive"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    deb_stage_dir=$(cd -- "$deb_stage_dir" && pwd -P)
    if ! chmod 0755 "$deb_stage_dir" 2>/dev/null; then
        INSTALL_DETAIL="failed to set mode 0755 on candidate deb staging directory $deb_stage_dir"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    deb_base=$(basename -- "$candidate_deb_input")
    case "$deb_base" in
        *.deb) deb_staged_name=$deb_base ;;
        *) deb_staged_name="${deb_base}.deb" ;;
    esac
    candidate_deb_install_path="$deb_stage_dir/$deb_staged_name"
    if ! cp -- "$candidate_deb_input" "$candidate_deb_install_path" 2>/dev/null; then
        INSTALL_DETAIL="failed to copy candidate deb $candidate_deb_input into $deb_stage_dir"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! chmod 0644 "$candidate_deb_install_path" 2>/dev/null; then
        INSTALL_DETAIL="failed to set mode 0644 on staged candidate deb $candidate_deb_install_path"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    candidate_deb_sha=$(sha256_file "$candidate_deb_install_path")
    if ! printf '%s' "$candidate_deb_sha" | grep -Eq '^[0-9a-f]{64}$'; then
        INSTALL_DETAIL="candidate deb archive digest unavailable: $candidate_deb_install_path"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    full_evidence "candidate-deb" \
        "candidate_deb=$candidate_deb_input"$'\n'"candidate_deb_install_path=$candidate_deb_install_path"$'\n'"candidate_deb_sha256=$candidate_deb_sha"
    candidate_pkg=$(dpkg-deb -f "$candidate_deb_install_path" Package 2>/dev/null || true)
    candidate_ver=$(dpkg-deb -f "$candidate_deb_install_path" Version 2>/dev/null || true)
    if [ "$candidate_pkg" != "agent-shell" ] || [ -z "$candidate_ver" ]; then
        INSTALL_DETAIL="candidate deb is not agent-shell or lacks a Version: package=$candidate_pkg version=$candidate_ver"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! deb_contents=$(dpkg-deb --contents "$candidate_deb_install_path" 2>&1); then
        INSTALL_DETAIL="dpkg-deb --contents failed for candidate deb: $deb_contents"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    for member in ./usr/bin/agent-shell ./usr/lib/udev/rules.d/60-agent-shell-uinput.rules; do
        if ! printf '%s\n' "$deb_contents" | grep -Fq "$member"; then
            INSTALL_DETAIL="candidate deb does not contain $member"
            assert_fail install "$INSTALL_DETAIL"
            return 0
        fi
    done
    member_work=$(mktemp -d)
    if ! dpkg-deb --fsys-tarfile "$candidate_deb_install_path" > "$member_work/fsys.tar" 2>/dev/null; then
        INSTALL_DETAIL="dpkg-deb --fsys-tarfile failed for candidate deb"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! tar -xOf "$member_work/fsys.tar" ./usr/bin/agent-shell > "$member_work/cli" 2>/dev/null || \
       ! tar -xOf "$member_work/fsys.tar" ./usr/lib/udev/rules.d/60-agent-shell-uinput.rules > "$member_work/rule" 2>/dev/null; then
        INSTALL_DETAIL="could not extract candidate deb members"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    candidate_cli_sha=$(sha256_file "$member_work/cli")
    candidate_rule_sha=$(sha256_file "$member_work/rule")

    INSTALL_RAN=1
    install_output=$(run_as_root apt-get install --reinstall -y "$candidate_deb_install_path" 2>&1)
    install_rc=$?
    INSTALL_RC=$install_rc
    full_evidence "install" "entry=apt-get install --reinstall -y $candidate_deb_install_path"$'\n'"$install_output"
    post_install_deb_sha=$(sha256_file "$candidate_deb_install_path")
    if [ "$install_rc" -ne 0 ]; then
        INSTALL_DETAIL="apt-get install --reinstall exited $install_rc"
        return 0
    fi
    if [ -z "$post_install_deb_sha" ] || [ "$post_install_deb_sha" != "$candidate_deb_sha" ]; then
        INSTALL_DETAIL="candidate deb archive digest changed during install: before ${candidate_deb_sha:-unavailable}, after ${post_install_deb_sha:-unavailable}"
        return 0
    fi

    if ! status=$(dpkg-query -W -f='${Status} ${Version}' agent-shell 2>&1); then
        INSTALL_DETAIL="dpkg-query failed: $status"
        return 0
    fi
    if [ "$status" != "install ok installed $candidate_ver" ]; then
        INSTALL_DETAIL="dpkg-query reports '$status', expected 'install ok installed $candidate_ver'"
        return 0
    fi
    if ! installed_files=$(dpkg -L agent-shell 2>&1); then
        INSTALL_DETAIL="dpkg -L agent-shell failed: $installed_files"
        return 0
    fi
    if ! printf '%s\n' "$installed_files" | grep -Fqx "$deb_installed_cli" || \
       ! printf '%s\n' "$installed_files" | grep -Fqx "$deb_installed_rule"; then
        INSTALL_DETAIL="installed agent-shell does not own CLI $deb_installed_cli and rule $deb_installed_rule"
        return 0
    fi
    if [ ! -f "$deb_cli_disk" ] || [ -L "$deb_cli_disk" ] || \
       [ ! -f "$deb_rule_disk" ] || [ -L "$deb_rule_disk" ]; then
        INSTALL_DETAIL="installed CLI $deb_cli_disk or rule $deb_rule_disk is missing or not a regular non-symlink file"
        return 0
    fi
    installed_cli_sha=$(sha256_file "$deb_cli_disk")
    installed_rule_sha=$(sha256_file "$deb_rule_disk")
    if [ "$installed_cli_sha" != "$candidate_cli_sha" ]; then
        INSTALL_DETAIL="installed CLI digest $installed_cli_sha does not match candidate deb member $candidate_cli_sha"
        return 0
    fi
    if [ "$installed_rule_sha" != "$candidate_rule_sha" ]; then
        INSTALL_DETAIL="installed rule digest $installed_rule_sha does not match candidate deb member $candidate_rule_sha"
        return 0
    fi
    INSTALL_OK=1
    INSTALLED_CLI=$deb_cli_disk
    INSTALLED_RULE=$deb_rule_disk
    INSTALL_DETAIL="apt-get install --reinstall exited 0; $candidate_deb_install_path (version $candidate_ver, sha256 $candidate_deb_sha) matches installed package, CLI and rule digests"
    INSTALL_EVIDENCE="candidate_version=$candidate_ver"$'\n'"package=$status"$'\n'"cli_sha256=$installed_cli_sha"$'\n'"rule_sha256=$installed_rule_sha"$'\n'"files=$installed_files"
    return 0
}

nix_run_install() {
    reset_install_result
    if [ -n "$deb_archive" ]; then
        INSTALL_DETAIL="channel mismatch: --channel nix does not accept --deb-archive"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if [ -z "$nix_flake_ref" ]; then
        assert_not_run install "no --nix-flake PATH#HOST supplied; installation not executed"
        return 0
    fi
    case "$nix_flake_ref" in
        *'#'*) ;;
        *)
            INSTALL_DETAIL="--nix-flake must be PATH#HOST: $nix_flake_ref"
            assert_fail install "$INSTALL_DETAIL"
            return 0
            ;;
    esac
    flake_dir=${nix_flake_ref%#*}
    nix_host=${nix_flake_ref#*#}
    if [ -z "$flake_dir" ] || [ -z "$nix_host" ]; then
        INSTALL_DETAIL="--nix-flake must include non-empty PATH and HOST: $nix_flake_ref"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! command -v nix >/dev/null 2>&1 || ! command -v nixos-rebuild >/dev/null 2>&1; then
        INSTALL_DETAIL="nix or nixos-rebuild unavailable; cannot resolve candidate or switch"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! candidate_toplevel=$(nix eval --raw \
        "${flake_dir}#nixosConfigurations.${nix_host}.config.system.build.toplevel" 2>&1); then
        INSTALL_DETAIL="candidate system derivation evaluation failed: $candidate_toplevel"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if ! candidate_pkg=$(nix eval --raw \
        "${flake_dir}#nixosConfigurations.${nix_host}.config.environment.systemPackages" \
        --apply 'ps: (builtins.head (builtins.filter (p: (p.pname or "") == "agent-shell") ps)).outPath' 2>&1); then
        INSTALL_DETAIL="candidate agent-shell package resolution failed in $nix_flake_ref: $candidate_pkg"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi
    if [ -z "$candidate_toplevel" ] || [ -z "$candidate_pkg" ]; then
        INSTALL_DETAIL="candidate system or agent-shell package resolved to an empty path"
        assert_fail install "$INSTALL_DETAIL"
        return 0
    fi

    INSTALL_RAN=1
    install_output=$(run_as_root nixos-rebuild switch --flake "${flake_dir}#${nix_host}" 2>&1)
    install_rc=$?
    INSTALL_RC=$install_rc
    full_evidence "install" "entry=nixos-rebuild switch --flake ${flake_dir}#${nix_host}"$'\n'"$install_output"
    if [ "$install_rc" -ne 0 ]; then
        INSTALL_DETAIL="nixos-rebuild switch exited $install_rc"
        return 0
    fi

    if [ ! -e "$nix_current_system" ]; then
        INSTALL_DETAIL="current NixOS system $nix_current_system does not exist after switch"
        return 0
    fi
    current_system=$(readlink -f "$nix_current_system" 2>/dev/null || true)
    candidate_system_resolved=$(readlink -f "$candidate_toplevel" 2>/dev/null || printf '%s' "$candidate_toplevel")
    if [ "$current_system" != "$candidate_system_resolved" ]; then
        INSTALL_DETAIL="current system $current_system is not the candidate toplevel $candidate_system_resolved"
        return 0
    fi
    system_cli="$nix_current_system/sw/bin/agent-shell"
    system_rule="$nix_current_system/sw/lib/udev/rules.d/60-agent-shell-uinput.rules"
    if [ ! -x "$system_cli" ] || [ ! -e "$system_rule" ]; then
        INSTALL_DETAIL="current NixOS system lacks $system_cli or $system_rule"
        return 0
    fi
    resolved_cli=$(readlink -f "$system_cli" 2>/dev/null || printf '%s' "$system_cli")
    resolved_rule=$(readlink -f "$system_rule" 2>/dev/null || printf '%s' "$system_rule")
    candidate_pkg_resolved=$(readlink -f "$candidate_pkg" 2>/dev/null || printf '%s' "$candidate_pkg")
    case "$resolved_cli" in
        "$candidate_pkg_resolved"/*) ;;
        *)
            INSTALL_DETAIL="$system_cli resolves to $resolved_cli, outside candidate agent-shell package $candidate_pkg_resolved"
            return 0
            ;;
    esac
    case "$resolved_rule" in
        "$candidate_pkg_resolved"/*) ;;
        *)
            INSTALL_DETAIL="$system_rule resolves to $resolved_rule, outside candidate agent-shell package $candidate_pkg_resolved"
            return 0
            ;;
    esac
    INSTALL_OK=1
    INSTALLED_CLI=$system_cli
    INSTALLED_RULE=$system_rule
    INSTALL_DETAIL="nixos-rebuild switch exited 0; current system $current_system is candidate toplevel and CLI/rule resolve inside $candidate_pkg_resolved"
    INSTALL_EVIDENCE="flake=$nix_flake_ref"$'\n'"candidate_toplevel=$candidate_system_resolved"$'\n'"candidate_package=$candidate_pkg_resolved"$'\n'"current_system=$current_system"$'\n'"cli=$resolved_cli"$'\n'"rule=$resolved_rule"
    return 0
}

resolve_expected_commit() {
    if [ -n "$expected_commit" ]; then
        printf '%s' "$expected_commit"
        return 0
    fi
    git -C "$repo_root" -c safe.directory="$repo_root" rev-parse --short=7 HEAD 2>/dev/null || true
}

full_channel() {
    ch=$1
    full_evidence_lines=
    "static_$ch"
    if [ "$channel_failed" -ne 0 ]; then
        assert_not_run install "static assertions failed; installation not executed"
        assert_not_run acl "ACL verification skipped: installation not executed"
        assert_not_run entry "entry verification skipped: installation not executed"
        assert_not_run click "click verification skipped: installation not executed"
        assert_not_run evidence "evidence skipped: static assertions failed"
        return
    fi

    env_ok=1
    if [ -c /dev/uinput ]; then
        assert_pass kernel-uinput "uinput character device present"
    elif command -v modinfo >/dev/null 2>&1 && modinfo uinput >/dev/null 2>&1; then
        assert_pass kernel-uinput "uinput kernel module available; device created during install"
    else
        assert_not_run kernel-uinput "kernel uinput capability unavailable"
        env_ok=0
    fi

    if ! command -v udevadm >/dev/null 2>&1; then
        assert_not_run udev "udevadm unavailable"
        env_ok=0
    else
        assert_pass udev "udevadm available"
    fi

    if full_active_session; then
        assert_pass logind-session "active local session $FULL_SESSION UID $FULL_UID on seat $FULL_SEAT"
        full_evidence "session-env" \
            "leader=${FULL_LEADER:-<none>}"$'\n'"xdg_current_desktop=${FULL_XDG_CURRENT_DESKTOP:-<none>}"$'\n'"xdg_session_desktop=${FULL_XDG_SESSION_DESKTOP:-<none>}"$'\n'"xdg_session_type=${FULL_XDG_SESSION_TYPE:-<none>}"
        effective_type=$FULL_TYPE
        if [ -z "$effective_type" ]; then
            effective_type=$FULL_XDG_SESSION_TYPE
        fi
        desktop_value=$FULL_DESKTOP
        desktop_source=logind
        if ! printf '%s' "$FULL_DESKTOP" | grep -qi 'gnome'; then
            if printf '%s' "$FULL_XDG_CURRENT_DESKTOP" | grep -qi 'gnome'; then
                desktop_value=$FULL_XDG_CURRENT_DESKTOP
                desktop_source=XDG_CURRENT_DESKTOP
            elif printf '%s' "$FULL_XDG_SESSION_DESKTOP" | grep -qi 'gnome'; then
                desktop_value=$FULL_XDG_SESSION_DESKTOP
                desktop_source=XDG_SESSION_DESKTOP
            else
                desktop_source=none
            fi
        fi
        if [ "$effective_type" = "wayland" ] && [ "$desktop_source" != "none" ]; then
            if [ "$desktop_source" = "logind" ]; then
                assert_pass desktop-session "GNOME Wayland session ($effective_type, $desktop_value)"
            else
                assert_pass desktop-session "GNOME Wayland session ($effective_type, $desktop_source=$desktop_value)"
            fi
        else
            assert_not_run desktop-session "active session is not GNOME Wayland (type=${effective_type:-<none>} desktop=${FULL_DESKTOP:-<empty>} xdg_current_desktop=${FULL_XDG_CURRENT_DESKTOP:-<empty>} xdg_session_desktop=${FULL_XDG_SESSION_DESKTOP:-<empty>})"
            env_ok=0
        fi
    else
        if [ "$FULL_QUERY_STATE" = "error" ]; then
            assert_fail logind-session "logind query failed: $FULL_QUERY_DETAIL"
        else
            assert_not_run logind-session "${FULL_QUERY_DETAIL:-no active local seat session}"
        fi
        assert_not_run desktop-session "no active GNOME Wayland desktop session"
        env_ok=0
    fi

    install_ran=0
    install_rc=0
    install_ok=0
    if [ "$env_ok" -ne 1 ]; then
        assert_not_run install "installation skipped: runtime preconditions missing"
    else
        case "$ch" in
            arch) arch_run_install ;;
            deb)  deb_run_install ;;
            nix)  nix_run_install ;;
        esac
        install_ran=$INSTALL_RAN
        install_rc=$INSTALL_RC
        install_ok=$INSTALL_OK
        if [ "$install_ran" -eq 1 ]; then
            channel_installed=1
        fi
        if [ "$install_ran" -eq 1 ] && [ "$install_rc" -ne 0 ]; then
            assert_fail install "install entry exited $install_rc: $INSTALL_DETAIL"
            full_evidence "install-state" "$INSTALL_DETAIL"
        elif [ "$install_ran" -eq 1 ] && [ "$install_ok" -ne 1 ]; then
            assert_fail install "install entry exited 0 but installed state is not bound to the candidate: $INSTALL_DETAIL"
            full_evidence "install-state" "$INSTALL_DETAIL"
        elif [ "$install_ran" -eq 1 ]; then
            assert_pass install "$INSTALL_DETAIL"
            full_evidence "install-state" "$INSTALL_EVIDENCE"
        fi
    fi

    if [ "$env_ok" -ne 1 ] || [ "$install_ran" -ne 1 ]; then
        assert_not_run acl "ACL verification skipped: install did not run"
    elif [ "$install_rc" -ne 0 ]; then
        assert_not_run acl "ACL verification skipped: install entry failed"
    elif [ "$install_ok" -ne 1 ]; then
        assert_not_run acl "ACL verification skipped: installed package state unverified"
    elif ! full_active_session; then
        if [ "$FULL_QUERY_STATE" = "error" ]; then
            assert_fail acl "active session query failed after install: $FULL_QUERY_DETAIL"
        else
            assert_not_run acl "ACL verification skipped: no active local seat session after install"
        fi
    else
        gid=$(id -g "$FULL_UID" 2>/dev/null || true)
        device_state=$(ls -ln /dev/uinput 2>&1 || true)
        acl_state=$(command -v getfacl >/dev/null 2>&1 && getfacl -p /dev/uinput 2>&1 || true)
        session_state=$(loginctl show-session "$FULL_SESSION" \
            --property=User --property=Active --property=Remote --property=Seat \
            --property=Type --property=Desktop --property=Leader 2>&1 || true)
        rule_state=
        for rule_candidate in \
            /usr/lib/udev/rules.d/60-agent-shell-uinput.rules \
            /run/current-system/sw/lib/udev/rules.d/60-agent-shell-uinput.rules; do
            if [ -f "$rule_candidate" ]; then
                rule_state="$rule_state$(sha256sum "$rule_candidate" 2>/dev/null || printf '%s' "$rule_candidate")"$'\n'
            fi
        done
        full_evidence "device" "$device_state"
        full_evidence "acl" "$acl_state"
        full_evidence "logind" "$session_state"
        full_evidence "rule" "${rule_state:-no installed uinput rule file found}"
        if [ -n "$gid" ] && command -v setpriv >/dev/null 2>&1 && \
           setpriv --reuid="$FULL_UID" --regid="$gid" --clear-groups sh -c 'exec 3<>/dev/uinput' 2>/dev/null; then
            assert_pass acl "active seat UID $FULL_UID opened /dev/uinput read-write"
        else
            assert_fail acl "active seat UID $FULL_UID cannot open /dev/uinput read-write"
        fi
    fi

    entry_ok=0
    binary=
    if [ "$env_ok" -ne 1 ]; then
        assert_not_run entry "entry verification skipped: no active GNOME Wayland session"
    elif [ "$install_ran" -ne 1 ]; then
        assert_not_run entry "entry verification skipped: install did not run"
    elif [ "$install_rc" -ne 0 ]; then
        assert_not_run entry "entry verification skipped: install entry failed"
    elif [ "$install_ok" -ne 1 ]; then
        assert_not_run entry "entry verification skipped: installed package state unverified"
    else
        binary=$INSTALLED_CLI
        if [ -n "$agent_shell_bin" ]; then
            if [ ! -x "$agent_shell_bin" ]; then
                assert_not_run entry "agent-shell binary $agent_shell_bin not found or not executable"
                binary=
            else
                installed_cli_real=$(readlink -f "$binary" 2>/dev/null || printf '%s' "$binary")
                requested_cli_real=$(readlink -f "$agent_shell_bin" 2>/dev/null || printf '%s' "$agent_shell_bin")
                if [ "$requested_cli_real" != "$installed_cli_real" ]; then
                    assert_fail entry "--agent-shell $agent_shell_bin ($requested_cli_real) is not the installed candidate CLI $binary ($installed_cli_real)"
                    binary=
                fi
            fi
        fi
        if [ -n "$binary" ] && [ ! -x "$binary" ]; then
            assert_not_run entry "installed agent-shell CLI $binary not found or not executable"
            binary=
        fi
        if [ -n "$binary" ]; then
            expected_version=$(grep -m1 '^version[[:space:]]*=' "$repo_root/Cargo.toml" 2>/dev/null | sed 's/.*"\(.*\)".*/\1/' || true)
            want_commit=$(resolve_expected_commit)
            binary_sha=$(sha256sum "$binary" 2>/dev/null | awk '{print $1}' || true)
            version_output=$("$binary" --version 2>&1)
            version_rc=$?
            full_evidence "entry" "binary=$binary"$'\n'"binary_sha256=${binary_sha:-unavailable}"$'\n'"installed_cli=$INSTALLED_CLI"$'\n'"expected_version=$expected_version"$'\n'"expected_commit=$want_commit"$'\n'"version_rc=$version_rc"$'\n'"$version_output"
            if [ "$version_rc" -ne 0 ]; then
                assert_fail entry "agent-shell --version exited $version_rc"
            elif [ -z "$expected_version" ]; then
                assert_fail entry "cannot determine expected version from $repo_root/Cargo.toml"
            elif [ -z "$want_commit" ]; then
                assert_fail entry "no expected commit (pass --expected-commit or run inside a git checkout)"
            else
                version_line=$(printf '%s\n' "$version_output" | head -n1)
                case "$version_line" in
                    "agent-shell "*) version_rest=${version_line#agent-shell } ;;
                    *) version_rest=$version_line ;;
                esac
                got_version=${version_rest%% *}
                version_tail=${version_rest#"$got_version"}
                case "$version_tail" in
                    " ("*")") got_commit=${version_tail# (}; got_commit=${got_commit%")"} ;;
                    *) got_commit= ;;
                esac
                want_short=$(printf '%s' "$want_commit" | cut -c1-7)
                if [ "$got_version" != "$expected_version" ]; then
                    assert_fail entry "agent-shell --version reports version '$got_version', expected '$expected_version'"
                elif [ -z "$got_commit" ] || [ "$got_commit" != "$want_short" ]; then
                    assert_fail entry "agent-shell --version reports commit '${got_commit:-missing}', expected '$want_short'"
                else
                    assert_pass entry "agent-shell --version matches $expected_version ($want_short): $binary"
                    entry_ok=1
                fi
            fi
        fi
    fi

    if [ "$env_ok" -ne 1 ]; then
        assert_not_run click "click verification skipped: no active GNOME Wayland session"
    elif [ "$install_ran" -ne 1 ]; then
        assert_not_run click "click verification skipped: install did not run"
    elif [ "$install_rc" -ne 0 ]; then
        assert_not_run click "click verification skipped: install entry failed"
    elif [ "$install_ok" -ne 1 ]; then
        assert_not_run click "click verification skipped: installed package state unverified"
    elif [ "$entry_ok" -ne 1 ]; then
        assert_not_run click "click verification skipped: real entry not verified"
    elif [ -z "$click_coordinates" ]; then
        assert_not_run click "no --click-coordinates supplied; real entry not executed"
    else
        gid=$(id -g "$FULL_UID" 2>/dev/null || true)
        click_output=$(XDG_RUNTIME_DIR="/run/user/$FULL_UID" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$FULL_UID/bus" \
            setpriv --reuid="$FULL_UID" --regid="$gid" --clear-groups \
            "$binary" input click --at "$click_coordinates" 2>&1)
        click_rc=$?
        full_evidence "click" "$click_output"
        if [ "$click_rc" -eq 0 ]; then
            assert_pass click "input click --at $click_coordinates exited 0"
        else
            assert_fail click "input click --at $click_coordinates exited $click_rc"
        fi
    fi

    if [ -z "$evidence_dir" ]; then
        assert_not_run evidence "no --evidence-dir supplied; raw evidence not retained"
    elif mkdir -p "$evidence_dir" 2>/dev/null && \
         printf '%s\n' "$full_evidence_lines" > "$evidence_dir/$ch-evidence.txt" 2>/dev/null; then
        assert_pass evidence "raw evidence written to $evidence_dir/$ch-evidence.txt"
    else
        assert_fail evidence "failed to write raw evidence under $evidence_dir"
    fi
}

overall_rc=0
overall_failed=0
overall_not_run=0
overall_installed=0
for ch in $channels; do
    reset_channel
    if [ "$mode" = "static" ]; then
        "static_$ch"
        if [ "$channel_failed" -ne 0 ]; then
            verdict=FAIL
            overall_rc=1
        else
            verdict=PASS
        fi
        emit "channel=$ch mode=static scope=static-only installation=NOT_RUN complete=false verdict=$verdict"
    else
        full_channel "$ch"
        if [ "$channel_failed" -ne 0 ]; then
            verdict=FAIL
            overall_failed=1
            overall_rc=1
        elif [ "$channel_not_run" -ne 0 ]; then
            verdict=NOT_RUN
            overall_not_run=1
            overall_rc=1
        else
            verdict=PASS
        fi
        if [ "$channel_installed" -eq 1 ]; then
            installation=RUN
            overall_installed=1
        else
            installation=NOT_RUN
        fi
        if [ "$verdict" = "PASS" ]; then
            complete=true
        else
            complete=false
        fi
        emit "channel=$ch mode=full scope=full-install installation=$installation complete=$complete verdict=$verdict"
    fi
done

if [ "$mode" = "static" ]; then
    if [ "$overall_rc" -eq 0 ]; then
        emit "overall mode=static scope=static-only installation=NOT_RUN complete=false verdict=PASS"
    else
        emit "overall mode=static scope=static-only installation=NOT_RUN complete=false verdict=FAIL"
    fi
else
    if [ "$overall_installed" -eq 1 ]; then
        overall_installation=RUN
    else
        overall_installation=NOT_RUN
    fi
    if [ "$overall_rc" -eq 0 ]; then
        overall_complete=true
        overall_verdict=PASS
    elif [ "$overall_failed" -ne 0 ]; then
        overall_complete=false
        overall_verdict=FAIL
    else
        overall_complete=false
        overall_verdict=NOT_RUN
    fi
    emit "overall mode=full scope=full-install installation=$overall_installation complete=$overall_complete verdict=$overall_verdict"
fi

if [ -n "$report_file" ]; then
    printf '%s' "$report_buffer" > "$report_file"
fi
exit "$overall_rc"
