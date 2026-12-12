#!/usr/bin/env python3
"""按 AC-123 行口径汇总覆盖率并裁决。

分子 N、分母 D 都是可执行行数：从 lcov 逐行计数，剔除 `#[cfg(test)]`
覆盖的测试专用范围。分母来自独立的生产源码清单（`git ls-files '*.rs'`
扣除 `scripts/coverage-exclusions.txt` 声明的排除项），不以报告中出现的
文件反推。

清单内但未被度量工具报告的文件分两种：独立清单已给出可执行行时，按未命中
计入分母（工具未报告不等于不可判定）；清单也给不出行、文件却仍有生产可执行
代码时，判不可判定（退出 2）。这样整文件缺失的 LCOV 记录不会让分母缩水。

裁决使用整数比较 `5 * N >= 4 * D`，不使用四舍五入后的显示百分比。最终裁决
（达标／不达标／缺证／单测失败）在打印与写文件之前确定，人读与机器报告里
看到的和退出码一致。
退出码：0 达标；1 低于门槛或单测失败；2 缺证或口径不可用。
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import subprocess
import sys
from collections import OrderedDict

TEST_ATTR = re.compile(r"^\s*#\[cfg\((?:test|any\(test[^)]*\))\)\]\s*$")
MOD_PREFIX = re.compile(r"^\s*(?:pub\s+)?mod\s+\w+\s*")

# 随正式包执行的安装/启动脚本（AC-123 生产清单）。它们不是构建脚本：由
# packaging/debian/build-deb.sh 与 packaging/arch/PKGBUILD 安装进包，并在安装/
# 卸载时执行。行覆盖由 scripts/shell_coverage.py 通过 bash -x 收集。
SCRIPT_FILES = [
    "packaging/debian/postinst",
    "packaging/debian/prerm",
    "packaging/arch/agent-shell.install",
    "packaging/rootd-pkexec",
]


def test_ranges(path: str) -> list[tuple[int, int]]:
    """返回文件内 `#[cfg(test)]` 覆盖的闭区间行号，1 起算。"""
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = handle.read().splitlines()
    except OSError:
        return []
    ranges: list[tuple[int, int]] = []
    index = 0
    while index < len(lines):
        if not TEST_ATTR.match(lines[index]):
            index += 1
            continue
        cursor = index + 1
        while cursor < len(lines) and (
            lines[cursor].strip() == ""
            or lines[cursor].strip().startswith("//")
            or lines[cursor].strip().startswith("#[")
        ):
            cursor += 1
        if cursor >= len(lines):
            index += 1
            continue
        if MOD_PREFIX.match(lines[cursor]) and lines[cursor].rstrip().endswith(";"):
            ranges.append((index + 1, cursor + 1))
            index = cursor + 1
            continue
        if MOD_PREFIX.match(lines[cursor]) and "{" in lines[cursor]:
            depth = 0
            end = cursor
            while end < len(lines):
                depth += lines[end].count("{") - lines[end].count("}")
                if depth == 0:
                    break
                end += 1
            ranges.append((index + 1, end + 1))
            index = end + 1
            continue
        # 单个测试项（fn / impl / const / use）。
        depth = 0
        end = cursor
        while end < len(lines):
            depth += lines[end].count("{") - lines[end].count("}")
            if depth == 0 and lines[end].rstrip().endswith(";"):
                break
            if depth == 0 and end > cursor:
                break
            end += 1
        ranges.append((index + 1, end + 1))
        index = end + 1
    return ranges


def covered_by(ranges: list[tuple[int, int]], line: int) -> bool:
    return any(start <= line <= end for start, end in ranges)


def load_exclusions(path: str) -> list[str]:
    patterns: list[str] = []
    if not os.path.exists(path):
        return patterns
    with open(path, encoding="utf-8") as handle:
        for raw in handle:
            entry = raw.strip()
            if not entry or entry.startswith("#"):
                continue
            patterns.append(entry)
    return patterns


def production_files(exclusions: list[str]) -> list[str]:
    listed = subprocess.check_output(["git", "ls-files", "*.rs", "*.js"], text=True).split()
    result = [
        entry
        for entry in listed
        if not any(fnmatch.fnmatchcase(entry, pattern) for pattern in exclusions)
    ]
    result.extend(path for path in SCRIPT_FILES if os.path.isfile(path))
    return sorted(result)


def load_lcov(paths: list[str], root: str) -> "OrderedDict[str, dict[int, int]]":
    """把多份 lcov 按 (文件, 行) 去重合并：同一行取各组合的最大命中次数。

    AC-123 要求把不同编译特性组合下可执行的行集合取并集：某一行只在一个
    组合里出现时仍留在分母（未命中计 0），不会因同文件在另一组合有命中
    就消失。
    """
    files: "OrderedDict[str, dict[int, int]]" = OrderedDict()
    for path in paths:
        current: str | None = None
        with open(path, encoding="utf-8", errors="replace") as handle:
            for raw in handle:
                line = raw.rstrip("\n")
                if line.startswith("SF:"):
                    source = line[3:]
                    current = os.path.relpath(source, root) if os.path.isabs(source) else source
                    files.setdefault(current, {})
                elif line.startswith("DA:") and current is not None:
                    parts = line[3:].split(",")
                    if len(parts) < 2:
                        continue
                    number, count = int(parts[0]), int(parts[1])
                    previous = files[current].get(number, 0)
                    files[current][number] = max(previous, count)
    return files


def executable_off_test(path: str) -> list[int]:
    """没有 lcov 数据也没有独立清单时，判断文件是否仍有生产可执行代码。"""
    ranges = test_ranges(path)
    hits: list[int] = []
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = handle.read().splitlines()
    except OSError:
        return hits
    for number, line in enumerate(lines, start=1):
        if covered_by(ranges, number):
            continue
        if re.search(r"\bfn\s+[A-Za-z_]", line) and ";" not in line:
            hits.append(number)
    return hits


def write_reports(summary: dict, text: str, json_path: str | None, text_path: str | None) -> None:
    """人读报告与机器汇总只在这里写出，正常统计与缺证分支共用一套字段。"""
    if text_path:
        with open(text_path, "w", encoding="utf-8") as handle:
            handle.write(text)
    if json_path:
        with open(json_path, "w", encoding="utf-8") as handle:
            json.dump(summary, handle, ensure_ascii=False, indent=2)
            handle.write("\n")


def missing_evidence(args: argparse.Namespace, exclusions: list[str]) -> tuple[dict, str]:
    """缺证分支：字段集与正常汇总一致，无法计算的指标写 null。"""
    missing = list(args.missing_report)
    test_status_failed = args.test_status != 0
    summary = {
        "min_percent": args.min,
        "n": None,
        "d": None,
        "percent": None,
        "integer_check": None,
        "integer_check_pass": False,
        "threshold_pass": False,
        "pass": False,
        "verdict": "缺证：不可判定",
        "exit_code": 2,
        "test_status_failed": test_status_failed,
        "unmeasured": [f"{entry} (缺少必需覆盖率报告)" for entry in missing],
        "exclusions": exclusions,
        "files": [],
        "missing_reports": missing,
    }
    lines_out = [
        "缺证：以下必需覆盖率报告未生成：",
        *[f"  - {entry}" for entry in missing],
        "生产源码可执行行：N=不可用 D=不可用",
        f"门槛：{args.min}%  → 不可判定",
        "裁决：缺证：不可判定（exit=2）",
    ]
    if test_status_failed:
        lines_out.append(f"单测失败：cargo test exit={args.test_status}")
    return summary, "\n".join(lines_out) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="按 AC-123 汇总单测行覆盖率")
    parser.add_argument(
        "--lcov",
        action="append",
        default=[],
        help="lcov 文件；可重复，多份按 (文件, 行) 取最大命中后合并",
    )
    parser.add_argument(
        "--missing-report",
        action="append",
        default=[],
        help="未生成的必需覆盖率报告（缺证分支；与 --lcov 互斥）",
    )
    parser.add_argument("--min", type=int, default=80, help="最低行覆盖率百分比（默认 80）")
    parser.add_argument("--root", default=".", help="实现仓根目录")
    parser.add_argument(
        "--exclude-file",
        default="scripts/coverage-exclusions.txt",
        help="生产源码排除清单（相对仓根）",
    )
    parser.add_argument("--manifest", help="独立可执行行清单（JSON: {files:{path:[line]}}）")
    parser.add_argument(
        "--test-status",
        type=int,
        default=0,
        help="外层单测退出码；非 0 时报告不得标为通过",
    )
    parser.add_argument("--json", help="写出机器可读汇总")
    parser.add_argument("--text", help="写出人读报告")
    parser.add_argument("--no-git", action="store_true", help="自测模式：cwd 下的 *.rs 即生产清单")
    args = parser.parse_args()

    root = os.path.abspath(args.root)
    os.chdir(root)
    exclusions = load_exclusions(args.exclude_file)
    if args.missing_report:
        if args.lcov:
            parser.error("缺证分支不接受 --lcov：缺证时不计算覆盖率")
        summary, text = missing_evidence(args, exclusions)
        print(text, end="")
        write_reports(summary, text, args.json, args.text)
        print("缺证：必需覆盖率报告缺失，不可判定", file=sys.stderr)
        return 2
    if not args.lcov:
        parser.error("至少需要一份 --lcov 或 --missing-report")
    if args.no_git:
        listed = sorted(
            path
            for path in (
                os.path.relpath(os.path.join(directory, name), root)
                for directory, _, names in os.walk(".")
                for name in names
                if name.endswith((".rs", ".js"))
            )
            if not any(fnmatch.fnmatchcase(path, pattern) for pattern in exclusions)
        )
        production = listed
    else:
        production = production_files(exclusions)
    reported = load_lcov(args.lcov, root)
    manifest: dict[str, set[int]] = {}
    if args.manifest:
        with open(args.manifest, encoding="utf-8") as handle:
            payload = json.load(handle)
        manifest = {
            path: {int(line) for line in lines}
            for path, lines in payload.get("files", {}).items()
        }
    production_set = set(production)
    extra = sorted(set(reported) - production_set)

    rows: list[dict[str, object]] = []
    unmeasured: list[str] = []
    data = {rel: sorted(entries.items()) for rel, entries in reported.items()}
    for rel in production:
        manifest_lines = manifest.get(rel, set())
        if rel in data:
            lines = dict(data[rel])
            for number in manifest_lines:
                # 清单补充工具未报告（未编译/未加载）的语句行，未命中计 0。
                lines.setdefault(number, 0)
        elif manifest_lines:
            # 整文件没有 lcov 记录不等于不可判定：独立清单已列出它的可执行
            # 行，按 0 命中计入分母，否则缺失整文件会让分母缩水。
            lines = {number: 0 for number in manifest_lines}
        else:
            if rel.endswith(".js"):
                unmeasured.append(f"{rel} (缺少 JS 覆盖数据)")
            elif rel in SCRIPT_FILES:
                unmeasured.append(f"{rel} (缺少 shell 覆盖数据)")
            else:
                offenders = executable_off_test(rel)
                if offenders:
                    unmeasured.append(f"{rel} (行 {offenders[:5]})")
            continue
        ranges = test_ranges(rel)
        counted = [(number, count) for number, count in sorted(lines.items()) if not covered_by(ranges, number)]
        denominator = len(counted)
        numerator = sum(1 for _, count in counted if count > 0)
        rows.append(
            {
                "file": rel,
                "n": numerator,
                "d": denominator,
                "missed": denominator - numerator,
            }
        )

    N = sum(int(row["n"]) for row in rows)
    D = sum(int(row["d"]) for row in rows)
    percent = (N * 100.0 / D) if D else 0.0
    arithmetic_pass = D > 0 and N <= D and 5 * N >= 4 * D
    threshold_pass = D > 0 and N <= D and N * 100 >= args.min * D
    pass_gate = arithmetic_pass and threshold_pass
    test_status_failed = args.test_status != 0
    if test_status_failed or unmeasured:
        pass_gate = False

    # 最终裁决先定下来，再打印/写文件：人读报告与机器汇总不得出现「算术
    # 达标但入口失败」而文字里只有达标的情况。
    if unmeasured:
        verdict = "缺证：不可判定"
        exit_code = 2
    elif test_status_failed:
        verdict = "单测失败：不标通过"
        exit_code = 1
    elif pass_gate:
        verdict = "达标"
        exit_code = 0
    else:
        verdict = "不达标"
        exit_code = 1

    summary = {
        "min_percent": args.min,
        "n": N,
        "d": D,
        "percent": round(percent, 2),
        "integer_check": f"5*{N}={5 * N} >= 4*{D}={4 * D}",
        "integer_check_pass": arithmetic_pass,
        "threshold_pass": threshold_pass,
        "pass": pass_gate,
        "verdict": verdict,
        "exit_code": exit_code,
        "test_status_failed": test_status_failed,
        "unmeasured": unmeasured,
        "exclusions": exclusions,
        "files": rows,
        "missing_reports": [],
    }

    lines_out: list[str] = []
    lines_out.append(f"生产源码可执行行：N={N} D={D} = {percent:.2f}%")
    lines_out.append(f"整数裁决：5*N={5 * N}，4*D={4 * D}  → {'达标' if arithmetic_pass else '不达标'}")
    lines_out.append(f"门槛：{args.min}%  → {'通过' if threshold_pass else '失败'}")
    lines_out.append(f"裁决：{verdict}（exit={exit_code}）")
    if unmeasured:
        lines_out.append("缺证：以下生产文件未被度量且含可执行代码：")
        lines_out.extend(f"  - {entry}" for entry in unmeasured)
    if extra:
        lines_out.append("报告含清单外文件（已忽略）：")
        lines_out.extend(f"  - {entry}" for entry in extra)
    lines_out.append("")
    lines_out.append(f"{'命中':>7} {'可执行':>7} {'未命中':>7}  文件")
    for row in sorted(rows, key=lambda item: int(item["missed"]), reverse=True):
        lines_out.append(
            f"{int(row['n']):>7} {int(row['d']):>7} {int(row['missed']):>7}  {row['file']}"
        )
    text = "\n".join(lines_out) + "\n"
    print(text, end="")

    write_reports(summary, text, args.json, args.text)

    if unmeasured:
        print("不可判定：生产源码清单存在未度量且无独立清单的文件", file=sys.stderr)
    if test_status_failed:
        print("单测失败：报告不标通过", file=sys.stderr)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
