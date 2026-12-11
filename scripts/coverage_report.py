#!/usr/bin/env python3
"""按 AC-123 行口径汇总覆盖率并裁决。

分子 N、分母 D 都是可执行行数：从 lcov 逐行计数，剔除 `#[cfg(test)]`
覆盖的测试专用范围。分母来自独立的生产源码清单（`git ls-files '*.rs'`
扣除 `scripts/coverage-exclusions.txt` 声明的排除项），不以报告中出现的
文件反推。清单内但未被度量工具报告的文件，若仍含生产可执行代码即判
不可判定（退出 2）；只有模块声明或纯数据类型的文件按 0 行计入。

裁决使用整数比较 `5 * N >= 4 * D`，不使用四舍五入后的显示百分比。
退出码：0 达标；1 低于门槛；2 缺证或口径不可用。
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
    listed = subprocess.check_output(["git", "ls-files", "*.rs"], text=True).split()
    result = [
        entry
        for entry in listed
        if not any(fnmatch.fnmatchcase(entry, pattern) for pattern in exclusions)
    ]
    return sorted(result)


def load_lcov(path: str, root: str) -> "OrderedDict[str, list[tuple[int, int]]]":
    """返回 仓库相对路径 -> [(行号, 命中次数)]。"""
    files: "OrderedDict[str, list[tuple[int, int]]]" = OrderedDict()
    current: str | None = None
    with open(path, encoding="utf-8", errors="replace") as handle:
        for raw in handle:
            line = raw.rstrip("\n")
            if line.startswith("SF:"):
                source = line[3:]
                current = os.path.relpath(source, root) if os.path.isabs(source) else source
                files.setdefault(current, [])
            elif line.startswith("DA:") and current is not None:
                parts = line[3:].split(",")
                if len(parts) < 2:
                    continue
                files[current].append((int(parts[0]), int(parts[1])))
    return files


def executable_off_test(path: str) -> list[int]:
    """没有 lcov 数据时，判断文件是否仍有生产可执行代码。"""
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


def main() -> int:
    parser = argparse.ArgumentParser(description="按 AC-123 汇总单测行覆盖率")
    parser.add_argument("--lcov", required=True, help="cargo llvm-cov 导出的 lcov 文件")
    parser.add_argument("--min", type=int, default=80, help="最低行覆盖率百分比（默认 80）")
    parser.add_argument("--root", default=".", help="实现仓根目录")
    parser.add_argument(
        "--exclude-file",
        default="scripts/coverage-exclusions.txt",
        help="生产源码排除清单（相对仓根）",
    )
    parser.add_argument("--json", help="写出机器可读汇总")
    parser.add_argument("--text", help="写出人读报告")
    parser.add_argument("--no-git", action="store_true", help="自测模式：cwd 下的 *.rs 即生产清单")
    args = parser.parse_args()

    root = os.path.abspath(args.root)
    os.chdir(root)
    exclusions = load_exclusions(args.exclude_file)
    if args.no_git:
        listed = sorted(
            path
            for path in (
                os.path.relpath(os.path.join(directory, name), root)
                for directory, _, names in os.walk(".")
                for name in names
                if name.endswith(".rs")
            )
            if not any(fnmatch.fnmatchcase(path, pattern) for pattern in exclusions)
        )
        production = listed
    else:
        production = production_files(exclusions)
    reported = load_lcov(args.lcov, root)
    production_set = set(production)
    extra = sorted(set(reported) - production_set)

    rows: list[dict[str, object]] = []
    unmeasured: list[str] = []
    data = {rel: list(entries) for rel, entries in reported.items()}
    for rel in production:
        if rel not in data:
            offenders = executable_off_test(rel)
            if offenders:
                unmeasured.append(f"{rel} (行 {offenders[:5]})")
            continue
        lines = data[rel]
        ranges = test_ranges(rel)
        counted = [(number, count) for number, count in lines if not covered_by(ranges, number)]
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

    summary = {
        "min_percent": args.min,
        "n": N,
        "d": D,
        "percent": round(percent, 2),
        "integer_check": f"5*{N}={5 * N} >= 4*{D}={4 * D}",
        "integer_check_pass": arithmetic_pass,
        "threshold_pass": threshold_pass,
        "pass": pass_gate,
        "unmeasured": unmeasured,
        "exclusions": exclusions,
        "files": rows,
    }

    lines_out: list[str] = []
    lines_out.append(f"生产源码可执行行：N={N} D={D} = {percent:.2f}%")
    lines_out.append(f"整数裁决：5*N={5 * N}，4*D={4 * D}  → {'达标' if arithmetic_pass else '不达标'}")
    lines_out.append(f"门槛：{args.min}%  → {'通过' if threshold_pass else '失败'}")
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

    if args.text:
        with open(args.text, "w", encoding="utf-8") as handle:
            handle.write(text)
    if args.json:
        with open(args.json, "w", encoding="utf-8") as handle:
            json.dump(summary, handle, ensure_ascii=False, indent=2)
            handle.write("\n")

    if unmeasured:
        print("不可判定：生产源码清单存在未度量文件", file=sys.stderr)
        return 2
    return 0 if pass_gate else 1


if __name__ == "__main__":
    sys.exit(main())
