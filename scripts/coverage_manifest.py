#!/usr/bin/env python3
"""静态生成“已知可执行行”清单，供 coverage_report.py 并集进分母。

AC-123 的分母不能只由已产出的 LCOV 反推：某个特性组合下未执行/未编译的
生产语句行也必须在分母（未命中计 0）。Rust 侧用保守词法扫描给出候选行：
- 去掉行/块注释与字符串字面量后，保留含执行关键字（fn/let/match/if/for/
  while/loop/return/impl/=>）的行；
- `#[cfg(test)]` 覆盖的测试范围剔除（与裁决器同口径）；
- `#[...]` 属性、`use`/`mod` 声明不算可执行语句。

清单只用于补分母，不会产生命中；与 LCOV 行集合按 (文件, 行) 取并集。
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import subprocess
import sys

EXECUTABLE = re.compile(
    r"(^|[^A-Za-z0-9_])("
    r"let|match|if|for|while|loop|return|=>|"
    r"assert!?|debug_assert!?|panic!|unwrap|expect"
    r")([^A-Za-z0-9_]|$)"
)
DECLARATION = re.compile(
    r"^\s*(#|use\s|pub\s+use\s|mod\s|pub\s+mod\s|extern\s+|"
    r"(pub\s+)?(async\s+)?fn\s|(pub\s+)?(unsafe\s+)?impl\b|"
    r"(pub\s+)?(struct|enum|trait|type|const|static)\b)"
)


def strip_rust(source: str) -> list[str]:
    """去掉注释与字符串字面量，逐行返回剩余代码文本。

    返回值与源码逐行一一对应：注释、字符串、原始字符串内部换行占位为空行，
    调用方拿到的行号就是源码行号。行号错位会把注释/花括号误判成可执行行。
    """
    lines: list[str] = []
    current: list[str] = []
    state = "code"
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        # 换行统一保留行号：任何状态都落一行；行注释与（非法）跨行字符串/字符
        # 在换行处回到代码态，避免把后续代码一直吞进数据态。
        if ch == "\n":
            lines.append("".join(current))
            current = []
            if state in ("line_comment", "string", "char"):
                state = "code"
            i += 1
            continue
        if state == "code":
            if ch == "/" and nxt == "/":
                state = "line_comment"
                i += 2
                continue
            if ch == "/" and nxt == "*":
                state = "block_comment"
                i += 2
                continue
            if ch == '"':
                state = "string"
                i += 1
                continue
            if ch == "'" and nxt not in ("\\", " "):
                # 区分字符字面量与生命周期：字面量在近处有闭合单引号；
                # 生命周期 `'a`/`'static` 按代码文本保留。
                window_end = min(n, i + 12)
                close = source.find("'", i + 1, window_end)
                newline = source.find("\n", i + 1, window_end)
                if close != -1 and (newline == -1 or close < newline):
                    state = "char"
                    i += 1
                    continue
            if ch == "r" and nxt in ("#", '"'):
                j = i + 1
                hashes = 0
                while j < n and source[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and source[j] == '"':
                    end = '"' + "#" * hashes
                    close = source.find(end, j + 1)
                    if close != -1:
                        # 原始字符串内容是数据；内部换行仍占行号。
                        segment = source[i : close + len(end)]
                        for _ in range(segment.count("\n")):
                            lines.append("".join(current))
                            current = []
                        i = close + len(end)
                        continue
            current.append(ch)
            i += 1
            continue
        if state == "line_comment":
            i += 1
            continue
        if state == "block_comment":
            if ch == "*" and nxt == "/":
                state = "code"
                i += 2
            else:
                i += 1
            continue
        if state == "string":
            if ch == "\\":
                # 转义换行是字符串续行：跳到换行符本身，由统一分支落行。
                if nxt == "\n":
                    i += 1
                    continue
                i += 2
                continue
            if ch == '"':
                state = "code"
            i += 1
            continue
        if state == "char":
            if ch == "\\":
                if nxt == "\n":
                    i += 1
                    continue
                i += 2
                continue
            if ch == "'":
                state = "code"
            i += 1
            continue
        raise AssertionError(state)
    lines.append("".join(current))
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 Rust 静态可执行行清单")
    parser.add_argument("--json", required=True, help="输出清单路径")
    parser.add_argument("--exclude-file", default="scripts/coverage-exclusions.txt")
    args = parser.parse_args()

    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    from coverage_report import load_exclusions, test_ranges

    exclusions = load_exclusions(args.exclude_file)
    listed = subprocess.check_output(["git", "ls-files", "*.rs"], text=True).split()
    files: dict[str, list[int]] = {}
    for path in listed:
        if any(fnmatch.fnmatchcase(path, pattern) for pattern in exclusions):
            continue
        try:
            source = open(path, encoding="utf-8", errors="replace").read()
            ranges = test_ranges(path)
        except OSError:
            continue
        stripped = strip_rust(source)
        expected = source.count("\n") + 1
        if len(stripped) != expected:
            # 行号必须与源码一一对应；错位会把注释/花括号算成可执行行。
            print(
                f"清单行号错位：{path} 得到 {len(stripped)} 行，源码 {expected} 行",
                file=sys.stderr,
            )
            return 2
        candidates: list[int] = []
        for number, line in enumerate(stripped, start=1):
            if not line.strip():
                continue
            if any(start <= number <= end for start, end in ranges):
                continue
            if DECLARATION.match(line):
                continue
            if EXECUTABLE.search(line):
                candidates.append(number)
        if candidates:
            files[path] = candidates

    with open(args.json, "w", encoding="utf-8") as handle:
        json.dump({"files": files}, handle, ensure_ascii=False, indent=2)
        handle.write("\n")
    print(f"静态可执行行清单：{len(files)} 个文件，{sum(len(v) for v in files.values())} 行")
    return 0


if __name__ == "__main__":
    sys.exit(main())
