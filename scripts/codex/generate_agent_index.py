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


def _match_rust_raw_string(text: str, index: int) -> tuple[int, int, int] | None:
    """Match a Rust raw string (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`).

    Returns `(content_start, content_end, token_end)` on match,
    `(-1, -1, -1)` if unterminated, or `None` if `index` does not start a raw string.
    """
    if index > 0 and (text[index - 1].isalnum() or text[index - 1] == "_"):
        return None
    raw = re.match(r'(?:br|cr|r)(?P<hashes>#*)"', text[index:])
    if not raw:
        return None
    delimiter = '"' + raw.group("hashes")
    content_start = index + raw.end()
    content_end = text.find(delimiter, content_start)
    if content_end < 0:
        return (-1, -1, -1)
    return (content_start, content_end, content_end + len(delimiter))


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

        raw_match = _match_rust_raw_string(text, index)
        if raw_match is not None:
            content_start, _, end = raw_match
            if content_start < 0:
                return "", "unterminated Rust raw string"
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
    raw_match = _match_rust_raw_string(text, index)
    if raw_match is not None:
        content_start, content_end, token_end = raw_match
        if content_start < 0:
            return None
        return text[content_start:content_end], token_end
    char_lit = re.match(r"'(?:\\.|[^'\\\n])'", text[index:])
    if char_lit:
        return None, index + char_lit.end()
    return None


def _skip_ws(text: str, pos: int) -> int:
    n = len(text)
    while pos < n and text[pos].isspace():
        pos += 1
    return pos


def _match_word_at(text: str, pos: int) -> tuple[str, int] | None:
    m = re.match(r"[A-Za-z_][A-Za-z0-9_]*", text[pos:])
    if not m:
        return None
    return m.group(0), pos + len(m.group(0))


def _consume_balanced_brace(code: str, open_pos: int) -> int:
    if open_pos >= len(code) or code[open_pos] != "{":
        raise ValueError("expected '{' while parsing Rust block in main.rs")
    depth = 0
    for idx in range(open_pos, len(code)):
        ch = code[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return idx + 1
    raise ValueError("unterminated Rust block in main.rs")


def _find_header_brace(code: str, start: int) -> int:
    """Scan a control-flow header (`if`/`while`/`for`/`match`) until its opening `{`.

    Raises `ValueError` if the header is empty (e.g. `if { cond } {}`) or ends in an
    operator/assignment/keyword token where the `{` could start a block sub-expression
    rather than the control-flow body.
    """
    paren_depth = 0
    bracket_depth = 0
    pos = start
    n = len(code)
    last_token = ""
    has_header_token = False
    while pos < n:
        ch = code[pos]
        if ch.isspace():
            pos += 1
            continue
        if ch == "(":
            paren_depth += 1
            has_header_token = True
            last_token = "("
            pos += 1
            continue
        if ch == ")":
            paren_depth -= 1
            if paren_depth < 0:
                raise ValueError("unbalanced ')' in match arm header in main.rs")
            last_token = ")"
            pos += 1
            continue
        if ch == "[":
            bracket_depth += 1
            has_header_token = True
            last_token = "["
            pos += 1
            continue
        if ch == "]":
            bracket_depth -= 1
            if bracket_depth < 0:
                raise ValueError("unbalanced ']' in match arm header in main.rs")
            last_token = "]"
            pos += 1
            continue
        if paren_depth == 0 and bracket_depth == 0:
            if ch == "{":
                if not has_header_token or last_token in {
                    "=", "&", "|", "!", "+", "-", "*", "/", "%", "^", "<", ">", ":", "?",
                    "in", "let", "if", "while", "for", "match", "unsafe", "async", "move", "const", "try", "loop",
                }:
                    raise ValueError(
                        "ambiguous block expression in control-flow match arm header in main.rs"
                    )
                return pos
            if ch == "," or code.startswith("=>", pos):
                raise ValueError("malformed control-flow match arm header in main.rs")
        word_info = _match_word_at(code, pos)
        if word_info is not None:
            word, next_pos = word_info
            has_header_token = True
            last_token = word
            pos = next_pos
            continue
        has_header_token = True
        last_token = ch
        pos += 1
    raise ValueError("unterminated control-flow match arm header in main.rs")


def _try_consume_block_arm(code: str, start: int) -> int | None:
    """Consume an `ExpressionWithBlock` at the start of a match arm, or return None."""
    n = len(code)
    pos = _skip_ws(code, start)
    if pos >= n:
        return None

    # Optional loop/block label: `'label:`
    label_match = re.match(r"'[A-Za-z_][A-Za-z0-9_]*\s*:", code[pos:])
    has_label = False
    if label_match:
        has_label = True
        pos = _skip_ws(code, pos + label_match.end())
        if pos >= n:
            raise ValueError("dangling label in match arm in main.rs")

    if code[pos] == "{":
        return _consume_balanced_brace(code, pos)

    word_info = _match_word_at(code, pos)
    if word_info is None:
        if has_label:
            raise ValueError("unsupported labeled match arm expression in main.rs")
        return None
    word, after_word = word_info

    if word in {"loop", "unsafe", "const", "try"}:
        brace_pos = _skip_ws(code, after_word)
        if brace_pos < n and code[brace_pos] == "{":
            return _consume_balanced_brace(code, brace_pos)
        if has_label or word == "loop":
            raise ValueError(f"expected block after '{word}' in match arm in main.rs")
        return None

    if word == "async":
        next_pos = _skip_ws(code, after_word)
        next_word = _match_word_at(code, next_pos)
        if next_word and next_word[0] == "move":
            next_pos = _skip_ws(code, next_word[1])
        if next_pos < n and code[next_pos] == "{":
            return _consume_balanced_brace(code, next_pos)
        return None

    if word in {"while", "for", "match"}:
        brace_pos = _find_header_brace(code, after_word)
        return _consume_balanced_brace(code, brace_pos)

    if word == "if":
        brace_pos = _find_header_brace(code, after_word)
        end_pos = _consume_balanced_brace(code, brace_pos)
        while True:
            probe = _skip_ws(code, end_pos)
            else_word = _match_word_at(code, probe)
            if not else_word or else_word[0] != "else":
                break
            after_else = _skip_ws(code, else_word[1])
            if after_else < n and code[after_else] == "{":
                end_pos = _consume_balanced_brace(code, after_else)
                break
            elif_word = _match_word_at(code, after_else)
            if elif_word and elif_word[0] == "if":
                brace_pos = _find_header_brace(code, elif_word[1])
                end_pos = _consume_balanced_brace(code, brace_pos)
                continue
            raise ValueError("malformed else branch in match arm in main.rs")
        return end_pos

    if has_label:
        raise ValueError(f"unsupported labeled match arm '{word}' in main.rs")
    return None


def _is_expr_continuation_after_block(code: str, pos: int) -> bool:
    """Return True if a token after a block expression continues the same expression."""
    if pos >= len(code):
        return False
    if code.startswith(("||", "&&", "==", "!=", "<=", ">=", "<<", ">>", ".."), pos):
        return True
    ch = code[pos]
    if ch in {".", "?", "+", "-", "*", "/", "%", "^", "&", "<", ">", "=", "!", ";", "["}:
        return True
    word_info = _match_word_at(code, pos)
    if word_info and word_info[0] == "as":
        return True
    return False


def cli_commands_from_masked(main_text: str) -> list[str]:
    code_only, code_err = mask_rust_noncode(main_text, keep_strings=False)
    if code_err:
        raise ValueError(f"cannot inspect main.rs: {code_err}")
    comment_free, comment_err = mask_rust_noncode(main_text, keep_strings=True)
    if comment_err:
        raise ValueError(f"cannot inspect main.rs: {comment_err}")

    dispatch_matches = list(
        re.finditer(r"\bmatch\s+args\s*\[\s*1\s*\]\s*\.as_str\s*\(\s*\)", code_only)
    )
    if len(dispatch_matches) != 1:
        raise ValueError(
            f"expected exactly one top-level CLI dispatch in main.rs, found {len(dispatch_matches)}"
        )

    opening = _skip_ws(code_only, dispatch_matches[0].end())
    if opening >= len(code_only) or code_only[opening] != "{":
        raise ValueError("cannot parse top-level CLI dispatch block in main.rs")
    closing = _consume_balanced_brace(code_only, opening) - 1

    code_body = code_only[opening + 1 : closing]
    text_body = comment_free[opening + 1 : closing]
    commands: set[str] = set()

    pos = 0
    n = len(code_body)
    while True:
        pos = _skip_ws(text_body, pos)
        if pos >= n:
            break

        # 0) Consume any leading outer attributes (`#[...]`) on the match arm
        while pos < n and text_body[pos] == code_body[pos] and code_body[pos] == "#":
            bracket_pos = _skip_ws(text_body, pos + 1)
            if bracket_pos >= n or code_body[bracket_pos] != "[":
                raise ValueError("unsupported '#' token before match arm pattern in main.rs")
            attr_depth = 0
            idx = bracket_pos
            while idx < n:
                if code_body[idx] == "[":
                    attr_depth += 1
                elif code_body[idx] == "]":
                    attr_depth -= 1
                    if attr_depth == 0:
                        pos = _skip_ws(text_body, idx + 1)
                        break
                idx += 1
            else:
                raise ValueError("unterminated Rust attribute before match arm pattern in main.rs")
            if pos >= n:
                raise ValueError("dangling Rust attribute without match arm in main.rs")

        # 1) Parse arm pattern until top-level `=>`
        brace_depth = 0
        paren_depth = 0
        bracket_depth = 0
        paren_is_grouping: list[bool] = []
        prev_nonspace = ""
        in_guard = False
        pattern_strings: list[str] = []
        pattern_has_wildcard = False
        found_arrow = False

        while pos < n:
            scanned = _scan_rust_string_or_char(text_body, pos)
            if scanned is not None:
                literal, next_pos = scanned
                if (
                    literal is not None
                    and not in_guard
                    and brace_depth == 0
                    and bracket_depth == 0
                    and all(paren_is_grouping)
                ):
                    pattern_strings.append(literal)
                prev_nonspace = '"' if literal is not None else "'"
                pos = next_pos
                continue

            if brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                if code_body.startswith("=>", pos):
                    found_arrow = True
                    pos += 2
                    break

            ch = code_body[pos]
            if not in_guard and brace_depth == 0 and bracket_depth == 0:
                word_info = _match_word_at(code_body, pos)
                if word_info is not None:
                    word, next_pos = word_info
                    if word == "if" and paren_depth == 0:
                        in_guard = True
                    elif word == "_" and all(paren_is_grouping):
                        pattern_has_wildcard = True
                    elif word == "other" and all(paren_is_grouping):
                        after_word = _skip_ws(text_body, next_pos)
                        if not (after_word < n and code_body[after_word] == "@"):
                            pattern_has_wildcard = True
                    prev_nonspace = word[-1]
                    pos = next_pos
                    continue

            if (
                ch == ","
                and not in_guard
                and brace_depth == 0
                and paren_depth == 0
                and bracket_depth == 0
            ):
                raise ValueError("unexpected ',' in match arm pattern in main.rs")

            if ch == "{":
                if (
                    brace_depth == 0
                    and paren_depth == 0
                    and bracket_depth == 0
                    and prev_nonspace == ""
                ):
                    raise ValueError("unexpected '{' at start of match arm pattern in main.rs")
                brace_depth += 1
            elif ch == "}":
                brace_depth -= 1
                if brace_depth < 0:
                    raise ValueError("unbalanced '}' in match arm pattern in main.rs")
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
            elif ch == ")":
                paren_depth -= 1
                if paren_depth < 0:
                    raise ValueError("unbalanced ')' in match arm pattern in main.rs")
                if paren_is_grouping:
                    paren_is_grouping.pop()
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth -= 1
                if bracket_depth < 0:
                    raise ValueError("unbalanced ']' in match arm pattern in main.rs")
            if not ch.isspace():
                prev_nonspace = ch
            pos += 1

        if not found_arrow:
            raise ValueError("unterminated match arm pattern in main.rs")

        if not pattern_has_wildcard:
            for cmd in pattern_strings:
                if re.fullmatch(r"[a-z][a-z0-9-]*", cmd):
                    commands.add(cmd)

        # 2) Parse arm expression until arm boundary (block end or top-level `,`)
        pos = _skip_ws(text_body, pos)
        if pos >= n:
            raise ValueError("missing match arm expression in main.rs")

        block_end = (
            _try_consume_block_arm(code_body, pos)
            if text_body[pos] == code_body[pos]
            else None
        )
        if block_end is not None:
            next_pos = _skip_ws(text_body, block_end)
            if next_pos >= n:
                pos = n
                break
            if code_body[next_pos] == "{":
                raise ValueError(
                    "ambiguous '{' immediately after block match arm expression in main.rs"
                )
            if code_body[next_pos] == ",":
                pos = next_pos + 1
                continue
            if not (
                text_body[next_pos] == code_body[next_pos]
                and _is_expr_continuation_after_block(code_body, next_pos)
            ):
                pos = next_pos
                continue
            pos = next_pos

        brace_depth = 0
        paren_depth = 0
        bracket_depth = 0
        angle_depth = 0
        while pos < n:
            ch = code_body[pos]
            if (
                brace_depth == 0
                and paren_depth == 0
                and bracket_depth == 0
                and angle_depth == 0
            ):
                if ch == ",":
                    pos += 1
                    break
                if code_body.startswith("=>", pos):
                    raise ValueError(
                        "cannot reliably determine match arm boundary before '=>' in main.rs"
                    )
            if code_body.startswith("::<", pos):
                angle_depth += 1
                pos += 3
                continue
            if angle_depth > 0:
                if code_body.startswith("=>", pos):
                    raise ValueError("unclosed generic argument list before '=>' in main.rs")
                if code_body.startswith("->", pos):
                    pos += 2
                    continue
                if ch == "<":
                    angle_depth += 1
                    pos += 1
                    continue
                if ch == ">":
                    angle_depth -= 1
                    pos += 1
                    continue
            if ch == "{":
                brace_depth += 1
            elif ch == "}":
                brace_depth -= 1
                if brace_depth < 0:
                    raise ValueError("unbalanced '}' in match arm expression in main.rs")
            elif ch == "(":
                paren_depth += 1
            elif ch == ")":
                paren_depth -= 1
                if paren_depth < 0:
                    raise ValueError("unbalanced ')' in match arm expression in main.rs")
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth -= 1
                if bracket_depth < 0:
                    raise ValueError("unbalanced ']' in match arm expression in main.rs")
            pos += 1

        if brace_depth != 0 or paren_depth != 0 or bracket_depth != 0 or angle_depth != 0:
            raise ValueError("unterminated match arm expression in main.rs")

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
    return cli_commands_from_masked(raw)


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
