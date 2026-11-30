#!/usr/bin/env python3
"""Generate the agent route and source/document maps from the route registry."""

from __future__ import annotations

import argparse
import json
import posixpath
import re
from pathlib import Path

import doc_layout


def load_registry(repo: Path) -> dict:
    return json.loads((repo / doc_layout.ROUTES).read_text(encoding="utf-8"))


def link(repo: Path, target: str, from_path: str) -> str:
    return posixpath.relpath(target, posixpath.dirname(from_path)).replace(" ", "%20")


def render_routes(repo: Path, registry: dict) -> str:
    commit = registry.get("knowledge_commit", "")
    lines = [
        "# Agent 路由（生成）",
        "",
        "> 文档角色：generated-reference",
        "> 生命周期状态：generated",
        "> 当前真源：docs/agent-index/README.md",
        "> 生成器：scripts/codex/generate_agent_index.py",
        "> 摘要：由稳定 route 注册表生成的症状、入口、调用链、核心文档、机制和验证导航",
        "",
        "<!-- GENERATED: do not edit -->",
    ]
    for route in registry["routes"]:
        lines.extend([f"## `{route['id']}`：{route['title']}", ""])
        lines.append(f"**优先级**：`{route['priority']}`")
        lines.append("")
        lines.append(f"**症状**：{'、'.join(route['symptoms'])}")
        lines.append("")
        lines.append(f"**判别**：{route['when']}")
        lines.append("")
        lines.append("**入口**：" + "；".join(f"`{item}`" for item in route["entrypoints"]))
        lines.append("")
        lines.append(f"**完整调用链**：[{route['chain_doc']}]({link(repo, route['chain_doc'], doc_layout.ROUTES_PAGE)})")
        lines.append("")
        lines.append("**相关文档**：" + "；".join(f"[{item}]({link(repo, item, doc_layout.ROUTES_PAGE)})" for item in route["module_docs"]))
        lines.append("")
        lines.append("**机制引用**：" + "；".join(f"[{item}]({link(repo, item.split('#', 1)[0], doc_layout.ROUTES_PAGE)}{'#' + item.split('#', 1)[1] if '#' in item else ''})" for item in route["mechanics"]))
        lines.append("")
        refs = route.get("knowledge_refs") or []
        if refs:
            lines.append(f"**知识库原文（RIIC-knowledge @ {commit}）**：" + "；".join(f"`{item}`" for item in refs))
            lines.append("")
        lines.append("**验证**：" + "；".join(f"`{item}`" for item in route["verification"]))
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def mask_rust_noncode(
    text: str, *, keep_strings: bool = False
) -> tuple[str, str | None]:
    masked = list(text)

    def blank(start: int, end: int) -> None:
        for index in range(start, end):
            if text[index] != "\n":
                masked[index] = " "

    index = 0
    while index < len(text):
        if text.startswith("//", index):
            end = text.find("\n", index + 2)
            end = len(text) if end < 0 else end
            blank(index, end)
            index = end
            continue
        if text.startswith("/*", index):
            depth = 1
            end = index + 2
            while end < len(text) and depth:
                if text.startswith("/*", end):
                    depth += 1
                    end += 2
                elif text.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            if depth:
                return "", "unterminated Rust block comment"
            blank(index, end)
            index = end
            continue

        raw = re.match(r'(?:br|r)(?P<hashes>#{0,16})"', text[index:])
        if raw:
            delimiter = '"' + raw.group("hashes")
            content_start = index + raw.end()
            end = text.find(delimiter, content_start)
            if end < 0:
                return "", "unterminated Rust raw string"
            end += len(delimiter)
            if not keep_strings:
                blank(index, end)
            index = end
            continue

        if text[index] == '"':
            end = index + 1
            escaped = False
            while end < len(text):
                character = text[end]
                if character == '"' and not escaped:
                    end += 1
                    break
                if character == "\\" and not escaped:
                    escaped = True
                else:
                    escaped = False
                end += 1
            else:
                return "", "unterminated Rust string"
            if not keep_strings:
                blank(index, end)
            index = end
            continue

        character = re.match(r"'(?:\\.|[^'\\\n])'", text[index:])
        if character:
            end = index + character.end()
            if not keep_strings:
                blank(index, end)
            index = end
            continue
        index += 1

    return "".join(masked), None


def _scan_rust_string_or_char(text: str, index: int) -> tuple[str | None, int] | None:
    if text[index] == '"':
        end = index + 1
        escaped = False
        chars: list[str] = []
        while end < len(text):
            ch = text[end]
            if ch == '"' and not escaped:
                return "".join(chars), end + 1
            if ch == "\\" and not escaped:
                escaped = True
            else:
                escaped = False
            chars.append(ch)
            end += 1
        return None
    raw = re.match(r'(?:br|r)(?P<hashes>#{0,16})"', text[index:])
    if raw:
        delimiter = '"' + raw.group("hashes")
        content_start = index + raw.end()
        end = text.find(delimiter, content_start)
        if end < 0:
            return None
        return text[content_start:end], end + len(delimiter)
    char_lit = re.match(r"'(?:\\.|[^'\\\n])'", text[index:])
    if char_lit:
        return None, index + char_lit.end()
    return None


def cli_commands_from_masked(main_text: str) -> list[str]:
    marker = "match args[1].as_str()"
    start = main_text.find(marker)
    if start < 0:
        raise ValueError("cannot parse top-level CLI dispatch in main.rs")
    opening = main_text.find("{", start + len(marker))
    if opening < 0:
        raise ValueError("cannot parse top-level CLI dispatch block in main.rs")

    depth = 0
    index = opening
    closing = -1
    while index < len(main_text):
        scanned = _scan_rust_string_or_char(main_text, index)
        if scanned is not None:
            _, index = scanned
            continue
        ch = main_text[index]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                closing = index
                break
        index += 1
    if closing < 0:
        raise ValueError("cannot parse top-level CLI dispatch in main.rs")

    body = main_text[opening + 1 : closing]
    commands: set[str] = set()
    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    paren_is_grouping: list[bool] = []
    prev_nonspace = ""
    in_pattern = True
    in_guard = False
    pattern_strings: list[str] = []
    pattern_has_wildcard = False
    arm_has_block = False
    awaiting_arm_head = False

    i = 0
    n = len(body)
    while i < n:
        scanned = _scan_rust_string_or_char(body, i)
        if scanned is not None:
            literal, next_i = scanned
            if (
                literal is not None
                and in_pattern
                and not in_guard
                and brace_depth == 0
                and bracket_depth == 0
                and all(paren_is_grouping)
            ):
                pattern_strings.append(literal)
            prev_nonspace = '"' if literal is not None else "'"
            i = next_i
            continue

        ch = body[i]
        if in_pattern:
            if brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                if body.startswith("=>", i):
                    if not pattern_has_wildcard:
                        for cmd in pattern_strings:
                            if re.fullmatch(r"[a-z][a-z0-9-]*", cmd):
                                commands.add(cmd)
                    in_pattern = False
                    in_guard = False
                    pattern_strings.clear()
                    pattern_has_wildcard = False
                    paren_is_grouping.clear()
                    prev_nonspace = ""
                    arm_has_block = False
                    awaiting_arm_head = True
                    i += 2
                    continue
            if not in_guard and brace_depth == 0 and bracket_depth == 0:
                ident_match = re.match(r"[A-Za-z_][A-Za-z0-9_]*", body[i:])
                if ident_match:
                    word = ident_match.group(0)
                    if word == "if" and paren_depth == 0:
                        in_guard = True
                    elif word in {"other", "_"} and all(paren_is_grouping):
                        pattern_has_wildcard = True
                    prev_nonspace = word[-1]
                    i += len(word)
                    continue
            if ch == "{":
                brace_depth += 1
            elif ch == "}" and brace_depth > 0:
                brace_depth -= 1
            elif ch == "(":
                is_grouping = (
                    not in_guard
                    and brace_depth == 0
                    and bracket_depth == 0
                    and all(paren_is_grouping)
                    and prev_nonspace in {"", "|", "(", "@"}
                )
                paren_is_grouping.append(is_grouping)
                paren_depth += 1
            elif ch == ")" and paren_depth > 0:
                paren_depth -= 1
                if paren_is_grouping:
                    paren_is_grouping.pop()
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]" and bracket_depth > 0:
                bracket_depth -= 1
            if not ch.isspace():
                prev_nonspace = ch
            i += 1
            continue

        if awaiting_arm_head:
            if ch.isspace():
                i += 1
                continue
            awaiting_arm_head = False
            if ch == "{":
                arm_has_block = True
                brace_depth = 1
                i += 1
                continue

        if ch == "{":
            brace_depth += 1
        elif ch == "}":
            if brace_depth > 0:
                brace_depth -= 1
                if arm_has_block and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                    j = i + 1
                    while j < n and body[j].isspace():
                        j += 1
                    if j < n and body[j] == ",":
                        i = j + 1
                    else:
                        i += 1
                    in_pattern = True
                    paren_is_grouping.clear()
                    prev_nonspace = ""
                    continue
        elif ch == "(":
            paren_depth += 1
        elif ch == ")" and paren_depth > 0:
            paren_depth -= 1
        elif ch == "[":
            bracket_depth += 1
        elif ch == "]" and bracket_depth > 0:
            bracket_depth -= 1
        elif (
            ch == ","
            and not arm_has_block
            and brace_depth == 0
            and paren_depth == 0
            and bracket_depth == 0
        ):
            in_pattern = True
            paren_is_grouping.clear()
            prev_nonspace = ""
        i += 1

    if not commands:
        raise ValueError("cannot parse top-level CLI dispatch in main.rs")
    return sorted(commands)


def rust_modules(repo: Path) -> list[str]:
    raw = (repo / "crates/infra-core/src/lib.rs").read_text(encoding="utf-8")
    text, mask_err = mask_rust_noncode(raw)
    if mask_err:
        raise ValueError(f"cannot inspect lib.rs: {mask_err}")
    return sorted(set(re.findall(r"^pub mod ([a-z_]+);", text, re.MULTILINE)))


def cli_commands(repo: Path) -> list[str]:
    raw = (repo / "crates/infra-cli/src/main.rs").read_text(encoding="utf-8")
    text, mask_err = mask_rust_noncode(raw, keep_strings=True)
    if mask_err:
        raise ValueError(f"cannot inspect main.rs: {mask_err}")
    return cli_commands_from_masked(text)


def resolve_core_module_source(repo: Path, module: str) -> str:
    file_path = f"crates/infra-core/src/{module}.rs"
    mod_path = f"crates/infra-core/src/{module}/mod.rs"
    if (repo / file_path).is_file():
        return file_path
    if (repo / mod_path).is_file():
        return mod_path
    raise FileNotFoundError(f"cannot resolve Rust module source for {module}")


def resolve_cli_command_source(repo: Path, command: str) -> str:
    cmd_path = f"crates/infra-cli/src/commands/{command}.rs"
    if (repo / cmd_path).is_file():
        return f"{cmd_path}::{command}_cmd"
    return f"crates/infra-cli/src/main.rs::{command}_cmd"


def render_code_map(repo: Path, registry: dict) -> str:
    lines = [
        "# 代码与文档地图（生成）",
        "",
        "> 文档角色：generated-reference",
        "> 生命周期状态：generated",
        "> 当前真源：docs/agent-index/README.md",
        "> 生成器：scripts/codex/generate_agent_index.py",
        "> 摘要：从 Rust 公共模块、CLI dispatch 和 route 注册表生成的快速定位表",
        "",
        "<!-- GENERATED: do not edit -->",
        "## `infra-core` 公共模块",
        "",
        "| 模块 | 源码入口 | 当前路由 |",
        "|---|---|---|",
    ]
    for module in rust_modules(repo):
        refs = []
        for route in registry["routes"]:
            for entrypoint in route["entrypoints"]:
                source = entrypoint.split("::", 1)[0]
                parts = Path(source).parts
                if (
                    len(parts) >= 4
                    and parts[:3] == ("crates", "infra-core", "src")
                    and (parts[3] == module or Path(parts[3]).stem == module)
                ):
                    refs.append(route["id"])
                    break
        source_entry = resolve_core_module_source(repo, module)
        lines.append(f"| `{module}` | `{source_entry}` | {', '.join(f'`{x}`' for x in refs) or '见 docs/架构与核心调用链.md'} |")
    lines.extend(["", "## `infra-cli` 顶层命令", "", "| 命令 | 源码入口 | 当前路由 |", "|---|---|---|"])
    for command in cli_commands(repo):
        refs = [r["id"] for r in registry["routes"] if command in r["title"].lower() or command in json.dumps(r, ensure_ascii=False)]
        cmd_entry = resolve_cli_command_source(repo, command)
        lines.append(f"| `{command}` | `{cmd_entry}` | {', '.join(f'`{x}`' for x in refs) or '见 docs/接口与导出契约.md'} |")
    lines.extend(["", "## 注册调用链", "", "| 链 ID | 链路文档 |", "|---|---|"])
    for route in registry["routes"]:
        lines.append(f"| `{route['id']}` | [{route['chain_doc']}]({link(repo, route['chain_doc'], doc_layout.CODE_MAP_PAGE)}) |")
    return "\n".join(lines).rstrip() + "\n"


def expected_outputs(repo: Path, registry: dict) -> dict[Path, str]:
    return {
        repo / doc_layout.ROUTES_PAGE: render_routes(repo, registry),
        repo / doc_layout.CODE_MAP_PAGE: render_code_map(repo, registry),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    repo = args.repo_root.resolve()
    registry = load_registry(repo)
    outputs = expected_outputs(repo, registry)
    mismatches = []
    for path, expected in outputs.items():
        actual = path.read_text(encoding="utf-8") if path.exists() else ""
        if actual != expected:
            mismatches.append(path.relative_to(repo).as_posix())
        if not args.check:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(expected, encoding="utf-8")
    if mismatches and args.check:
        for item in mismatches:
            print(f"error: generated agent index drift: {item}")
        return 1
    print(f"{'FAIL' if mismatches and args.check else 'PASS'} agent_index routes={len(registry['routes'])}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
