#!/usr/bin/env python3
"""把 Node V8 覆盖数据里的 GNOME 扩展映射为行覆盖 lcov。

扩展由 Rust 单测 `extension_js_dispatch_branches_are_executable` 驱动：它把
`components/compositor/mutter/src/extension.js` 的 import 改写到 mock 后交给
node 运行。设置 `NODE_V8_COVERAGE` 时 node 会为每次运行写 coverage JSON。

行口径（在 docs/dev/coverage.md 申报）：
- 可执行行 D 由源码静态确定：非空、非注释、非纯括号/分号行；
- 命中 N：该行内任一 V8 range 起点 count>0；没有 range 起点时取包含行首的
  最内层 range 的 count；
- 未执行函数仍出现在 V8 coverage 的函数表里（count=0），因此 D 不依赖测试
  是否加载某个分支；没有 coverage 文件则判不可判定（退出 2）。

同一扩展在两次测试运行（无显示 + Xvfb）里各有一份 JSON，按行取或合并。
"""

from __future__ import annotations

import argparse
import bisect
import glob
import json
import os
import re
import sys

IMPORT_REWRITES = [
    ("from 'gi://GLib'", "from './mock-glib.mjs'"),
    ("from 'gi://Gio'", "from './mock-gio.mjs'"),
    ("from 'gi://Meta'", "from './mock-meta.mjs'"),
    (
        "from 'resource:///org/gnome/shell/extensions/extension.js'",
        "from './mock-extension.mjs'",
    ),
]
PUNCT_CHARS = set("{}()[];,")


def executable_lines(source: str) -> list[int]:
    """按 JS 词法把“可执行代码行”与字面量/注释数据分开。

    - 注释、单双引号字符串、模板字面量的文本内容都不算代码行；
    - 模板里的 `${...}` 表达式是代码，按花括号深度回到模板文本；
    - 只由括号/分号/反引号组成的行不算可执行语句。
    """
    code_chars: dict[int, set[str]] = {}
    state = "code"
    expr_depths: list[int] = []
    line = 1
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if ch == "\n":
            if state == "line_comment":
                state = "code"
            line += 1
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
            if ch == "'":
                state = "single"
                i += 1
                continue
            if ch == '"':
                state = "double"
                i += 1
                continue
            if ch == "`":
                state = "template"
                i += 1
                continue
            if expr_depths:
                if ch == "{":
                    expr_depths[-1] += 1
                elif ch == "}":
                    if expr_depths[-1] == 0:
                        expr_depths.pop()
                        state = "template"
                        i += 1
                        continue
                    expr_depths[-1] -= 1
            if not ch.isspace():
                code_chars.setdefault(line, set()).add(ch)
            i += 1
            continue
        if state == "line_comment":
            if ch == "\n":
                state = "code"
            i += 1
            continue
        if state == "block_comment":
            if ch == "*" and nxt == "/":
                state = "code"
                i += 2
            else:
                i += 1
            continue
        if state in ("single", "double"):
            if ch == "\\":
                i += 2
                continue
            if (state == "single" and ch == "'") or (state == "double" and ch == '"'):
                state = "code"
            i += 1
            continue
        if state == "template":
            if ch == "\\":
                i += 2
                continue
            if ch == "`":
                state = "code"
                i += 1
                continue
            if ch == "$" and nxt == "{":
                expr_depths.append(0)
                state = "code"
                code_chars.setdefault(line, set()).add("$")
                i += 2
                continue
            i += 1
            continue
        raise AssertionError(state)

    result = []
    for number in sorted(code_chars):
        if any(ch not in PUNCT_CHARS for ch in code_chars[number]):
            result.append(number)
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description="把扩展的 V8 coverage 转成 lcov")
    parser.add_argument("--coverage-dir", required=True)
    parser.add_argument("--source", required=True, help="仓内相对路径的 extension.js")
    parser.add_argument("--lcov", required=True, help="输出 lcov 路径")
    args = parser.parse_args()

    source = open(args.source, encoding="utf-8").read()
    rewritten = source
    for old, new in IMPORT_REWRITES:
        if old not in rewritten:
            print(f"扩展 import 布局已变化，无法对齐 coverage：{old}", file=sys.stderr)
            return 2
        rewritten = rewritten.replace(old, new)

    lines = rewritten.splitlines()
    line_starts: list[int] = []
    offset = 0
    for line in rewritten.splitlines(keepends=True):
        line_starts.append(offset)
        offset += len(line)
    line_count = len(lines)

    runs: list[list[tuple[int, int, int]]] = []
    for path in glob.glob(os.path.join(args.coverage_dir, "*.json")):
        try:
            payload = json.load(open(path, encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        for script in payload.get("result", []):
            if not script.get("url", "").endswith("extension_under_test.mjs"):
                continue
            ranges = [
                (item["startOffset"], item["endOffset"], item["count"])
                for function in script.get("functions", [])
                for item in function.get("ranges", [])
            ]
            if ranges:
                runs.append(ranges)

    if not runs:
        print(
            f"没有找到扩展的 V8 coverage（{args.coverage_dir}）：扩展不可判定",
            file=sys.stderr,
        )
        return 2

    executable = executable_lines(rewritten)
    hit_lines: set[int] = set()
    for ranges in runs:
        for line in executable:
            start = line_starts[line - 1]
            end = line_starts[line] if line < line_count else len(rewritten) + 1
            inside = [item for item in ranges if item[0] <= start < item[1]]
            starting = [item for item in ranges if start <= item[0] < end]
            # 行内任一语句块执行即算命中；否则看包含行首的最内层块
            # （未执行函数的外层块 count 为 0，不会把整段误判为命中）。
            if any(item[2] > 0 for item in starting):
                hit_lines.add(line)
            elif inside:
                innermost = min(inside, key=lambda item: item[1] - item[0])
                if innermost[2] > 0:
                    hit_lines.add(line)

    denominator = len(executable)
    numerator = len(hit_lines)
    with open(args.lcov, "w", encoding="utf-8") as handle:
        handle.write(f"SF:{args.source}\n")
        for line in executable:
            handle.write(f"DA:{line},{1 if line in hit_lines else 0}\n")
        handle.write("end_of_record\n")

    print(f"JS 扩展行覆盖：N={numerator} D={denominator} = {numerator * 100 / denominator:.2f}%")
    return 0


if __name__ == "__main__":
    sys.exit(main())
