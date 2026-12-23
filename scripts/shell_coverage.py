#!/usr/bin/env python3
"""用 `bash -x` 收集随包执行的安装/启动脚本行覆盖，输出 lcov。

AC-123 的生产源码包括随正式包安装并在安装/卸载时执行的脚本：
- `packaging/debian/postinst` / `packaging/debian/prerm`（dpkg 维护脚本）
- `packaging/arch/agent-shell.install`（pacman 安装钩子）
- `packaging/rootd-pkexec`（polkit exec.path 入口）

这些脚本不经过 Rust/JS 覆盖工具，入口在 stub PATH 下用 `bash -x` 实际执行：
`PS4='+${LINENO}: '` 让 trace 携带行号，命中行从 trace 里取。

隔离与断言：
- 宿主状态不参与分支选择：Debian 钩子里的 `/run/systemd/system` 在沙箱副本
  中改写为固定夹具路径，分别以「夹具存在」和「夹具不存在」跑一遍；
- stub 不只吞掉副作用，还把收到的命令与参数逐行记录，每个采样点断言调用的
  具体命令（`systemctl enable/--global enable/stop/disable` 等），单个钩子
  失败或没有命中都判不可判定；
- Arch 三个钩子逐个执行、逐个断言，不靠一次性调用后的总退出码；
- `rootd-pkexec` 的 exec 目标在沙箱副本中指向 stub，真实 rootd 二进制不会被
  调用，仍按 wrapper 自身行号计命中。

可执行行 D 由 shell 结构静态确定：排除空行、注释、纯结构行（`{`/`}`/`fi`/
`done`/`esac`/`then`/`else`/`;;`）、函数定义头和 case 模式行；其余行即使未
命中也在 D。没有 trace 数据时退出 2，判不可判定。
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile

SCRIPT_FILES = [
    "packaging/debian/postinst",
    "packaging/debian/prerm",
    "packaging/arch/agent-shell.install",
    "packaging/rootd-pkexec",
]

STRUCT_ONLY = {"{", "}", "fi", "done", "esac", "then", "else", ";;", ";&", "in"}
FUNC_DEF = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*\s*\(\s*\)\s*\{?$")
CASE_PATTERN = re.compile(r"^[^()\s]+\)$")
TRACE_LINE = re.compile(r"^\++(\d+):")
STUB_COMMANDS = [
    "systemctl",
    "pkaction",
    "udevadm",
    "pkexec",
    "modprobe",
    "loginctl",
    "setpriv",
    "id",
]

# 宿主 systemd 探测路径：沙箱副本改写为固定夹具，分支不再由宿主决定。
HOST_SYSTEMD = "/run/systemd/system"
HOST_UINPUT = "/dev/uinput"


def shell_code_lines(path: str) -> list[int]:
    result: list[int] = []
    with open(path, encoding="utf-8", errors="replace") as handle:
        for number, raw in enumerate(handle.read().splitlines(), start=1):
            stripped = raw.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if stripped in STRUCT_ONLY:
                continue
            if FUNC_DEF.match(stripped) or CASE_PATTERN.match(stripped):
                continue
            result.append(number)
    return result


def make_stubs(directory: str, log_path: str) -> None:
    """stub 记录收到的命令与参数；只吞副作用，不吞可核查的证据。"""
    log_line = f'printf \'%s %s\\n\' "${{0##*/}}" "$*" >> "{log_path}"\n'

    def write(name: str, body: str) -> None:
        path = os.path.join(directory, name)
        with open(path, "w", encoding="utf-8") as handle:
            handle.write("#!/bin/sh\n" + body)
        os.chmod(path, 0o755)

    for name in STUB_COMMANDS:
        write(name, log_line + "exit 0\n")

    # udevadm info / loginctl / id 返回固定夹具值，让活动 seat 分支与 ACL
    # 核对路径真实执行；其余命令只记录调用并成功。
    write(
        "udevadm",
        log_line
        + 'if [ "$1" = "info" ]; then\n    echo "ID_SEAT=seat0"\nfi\n'
        + "exit 0\n",
    )
    write(
        "loginctl",
        log_line
        + 'if [ "$1" = "show-seat" ]; then\n'
        + '    echo "ActiveSession=c1"\n'
        + 'elif [ "$1" = "show-session" ]; then\n'
        + '    case "$*" in\n'
        + '        *--property=User*) echo "User=1000" ;;\n'
        + "    esac\n"
        + '    case "$*" in\n'
        + '        *--property=Active*) echo "Active=yes" ;;\n'
        + "    esac\n"
        + '    case "$*" in\n'
        + '        *--property=Remote*) echo "Remote=no" ;;\n'
        + "    esac\n"
        + '    case "$*" in\n'
        + '        *--property=Seat*) echo "Seat=seat0" ;;\n'
        + "    esac\n"
        + "fi\nexit 0\n",
    )
    write("id", log_line + 'echo "1000"\nexit 0\n')


BASH = shutil.which("bash") or "/bin/bash"


def trace(argv: list[str], env: dict[str, str], cwd: str) -> tuple[set[int], int]:
    completed = subprocess.run(
        [BASH, "-x"] + argv,
        capture_output=True,
        text=True,
        env=env,
        cwd=cwd,
    )
    hit: set[int] = set()
    for line in completed.stderr.splitlines():
        matched = TRACE_LINE.match(line)
        if matched:
            hit.add(int(matched.group(1)))
    return hit, completed.returncode


def recorded_calls(log_path: str) -> list[str]:
    try:
        with open(log_path, encoding="utf-8") as handle:
            return [line.strip() for line in handle if line.strip()]
    except FileNotFoundError:
        return []


def run_suite(root: str, stub_dir: str, home: str) -> dict[str, set[int]]:
    # 隔离宿主：不继承宿主的 PATH/HOME/环境变量，只保留最小 shell 环境。
    log_path = os.path.join(home, "calls.log")
    base_env = {
        "PATH": stub_dir,
        "HOME": home,
        "TMPDIR": home,
        "LANG": "C",
        "LC_ALL": "C",
        "PS4": "+${LINENO}: ",
    }

    def run(
        argv: list[str], extra_env: dict[str, str] | None = None
    ) -> tuple[set[int], int]:
        env = dict(base_env)
        if extra_env:
            env.update(extra_env)
        hit, status = trace(argv, env, root)
        return hit, status

    hits: dict[str, set[int]] = {path: set() for path in SCRIPT_FILES}
    failures: list[str] = []

    def sample(
        label: str,
        path: str,
        argv: list[str],
        expected: int,
        extra: dict[str, str] | None = None,
    ) -> list[str]:
        open(log_path, "w", encoding="utf-8").close()
        hit, status = run(argv, extra)
        if status != expected:
            failures.append(f"{label} exit={status} expected={expected}")
        if not hit:
            failures.append(f"{label} 没有 trace 输出")
        if not (hit & set(shell_code_lines(path))):
            failures.append(f"{label} 没有任何命中行")
        hits[os.path.relpath(path, root)] |= hit
        return recorded_calls(log_path)

    def expect(label: str, calls: list[str], command: str, present: bool) -> None:
        matched = [entry for entry in calls if entry == command]
        if present and not matched:
            failures.append(f"{label} 未调用 [{command}]，实际 {calls}")
        if not present and matched:
            failures.append(f"{label} 不应调用 [{command}]，实际 {calls}")

    def hook_copy(source: str, name: str, with_systemd: bool) -> str:
        """把随包钩子复制到沙箱，宿主 systemd 与设备路径换成固定夹具。"""
        with open(source, encoding="utf-8") as handle:
            text = handle.read()
        if text.count(HOST_SYSTEMD) == 0:
            failures.append(f"{name} 未找到 {HOST_SYSTEMD}：夹具无法固定分支")
        marker = "present" if with_systemd else "absent"
        fixture = os.path.join(home, f"systemd-{marker}")
        if with_systemd:
            os.makedirs(fixture, exist_ok=True)
        rewritten = text.replace(HOST_SYSTEMD, fixture)
        if HOST_UINPUT in text:
            dev_fixture = os.path.join(home, f"uinput-{marker}")
            with open(dev_fixture, "w", encoding="utf-8") as handle:
                handle.write("")
            rewritten = rewritten.replace(HOST_UINPUT, dev_fixture)
        copy_path = os.path.join(home, f"{name}-{marker}")
        with open(copy_path, "w", encoding="utf-8") as handle:
            handle.write(rewritten)
        os.chmod(copy_path, 0o755)
        return copy_path

    packages = {
        "agent-shell": {
            "postinst": "systemctl --global enable agent-shell-daemon.service",
            "prerm": "systemctl --global disable agent-shell-daemon.service",
        },
        "agent-shell-rootd": {
            "postinst": "systemctl enable agent-shell-rootd.service",
            "prerm": "systemctl stop agent-shell-rootd.service",
        },
    }
    for with_systemd in (True, False):
        marker = "systemd-present" if with_systemd else "systemd-absent"
        for hook, argument in (("postinst", "configure"), ("prerm", "remove")):
            original = os.path.join(root, "packaging/debian", hook)
            copy_path = hook_copy(original, hook, with_systemd)
            for package, expected_commands in packages.items():
                label = f"{marker}:{hook}:{package}"
                calls = sample(
                    label,
                    original,
                    [copy_path, argument],
                    0,
                    {"DPKG_MAINTSCRIPT_PACKAGE": package},
                )
                command = expected_commands[hook]
                expect(label, calls, command, with_systemd)
                if hook == "prerm" and package == "agent-shell-rootd":
                    expect(
                        label,
                        calls,
                        "systemctl disable agent-shell-rootd.service",
                        with_systemd,
                    )
                if hook == "postinst" and package == "agent-shell":
                    expect(label, calls, "modprobe uinput", with_systemd)
                    expect(
                        label, calls, "udevadm control --reload-rules", with_systemd
                    )
                    if with_systemd and not any(
                        entry.startswith("setpriv ") for entry in calls
                    ):
                        failures.append(
                            f"{label} 未以活动 seat UID 打开设备，实际 {calls}"
                        )
                elif hook == "postinst":
                    expect(label, calls, "modprobe uinput", False)

    arch_install = os.path.join(root, "packaging/arch/agent-shell.install")
    arch_copy = hook_copy(arch_install, "agent-shell.install", True)
    for hook, expected in (
        (
            "post_install",
            [
                "systemctl --global enable agent-shell-daemon.service",
                "modprobe uinput",
                "udevadm control --reload-rules",
                "udevadm trigger --subsystem-match=misc --sysname-match=uinput",
                "udevadm settle",
                "loginctl show-seat seat0 --property=ActiveSession",
            ],
        ),
        (
            "post_upgrade",
            [
                "systemctl --global enable agent-shell-daemon.service",
                "modprobe uinput",
                "udevadm control --reload-rules",
                "udevadm trigger --subsystem-match=misc --sysname-match=uinput",
                "udevadm settle",
                "loginctl show-seat seat0 --property=ActiveSession",
            ],
        ),
        ("pre_remove", ["systemctl --global disable agent-shell-daemon.service"]),
    ):
        label = f"arch:{hook}"
        calls = sample(
            label,
            arch_install,
            ["-c", f'. "$1"; {hook}', "bash", arch_copy],
            0,
        )
        if hook == "pre_remove":
            if calls != expected:
                failures.append(f"{label} 期望只调用 {expected}，实际 {calls}")
        else:
            for command in expected:
                if command not in calls:
                    failures.append(f"{label} 未调用 [{command}]，实际 {calls}")
            if not any(entry.startswith("setpriv ") for entry in calls):
                failures.append(f"{label} 未以活动 seat UID 打开设备，实际 {calls}")

    # 真实 rootd-pkexec 会 exec /usr/bin/agent-shell-rootd；在副本里把该绝对
    # 路径换成 stub，行号不变，宿主真实二进制绝不会被调用。
    pkexec = os.path.join(root, "packaging/rootd-pkexec")
    with open(pkexec, encoding="utf-8") as handle:
        original = handle.read()
    stub_target = os.path.join(stub_dir, "agent-shell-rootd")
    with open(stub_target, "w", encoding="utf-8") as handle:
        handle.write(
            "#!/bin/sh\n"
            f'printf \'%s %s\\n\' "${{0##*/}}" "$*" >> "{log_path}"\n'
            "exit 0\n"
        )
    os.chmod(stub_target, 0o755)
    rewritten = original.replace("/usr/bin/agent-shell-rootd", stub_target)
    copy_path = os.path.join(home, "rootd-pkexec")
    with open(copy_path, "w", encoding="utf-8") as handle:
        handle.write(rewritten)
    os.chmod(copy_path, 0o755)
    calls = sample("rootd-pkexec", pkexec, [copy_path, "--help"], 0)
    if calls != ["agent-shell-rootd pkexec --help"]:
        failures.append(
            "rootd-pkexec 期望转发 [agent-shell-rootd pkexec --help]，实际 "
            f"{calls}"
        )

    if failures:
        for entry in failures:
            print(f"shell 覆盖采样失败：{entry}", file=sys.stderr)
        raise SystemExit(2)
    return hits


def main() -> int:
    parser = argparse.ArgumentParser(description="收集随包脚本的 shell 行覆盖")
    parser.add_argument("--lcov", required=True, help="输出 lcov 路径")
    parser.add_argument("--root", default=".", help="实现仓根目录")
    args = parser.parse_args()

    root = os.path.abspath(args.root)
    os.chdir(root)

    with tempfile.TemporaryDirectory(prefix="shell-cov-") as sandbox:
        stub_dir = os.path.join(sandbox, "stubs")
        home = os.path.join(sandbox, "home")
        os.makedirs(stub_dir)
        os.makedirs(home)
        make_stubs(stub_dir, os.path.join(home, "calls.log"))
        hits = run_suite(root, stub_dir, home)

    if not any(hits.values()):
        print("没有收集到任何 shell 覆盖行：脚本不可判定", file=sys.stderr)
        return 2

    total_n = 0
    total_d = 0
    with open(args.lcov, "w", encoding="utf-8") as handle:
        for path in SCRIPT_FILES:
            code = shell_code_lines(path)
            hit = hits.get(path, set())
            total_n += len([line for line in code if line in hit])
            total_d += len(code)
            handle.write(f"SF:{path}\n")
            for line in code:
                handle.write(f"DA:{line},{1 if line in hit else 0}\n")
            handle.write("end_of_record\n")

    if total_d == 0:
        print("shell 组件没有可执行行：不可判定", file=sys.stderr)
        return 2
    print(f"Shell 随包脚本行覆盖：N={total_n} D={total_d} = {total_n * 100 / total_d:.2f}%")
    return 0


if __name__ == "__main__":
    sys.exit(main())
