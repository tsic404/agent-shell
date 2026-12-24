#!/bin/bash
# check.test.sh — 验证打包检查入口的静态/完整模式退出语义与负向输入。
#
# 覆盖 TC-package-01 T 栏：
#   - 合法产物静态模式退出 0，报告 scope=static-only / installation=NOT_RUN /
#     complete=false；
#   - 悬空组引用、缺模块加载配置、缺 ACL 依赖、晚于 seat 授权执行的规则分别
#     作为负向输入，均须非零失败并指出对应断言；
#   - 完整安装模式缺运行条件或未执行安装时报告 NOT_RUN / complete=false 并
#     非零退出，不把静态通过当作完整检查通过。
#
# 用法：bash packaging/check.test.sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CHECK="$SCRIPT_DIR/check.sh"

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

run_static() {
    out_file=$1
    shift
    set +e
    bash "$CHECK" --mode static "$@" >"$out_file" 2>&1
    rc=$?
    set -e
    printf '%s' "$rc"
}

assert_has() {
    if grep -qF -- "$2" "$1"; then
        echo present
    else
        echo missing
    fi
}

# ── 1. 合法产物：静态模式 0，且明确报告不是完整检查 ──
out="$WORK/legal.out"
rc=$(run_static "$out" --channel all)
check "合法产物静态模式 exit 0" "$rc" "0"
check "静态模式报告 scope=static-only" \
    "$(assert_has "$out" 'scope=static-only')" "present"
check "静态模式报告 installation=NOT_RUN" \
    "$(assert_has "$out" 'installation=NOT_RUN')" "present"
check "静态模式报告 complete=false" \
    "$(assert_has "$out" 'complete=false')" "present"
check "合法产物逐渠道 verdict=PASS" \
    "$(grep -c 'channel=.* verdict=PASS' "$out")" "3"
check "合法产物三渠道 rule-installed PASS" \
    "$(grep -c 'assertion=rule-installed result=PASS' "$out")" "3"
check "合法产物 Arch rule-destination PASS 指向完整目标路径" \
    "$(assert_has "$out" 'assertion=rule-destination result=PASS detail=PKGBUILD installs the shared rule to $pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules before 73-seat-late.rules')" "present"
check "合法产物 deb rule-destination PASS 指向完整目标路径" \
    "$(assert_has "$out" 'assertion=rule-destination result=PASS detail=build-deb.sh installs the shared rule to $PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules before 73-seat-late.rules')" "present"
check "合法产物 Nix rule-destination PASS 指向完整目标路径" \
    "$(assert_has "$out" 'assertion=rule-destination result=PASS detail=flake.nix installs the shared rule to $out/lib/udev/rules.d/60-agent-shell-uinput.rules before 73-seat-late.rules')" "present"

# ── 2. 负向输入：在打包目录副本上逐项注入 ──
copy_packaging() {
    rm -rf "$WORK/packaging"
    cp -R "$SCRIPT_DIR" "$WORK/packaging"
}

# 2a. 悬空组引用：规则引用不存在的 uinput 组
copy_packaging
printf '\nKERNEL=="uinput", SUBSYSTEM=="misc", GROUP="uinput"\n' \
    >> "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/dangling.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "悬空组引用非零失败" "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "悬空组引用指出 dangling-group" \
    "$(assert_has "$out" 'assertion=dangling-group result=FAIL')" "present"

# 2b. 缺模块加载配置：Arch/deb 共享 modules-load 配置为空
copy_packaging
: > "$WORK/packaging/modules-load.d/agent-shell-uinput.conf"
out="$WORK/no-module-arch.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "缺模块加载配置（Arch）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "缺模块加载配置指出 module-load" \
    "$(assert_has "$out" 'assertion=module-load result=FAIL')" "present"

out="$WORK/no-module-deb.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "缺模块加载配置（deb）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "缺模块加载配置（deb）指出 module-load" \
    "$(assert_has "$out" 'assertion=module-load result=FAIL')" "present"

copy_packaging
sed -i 's/boot\.kernelModules = \[ "uinput" \];/boot.kernelModules = [ ];/' \
    "$WORK/packaging/nix/flake.nix"
out="$WORK/no-module-nix.out"
rc=$(run_static "$out" --channel nix --packaging-dir "$WORK/packaging")
check "缺模块加载配置（Nix）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "缺模块加载配置（Nix）指出 module-load" \
    "$(assert_has "$out" 'assertion=module-load result=FAIL')" "present"

# 2c. 缺 ACL 依赖：规则去掉 TAG+="uaccess"
copy_packaging
sed -i 's/TAG+="uaccess", //' "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/no-acl-tag.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "缺 uaccess 标签非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "缺 uaccess 标签指出 acl-tag" \
    "$(assert_has "$out" 'assertion=acl-tag result=FAIL')" "present"

# 2c'. 缺 ACL 依赖：包依赖缺 acl / systemd
copy_packaging
sed -i "s/ 'acl'//" "$WORK/packaging/arch/PKGBUILD"
out="$WORK/no-acl-dep.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "包依赖缺 acl 非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "包依赖缺 acl 指出 acl-dependency" \
    "$(assert_has "$out" 'assertion=acl-dependency result=FAIL')" "present"

# 2d. 晚于 seat 授权执行的规则：Arch 规则落 99-，Nix 使用 extraRules
copy_packaging
sed -i 's#usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules#usr/lib/udev/rules.d/99-agent-shell-uinput.rules#' \
    "$WORK/packaging/arch/PKGBUILD"
out="$WORK/late-rule-arch.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "晚于 seat 的规则（Arch）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "晚于 seat 的规则（Arch）指出 rule-destination" \
    "$(assert_has "$out" 'assertion=rule-destination result=FAIL')" "present"

copy_packaging
sed -i 's#services\.udev\.packages = \[#services.udev.extraRules = "";\n          services.udev.packages = [#' \
    "$WORK/packaging/nix/flake.nix"
out="$WORK/late-rule-nix.out"
rc=$(run_static "$out" --channel nix --packaging-dir "$WORK/packaging")
check "使用 udev.extraRules（Nix）非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "使用 udev.extraRules 指出 rule-destination" \
    "$(assert_has "$out" 'assertion=rule-destination result=FAIL')" "present"

# 2e. sysusers/tmpfiles 与 uaccess 机制冲突：交付了 uinput 组定义
copy_packaging
mkdir -p "$WORK/packaging/sysusers.d"
printf 'g uinput -\n' > "$WORK/packaging/sysusers.d/agent-shell-uinput.conf"
out="$WORK/sysusers.out"
rc=$(run_static "$out" --channel all --packaging-dir "$WORK/packaging")
check "交付 uinput sysusers 组定义非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "sysusers 冲突指出 sysusers-tmpfiles" \
    "$(assert_has "$out" 'assertion=sysusers-tmpfiles result=FAIL')" "present"

# 2f. 整行注释掉的规则不算有效规则
copy_packaging
sed -i 's/^KERNEL=/#KERNEL=/' "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/commented-rule.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "整行注释掉授权规则非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "注释规则指出 acl-tag/rule-scope 失败" \
    "$(grep -cE 'assertion=(acl-tag|rule-scope) result=FAIL' "$out")" "2"

# 2g. 范围与 uaccess 标签拆在不同规则行不算有效授权
copy_packaging
printf 'KERNEL=="uinput", SUBSYSTEM=="misc"\nKERNEL=="uinput", TAG+="uaccess"\n' \
    > "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/split-rule.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "范围与标签分离非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "范围与标签分离指出 acl-tag 失败" \
    "$(assert_has "$out" 'assertion=acl-tag result=FAIL')" "present"

# 2g'. 保留合法规则行再追加任意 TAG 写法（=、:=、+=）扩大范围必须失败
for tag_op in '=' ':=' '+='; do
    copy_packaging
    printf 'SUBSYSTEM=="misc", TAG%s"uaccess"\n' "$tag_op" \
        >> "$WORK/packaging/debian/60-agent-shell-uinput.rules"
    out="$WORK/broaden-$tag_op.out"
    rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
    check "保留合法行并追加 TAG${tag_op} 外扩非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "TAG${tag_op} 外扩指出 rule-scope 与 acl-tag 失败" \
        "$(grep -cE 'assertion=(rule-scope|acl-tag) result=FAIL' "$out")" "2"
done

# 2g''. udev 其它合法写法（TAG=/TAG:=）不属于本项目许可格式，静态必须失败
for tag_op in '=' ':='; do
    copy_packaging
    sed -i "s/TAG+=\"uaccess\"/TAG${tag_op}\"uaccess\"/" \
        "$WORK/packaging/debian/60-agent-shell-uinput.rules"
    out="$WORK/tag-op-valid-$tag_op.out"
    rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
    check "非许可格式 TAG${tag_op} 非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "非许可格式 TAG${tag_op} 指出 rule-scope 与 acl-tag" \
        "$(grep -cE 'assertion=(rule-scope|acl-tag) result=FAIL' "$out")" "2"
done

# 2g'''. 赋值项内空白、间接 TAG 与额外规则文件都不得通过
for extra in \
    'SUBSYSTEM=="misc", TAG += "uaccess"' \
    'SUBSYSTEM=="misc", TAG = "uaccess"' \
    'SUBSYSTEM=="misc", TAG := "uaccess"' \
    'SUBSYSTEM=="misc", ENV{TAG}="uaccess"'; do
    copy_packaging
    printf '%s\n' "$extra" >> "$WORK/packaging/debian/60-agent-shell-uinput.rules"
    out="$WORK/whitespace-extra.out"
    rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
    check "追加 '$extra' 非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "追加 '$extra' 指出 rule-scope 与 acl-tag" \
        "$(grep -cE 'assertion=(rule-scope|acl-tag) result=FAIL' "$out")" "2"
done

# 2g''''. 修改静态节点、附加 GROUP=/MODE= 不得通过
copy_packaging
sed -i 's/static_node=uinput/static_node=other/' "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/wrong-static-node.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "修改 static_node 非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "修改 static_node 指出 rule-scope 与 acl-tag" \
    "$(grep -cE 'assertion=(rule-scope|acl-tag) result=FAIL' "$out")" "2"

copy_packaging
sed -i 's/OPTIONS+="static_node=uinput"/OPTIONS+="static_node=uinput", GROUP="uinput"/' \
    "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/extra-group.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "规则附加 GROUP= 非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "规则附加 GROUP= 指出 rule-group 与 rule-scope" \
    "$(grep -cE 'assertion=(rule-group|rule-scope) result=FAIL' "$out")" "2"

copy_packaging
sed -i 's/OPTIONS+="static_node=uinput"/OPTIONS+="static_node=uinput", MODE="0666"/' \
    "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/extra-mode.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "规则附加 MODE= 非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "规则附加 MODE= 指出 rule-mode 与 rule-scope" \
    "$(grep -cE 'assertion=(rule-mode|rule-scope) result=FAIL' "$out")" "2"

copy_packaging
printf 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess"\n' \
    > "$WORK/packaging/debian/99-extra.rules"
out="$WORK/extra-rule-file.out"
rc=$(run_static "$out" --channel all --packaging-dir "$WORK/packaging")
check "额外规则文件非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "额外规则文件指出 rule-delivery" \
    "$(assert_has "$out" 'assertion=rule-delivery result=FAIL')" "present"

copy_packaging
printf '\ninstall -Dm644 packaging/debian/99-extra.rules "$pkgdir/usr/lib/udev/rules.d/99-extra.rules"\n' \
    >> "$WORK/packaging/arch/PKGBUILD"
out="$WORK/extra-rule-dest.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "PKGBUILD 投递第二份规则目标非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "PKGBUILD 投递第二份规则目标指出 rule-destination" \
    "$(assert_has "$out" 'assertion=rule-destination result=FAIL')" "present"

# 规则交付：路径子串排除不得漏掉额外目录项，链接与错目录必须定向失败
copy_packaging
mkdir -p "$WORK/packaging/debian/60-agent-shell-uinput.rules.d"
printf 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess"\n' \
    > "$WORK/packaging/debian/60-agent-shell-uinput.rules.d/extra.rules"
out="$WORK/extra-rule-dir.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "规则目录项路径含共享源子串仍被枚举非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "规则目录项路径含共享源子串指出 rule-delivery 与路径" \
    "$(grep -c 'assertion=rule-delivery result=FAIL.*unexpected extra udev rule path: .*/60-agent-shell-uinput\.rules\.d/extra\.rules' "$out")" "1"

copy_packaging
ln -s "$WORK/packaging/debian/60-agent-shell-uinput.rules" \
    "$WORK/packaging/debian/99-extra.rules"
out="$WORK/extra-rule-symlink.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "指向共享规则的额外链接非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "指向共享规则的额外链接指出 rule-delivery 与链接路径" \
    "$(grep -c 'assertion=rule-delivery result=FAIL.*udev rule symlink not permitted: .*/99-extra\.rules' "$out")" "1"

copy_packaging
ln -s "$WORK/no-such-rule-target" "$WORK/packaging/debian/99-extra.rules"
out="$WORK/extra-rule-dangling.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "悬空规则链接非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "悬空规则链接指出 rule-delivery 与链接路径" \
    "$(grep -c 'assertion=rule-delivery result=FAIL.*udev rule symlink not permitted: .*/99-extra\.rules' "$out")" "1"

copy_packaging
rm -f "$WORK/packaging/debian/60-agent-shell-uinput.rules"
ln -s "$REPO_ROOT/packaging/debian/60-agent-shell-uinput.rules" \
    "$WORK/packaging/debian/60-agent-shell-uinput.rules"
out="$WORK/shared-rule-symlink.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "共享规则本身为链接非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "共享规则本身为链接指出 rule-file 失败" \
    "$(assert_has "$out" 'assertion=rule-file result=FAIL')" "present"

copy_packaging
mv "$WORK/packaging/debian" "$WORK/packaging/debian-real"
ln -s debian-real "$WORK/packaging/debian"
out="$WORK/debian-dir-symlink.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "debian 源目录为链接非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "debian 源目录为链接指出 rule-delivery 失败" \
    "$(assert_has "$out" 'assertion=rule-delivery result=FAIL')" "present"

copy_packaging
mkdir -p "$WORK/linked-rules-dir"
ln -s "$WORK/linked-rules-dir" "$WORK/packaging/linked-rules-dir"
out="$WORK/packaging-dir-symlink.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "包装树内目录链接非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "包装树内目录链接指出 rule-delivery 与链接路径" \
    "$(grep -c 'assertion=rule-delivery result=FAIL.*symlinked directory not permitted in packaging tree: .*/linked-rules-dir' "$out")" "1"

copy_packaging
sed -i 's#\$pkgdir/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules#$pkgdir/usr/local/lib/udev/rules.d/60-agent-shell-uinput.rules#' \
    "$WORK/packaging/arch/PKGBUILD"
out="$WORK/wrong-dest-arch.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "Arch 规则错装目录非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 规则错装目录指出 rule-destination 与实际/期望路径" \
    "$(grep -c 'assertion=rule-destination result=FAIL.*unexpected udev rule destination: got "\$pkgdir/usr/local/lib/udev/rules\.d/60-agent-shell-uinput\.rules", want "\$pkgdir/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"' "$out")" "1"

copy_packaging
sed -i 's#\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules#$PKG1/usr/local/lib/udev/rules.d/60-agent-shell-uinput.rules#' \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/wrong-dest-deb.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check "deb 规则错装目录非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "deb 规则错装目录指出 rule-destination 与实际/期望路径" \
    "$(grep -c 'assertion=rule-destination result=FAIL.*unexpected udev rule destination: got "\$PKG1/usr/local/lib/udev/rules\.d/60-agent-shell-uinput\.rules", want "\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"' "$out")" "1"

copy_packaging
sed -i 's#\$out/lib/udev/rules\.d/60-agent-shell-uinput\.rules#$out/local/lib/udev/rules.d/60-agent-shell-uinput.rules#' \
    "$WORK/packaging/nix/flake.nix"
out="$WORK/wrong-dest-nix.out"
rc=$(run_static "$out" --channel nix --packaging-dir "$WORK/packaging")
check "Nix 规则错装目录非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 规则错装目录指出 rule-destination 与实际/期望路径" \
    "$(grep -c 'assertion=rule-destination result=FAIL.*unexpected udev rule destination: got \$out/local/lib/udev/rules\.d/60-agent-shell-uinput\.rules, want \$out/lib/udev/rules\.d/60-agent-shell-uinput\.rules' "$out")" "1"

check_install_syntax_failure() {
    desc=$1
    out_file=$2
    label=$3
    ch=$4
    rc=$5
    check "$desc 非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "$desc 指出 rule-destination 语法明细" \
        "$(assert_has "$out_file" 'unexpected udev rule install syntax')" "present"
    check "$desc 给出 got/want 完整命令" \
        "$(grep -cE 'unexpected udev rule install syntax: got .+, want .+' "$out_file")" "1"
    check "$desc 指出 rule-installed" \
        "$(assert_has "$out_file" "assertion=rule-installed result=FAIL detail=$label does not install the shared rule with one explicit install -Dm644 statement")" "present"
    check "$desc 保持 rule-file/rule-scope/rule-delivery PASS" \
        "$(grep -cE 'assertion=(rule-file|rule-scope|rule-delivery) result=PASS' "$out_file")" "3"
    check "$desc 渠道裁决 FAIL" \
        "$(assert_has "$out_file" "channel=$ch mode=static scope=static-only installation=NOT_RUN complete=false verdict=FAIL")" "present"
}

# v3 决定性负例：只改 deb 规则源引号，Shell 不再展开 $SCRIPT_DIR，必须拒绝
copy_packaging
sed -i "s#\"\\\$SCRIPT_DIR/60-agent-shell-uinput\\.rules\"#'\\\$SCRIPT_DIR/60-agent-shell-uinput.rules'#" \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-single-quote-src.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb 规则源单引号" "$out" "build-deb.sh" "deb" "$rc"
check "deb 规则源单引号给出原样引号的 got/want" \
    "$(grep -cF "unexpected udev rule install syntax: got install -Dm644 '\$SCRIPT_DIR/60-agent-shell-uinput.rules' \"\$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules\", want install -Dm644 \"\$SCRIPT_DIR/60-agent-shell-uinput.rules\" \"\$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules\"" "$out")" "1"

# v3 保护接受边界：三渠道目标引号形式都必须精确保留
copy_packaging
sed -i "s#\"\\\$pkgdir/usr/lib/udev/rules\\.d/60-agent-shell-uinput\\.rules\"#'\\\$pkgdir/usr/lib/udev/rules.d/60-agent-shell-uinput.rules'#" \
    "$WORK/packaging/arch/PKGBUILD"
out="$WORK/arch-single-quote-target.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Arch 目标单引号" "$out" "PKGBUILD" "arch" "$rc"

copy_packaging
sed -i "s#\"\\\$PKG1/usr/lib/udev/rules\\.d/60-agent-shell-uinput\\.rules\"#'\\\$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules'#" \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-single-quote-target.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb 目标单引号" "$out" "build-deb.sh" "deb" "$rc"

copy_packaging
sed -i "s#\\\$out/lib/udev/rules\\.d/60-agent-shell-uinput\\.rules#'\\\$out/lib/udev/rules.d/60-agent-shell-uinput.rules'#" \
    "$WORK/packaging/nix/flake.nix"
out="$WORK/nix-single-quote-target.out"
rc=$(run_static "$out" --channel nix --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Nix 目标单引号" "$out" "flake.nix" "nix" "$rc"

# v3 接受边界：裸 deb 源、Nix 双引号目标、转义 $、${VAR} 均不得被接受
copy_packaging
sed -i 's#"\$SCRIPT_DIR/60-agent-shell-uinput\.rules"#\$SCRIPT_DIR/60-agent-shell-uinput.rules#' \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-bare-src.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb 裸源路径" "$out" "build-deb.sh" "deb" "$rc"

copy_packaging
sed -i 's#\$out/lib/udev/rules\.d/60-agent-shell-uinput\.rules#"\$out/lib/udev/rules.d/60-agent-shell-uinput.rules"#' \
    "$WORK/packaging/nix/flake.nix"
out="$WORK/nix-quoted-target.out"
rc=$(run_static "$out" --channel nix --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Nix 双引号目标" "$out" "flake.nix" "nix" "$rc"

copy_packaging
sed -i 's#"\$SCRIPT_DIR/60-agent-shell-uinput\.rules"#"\\\$SCRIPT_DIR/60-agent-shell-uinput.rules"#' \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-escaped-dollar.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb 转义美元源路径" "$out" "build-deb.sh" "deb" "$rc"

copy_packaging
sed -i 's#"\$SCRIPT_DIR/60-agent-shell-uinput\.rules"#"\${SCRIPT_DIR}/60-agent-shell-uinput.rules"#' \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-braced-var.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb \${VAR} 源路径" "$out" "build-deb.sh" "deb" "$rc"

# v3 续行边界：尾随空白、未闭合引号、跨注释续行、EOF 悬空续行均不得成为有效投递
copy_packaging
sed -i 's#^\(    install -Dm644 packaging/debian/60-agent-shell-uinput\.rules \)\\$#\1\\   #' \
    "$WORK/packaging/arch/PKGBUILD"
out="$WORK/arch-trailing-space-after-continuation.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Arch 行尾反斜杠带空白" "$out" "PKGBUILD" "arch" "$rc"

copy_packaging
sed -i 's#^    "\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"$#    "$PKG1/usr/lib/udev/rules.d/60-agent-shell-uinput.rules#' \
    "$WORK/packaging/debian/build-deb.sh"
out="$WORK/deb-unclosed-quote.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_install_syntax_failure "deb 未闭合引号" "$out" "build-deb.sh" "deb" "$rc"

copy_packaging
sed -i '/60-agent-shell-uinput\.rules \\$/a\        # comment cannot bridge continuation' \
    "$WORK/packaging/arch/PKGBUILD"
out="$WORK/arch-comment-cross-continuation.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Arch 跨注释续行" "$out" "PKGBUILD" "arch" "$rc"

copy_packaging
printf '\ninstall -Dm644 packaging/debian/60-agent-shell-uinput.rules \\\n' \
    >> "$WORK/packaging/arch/PKGBUILD"
out="$WORK/arch-eof-continuation.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check_install_syntax_failure "Arch EOF 悬空续行" "$out" "PKGBUILD" "arch" "$rc"

check_v4_syntax_failure() {
    desc=$1
    out_file=$2
    label=$3
    ch=$4
    rc=$5
    check "$desc 非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "$desc 指出 rule-installed 精确明细" \
        "$(assert_has "$out_file" "assertion=rule-installed result=FAIL detail=$label does not install the shared rule with one explicit install -Dm644 statement")" "present"
    check "$desc 未把原安装行计为 rule-installed PASS" \
        "$(grep -c 'assertion=rule-installed result=PASS' "$out_file")" "0"
    check "$desc 保持 rule-file/rule-scope/rule-delivery PASS" \
        "$(grep -cE 'assertion=(rule-file|rule-scope|rule-delivery) result=PASS' "$out_file")" "3"
    check "$desc 渠道与总裁决 FAIL" \
        "$(assert_has "$out_file" "channel=$ch mode=static scope=static-only installation=NOT_RUN complete=false verdict=FAIL")/$(assert_has "$out_file" 'overall mode=static scope=static-only installation=NOT_RUN complete=false verdict=FAIL')" "present/present"
}

# v4 ①：仅插入 ": prefix\\"（5c 0a）时整条逻辑行不得被截断成独立 install
copy_packaging
cp "$WORK/packaging/debian/build-deb.sh" "$WORK/deb-v4-prefix.orig"
sed -i '/^install -Dm644 "\$SCRIPT_DIR\/60-agent-shell-uinput\.rules" \\$/i\
: prefix\\' "$WORK/packaging/debian/build-deb.sh"
check "v4 prefix 夹具只插入一行" \
    "$(sed '116d' "$WORK/packaging/debian/build-deb.sh" | cmp -s - "$WORK/deb-v4-prefix.orig" && echo same || echo differ)" "same"
check "v4 prefix 插入行字节为 : prefix\\ LF" \
    "$(sed -n '116p' "$WORK/packaging/debian/build-deb.sh" | od -An -tx1 | tr -d ' \n')" "3a207072656669785c0a"
out="$WORK/v4-prefix.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_v4_syntax_failure "v4 prefix" "$out" "build-deb.sh" "deb" "$rc"
check "v4 prefix 命中 non-word-boundary continuation 与物理行号 116" \
    "$(grep -cF 'unexpected udev rule install syntax: non-word-boundary continuation (line 116): got ' "$out")" "1"
check "v4 prefix 保留合并后完整实际命令与预期命令引号" \
    "$(grep -cE 'non-word-boundary continuation \(line 116\): got : prefixinstall -Dm644 "\$SCRIPT_DIR/60-agent-shell-uinput\.rules"[[:space:]]+"\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules", want install -Dm644 "\$SCRIPT_DIR/60-agent-shell-uinput\.rules" "\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"' "$out")" "1"

# v4 ②：目标闭合引号后的 CR 必须保留并拒绝，不得擦除后通过
copy_packaging
cp "$WORK/packaging/debian/build-deb.sh" "$WORK/deb-v4-cr.orig"
awk '/^    "\$PKG1\/usr\/lib\/udev\/rules\.d\/60-agent-shell-uinput\.rules"$/ { printf "%s\r\n", $0; next } { print }' \
    "$WORK/packaging/debian/build-deb.sh" > "$WORK/deb-v4-cr.tmp"
mv "$WORK/deb-v4-cr.tmp" "$WORK/packaging/debian/build-deb.sh"
check "v4 CR 夹具除 CR 外字节不变" \
    "$(tr -d '\015' < "$WORK/packaging/debian/build-deb.sh" | cmp -s - "$WORK/deb-v4-cr.orig" && echo same || echo differ)" "same"
check "v4 CR 夹具仅在目标行尾新增一个 CR" \
    "$(tr -cd '\015' < "$WORK/packaging/debian/build-deb.sh" | wc -c | tr -d ' ')/$(sed -n '117p' "$WORK/packaging/debian/build-deb.sh" | od -An -tx1 | tr -d ' \n' | tail -c 6)" "1/220d0a"
out="$WORK/v4-cr.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_v4_syntax_failure "v4 CR" "$out" "build-deb.sh" "deb" "$rc"
check "v4 CR 命中 CR byte in rule delivery 与物理行号 117" \
    "$(grep -cF 'unexpected udev rule install syntax: CR byte in rule delivery (line 117): got ' "$out")" "1"
check "v4 CR 诊断显示 <CR> 并保留 got/want 完整命令" \
    "$(grep -cE 'CR byte in rule delivery \(line 117\): got install -Dm644 "\$SCRIPT_DIR/60-agent-shell-uinput\.rules"[[:space:]]+"\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"<CR>, want install -Dm644 "\$SCRIPT_DIR/60-agent-shell-uinput\.rules" "\$PKG1/usr/lib/udev/rules\.d/60-agent-shell-uinput\.rules"' "$out")" "1"

# v4 ② 补充：整份文件 CRLF 不得靠规范化通过
copy_packaging
awk '{ printf "%s\r\n", $0 }' "$WORK/packaging/debian/build-deb.sh" > "$WORK/deb-v4-crlf.tmp"
mv "$WORK/deb-v4-crlf.tmp" "$WORK/packaging/debian/build-deb.sh"
out="$WORK/v4-crlf.out"
rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
check_v4_syntax_failure "v4 CRLF 整文件" "$out" "build-deb.sh" "deb" "$rc"
check "v4 CRLF 整文件命中 CR byte in rule delivery" \
    "$(assert_has "$out" 'unexpected udev rule install syntax: CR byte in rule delivery')" "present"

# 2h. deb 缺在线钩子依赖（kmod / udev）
for dep in kmod udev; do
    copy_packaging
    sed -i "s/, ${dep}//" "$WORK/packaging/debian/build-deb.sh"
    sed -i "s/, ${dep}//" "$WORK/packaging/debian/control"
    out="$WORK/deb-missing-$dep.out"
    rc=$(run_static "$out" --channel deb --packaging-dir "$WORK/packaging")
    check "deb 缺 $dep 依赖非零失败" \
        "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
    check "deb 缺 $dep 指出 acl-dependency" \
        "$(assert_has "$out" 'assertion=acl-dependency result=FAIL')" "present"
done

# 2i. Arch 内层源码未固定到外层 checkout 提交
copy_packaging
sed -i 's/#commit=\$_commit//' "$WORK/packaging/arch/PKGBUILD"
out="$WORK/no-source-pin.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "Arch 未固定内层源码非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 未固定内层源码指出 source-pin" \
    "$(assert_has "$out" 'assertion=source-pin result=FAIL')" "present"

# 2j. Arch 安装入口未传播验权结果
copy_packaging
sed -i 's/; post_install//' "$WORK/packaging/arch/install.sh"
out="$WORK/no-install-entry.out"
rc=$(run_static "$out" --channel arch --packaging-dir "$WORK/packaging")
check "Arch 安装入口缺验权传播非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 安装入口缺验权传播指出 arch-install-entry" \
    "$(assert_has "$out" 'assertion=arch-install-entry result=FAIL')" "present"

# 2k. 版本化发行入口不完整
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$WORK/release.md"
sed -i 's/?dir=packaging\/nix//' "$WORK/release.md"
out="$WORK/release-nix.out"
rc=$(run_static "$out" --channel nix --release-doc "$WORK/release.md")
check "Nix 发行入口缺 packaging/nix 指向非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 发行入口缺目录指向指出 release-entry" \
    "$(assert_has "$out" 'assertion=release-entry result=FAIL')" "present"
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$WORK/release.md"
sed -i 's#packaging/arch/install\.sh#makepkg -si#' "$WORK/release.md"
out="$WORK/release-arch.out"
rc=$(run_static "$out" --channel arch --release-doc "$WORK/release.md")
check "Arch 发行入口未用受支持安装入口非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 发行入口指出 release-entry" \
    "$(assert_has "$out" 'assertion=release-entry result=FAIL')" "present"
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$WORK/release.md"
sed -i 's/dpkg --print-architecture/echo amd64/' "$WORK/release.md"
out="$WORK/release-deb.out"
rc=$(run_static "$out" --channel deb --release-doc "$WORK/release.md")
check "deb 发行入口写死架构非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "deb 发行入口指出 release-entry" \
    "$(assert_has "$out" 'assertion=release-entry result=FAIL')" "present"
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$WORK/release.md"
printf '\n禁用写法：REV=$(git log -1 --format=%%H -- docs/releases/0.1.0.md)\n' \
    >> "$WORK/release.md"
out="$WORK/release-gitlog.out"
rc=$(run_static "$out" --channel arch --release-doc "$WORK/release.md")
check "发行入口用 git log 取文档提交非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "发行入口用 git log 指出 release-entry" \
    "$(assert_has "$out" 'assertion=release-entry result=FAIL')" "present"
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$WORK/release.md"
sed -i 's/RELEASE_REF/RELEASE_VERSION/g' "$WORK/release.md"
out="$WORK/release-no-pin.out"
rc=$(run_static "$out" --channel deb --release-doc "$WORK/release.md")
check "发行入口缺显式发布输入非零失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "发行入口缺显式发布输入指出 release-entry" \
    "$(assert_has "$out" 'assertion=release-entry result=FAIL')" "present"

# ── 3. 完整安装模式：按渠道结构化输入、候选绑定与三态（夹具环境） ──
FULL_BIN="$WORK/full-bin"
mkdir -p "$FULL_BIN"
cat > "$FULL_BIN/id" <<'EOF'
#!/bin/sh
printf 'id %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "${1:-}" = "-u" ]; then
    if [ $# -eq 1 ]; then
        echo "${STUB_EUID:-1000}"
        exit 0
    fi
    case "$2" in
        root) echo 0 ;;
        builder) echo 1002 ;;
        nobody) echo 65534 ;;
        *) echo 1000 ;;
    esac
    exit 0
fi
if [ "${1:-}" = "-g" ]; then
    echo "${STUB_GID:-1000}"
    exit 0
fi
echo "${STUB_EUID:-1000}"
EOF
cat > "$FULL_BIN/sudo" <<'EOF'
#!/bin/sh
printf 'sudo %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
STUB_EUID=0 exec "$@"
EOF
cat > "$FULL_BIN/runuser" <<'EOF'
#!/bin/sh
printf 'runuser %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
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
    *) target_uid=1000 ;;
esac
STUB_EUID="$target_uid" exec "$@"
EOF
cat > "$FULL_BIN/chown" <<'EOF'
#!/bin/sh
printf 'chown %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
exit 0
EOF
for tool in git cargo pkg-config; do
    cat > "$FULL_BIN/$tool" <<'EOF'
#!/bin/sh
printf '%s %s\n' "${0##*/}" "$*" >> "${CALL_LOG:-/dev/null}"
exit 0
EOF
done
cat > "$FULL_BIN/systemctl" <<'EOF'
#!/bin/sh
printf 'systemctl %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
case "$*" in
    *"show-environment"*)
        if [ -n "${STUB_USER_ENV_FILE:-}" ] && [ -f "$STUB_USER_ENV_FILE" ]; then
            cat "$STUB_USER_ENV_FILE"
        fi
        exit 0
        ;;
esac
exit 0
EOF
cat > "$FULL_BIN/modprobe" <<'EOF'
#!/bin/sh
printf 'modprobe %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
exit "${STUB_MODPROBE_RC:-0}"
EOF
cat > "$FULL_BIN/udevadm" <<'EOF'
#!/bin/sh
printf 'udevadm %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "$1" = "info" ]; then
    echo "ID_SEAT=seat0"
fi
exit 0
EOF
cat > "$FULL_BIN/loginctl" <<'EOF'
#!/bin/sh
printf 'loginctl %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "$1" = "show-seat" ]; then
    if [ "${STUB_SHOW_SEAT_RC:-0}" -ne 0 ]; then
        echo "seat query failed" >&2
        exit "$STUB_SHOW_SEAT_RC"
    fi
    if [ "${STUB_SEAT_SESSION+set}" = "set" ]; then
        printf 'ActiveSession=%s\n' "$STUB_SEAT_SESSION"
    else
        echo "ActiveSession=c1"
    fi
    exit 0
fi
if [ "$1" = "show-session" ]; then
    if [ "${STUB_SHOW_SESSION_RC:-0}" -ne 0 ]; then
        echo "session query failed" >&2
        exit "$STUB_SHOW_SESSION_RC"
    fi
    case "$*" in *--property=User*)
        [ "${STUB_OMIT_USER:-0}" = "1" ] || echo "User=${STUB_SESSION_UID:-1000}" ;;
    esac
    case "$*" in *--property=Active*) echo "Active=${STUB_ACTIVE:-yes}" ;; esac
    case "$*" in *--property=Remote*) echo "Remote=${STUB_REMOTE:-no}" ;; esac
    case "$*" in *--property=Seat*) echo "Seat=${STUB_SESSION_SEAT:-seat0}" ;; esac
    case "$*" in *--property=Type*) echo "Type=${STUB_TYPE:-wayland}" ;; esac
    case "$*" in *--property=Desktop*) echo "Desktop=${STUB_DESKTOP-GNOME}" ;; esac
    case "$*" in *--property=Leader*) echo "Leader=${STUB_LEADER:-}" ;; esac
    exit 0
fi
exit 0
EOF
cat > "$FULL_BIN/modinfo" <<'EOF'
#!/bin/sh
exit 0
EOF
cat > "$FULL_BIN/getfacl" <<'EOF'
#!/bin/sh
echo "user::rw-"
echo "user:1000:rw-"
EOF
cat > "$FULL_BIN/setpriv" <<'EOF'
#!/bin/sh
printf 'setpriv %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
case "$*" in
    *"exec 3<>"*)
        count=0
        if [ -f "${SETPRIV_COUNT_FILE:?}" ]; then
            count=$(cat "$SETPRIV_COUNT_FILE")
        fi
        count=$((count + 1))
        printf '%s\n' "$count" > "$SETPRIV_COUNT_FILE"
        if [ -n "${STUB_ACL_DENY_AT:-}" ] && [ "$count" -eq "$STUB_ACL_DENY_AT" ]; then
            exit 1
        fi
        exit 0
        ;;
esac
while [ $# -gt 0 ]; do
    case "$1" in
        --reuid=*|--regid=*|--clear-groups) shift ;;
        *) break ;;
    esac
done
exec "$@"
EOF
cat > "$FULL_BIN/bsdtar" <<'EOF'
#!/bin/sh
exec tar "$@"
EOF
cat > "$FULL_BIN/makepkg" <<'EOF'
#!/bin/sh
printf 'makepkg euid=%s pkgdest=%s home=%s\n' \
    "${STUB_EUID:-1000}" "${PKGDEST:-}" "${HOME:-unset}" >> "${CALL_LOG:-/dev/null}"
if [ "${STUB_EUID:-1000}" -eq 0 ]; then
    echo "ERROR: Running makepkg as root is not allowed" >&2
    exit 1
fi
if [ "${STUB_MAKEPKG_RC:-0}" -ne 0 ]; then
    exit "$STUB_MAKEPKG_RC"
fi
dest="${PKGDEST:-$PWD}"
stage=$(mktemp -d)
mkdir -p "$stage/usr/bin" "$stage/usr/lib/udev/rules.d"
if [ "${STUB_MAKEPKG_SYMLINK_CLI:-0}" = "1" ]; then
    printf '#!/bin/sh\n' > "$stage/usr/bin/agent-shell-real"
    chmod 755 "$stage/usr/bin/agent-shell-real"
    ln -s agent-shell-real "$stage/usr/bin/agent-shell"
else
    cp "${CANDIDATE_CLI_SRC:?}" "$stage/usr/bin/agent-shell"
    chmod 755 "$stage/usr/bin/agent-shell"
fi
cp "${CANDIDATE_RULE_SRC:?}" "$stage/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
tar -cf "$dest/agent-shell-0.1.0-1-x86_64.pkg.tar.zst" -C "$stage" usr
rm -rf "$stage"
exit 0
EOF
cat > "$FULL_BIN/pacman" <<'EOF'
#!/bin/sh
printf 'pacman euid=%s args=%s\n' "${STUB_EUID:-1000}" "$*" >> "${CALL_LOG:-/dev/null}"
q=$1
shift || true
case "$q" in
    -Qp)
        echo "${STUB_CANDIDATE_PKG:-agent-shell 0.1.0-1}"
        exit 0
        ;;
    -Qplq)
        if [ "${1:-}" != "--" ] || [ $# -ne 2 ] || [ ! -f "${2:-}" ]; then
            echo "unexpected pacman -Qplq args: $*" >&2
            exit 2
        fi
        echo "/usr/"
        echo "/usr/bin/"
        if [ "${STUB_CANDIDATE_MISSING:-}" = "cli" ]; then
            echo "/usr/bin/agent-shell.bak"
        else
            echo "/usr/bin/agent-shell"
        fi
        echo "/usr/lib/"
        echo "/usr/lib/udev/"
        echo "/usr/lib/udev/rules.d/"
        if [ "${STUB_CANDIDATE_MISSING:-}" = "rule" ]; then
            echo "/usr/lib/udev/rules.d/60-agent-shell-uinput.rules.d/"
        else
            echo "/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
        fi
        exit 0
        ;;
    -Q)
        if [ "${STUB_PACMAN_NOT_INSTALLED:-0}" = "1" ]; then
            echo "error: package 'agent-shell' was not found" >&2
            exit 1
        fi
        echo "${STUB_INSTALLED_PKG:-agent-shell 0.1.0-1}"
        exit 0
        ;;
    -Qlq)
        if [ "${1:-}" != "--" ] || [ $# -ne 2 ] || [ "${2:-}" != "agent-shell" ]; then
            echo "unexpected pacman -Qlq args: $*" >&2
            exit 2
        fi
        echo "/usr/"
        echo "/usr/bin/"
        if [ "${STUB_INSTALLED_MISSING:-}" = "cli" ]; then
            echo "/usr/bin/agent-shell.old"
        else
            echo "/usr/bin/agent-shell"
        fi
        echo "/usr/lib/"
        echo "/usr/lib/udev/"
        echo "/usr/lib/udev/rules.d/"
        if [ "${STUB_INSTALLED_MISSING:-}" = "rule" ]; then
            echo "/usr/lib/udev/rules.d/60-agent-shell-uinput.rules.d/"
        else
            echo "/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
        fi
        exit 0
        ;;
    -U)
        if [ "${STUB_PACMAN_RC:-0}" -ne 0 ]; then
            exit "$STUB_PACMAN_RC"
        fi
        if [ "${STUB_PACMAN_NO_UPDATE:-0}" = "1" ]; then
            exit 0
        fi
        for arg in "$@"; do
            case "$arg" in
                *.pkg.tar.*)
                    tar -xf "$arg" -C "${STUB_INSTALL_ROOT:?}" || exit 1
                    ;;
            esac
        done
        exit 0
        ;;
    *)
        echo "unexpected pacman args: $q $*" >&2
        exit 2
        ;;
esac
EOF
cat > "$FULL_BIN/apt-get" <<'EOF'
#!/bin/sh
printf 'apt-get %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "${1:-}" != "install" ] || [ "${2:-}" != "--reinstall" ] || [ "${3:-}" != "-y" ]; then
    echo "unexpected apt-get argv: $*" >&2
    exit 2
fi
deb=${4:-}
case "$deb" in
    /*.deb) ;;
    *) echo "apt-get expected an absolute .deb path, got: $deb" >&2; exit 2 ;;
esac
[ -f "$deb" ] || { echo "apt-get missing deb: $deb" >&2; exit 1; }
printf '%s\n' "$deb" > "${APT_DEB_PATH_LOG:?}"
sha_before=$(sha256sum "$deb" | awk '{print $1}')
printf '%s\n' "$sha_before" > "${APT_DEB_SHA_LOG:?}"
if [ "${STUB_APT_MUTATE:-0}" = "1" ]; then
    printf '\nmutated-during-install\n' >> "$deb"
    exit 0
fi
if [ "${STUB_APT_RC:-0}" -ne 0 ]; then
    exit "$STUB_APT_RC"
fi
if [ "${STUB_APT_NO_UPDATE:-0}" = "1" ]; then
    exit 0
fi
"${REAL_DPKG_DEB:?}" -x "$deb" "${STUB_INSTALL_ROOT:?}"
exit $?
EOF
cat > "$FULL_BIN/dpkg-query" <<'EOF'
#!/bin/sh
printf 'dpkg-query %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
echo "${STUB_DPKG_STATUS:-install ok installed 0.1.0}"
exit 0
EOF
cat > "$FULL_BIN/dpkg" <<'EOF'
#!/bin/sh
printf 'dpkg %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "$1" = "-L" ]; then
    echo "/usr/bin/agent-shell"
    echo "/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
fi
exit 0
EOF
cat > "$FULL_BIN/nix" <<'EOF'
#!/bin/sh
printf 'nix %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
attr=
for arg in "$@"; do
    case "$arg" in
        *nixosConfigurations.*) attr=$arg ;;
    esac
done
case "$attr" in
    *config.system.build.toplevel*)
        printf '%s\n' "${STUB_NIX_TOPLEVEL:?}"
        exit 0
        ;;
    *config.environment.systemPackages*)
        printf '%s\n' "${STUB_NIX_PKG:?}"
        exit 0
        ;;
esac
echo "error: unexpected nix eval attribute: $attr" >&2
exit 1
EOF
cat > "$FULL_BIN/nixos-rebuild" <<'EOF'
#!/bin/sh
printf 'nixos-rebuild %s\n' "$*" >> "${CALL_LOG:-/dev/null}"
if [ "${1:-}" != "switch" ]; then
    echo "error: fixed entry must use nixos-rebuild switch, got $1" >&2
    exit 1
fi
if [ "${STUB_NIX_NO_UPDATE:-0}" = "1" ]; then
    rm -f "${STUB_NIX_CURRENT_SYSTEM:?}"
    ln -s "${STUB_NIX_OLD_SYSTEM:?}" "${STUB_NIX_CURRENT_SYSTEM:?}"
    exit 0
fi
target="${STUB_NIX_TOPLEVEL:?}"
rm -f "${STUB_NIX_CURRENT_SYSTEM:?}"
ln -s "$target" "${STUB_NIX_CURRENT_SYSTEM:?}"
mkdir -p "$target/sw/bin" "$target/sw/lib/udev/rules.d"
if [ "${STUB_NIX_BAD_CLI:-0}" = "1" ]; then
    ln -sf "${STUB_EXTERNAL_CLI:?}" "$target/sw/bin/agent-shell"
else
    ln -sf "${STUB_NIX_PKG:?}/bin/agent-shell" "$target/sw/bin/agent-shell"
fi
if [ "${STUB_NIX_BAD_RULE:-0}" = "1" ]; then
    ln -sf "${STUB_EXTERNAL_RULE:?}" "$target/sw/lib/udev/rules.d/60-agent-shell-uinput.rules"
else
    ln -sf "${STUB_NIX_PKG:?}/lib/udev/rules.d/60-agent-shell-uinput.rules" \
        "$target/sw/lib/udev/rules.d/60-agent-shell-uinput.rules"
fi
exit 0
EOF
chmod +x "$FULL_BIN/"*

CANDIDATE_CLI_SRC="$WORK/candidate-cli.sh"
cat > "$CANDIDATE_CLI_SRC" <<'EOF'
#!/bin/sh
case "$1" in
    --version)
        echo "${STUB_VERSION:-0.1.0 (abcdef0)}"
        exit "${STUB_VERSION_RC:-0}"
        ;;
    input)
        echo "click $*"
        exit "${STUB_CLICK_RC:-0}"
        ;;
esac
exit 0
EOF
chmod +x "$CANDIDATE_CLI_SRC"
CANDIDATE_RULE_SRC="$REPO_ROOT/packaging/debian/60-agent-shell-uinput.rules"
export CANDIDATE_CLI_SRC CANDIDATE_RULE_SRC

FULL_ROOT="$WORK/full-root"
INSTALLED_CLI="$FULL_ROOT/usr/bin/agent-shell"
INSTALLED_RULE="$FULL_ROOT/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
DEB_PRIMARY="$WORK/agent-shell_0.1.0_amd64.deb"
DEB_ALT="$WORK/agent-shell_0.1.0_amd64-alt.deb"
REAL_DPKG_DEB=$(command -v dpkg-deb)
NIX_PKG="$WORK/nix-pkg"
NIX_SYSTEM_CAND="$WORK/nix-system-cand"
NIX_SYSTEM_OLD="$WORK/nix-system-old"
CURRENT_SYSTEM="$WORK/current-system"
EXTERNAL_CLI="$WORK/external-agent-shell"
EXTERNAL_MARKER="$WORK/external-cli-ran"
EXTERNAL_RULE="$WORK/external-rule.rules"

cat > "$EXTERNAL_CLI" <<'EOF'
#!/bin/sh
touch "${EXTERNAL_MARKER:?}"
case "$1" in
    --version) echo "0.1.0 (abcdef0)" ;;
    input) echo "external $*" ;;
esac
exit 0
EOF
chmod +x "$EXTERNAL_CLI"

build_test_deb() {
    deb_out=$1
    postinst_line=$2
    deb_root=$(mktemp -d)
    mkdir -p "$deb_root/DEBIAN" "$deb_root/usr/bin" "$deb_root/usr/lib/udev/rules.d"
    cp "$CANDIDATE_CLI_SRC" "$deb_root/usr/bin/agent-shell"
    chmod 755 "$deb_root/usr/bin/agent-shell"
    cp "$CANDIDATE_RULE_SRC" "$deb_root/usr/lib/udev/rules.d/60-agent-shell-uinput.rules"
    cat > "$deb_root/DEBIAN/control" <<'EOF'
Package: agent-shell
Version: 0.1.0
Architecture: amd64
Maintainer: Agent Shell <agent-shell@example.com>
Description: Agent Shell test candidate
EOF
    cat > "$deb_root/DEBIAN/postinst" <<EOF
#!/bin/sh
$postinst_line
EOF
    chmod 755 "$deb_root/DEBIAN/postinst"
    "$REAL_DPKG_DEB" --build --root-owner-group "$deb_root" "$deb_out" >/dev/null
    rm -rf "$deb_root"
}
build_test_deb "$DEB_PRIMARY" 'echo primary-postinst'
build_test_deb "$DEB_ALT" 'echo alternate-postinst'
DEB_PRIMARY_SHA=$(sha256sum "$DEB_PRIMARY" | awk '{print $1}')
DEB_ALT_SHA=$(sha256sum "$DEB_ALT" | awk '{print $1}')

FULL_REPO="$WORK/full-repo"
rm -rf "$FULL_REPO"
mkdir -p "$FULL_REPO/docs/releases" "$WORK/systemd"
cp -R "$SCRIPT_DIR" "$FULL_REPO/packaging"
cp "$REPO_ROOT/Cargo.toml" "$FULL_REPO/Cargo.toml"
cp "$REPO_ROOT/docs/releases/0.1.0.md" "$FULL_REPO/docs/releases/0.1.0.md"
sed -e "s#/run/systemd/system#$WORK/systemd#g" \
    -e "s#/dev/uinput#$WORK/uinput#g" \
    "$SCRIPT_DIR/arch/agent-shell.install" > "$FULL_REPO/packaging/arch/agent-shell.install"
: > "$WORK/uinput"
CHECK_FULL="$FULL_REPO/packaging/check-full.sh"
sed -e "s#/run/systemd/system#$WORK/systemd#g" \
    -e "s#/dev/uinput#$WORK/uinput#g" \
    -e "s#^arch_cli_disk=.*#arch_cli_disk=$INSTALLED_CLI#" \
    -e "s#^deb_cli_disk=.*#deb_cli_disk=$INSTALLED_CLI#" \
    -e "s#^arch_rule_disk=.*#arch_rule_disk=$INSTALLED_RULE#" \
    -e "s#^deb_rule_disk=.*#deb_rule_disk=$INSTALLED_RULE#" \
    -e "s#^full_proc_root=.*#full_proc_root=$WORK/full-proc#" \
    -e "s#^full_runtime_root=.*#full_runtime_root=$WORK/full-runtime#" \
    -e "s#/run/current-system#$CURRENT_SYSTEM#g" \
    "$SCRIPT_DIR/check.sh" > "$CHECK_FULL"
chmod +x "$CHECK_FULL"

FULL_PROC="$WORK/full-proc"
FULL_RUNTIME="$WORK/full-runtime"

reset_full_fixture() {
    rm -rf "$FULL_ROOT" "$NIX_PKG" "$NIX_SYSTEM_CAND" "$NIX_SYSTEM_OLD" "$CURRENT_SYSTEM" "$EXTERNAL_MARKER" \
        "$FULL_PROC" "$FULL_RUNTIME"
    mkdir -p "$FULL_ROOT/usr/bin" "$FULL_ROOT/usr/lib/udev/rules.d" \
        "$NIX_PKG/bin" "$NIX_PKG/lib/udev/rules.d" "$NIX_SYSTEM_CAND" "$NIX_SYSTEM_OLD" \
        "$FULL_PROC" "$FULL_RUNTIME"
    cp "$CANDIDATE_CLI_SRC" "$NIX_PKG/bin/agent-shell"
    chmod 755 "$NIX_PKG/bin/agent-shell"
    cp "$CANDIDATE_RULE_SRC" "$NIX_PKG/lib/udev/rules.d/60-agent-shell-uinput.rules"
    cp "$CANDIDATE_RULE_SRC" "$EXTERNAL_RULE"
}

write_proc_environ() {
    proc_dir=$FULL_PROC/$1
    shift
    mkdir -p "$proc_dir"
    : > "$proc_dir/environ"
    for entry in "$@"; do
        printf '%s\0' "$entry" >> "$proc_dir/environ"
    done
}

reset_full_env() {
    unset STUB_SHOW_SEAT_RC STUB_SHOW_SESSION_RC STUB_OMIT_USER STUB_SEAT_SESSION
    unset STUB_ACL_DENY STUB_ACL_DENY_AT STUB_CLICK_RC STUB_VERSION_RC STUB_MAKEPKG_RC STUB_MAKEPKG_SYMLINK_CLI STUB_PACMAN_RC
    unset STUB_PACMAN_NOT_INSTALLED STUB_PACMAN_NO_UPDATE STUB_INSTALLED_PKG STUB_CANDIDATE_PKG
    unset STUB_CANDIDATE_MISSING STUB_INSTALLED_MISSING
    unset STUB_APT_RC STUB_APT_NO_UPDATE STUB_APT_MUTATE STUB_DPKG_STATUS
    unset STUB_NIX_NO_UPDATE STUB_NIX_BAD_CLI STUB_NIX_BAD_RULE STUB_MODPROBE_RC
    unset STUB_EXPECTED_COMMIT
    export STUB_VERSION="0.1.0 (abcdef0)"
    export STUB_SESSION_UID=1000 STUB_ACTIVE=yes STUB_REMOTE=no STUB_SESSION_SEAT=seat0
    export STUB_TYPE=wayland STUB_DESKTOP=GNOME
    export STUB_EUID=1000 STUB_GID=1000
    export CALL_LOG="$WORK/full-calls.log"
    : > "$CALL_LOG"
    export STUB_INSTALL_ROOT="$FULL_ROOT"
    export REAL_DPKG_DEB
    export APT_DEB_PATH_LOG="$WORK/apt-deb-path"
    export APT_DEB_SHA_LOG="$WORK/apt-deb-sha"
    : > "$APT_DEB_PATH_LOG"
    : > "$APT_DEB_SHA_LOG"
    export STUB_NIX_TOPLEVEL="$NIX_SYSTEM_CAND"
    export STUB_NIX_PKG="$NIX_PKG"
    export STUB_NIX_OLD_SYSTEM="$NIX_SYSTEM_OLD"
    export STUB_NIX_CURRENT_SYSTEM="$CURRENT_SYSTEM"
    export STUB_EXTERNAL_CLI="$EXTERNAL_CLI"
    export STUB_EXTERNAL_RULE="$EXTERNAL_RULE"
    export EXTERNAL_MARKER="$EXTERNAL_MARKER"
    export SETPRIV_COUNT_FILE="$WORK/setpriv-count"
    : > "$SETPRIV_COUNT_FILE"
    export AGENT_SHELL_SOURCE_COMMIT="abcdef0123456789abcdef0123456789abcdef01"
}

run_full() {
    out_file=$1
    shift
    set +e
    PATH="$FULL_BIN:$PATH" bash "$CHECK_FULL" --mode full \
        --expected-commit "${STUB_EXPECTED_COMMIT:-abcdef0}" "$@" \
        > "$out_file" 2>&1
    rc=$?
    set -e
    printf '%s' "$rc"
}

reset_full_fixture
reset_full_env
EVID="$WORK/ev-pass"
out="$WORK/full-pass.out"
rc=$(run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$EVID")
check "Arch 完整模式全通过退出 0" "$rc" "0"
check "Arch 完整模式全通过报告 complete=true" \
    "$(assert_has "$out" 'complete=true')" "present"
check "Arch 完整模式全通过报告 installation=RUN 与 PASS" \
    "$(assert_has "$out" 'installation=RUN complete=true verdict=PASS')" "present"
check "Arch 完整模式报告 install PASS" \
    "$(assert_has "$out" 'assertion=install result=PASS')" "present"
check "Arch 完整模式调用真实 install.sh 构建候选归档" \
    "$(grep -c '^makepkg euid=1000' "$CALL_LOG")/$(grep -c 'pacman euid=0 args=-U --noconfirm' "$CALL_LOG")" "1/1"
check "Arch 完整模式核对已安装包与规则" \
    "$(grep -c 'pacman euid=1000 args=-Q agent-shell' "$CALL_LOG")/$(grep -c 'pacman euid=1000 args=-Qlq -- agent-shell' "$CALL_LOG")/$(grep -c 'pacman euid=1000 args=-Qplq -- ' "$CALL_LOG")" "1/1/1"
check "Arch 完整模式留存候选摘要与入口证据" \
    "$(grep -c 'candidate_archive=' "$EVID/arch-evidence.txt")/$(grep -c 'candidate_sha256=' "$EVID/arch-evidence.txt")/$(grep -c 'version_rc=0' "$EVID/arch-evidence.txt")/$(grep -c 'click input click --at 150,150' "$EVID/arch-evidence.txt")" "1/1/1/1"

reset_full_fixture
reset_full_env
out="$WORK/full-pass-matching-cli.out"
rc=$(run_full "$out" --channel arch --agent-shell "$INSTALLED_CLI" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-pass-matching")
check "Arch 完整模式 --agent-shell 与已安装 CLI 同路径时通过" "$rc" "0"

reset_full_fixture
reset_full_env
out="$WORK/full-missing-entry.out"
mv "$FULL_REPO/packaging/arch/install.sh" "$WORK/install.sh.bak"
rc=$(run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-missing-entry")
mv "$WORK/install.sh.bak" "$FULL_REPO/packaging/arch/install.sh"
check "Arch 缺受支持安装入口非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 缺受支持安装入口报告 install NOT_RUN" \
    "$(assert_has "$out" 'assertion=install result=NOT_RUN')" "present"
check "Arch 缺受支持安装入口 installation=NOT_RUN complete=false" \
    "$(assert_has "$out" 'installation=NOT_RUN complete=false')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-install-fail.out"
rc=$(STUB_PACMAN_RC=7 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-install-fail")
check "Arch 安装失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Arch 安装失败报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "Arch 安装失败仍报告 installation=RUN" \
    "$(assert_has "$out" 'channel=arch mode=full scope=full-install installation=RUN complete=false verdict=FAIL')" "present"
check "Arch 安装失败不把未执行入口记成通过" \
    "$(assert_has "$out" 'assertion=entry result=NOT_RUN')" "present"

# 旧包仍在：安装命令 0 退出但未用候选更新（同版号）→ 安装摘要绑定失败
reset_full_fixture
reset_full_env
printf 'old-binary-content\n' > "$INSTALLED_CLI"
printf 'KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="uinput"\n' > "$INSTALLED_RULE"
out="$WORK/full-old-pkg.out"
rc=$(STUB_PACMAN_NO_UPDATE=1 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-old-pkg")
check "旧包仍在（安装 0 退出未更新）非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "旧包仍在报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "旧包仍在指出候选摘要与安装文件不符" \
    "$(grep -c 'does not match candidate archive member' "$out")" "1"
check "旧包仍在摘要比较处失败而非列表格式" \
    "$(grep -c 'installed CLI digest .* does not match candidate archive member' "$out")/$(grep -c 'pacman -Qplq failed\|does not own\|does not contain' "$out")" "1/0"
check "旧包仍在 installation=RUN complete=false" \
    "$(assert_has "$out" 'installation=RUN complete=false verdict=FAIL')" "present"

# 候选归档缺精确成员：同名前缀与尾斜杠目录不能补足
reset_full_fixture
reset_full_env
out="$WORK/full-candidate-missing-cli.out"
rc=$(STUB_CANDIDATE_MISSING=cli run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-candidate-missing-cli")
check "候选归档缺 CLI 精确成员非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "候选归档缺 CLI 精确成员指向安装断言" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "候选归档缺 CLI 精确成员指出绝对路径" \
    "$(assert_has "$out" 'candidate archive does not contain /usr/bin/agent-shell')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-candidate-missing-rule.out"
rc=$(STUB_CANDIDATE_MISSING=rule run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-candidate-missing-rule")
check "候选归档缺规则精确成员非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "候选归档缺规则精确成员指出绝对路径" \
    "$(assert_has "$out" 'candidate archive does not contain /usr/lib/udev/rules.d/60-agent-shell-uinput.rules')" "present"

# 候选归档解出的 CLI 为符号链接 → 拒绝非普通文件
reset_full_fixture
reset_full_env
out="$WORK/full-candidate-symlink-cli.out"
rc=$(STUB_MAKEPKG_SYMLINK_CLI=1 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-candidate-symlink-cli")
check "候选归档解出 CLI 为符号链接非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "候选归档解出 CLI 为符号链接报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "候选归档解出 CLI 为符号链接指出非普通文件" \
    "$(assert_has "$out" 'candidate archive members are missing or not regular non-symlink files')" "present"

# 实装清单缺精确成员（仅有同名前缀与目录项）→ 归属核对失败
reset_full_fixture
reset_full_env
out="$WORK/full-installed-missing-rule.out"
rc=$(STUB_INSTALLED_MISSING=rule run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-installed-missing-rule")
check "实装缺规则精确成员非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "实装缺规则精确成员指向归属断言" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "实装缺规则精确成员指出绝对路径" \
    "$(assert_has "$out" 'installed agent-shell does not own /usr/lib/udev/rules.d/60-agent-shell-uinput.rules')" "present"

# 磁盘上的已安装 CLI 是符号链接 → 拒绝非普通文件
reset_full_fixture
reset_full_env
rm -f "$INSTALLED_CLI"
ln -s "$CANDIDATE_CLI_SRC" "$INSTALLED_CLI"
out="$WORK/full-installed-symlink.out"
rc=$(STUB_PACMAN_NO_UPDATE=1 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-installed-symlink")
check "已安装 CLI 为符号链接非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "已安装 CLI 为符号链接报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"

# 旧版本仍装在系统上（版本不一致）→ 安装身份绑定失败
reset_full_fixture
reset_full_env
printf 'old-binary-content\n' > "$INSTALLED_CLI"
printf 'old-rule-content\n' > "$INSTALLED_RULE"
out="$WORK/full-old-version.out"
rc=$(STUB_PACMAN_NO_UPDATE=1 STUB_INSTALLED_PKG="agent-shell 0.0.9-1" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-old-version")
check "旧版本仍在非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "旧版本仍在报告 install FAIL 且指出版本不符" \
    "$(grep -c 'assertion=install result=FAIL.*does not match candidate archive' "$out")" "1"

# 已装正确包但 --agent-shell 指向外部 CLI → entry FAIL，且外部 CLI 未被执行
reset_full_fixture
reset_full_env
out="$WORK/full-external-cli.out"
rc=$(run_full "$out" --channel arch --agent-shell "$EXTERNAL_CLI" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-external-cli")
check "已装正确包但 CLI 指向外部非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "已装正确包但 CLI 指向外部报告 entry FAIL" \
    "$(assert_has "$out" 'assertion=entry result=FAIL')" "present"
check "已装正确包但 CLI 指向外部时不执行外部 CLI" \
    "$([ -e "$EXTERNAL_MARKER" ] && echo ran || echo not-run)" "not-run"
check "外部 CLI 反例不报告完整通过" \
    "$(grep -c 'complete=true' "$out")" "0"

# 渠道错配：arch 不接受 --deb-archive，且不执行 apt
reset_full_fixture
reset_full_env
out="$WORK/full-channel-mismatch.out"
rc=$(run_full "$out" --channel arch --deb-archive "$DEB_PRIMARY" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-channel-mismatch")
check "渠道错配非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "渠道错配报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "渠道错配不执行 apt" \
    "$(grep -c 'apt-get' "$CALL_LOG")" "0"

# 旧 --install-command 任意 Shell 文本入口不再被接受
reset_full_fixture
reset_full_env
set +e
PATH="$FULL_BIN:$PATH" bash "$CHECK_FULL" --mode full --channel arch \
    --install-command 'true' --expected-commit abcdef0 \
    > "$WORK/full-install-command.out" 2>&1
rc=$?
set -e
check "完整模式拒绝已移除的 --install-command（exit 2）" "$rc" "2"

# deb：结构化候选归档 + apt 同版重装
reset_full_fixture
reset_full_env
out="$WORK/full-deb-pass.out"
rc=$(run_full "$out" --channel deb --deb-archive "$DEB_PRIMARY" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-deb-pass")
check "deb 完整模式同版重装通过" "$rc" "0"
check "deb 完整模式报告 complete=true" \
    "$(assert_has "$out" 'complete=true')" "present"
check "deb 完整模式调用 apt-get --reinstall 并核对 dpkg 状态" \
    "$(grep -c '^apt-get install --reinstall -y ' "$CALL_LOG")/$(grep -c '^dpkg-query ' "$CALL_LOG")" "1/1"
check "deb 完整模式报告 install PASS" \
    "$(assert_has "$out" 'assertion=install result=PASS')" "present"
check "deb 完整模式 apt 收到独立暂存路径的同一候选归档" \
    "$( [ "$(cat "$APT_DEB_PATH_LOG")" != "$DEB_PRIMARY" ] && [ -f "$(cat "$APT_DEB_PATH_LOG")" ] && echo staged || echo direct )" "staged"
check "deb 完整模式 apt 实算摘要等于证据 candidate_deb_sha256" \
    "$( [ "$(cat "$APT_DEB_SHA_LOG")" = "$DEB_PRIMARY_SHA" ] && grep -qF "candidate_deb_sha256=$DEB_PRIMARY_SHA" "$WORK/ev-deb-pass/deb-evidence.txt" && echo match || echo mismatch )" "match"
check "deb 完整模式证据 candidate_deb 规范化原输入与 install_path 暂存路径" \
    "$( grep -qF "candidate_deb=$DEB_PRIMARY" "$WORK/ev-deb-pass/deb-evidence.txt" && grep -qF "candidate_deb_install_path=$(cat "$APT_DEB_PATH_LOG")" "$WORK/ev-deb-pass/deb-evidence.txt" && echo match || echo mismatch )" "match"

reset_full_fixture
reset_full_env
out="$WORK/full-deb-alt.out"
rc=$(run_full "$out" --channel deb --deb-archive "$DEB_ALT" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-deb-alt")
check "deb 仅 postinst 不同的第二归档同样通过" "$rc" "0"
check "两个归档整体摘要不同而成员摘要相同" \
    "$( [ "$DEB_PRIMARY_SHA" != "$DEB_ALT_SHA" ] && [ "$(grep -o 'cli_sha256=[0-9a-f]*' "$WORK/ev-deb-pass/deb-evidence.txt")" = "$(grep -o 'cli_sha256=[0-9a-f]*' "$WORK/ev-deb-alt/deb-evidence.txt")" ] && [ "$(grep -o 'rule_sha256=[0-9a-f]*' "$WORK/ev-deb-pass/deb-evidence.txt")" = "$(grep -o 'rule_sha256=[0-9a-f]*' "$WORK/ev-deb-alt/deb-evidence.txt")" ] && echo distinct-and-same-members || echo unexpected )" "distinct-and-same-members"
check "第二归档证据记录其自身整体摘要" \
    "$(grep -cF "candidate_deb_sha256=$DEB_ALT_SHA" "$WORK/ev-deb-alt/deb-evidence.txt")" "1"

reset_full_fixture
reset_full_env
out="$WORK/full-deb-mutate.out"
rc=$(STUB_APT_MUTATE=1 run_full "$out" --channel deb --deb-archive "$DEB_PRIMARY" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-deb-mutate")
check "apt 期间修改暂存归档非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "apt 期间修改暂存归档报告 install FAIL 与摘要变化原文" \
    "$(assert_has "$out" 'candidate deb archive digest changed during install')" "present"
check "apt 期间修改暂存归档保持 installation=RUN complete=false" \
    "$(assert_has "$out" 'channel=deb mode=full scope=full-install installation=RUN complete=false verdict=FAIL')" "present"

reset_full_fixture
reset_full_env
printf 'old-binary-content\n' > "$INSTALLED_CLI"
printf 'old-rule-content\n' > "$INSTALLED_RULE"
out="$WORK/full-deb-old-pkg.out"
rc=$(STUB_APT_NO_UPDATE=1 run_full "$out" --channel deb --deb-archive "$DEB_PRIMARY" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-deb-old-pkg")
check "deb 旧包仍在（apt 0 退出未更新）非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "deb 旧包仍在报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"
check "deb 旧包仍在指出候选成员摘要不符" \
    "$(grep -c 'does not match candidate deb member' "$out")" "1"

reset_full_fixture
reset_full_env
out="$WORK/full-deb-missing-archive.out"
rc=$(run_full "$out" --channel deb \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-deb-missing")
check "deb 缺候选归档非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "deb 缺候选归档报告 install NOT_RUN" \
    "$(assert_has "$out" 'assertion=install result=NOT_RUN')" "present"

# Nix：固定 flake#host 先解析候选闭包再 switch
reset_full_fixture
reset_full_env
out="$WORK/full-nix-pass.out"
rc=$(run_full "$out" --channel nix --nix-flake "$FULL_REPO#testhost" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-nix-pass")
check "Nix 完整模式通过" "$rc" "0"
check "Nix 完整模式报告 complete=true" \
    "$(assert_has "$out" 'complete=true')" "present"
check "Nix 完整模式以固定 flake#host 执行 nixos-rebuild switch" \
    "$(grep -c "^nixos-rebuild switch --flake $FULL_REPO#testhost" "$CALL_LOG")" "1"
check "Nix 完整模式先解析候选 toplevel 与包" \
    "$(grep -c 'nix eval --raw .*nixosConfigurations.testhost.config.system.build.toplevel' "$CALL_LOG")/$(grep -c 'nix eval --raw .*nixosConfigurations.testhost.config.environment.systemPackages' "$CALL_LOG")" "1/1"

reset_full_fixture
reset_full_env
out="$WORK/full-nix-old-system.out"
rc=$(STUB_NIX_NO_UPDATE=1 run_full "$out" --channel nix --nix-flake "$FULL_REPO#testhost" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-nix-old-system")
check "Nix 当前系统未切到候选非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 当前系统未切到候选报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-nix-bad-rule.out"
rc=$(STUB_NIX_BAD_RULE=1 run_full "$out" --channel nix --nix-flake "$FULL_REPO#testhost" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-nix-bad-rule")
check "Nix 规则不属于候选包非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 规则不属于候选包报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-nix-invalid-ref.out"
rc=$(run_full "$out" --channel nix --nix-flake "$FULL_REPO" \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-nix-invalid-ref")
check "Nix 缺 #host 的 flake 输入非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 缺 #host 的 flake 输入报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-nix-missing-flake.out"
rc=$(run_full "$out" --channel nix \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-nix-missing")
check "Nix 缺候选 flake 非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "Nix 缺候选 flake 报告 install NOT_RUN" \
    "$(assert_has "$out" 'assertion=install result=NOT_RUN')" "present"

# ── 4. 完整模式：运行条件、入口与三态反例（Arch 夹具） ──
reset_full_fixture
reset_full_env
out="$WORK/full-click-fail.out"
rc=$(STUB_CLICK_RC=3 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-click-fail")
check "完整模式真实入口失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式真实入口失败报告 click FAIL" \
    "$(assert_has "$out" 'assertion=click result=FAIL')" "present"
check "完整模式真实入口失败仍报告 installation=RUN" \
    "$(assert_has "$out" 'installation=RUN complete=false verdict=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-acl-deny.out"
rc=$(STUB_ACL_DENY_AT=2 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-acl-deny")
check "完整模式 ACL 拒绝非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式 ACL 拒绝报告 acl FAIL" \
    "$(assert_has "$out" 'assertion=acl result=FAIL')" "present"

# 安装后验权阶段 ACL 拒绝时，支持入口本身（post_install）须非零整装失败
reset_full_fixture
reset_full_env
out="$WORK/full-acl-deny-install.out"
rc=$(STUB_ACL_DENY_AT=1 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-acl-deny-install")
check "安装阶段 ACL 拒绝使受支持入口非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "安装阶段 ACL 拒绝报告 install FAIL" \
    "$(assert_has "$out" 'assertion=install result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-logind-error.out"
rc=$(STUB_SHOW_SEAT_RC=1 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-logind-error")
check "完整模式 logind 查询失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式 logind 查询失败报告 FAIL 而非无会话" \
    "$(assert_has "$out" 'assertion=logind-session result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-no-session.out"
rc=$(STUB_SEAT_SESSION="" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-no-session")
check "完整模式合法无会话非零但不判失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式合法无会话报告 logind NOT_RUN" \
    "$(assert_has "$out" 'assertion=logind-session result=NOT_RUN')" "present"
check "完整模式合法无会话 verdict=NOT_RUN" \
    "$(assert_has "$out" 'verdict=NOT_RUN')" "present"

# GDM 不向 pam_systemd 传 desktop=，logind Desktop 为空；活动会话环境的
# XDG_* 变量仍描述实际桌面，完整模式须据此识别 GNOME Wayland。
reset_full_fixture
reset_full_env
write_proc_environ 700 XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_DESKTOP=gnome XDG_SESSION_TYPE=wayland
out="$WORK/full-gdm-leader-env.out"
rc=$(STUB_DESKTOP="" STUB_LEADER=700 STUB_SEAT_SESSION=963 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-gdm-leader-env")
check "GDM 空 Desktop 从会话领导者环境识别 GNOME Wayland 并全通过" "$rc" "0"
check "GDM 空 Desktop 报告 desktop-session PASS" \
    "$(assert_has "$out" 'assertion=desktop-session result=PASS')" "present"
check "GDM 空 Desktop 报告 installation=RUN complete=true verdict=PASS" \
    "$(assert_has "$out" 'installation=RUN complete=true verdict=PASS')" "present"
check "GDM 空 Desktop 证据记录会话环境" \
    "$(grep -c 'xdg_current_desktop=GNOME' "$WORK/ev-gdm-leader-env/arch-evidence.txt")" "1"

reset_full_fixture
reset_full_env
write_proc_environ 802 XDG_CURRENT_DESKTOP=KDE XDG_SESSION_DESKTOP=KDE XDG_SESSION_TYPE=wayland
printf '999\n' > "$FULL_PROC/802/sessionid"
write_proc_environ 801 XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_DESKTOP=gnome XDG_SESSION_TYPE=wayland
printf '963\n' > "$FULL_PROC/801/sessionid"
out="$WORK/full-gdm-session-env.out"
rc=$(STUB_DESKTOP="" STUB_SEAT_SESSION=963 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-gdm-session-env")
check "GDM 空 Desktop 仅从活动 logind 会话进程环境识别 GNOME Wayland" "$rc" "0"
check "GDM 空 Desktop 同会话进程报告 desktop-session PASS" \
    "$(assert_has "$out" 'assertion=desktop-session result=PASS')" "present"
check "GDM 空 Desktop 同会话进程报告 complete=true" \
    "$(assert_has "$out" 'installation=RUN complete=true verdict=PASS')" "present"

reset_full_fixture
reset_full_env
mkdir -p "$FULL_RUNTIME/1000"
printf 'XDG_CURRENT_DESKTOP=GNOME\nXDG_SESSION_DESKTOP=gnome\nXDG_SESSION_TYPE=wayland\n' > "$WORK/user-manager-env"
out="$WORK/full-user-manager-env.out"
rc=$(STUB_DESKTOP="" STUB_USER_ENV_FILE="$WORK/user-manager-env" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-user-manager-env")
check "GDM 空 Desktop 从用户管理器环境识别 GNOME Wayland 并全通过" "$rc" "0"
check "GDM 空 Desktop 用户管理器环境报告 desktop-session PASS" \
    "$(assert_has "$out" 'assertion=desktop-session result=PASS')" "present"

reset_full_fixture
reset_full_env
write_proc_environ 830 XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_DESKTOP=gnome XDG_SESSION_TYPE=wayland
printf 'Name:\tgnome-shell\nUid:\t1000\t1000\t1000\t1000\n' > "$FULL_PROC/830/status"
out="$WORK/full-uid-env.out"
rc=$(STUB_DESKTOP="" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-uid-env")
check "GDM 空 Desktop 从同 UID 进程环境识别 GNOME Wayland 并全通过" "$rc" "0"
check "GDM 空 Desktop 同 UID 进程报告 desktop-session PASS" \
    "$(assert_has "$out" 'assertion=desktop-session result=PASS')" "present"

reset_full_fixture
reset_full_env
write_proc_environ 810 XDG_CURRENT_DESKTOP=KDE XDG_SESSION_DESKTOP=KDE XDG_SESSION_TYPE=wayland
printf '963\n' > "$FULL_PROC/810/sessionid"
out="$WORK/full-kde-wayland.out"
rc=$(STUB_DESKTOP="" STUB_LEADER=810 STUB_SEAT_SESSION=963 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-kde-wayland")
check "完整模式非 GNOME Wayland 非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式非 GNOME Wayland 报告 desktop-session NOT_RUN" \
    "$(assert_has "$out" 'assertion=desktop-session result=NOT_RUN')" "present"
check "完整模式非 GNOME Wayland 不执行安装" \
    "$(assert_has "$out" 'installation=NOT_RUN complete=false verdict=NOT_RUN')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-gnome-x11.out"
rc=$(STUB_TYPE=x11 STUB_DESKTOP=GNOME run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-gnome-x11")
check "完整模式 GNOME X11 非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式 GNOME X11 报告 desktop-session NOT_RUN" \
    "$(assert_has "$out" 'assertion=desktop-session result=NOT_RUN')" "present"

reset_full_fixture
reset_full_env
write_proc_environ 820 XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_DESKTOP=gnome XDG_SESSION_TYPE=wayland
printf '963\n' > "$FULL_PROC/820/sessionid"
out="$WORK/full-no-session-env.out"
rc=$(STUB_SEAT_SESSION="" STUB_LEADER=820 run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-no-session-env")
check "完整模式无活动会话报告 logind NOT_RUN 而非 FAIL" \
    "$(assert_has "$out" 'assertion=logind-session result=NOT_RUN')" "present"
check "完整模式无活动会话且会话环境为 GNOME 仍报 desktop-session NOT_RUN" \
    "$(assert_has "$out" 'assertion=desktop-session result=NOT_RUN')" "present"
check "完整模式无活动会话且会话环境为 GNOME 不执行安装" \
    "$(assert_has "$out" 'installation=NOT_RUN complete=false verdict=NOT_RUN')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-wrong-version.out"
rc=$(STUB_VERSION="9.9.9 (deadbee)" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-wrong-version")
check "完整模式替代入口版本不符非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式替代入口版本不符报告 entry FAIL" \
    "$(assert_has "$out" 'assertion=entry result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-wrong-commit.out"
rc=$(STUB_VERSION="0.1.0 (deadbee)" run_full "$out" --channel arch \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-wrong-commit")
check "完整模式同版号错构建非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式同版号错构建报告 entry FAIL" \
    "$(assert_has "$out" 'assertion=entry result=FAIL')" "present"
check "完整模式同版号错构建不报告完整通过" \
    "$(grep -c 'complete=true' "$out")" "0"

reset_full_fixture
reset_full_env
out="$WORK/full-no-evidence.out"
rc=$(run_full "$out" --channel arch \
    --click-coordinates 150,150)
check "完整模式缺证据目录非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式缺证据目录报告 evidence NOT_RUN" \
    "$(assert_has "$out" 'assertion=evidence result=NOT_RUN')" "present"
check "完整模式缺证据目录不报告完整通过" \
    "$(grep -c 'complete=true' "$out")" "0"

reset_full_fixture
reset_full_env
: > "$WORK/not-a-dir"
out="$WORK/full-evidence-fail.out"
rc=$(run_full "$out" --channel arch \
    --click-coordinates 150,150 --agent-shell "$INSTALLED_CLI" \
    --evidence-dir "$WORK/not-a-dir/sub")
check "完整模式证据写入失败非零" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式证据写入失败报告 evidence FAIL" \
    "$(assert_has "$out" 'assertion=evidence result=FAIL')" "present"

reset_full_fixture
reset_full_env
out="$WORK/full-offline.out"
rm -rf "$WORK/systemd-offline"
CHECK_OFFLINE="$FULL_REPO/packaging/check-offline.sh"
sed -e "s#/run/systemd/system#$WORK/systemd-offline#g" \
    -e "s#/dev/uinput#$WORK/uinput#g" \
    -e "s#^arch_cli_disk=.*#arch_cli_disk=$INSTALLED_CLI#" \
    -e "s#^deb_cli_disk=.*#deb_cli_disk=$INSTALLED_CLI#" \
    -e "s#^arch_rule_disk=.*#arch_rule_disk=$INSTALLED_RULE#" \
    -e "s#^deb_rule_disk=.*#deb_rule_disk=$INSTALLED_RULE#" \
    -e "s#^full_proc_root=.*#full_proc_root=$WORK/full-proc#" \
    -e "s#^full_runtime_root=.*#full_runtime_root=$WORK/full-runtime#" \
    -e "s#/run/current-system#$CURRENT_SYSTEM#g" \
    "$FULL_REPO/packaging/check.sh" > "$CHECK_OFFLINE"
chmod +x "$CHECK_OFFLINE"
set +e
PATH="$FULL_BIN:$PATH" bash "$CHECK_OFFLINE" --mode full --channel arch \
    --expected-commit abcdef0 --click-coordinates 150,150 \
    --evidence-dir "$WORK/ev-offline" > "$out" 2>&1
rc=$?
set -e
check "完整模式离线宿主非零且不判失败" \
    "$([ "$rc" -ne 0 ] && echo nonzero || echo zero)" "nonzero"
check "完整模式离线宿主报告 logind NOT_RUN" \
    "$(assert_has "$out" 'assertion=logind-session result=NOT_RUN')" "present"
check "完整模式离线宿主 installation=NOT_RUN" \
    "$(assert_has "$out" 'installation=NOT_RUN complete=false verdict=NOT_RUN')" "present"

reset_full_fixture
reset_full_env
set +e
PATH="$FULL_BIN:$PATH" bash "$CHECK_FULL" --mode full --channel all \
    --deb-archive "$DEB_PRIMARY" --expected-commit abcdef0 \
    --click-coordinates 150,150 --evidence-dir "$WORK/ev-all" \
    > "$WORK/full-all.out" 2>&1
rc=$?
set -e
check "完整模式拒绝 --channel all（exit 2）" "$rc" "2"

echo
echo "check.test.sh: $pass passed, $fail failed"
[ "$fail" -eq 0 ]

