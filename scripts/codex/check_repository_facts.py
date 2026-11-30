#!/usr/bin/env python3
"""Check repository-wide stable documentation, lifecycle, knowledge source, and CLI facts."""

from __future__ import annotations

import argparse
import ast
import html
import json
import os
import re
import subprocess
import sys
import unicodedata
from pathlib import Path
from urllib.parse import unquote

import docs_inventory
import doc_layout
import generate_agent_index
from check_feedback_evidence import check_tracking


PINNED_KNOWLEDGE_COMMIT = "99048696e8a8abc249c8fc3d858962383ddb5c77"
DEFAULT_KB_REPO_CANDIDATES = (
    Path(r"C:\Users\KnightCode\WorkBuddy\2026-11-06-19-26-21\RIIC-knowledge"),
    Path("/mnt/c/Users/KnightCode/WorkBuddy/2026-11-06-19-26-21/RIIC-knowledge"),
)


INDEX_RETRIEVAL_FACTS = (
    "[Agent 路由](生成索引/Agent路由.md)",
    "[代码与文档地图](生成索引/代码与文档地图.md)",
    "[文档目录](生成索引/文档目录.md)",
    "[机制防错与知识库引用](机制防错与知识库引用.md)",
    "docs/agent-index/routes.json",
    "query_project_knowledge.py --query",
)


PROJECT_MAP_PROTECTED_FACTS = (
    "`crates/infra-cli/src/commands/plan_compute.rs`",
    "`data/orchestration_rules.json`",
    "`data/producer_rules.json`",
    "`scripts/assert_rotation_invariants.py`",
    "docs/ARCHIVE/legacy-v2-docs/",
)


STALE_PATTERNS = (
    ("stale_knowledge_repo", re.compile("arknights-" + "base-vault", re.IGNORECASE)),
    ("stale_knowledge_owner", re.compile("lej" + "ciy", re.IGNORECASE)),
    (
        "stale_knowledge_sha",
        re.compile(r"(?<![0-9a-fA-F])977b" + r"6ab0(?:[0-9a-fA-F]{0,32})?(?![0-9a-fA-F])", re.IGNORECASE),
    ),
    ("stale_legacy_systems", re.compile(r"base_" + r"systems\.json")),
)


_mask_rust_noncode = generate_agent_index.mask_rust_noncode


def _extract_rust_match_body(text: str, marker: str) -> tuple[str, str | None]:
    masked, mask_error = _mask_rust_noncode(text)
    if mask_error:
        return "", mask_error
    if masked.count(marker) != 1:
        return "", f"expected exactly one Rust match marker: {marker}"

    marker_start = masked.find(marker)
    opening = masked.find("{", marker_start + len(marker))
    if opening < 0:
        return "", f"Rust match marker has no block: {marker}"
    depth = 0
    for index in range(opening, len(masked)):
        if masked[index] == "{":
            depth += 1
        elif masked[index] == "}":
            depth -= 1
            if depth == 0:
                return text[opening + 1 : index], None
    return "", f"Rust match block is unclosed: {marker}"


def _top_level_arm_position(body: str, arm: str) -> tuple[int | None, str | None]:
    positions, position_error = _top_level_match_positions(
        body, re.compile(rf"^[ \t]*{re.escape(arm)}[ \t]*=>", re.MULTILINE)
    )
    if position_error:
        return None, position_error
    if positions:
        return positions[0], None
    return None, f"Rust match has no top-level {arm} fallback"


def _top_level_match_positions(
    body: str, pattern: re.Pattern[str]
) -> tuple[list[int], str | None]:
    masked, mask_error = _mask_rust_noncode(body)
    if mask_error:
        return [], mask_error
    comment_free, comment_error = _mask_rust_noncode(body, keep_strings=True)
    if comment_error:
        return [], comment_error
    depth = 0
    depth_at: list[int] = []
    for character in masked:
        depth_at.append(depth)
        if character == "{":
            depth += 1
        elif character == "}":
            depth -= 1
    return [
        match.start()
        for match in pattern.finditer(comment_free)
        if depth_at[match.start()] == 0
    ], None


def parse_profile_actions(text: str) -> tuple[set[str], str | None]:
    marker = "match args.first().map(String::as_str)"
    match_body, block_error = _extract_rust_match_body(text, marker)
    if block_error:
        return set(), block_error
    fallback, fallback_error = _top_level_arm_position(match_body, "_")
    if fallback_error or fallback is None:
        return set(), fallback_error
    match_body = match_body[:fallback]
    arm_re = re.compile(
        r'^\s*Some\(\s*"([a-z][a-z-]*)"\s*\)\s*=>', re.MULTILINE
    )
    arm_positions, arm_error = _top_level_match_positions(match_body, arm_re)
    if arm_error:
        return set(), arm_error
    comment_free, comment_error = _mask_rust_noncode(match_body, keep_strings=True)
    if comment_error:
        return set(), comment_error
    actions = {
        arm.group(1)
        for position in arm_positions
        if (arm := arm_re.match(comment_free, position))
    }
    if not actions:
        return set(), "profile action match has no actions"
    return actions, None


def _markdown_heading_text(value: str) -> str:
    value = re.sub(r"!\[([^]]*)\]\([^)]*\)", r"\1", value)
    value = re.sub(r"\[([^]]+)\]\([^)]*\)", r"\1", value)
    value = re.sub(r"<[^>]+>", "", value)
    value = html.unescape(value)
    value = re.sub(r"\\([\\`*{}\[\]()#+.!_>~-])", r"\1", value)
    return value.replace("`", "").strip()


def _github_slug(value: str) -> str:
    """Approximate GitHub's heading slugger for Unicode prose headings."""
    value = re.sub(r"\s+", " ", _markdown_heading_text(value).lower())
    kept: list[str] = []
    for character in value:
        category = unicodedata.category(character)
        if character in {"-", " "} or category.startswith(("L", "N", "M")) or category == "Pc":
            kept.append(character)
    return "".join(kept).strip().replace(" ", "-")


def _markdown_anchors(text: str) -> set[str]:
    anchors: set[str] = set()
    heading_counts: dict[str, int] = {}
    headings: list[str] = []
    lines = text.splitlines()
    fence_character: str | None = None
    fence_length = 0
    for index, line in enumerate(lines):
        fence = re.match(r"^ {0,3}(`{3,}|~{3,})(.*)$", line)
        if fence_character is not None:
            if (
                fence
                and fence.group(1)[0] == fence_character
                and len(fence.group(1)) >= fence_length
                and not fence.group(2).strip()
            ):
                fence_character = None
                fence_length = 0
            continue
        if fence:
            fence_character = fence.group(1)[0]
            fence_length = len(fence.group(1))
            continue

        anchors.update(
            match.group(1)
            for match in re.finditer(r"\b(?:id|name)\s*=\s*[\"']([^\"']+)[\"']", line, re.IGNORECASE)
        )
        heading = re.match(r"^ {0,3}#{1,6}[ \t]+(.+?)[ \t]*#*[ \t]*$", line)
        if heading:
            headings.append(heading.group(1))
            continue
        if index + 1 < len(lines) and line.strip():
            underline = re.match(r"^ {0,3}(?:=+|-+)[ \t]*$", lines[index + 1])
            if underline and not line.lstrip().startswith(("#", "|", ">", "- ", "* ", "+ ")):
                headings.append(line.strip())

    for heading in headings:
        base = _github_slug(heading)
        if not base:
            continue
        occurrence = heading_counts.get(base, 0)
        anchors.add(base if occurrence == 0 else f"{base}-{occurrence}")
        heading_counts[base] = occurrence + 1
    return anchors


def _markdown_link_inputs(repo: Path, documents: list[str]) -> list[str]:
    paths = {
        doc
        for doc in documents
        if not doc.startswith("docs/ARCHIVE/") or Path(doc).parent.as_posix() == doc_layout.ARCHIVE_ROOT
    }
    for name in ("README.md", "AGENTS.md", "CLAUDE.md", "CONTRIBUTING.md"):
        if (repo / name).is_file():
            paths.add(name)
    contracts = repo / "contracts"
    if contracts.is_dir():
        paths.update(path.relative_to(repo).as_posix() for path in contracts.rglob("*.md"))
    return sorted(paths)


def check_markdown_links(repo: Path, documents: list[str]) -> list[str]:
    errors: list[str] = []
    repo_root = repo.resolve()
    link_re = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
    anchor_cache: dict[Path, set[str]] = {}
    for document in _markdown_link_inputs(repo, documents):
        path = repo / document
        if path.suffix.lower() != ".md" or not path.is_file():
            continue
        text = path.read_text(encoding="utf-8")
        for raw_target in link_re.findall(text):
            target = raw_target.strip()
            if target.startswith("<") and ">" in target:
                target = target[1 : target.index(">")]
            else:
                target = target.split(" ", 1)[0]
            if (
                not target
                or target.startswith("//")
                or re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:", target)
            ):
                continue
            local_raw, separator, fragment_raw = target.partition("#")
            local = unquote(local_raw)
            if local:
                if local.startswith("/"):
                    target_path = (repo_root / local.lstrip("/")).resolve(strict=False)
                else:
                    target_path = (path.parent / local).resolve(strict=False)
            else:
                target_path = path.resolve(strict=False)
            if not target_path.is_relative_to(repo_root):
                errors.append(f"Markdown link escapes repository in {document}: {raw_target}")
                continue
            if not target_path.exists():
                errors.append(f"broken Markdown link in {document}: {raw_target}")
                continue
            if not separator or not fragment_raw or target_path.suffix.lower() != ".md":
                continue
            anchors = anchor_cache.get(target_path)
            if anchors is None:
                anchors = _markdown_anchors(target_path.read_text(encoding="utf-8"))
                anchor_cache[target_path] = anchors
            fragment = unquote(fragment_raw)
            if fragment not in anchors:
                errors.append(f"broken Markdown fragment in {document}: {raw_target}")
    return errors


def check_cli_help_map(repo: Path) -> list[str]:
    errors: list[str] = []
    main_path = repo / "crates/infra-cli/src/main.rs"
    layout_path = repo / "crates/infra-cli/src/commands/layout.rs"
    map_path = repo / doc_layout.PROJECT_MAP
    for path in (main_path, layout_path, map_path):
        if not path.is_file():
            return [f"cli-help-map input is missing: {path}"]

    main_raw = main_path.read_text(encoding="utf-8")
    layout_raw = layout_path.read_text(encoding="utf-8")
    main_text, main_mask_err = _mask_rust_noncode(main_raw, keep_strings=True)
    if main_mask_err:
        return [f"cannot inspect main.rs: {main_mask_err}"]
    layout_text, layout_mask_err = _mask_rust_noncode(layout_raw, keep_strings=True)
    if layout_mask_err:
        return [f"cannot inspect layout.rs: {layout_mask_err}"]
    map_text = map_path.read_text(encoding="utf-8")
    try:
        source_commands = set(generate_agent_index.cli_commands_from_masked(main_text))
    except ValueError:
        return ["cannot parse top-level CLI dispatch in main.rs"]

    section_start = map_text.find("## `infra-cli` 命令")
    if section_start < 0:
        return ["cannot find infra-cli command section in PROJECT_MAP.md"]
    next_heading = re.search(r"\n#{2,3} ", map_text[section_start + 1 :])
    section_end = section_start + 1 + next_heading.start() if next_heading else len(map_text)
    section = map_text[section_start:section_end]
    doc_commands: set[str] = set()
    doc_layout_commands: set[str] = set()
    for line in section.splitlines():
        if not line.startswith("|"):
            continue
        in_code = False
        column_end = None
        for index, character in enumerate(line[1:], start=1):
            if character == "`":
                in_code = not in_code
            elif character == "|" and not in_code:
                column_end = index
                break
        if column_end is None:
            continue
        for value in re.findall(r"`([^`]+)`", line[1:column_end]):
            words = value.split()
            if not words or words[0].startswith("-"):
                continue
            doc_commands.add(words[0])
            if words[0] == "layout" and len(words) > 1:
                doc_layout_commands.add(words[1])

    source_layout_commands = set(re.findall(r'Some\("([a-z][a-z0-9-]*)"\)\s*=>', layout_text))
    usage_commands = set(re.findall(r"infra-cli ([a-z][a-z0-9-]*)", main_text))
    usage_layout_commands = set(re.findall(r"infra-cli layout ([a-z][a-z0-9-]*)", main_text))
    if source_commands != doc_commands:
        errors.append(
            f"top-level CLI map mismatch: source_only={sorted(source_commands - doc_commands)} "
            f"docs_only={sorted(doc_commands - source_commands)}"
        )
    if source_commands != usage_commands:
        errors.append(
            f"top-level usage/dispatch mismatch: source_only={sorted(source_commands - usage_commands)} "
            f"usage_only={sorted(usage_commands - source_commands)}"
        )
    if source_layout_commands != doc_layout_commands:
        errors.append(
            f"layout CLI map mismatch: source_only={sorted(source_layout_commands - doc_layout_commands)} "
            f"docs_only={sorted(doc_layout_commands - source_layout_commands)}"
        )
    if source_layout_commands != usage_layout_commands:
        errors.append(
            f"layout usage/dispatch mismatch: source_only={sorted(source_layout_commands - usage_layout_commands)} "
            f"usage_only={sorted(usage_layout_commands - source_layout_commands)}"
        )
    return errors


def check_project_map_owner_contract(repo: Path) -> list[str]:
    errors: list[str] = []
    lib_path = repo / "crates/infra-core/src/lib.rs"
    profile_path = repo / "crates/infra-cli/src/commands/profile.rs"
    map_path = repo / doc_layout.PROJECT_MAP
    for path in (lib_path, profile_path, map_path):
        if not path.is_file():
            return [f"project-map owner input is missing: {path}"]

    lib_text = lib_path.read_text(encoding="utf-8")
    profile_text = profile_path.read_text(encoding="utf-8")
    map_text = map_path.read_text(encoding="utf-8")
    source_modules = set(re.findall(r"^pub mod ([a-z_]+);", lib_text, re.MULTILINE))
    section_start = map_text.find("## `infra-core` 模块索引")
    if section_start < 0:
        return ["cannot find infra-core module section in PROJECT_MAP.md"]
    section_tail = map_text[section_start + 1 :]
    next_heading = re.search(r"\n#{2,3} ", section_tail)
    section_end = section_start + 1 + next_heading.start() if next_heading else len(map_text)
    section = map_text[section_start:section_end]
    documented_modules = set(
        re.findall(r"^\| `([a-z_]+)` \|", section, flags=re.MULTILINE)
    )
    if source_modules != documented_modules:
        errors.append(
            "infra-core module map mismatch: "
            f"source_only={sorted(source_modules - documented_modules)} "
            f"docs_only={sorted(documented_modules - source_modules)}"
        )

    repo_root = repo.resolve()

    def check_table_source_paths(table_section: str, table_label: str) -> None:
        for line in table_section.splitlines():
            if not line.startswith("| `"):
                continue
            cells = [cell.strip() for cell in line.strip("|").split("|")]
            if len(cells) < 2:
                continue
            path_match = re.fullmatch(r"`([^`]+)`", cells[1])
            if not path_match:
                errors.append(
                    f"PROJECT_MAP.md {table_label} row missing backticked source path: {line}"
                )
                continue
            entry_path = path_match.group(1)
            resolved_entry = (repo_root / entry_path).resolve(strict=False)
            if not resolved_entry.is_relative_to(repo_root) or not resolved_entry.is_file():
                errors.append(
                    f"PROJECT_MAP.md {table_label} source entry does not exist: {entry_path}"
                )
                continue
            if table_label == "infra-core":
                mod_match = re.fullmatch(r"`([a-z_]+)`", cells[0])
                if mod_match:
                    mod_name = mod_match.group(1)
                    expected_paths = {
                        f"crates/infra-core/src/{mod_name}.rs",
                        f"crates/infra-core/src/{mod_name}/mod.rs",
                    }
                    if entry_path not in expected_paths:
                        errors.append(
                            f"PROJECT_MAP.md {table_label} path mismatch for {mod_name}: {entry_path}"
                        )
            elif table_label == "infra-cli":
                cmd_match = re.search(r"`([^`]+)`", cells[0])
                if cmd_match:
                    top_cmd = cmd_match.group(1).split()[0]
                    cmd_file = f"crates/infra-cli/src/commands/{top_cmd}.rs"
                    expected_path = (
                        cmd_file
                        if (repo_root / cmd_file).is_file()
                        else "crates/infra-cli/src/main.rs"
                    )
                    if entry_path != expected_path:
                        errors.append(
                            f"PROJECT_MAP.md {table_label} path mismatch for {top_cmd}: "
                            f"expected {expected_path}, got {entry_path}"
                        )

    check_table_source_paths(section, "infra-core")

    command_start = map_text.find("## `infra-cli` 命令")
    command_tail = map_text[command_start + 1 :] if command_start >= 0 else ""
    command_heading = re.search(r"\n#{2,3} ", command_tail)
    command_end = (
        command_start + 1 + command_heading.start()
        if command_start >= 0 and command_heading
        else len(map_text)
    )
    command_section = map_text[command_start:command_end] if command_start >= 0 else ""
    check_table_source_paths(command_section, "infra-cli")

    def documented_actions(command: str) -> set[str]:
        actions: set[str] = set()
        for value in re.findall(r"`([^`]+)`", command_section):
            words = value.split(maxsplit=1)
            if len(words) == 2 and words[0] == command:
                actions.update(re.findall(r"[a-z][a-z-]*", words[1]))
        return actions

    source_profile_actions, profile_parse_error = parse_profile_actions(profile_text)
    if profile_parse_error:
        errors.append(profile_parse_error)
    else:
        usage_profile_actions = set(
            re.findall(r"infra-cli profile ([a-z][a-z-]*)", profile_text)
        )
        if source_profile_actions != usage_profile_actions:
            errors.append(
                "profile source/help mismatch: "
                f"source_only={sorted(source_profile_actions - usage_profile_actions)} "
                f"help_only={sorted(usage_profile_actions - source_profile_actions)}"
            )
        doc_profile_actions = documented_actions("profile")
        if source_profile_actions != doc_profile_actions:
            errors.append(
                "profile CLI map mismatch: "
                f"source_only={sorted(source_profile_actions - doc_profile_actions)} "
                f"docs_only={sorted(doc_profile_actions - source_profile_actions)}"
            )

    errors.extend(check_project_map_protected_facts(map_text))
    for stale in ("commands/bake.rs", "expect_shortcut", "tests/fixtures/"):
        if stale in map_text:
            errors.append(f"PROJECT_MAP.md retains stale owner fact: {stale}")
    return errors


def check_project_map_protected_facts(map_text: str) -> list[str]:
    return [
        f"PROJECT_MAP.md is missing current owner fact: {fact}"
        for fact in PROJECT_MAP_PROTECTED_FACTS
        if fact not in map_text
    ]


def check_navigation_contract(repo: Path) -> list[str]:
    errors: list[str] = []
    agents_path = repo / "AGENTS.md"
    index_path = repo / doc_layout.INDEX
    for path in (agents_path, index_path):
        if not path.is_file():
            return [f"navigation contract input is missing: {path}"]

    agents_text = agents_path.read_text(encoding="utf-8")
    index_text = index_path.read_text(encoding="utf-8")
    if "根 `AGENTS.md` 是任务分类、真源顺序和项目硬门禁的唯一入口" not in agents_text:
        errors.append("AGENTS.md does not declare the unique task-classification boundary")
    if "本文不维护第二份分类表" not in index_text:
        errors.append("INDEX.md does not defer task classification to AGENTS.md")
    if "## 按任务意图进入" in index_text:
        errors.append("INDEX.md retains an intent-classification table")
    project_skill_link = r"\(\.\./\.agents/skills/[^)]+/SKILL\.md(?:#[^)]*)?\)"
    project_skill_id = r"\b(?:arknights|gongsun)-[a-z][a-z-]+\b"
    if re.search(project_skill_link, index_text) or re.search(project_skill_id, index_text):
        errors.append("INDEX.md routes project Skills directly instead of deferring to AGENTS.md")
    for fact in INDEX_RETRIEVAL_FACTS:
        if fact not in index_text:
            errors.append(f"INDEX.md is missing bounded owner retrieval route: {fact}")

    for core_doc in doc_layout.CORE_DOCS:
        if core_doc == doc_layout.INDEX:
            continue
        link = f"({Path(core_doc).relative_to('docs').as_posix()})"
        if link not in index_text:
            errors.append(f"INDEX.md does not route to core doc: {core_doc}")
    if "(ARCHIVE/README.md)" not in index_text:
        errors.append("INDEX.md does not route to ARCHIVE/README.md")

    section_reference = re.compile(r"AGENTS\.md[^\n]*§")
    for root in (repo / "docs", repo / "data"):
        for path in root.rglob("*.md"):
            relative = path.relative_to(repo).as_posix()
            if relative.startswith("docs/ARCHIVE/"):
                continue
            for line_no, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
                if section_reference.search(line):
                    errors.append(f"fragile AGENTS section-number reference: {relative}:{line_no}")
    return errors


def _has_pinned_kb_commit(repo_path: Path) -> bool:
    if not repo_path.is_dir():
        return False
    proc = subprocess.run(
        ["git", "-C", str(repo_path), "rev-parse", "--verify", f"{PINNED_KNOWLEDGE_COMMIT}^{{commit}}"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    return proc.returncode == 0


def resolve_knowledge_repo(kb_repo: Path | None = None) -> tuple[Path | None, str | None]:
    if kb_repo is not None:
        if _has_pinned_kb_commit(kb_repo):
            return kb_repo, None
        return None, f"RIIC-knowledge repository does not contain pinned commit {PINNED_KNOWLEDGE_COMMIT}: {kb_repo}"
    env_dir = os.environ.get("RIIC_KNOWLEDGE_DIR", "").strip()
    if env_dir:
        candidate = Path(env_dir)
        if _has_pinned_kb_commit(candidate):
            return candidate, None
        return None, f"RIIC_KNOWLEDGE_DIR does not contain pinned commit {PINNED_KNOWLEDGE_COMMIT}: {env_dir}"
    for candidate in DEFAULT_KB_REPO_CANDIDATES:
        if _has_pinned_kb_commit(candidate):
            return candidate, None
    return None, None


def _check_pinned_knowledge_consistency(repo: Path, knowledge_commit: str) -> tuple[list[str], set[str]]:
    errors: list[str] = []
    kb_object_paths: set[str] = set()
    if knowledge_commit != PINNED_KNOWLEDGE_COMMIT:
        errors.append(
            f"Agent route registry knowledge_commit must equal pinned commit {PINNED_KNOWLEDGE_COMMIT}: {knowledge_commit!r}"
        )

    mech_path = repo / "docs/机制防错与知识库引用.md"
    if not mech_path.is_file():
        errors.append("missing canonical mechanics bridge doc: docs/机制防错与知识库引用.md")
    else:
        mech_text = mech_path.read_text(encoding="utf-8")
        pinned_decl = re.search(r"固定核验提交（40 位 SHA）[^\n]*`([0-9a-f]{40})`", mech_text)
        if not pinned_decl:
            errors.append("docs/机制防错与知识库引用.md missing pinned 40-char knowledge commit declaration")
        elif pinned_decl.group(1) != PINNED_KNOWLEDGE_COMMIT:
            errors.append(
                f"docs/机制防错与知识库引用.md declared commit {pinned_decl.group(1)} != {PINNED_KNOWLEDGE_COMMIT}"
            )
        for ref_commit in re.findall(r"RIIC-knowledge@([0-9a-f]{7,40})", mech_text):
            if not PINNED_KNOWLEDGE_COMMIT.startswith(ref_commit):
                errors.append(
                    f"docs/机制防错与知识库引用.md contains unpinned RIIC-knowledge commit ref: {ref_commit}"
                )
        for raw_ref in re.findall(r"RIIC-knowledge(?:@[0-9a-f]+[:/]|/)(docs/[^\s`），)。]+)", mech_text):
            rel_path = raw_ref.split("#", 1)[0]
            if "{" not in rel_path and "}" not in rel_path and ".." not in Path(rel_path).parts:
                kb_object_paths.add(rel_path)

    agents_path = repo / "AGENTS.md"
    if not agents_path.is_file():
        errors.append("missing root AGENTS.md")
    else:
        agents_text = agents_path.read_text(encoding="utf-8")
        agents_commits = set(re.findall(r"固定核验提交\s*`([0-9a-f]{40})`", agents_text))
        agents_commits.update(re.findall(r"RIIC-knowledge@([0-9a-f]{40})", agents_text))
        if PINNED_KNOWLEDGE_COMMIT not in agents_commits:
            errors.append(f"AGENTS.md missing pinned 40-char RIIC-knowledge commit {PINNED_KNOWLEDGE_COMMIT}")
        for ref_commit in re.findall(r"RIIC-knowledge@([0-9a-f]{7,40})", agents_text):
            if not PINNED_KNOWLEDGE_COMMIT.startswith(ref_commit):
                errors.append(f"AGENTS.md contains unpinned RIIC-knowledge commit ref: {ref_commit}")

    rec_path = repo / "data/training_recommendations.json"
    if not rec_path.is_file():
        errors.append("missing data/training_recommendations.json")
    else:
        try:
            rec_data = json.loads(rec_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError) as error:
            errors.append(f"invalid data/training_recommendations.json: {error}")
        else:
            for rule in rec_data.get("rules", []):
                rule_id = rule.get("id", "?")
                for ev in rule.get("evidence", []):
                    ev_path = ev.get("path", "")
                    if "RIIC-knowledge" not in ev_path:
                        continue
                    match = re.fullmatch(
                        r"Closure-RIIC/RIIC-knowledge@([0-9a-f]{40}):(docs/[^#\s]+)(?:#.*)?",
                        ev_path,
                    )
                    if not match:
                        errors.append(
                            f"training_recommendations rule {rule_id} has invalid RIIC-knowledge ref: {ev_path!r}"
                        )
                        continue
                    ev_commit, rel_path = match.groups()
                    if ev_commit != PINNED_KNOWLEDGE_COMMIT:
                        errors.append(
                            f"training_recommendations rule {rule_id} commit {ev_commit} != {PINNED_KNOWLEDGE_COMMIT}"
                        )
                    elif ".." in Path(rel_path).parts:
                        errors.append(
                            f"training_recommendations rule {rule_id} path escapes docs/: {rel_path!r}"
                        )
                    else:
                        kb_object_paths.add(rel_path)

    return errors, kb_object_paths


def check_agent_index(
    repo: Path,
    *,
    kb_repo: Path | None = None,
    require_kb_repo: bool = False,
) -> list[str]:
    """Check generated Agent navigation without rewriting it."""
    errors: list[str] = []
    registry_path = repo / doc_layout.ROUTES
    if not registry_path.is_file():
        return [f"missing machine-readable Agent route registry: {doc_layout.ROUTES}"]
    try:
        registry = generate_agent_index.load_registry(repo)
    except (OSError, UnicodeError, ValueError) as error:
        return [f"invalid Agent route registry: {error}"]
    if registry.get("schema") != 1:
        errors.append(f"unsupported Agent route registry schema: {registry.get('schema')!r}")
    knowledge_commit = registry.get("knowledge_commit", "")
    if not isinstance(knowledge_commit, str) or not re.fullmatch(r"[0-9a-f]{40}", knowledge_commit):
        errors.append("Agent route registry requires a 40-character lowercase knowledge_commit")
    kb_errors, kb_object_paths = _check_pinned_knowledge_consistency(repo, str(knowledge_commit))
    errors.extend(kb_errors)
    routes = registry.get("routes")
    if not isinstance(routes, list):
        return errors + ["Agent route registry routes must be a list"]
    expected = generate_agent_index.expected_outputs(repo, registry)
    for path, content in expected.items():
        if not path.is_file():
            errors.append(f"missing generated Agent index: {path.relative_to(repo)}")
        elif path.read_text(encoding="utf-8") != content:
            errors.append(f"generated Agent index drift: {path.relative_to(repo)}")
    seen_ids: set[str] = set()
    required_fields = {
        "id", "title", "symptoms", "entrypoints", "chain_doc",
        "module_docs", "mechanics", "knowledge_refs", "verification", "priority", "when",
    }
    for route in routes:
        route_id = route.get("id", "?")
        if route_id in seen_ids:
            errors.append(f"duplicate Agent route id: {route_id}")
        seen_ids.add(route_id)
        missing = sorted(field for field in required_fields if field not in route)
        if missing:
            errors.append(f"Agent route {route_id} missing fields: {', '.join(missing)}")
            continue
        if not isinstance(route["priority"], int) or route["priority"] < 0:
            errors.append(f"Agent route {route_id} priority must be a non-negative integer")
        if not isinstance(route["when"], str) or not route["when"].strip():
            errors.append(f"Agent route {route_id} requires a non-empty when rule")
        for field in ("symptoms", "entrypoints", "module_docs", "mechanics", "knowledge_refs", "verification"):
            if not isinstance(route[field], list) or not route[field]:
                errors.append(f"Agent route {route_id} requires non-empty list: {field}")
        for field in ("chain_doc",):
            target = route.get(field, "")
            if not (repo / target).is_file():
                errors.append(f"Agent route {route_id} points to missing {field}: {target}")
        for field in ("module_docs",):
            for target in route.get(field, []):
                if not (repo / target).is_file():
                    errors.append(f"Agent route {route_id} points to missing {field}: {target}")
        for field in ("mechanics",):
            for target in route.get(field, []):
                local, _, frag = target.partition("#")
                target_file = repo / local
                if not target_file.is_file():
                    errors.append(f"Agent route {route_id} points to missing {field}: {target}")
                elif frag and target_file.suffix.lower() == ".md":
                    anchors = _markdown_anchors(target_file.read_text(encoding="utf-8"))
                    if unquote(frag) not in anchors:
                        errors.append(f"Agent route {route_id} points to missing mechanics anchor: {target}")
        for target in route.get("knowledge_refs", []):
            if (
                not isinstance(target, str)
                or not target.startswith("docs/")
                or not target.endswith(".md")
                or "{" in target
                or "}" in target
                or ".." in Path(target).parts
                or target == "docs/机制防错与知识库引用.md"
            ):
                errors.append(f"Agent route {route_id} has invalid knowledge reference: {target!r}")
            else:
                kb_object_paths.add(target)
        for entrypoint in route.get("entrypoints", []):
            source = entrypoint.split("::", 1)[0]
            source_path = (repo / source).resolve(strict=False)
            if not source_path.is_relative_to(repo.resolve()) or not source_path.is_file():
                errors.append(f"Agent route {route_id} points to missing entrypoint file: {entrypoint}")
                continue
            if "::" in entrypoint:
                symbol = entrypoint.rsplit("::", 1)[1]
                raw_source = source_path.read_text(encoding="utf-8")
                masked_source, mask_err = _mask_rust_noncode(raw_source)
                if mask_err:
                    errors.append(f"Agent route {route_id} cannot parse entrypoint file {entrypoint}: {mask_err}")
                    continue
                decl_re = rf"\b(?:fn|struct|enum|trait|type|const|static)\s+{re.escape(symbol)}\b"
                if not re.search(decl_re, masked_source):
                    errors.append(f"Agent route {route_id} points to missing entrypoint symbol: {entrypoint}")

    resolved_kb, kb_err = resolve_knowledge_repo(kb_repo)
    if kb_err:
        errors.append(kb_err)
    elif resolved_kb is None:
        if require_kb_repo:
            errors.append(
                f"RIIC-knowledge repository at pinned commit {PINNED_KNOWLEDGE_COMMIT} is required (--require-kb-repo) but unavailable"
            )
    else:
        for rel_path in sorted(kb_object_paths):
            proc = subprocess.run(
                ["git", "-C", str(resolved_kb), "cat-file", "-e", f"{PINNED_KNOWLEDGE_COMMIT}:{rel_path}"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
            if proc.returncode != 0:
                errors.append(f"RIIC-knowledge object missing at {PINNED_KNOWLEDGE_COMMIT}: {rel_path}")

    return errors


# 按具体规则豁免历史真实案情：仅豁免旧体系表文件名上下文，不豁免任何旧知识库引用。
STALE_SCAN_EXEMPTIONS: dict[str, set[str]] = {
    "stale_legacy_systems": {
        "data/feedback_regression_seeds/purestream_weedy_windflit_gold_automation.json",
    },
}


def _iter_active_repo_files(repo: Path) -> tuple[list[Path], list[str]]:
    """Enumerate active repository files (single atomic `git ls-files`, or walk fallback for non-Git dirs)."""
    skip_dirs = {".git", "__pycache__", "target", "out", "dist", "node_modules"}

    def _is_skipped_rel(rel: str) -> bool:
        if rel == ".claude/worktrees" or rel.startswith(".claude/worktrees/"):
            return True
        if rel.startswith("docs/ARCHIVE/") and rel != doc_layout.ARCHIVE_INDEX:
            return True
        parts = Path(rel).parts
        return any(part in skip_dirs for part in parts)

    if (repo / ".git").exists():
        proc = subprocess.run(
            [
                "git",
                "-C",
                str(repo),
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if proc.returncode != 0:
            detail = proc.stderr.decode("utf-8", errors="replace").strip()
            return [], [
                f"cannot enumerate active repository files via git ls-files (exit={proc.returncode}): {detail}"
            ]
        rels = {
            raw_rel.decode("utf-8", errors="surrogateescape")
            for raw_rel in proc.stdout.split(b"\0")
            if raw_rel
        }
        results: list[Path] = []
        for rel in sorted(rels):
            if _is_skipped_rel(rel):
                continue
            p = repo / rel
            if p.is_file():
                results.append(p)
        return results, []

    results = []
    for root, dirs, files in os.walk(repo):
        rel_root = Path(root).relative_to(repo).as_posix()
        if rel_root == ".claude":
            dirs[:] = sorted(d for d in dirs if d != "worktrees" and d not in skip_dirs)
        else:
            dirs[:] = sorted(d for d in dirs if d not in skip_dirs)
        if rel_root == "docs/ARCHIVE":
            for name in sorted(files):
                if name == "README.md":
                    results.append(Path(root) / name)
            dirs[:] = []
            continue
        if rel_root.startswith("docs/ARCHIVE/"):
            dirs[:] = []
            continue
        for name in sorted(files):
            full_path = Path(root) / name
            rel = full_path.relative_to(repo).as_posix()
            if not _is_skipped_rel(rel):
                results.append(full_path)
    return sorted(results), []


KNOWN_TEXT_EXTENSIONS = {
    ".md", ".json", ".rs", ".py", ".sh", ".toml", ".yml", ".yaml",
    ".txt", ".csv", ".html", ".css", ".js", ".ts", ".mjs", ".cjs",
    ".ps1", ".cmd", ".bat", ".xml", ".svg", ".cfg", ".ini", ".lock",
    ".dockerignore", ".gitignore", ".gitattributes", ".editorconfig",
    ".env", ".example",
}
KNOWN_TEXT_FILENAMES = {"LICENSE", "Makefile", "Dockerfile", ".gitignore", ".gitattributes"}


def _is_known_text_file(path: Path) -> bool:
    name = path.name
    return (
        path.suffix.lower() in KNOWN_TEXT_EXTENSIONS
        or name in KNOWN_TEXT_FILENAMES
        or name.startswith(("Dockerfile.", ".env."))
        or name.endswith((".dockerignore", ".env.example"))
    )


def check_no_stale_knowledge_repo(repo: Path) -> list[str]:
    """Fail if active repository text files retain obsolete external vault or removed base_systems refs."""
    files, errors = _iter_active_repo_files(repo)
    for path in files:
        rel = path.relative_to(repo).as_posix()
        try:
            raw = path.read_bytes()
        except OSError as error:
            errors.append(f"cannot read active file for stale-ref scan: {rel}: {error}")
            continue
        is_known_text = _is_known_text_file(path)
        if b"\x00" in raw:
            if is_known_text:
                errors.append(f"active text file contains NUL bytes or non-UTF-8 encoding: {rel}")
            continue
        try:
            text = raw.decode("utf-8")
        except UnicodeError as error:
            errors.append(f"cannot decode active text file as UTF-8: {rel}: {error}")
            continue
        for label, pattern in STALE_PATTERNS:
            if rel in STALE_SCAN_EXEMPTIONS.get(label, set()):
                continue
            if pattern.search(text):
                errors.append(f"{label} found in active file: {rel}")
    return errors


def _extract_balanced_group(
    text: str, open_index: int, open_char: str, close_char: str
) -> tuple[str, int] | None:
    if open_index < 0 or open_index >= len(text) or text[open_index] != open_char:
        return None
    depth = 0
    for index in range(open_index, len(text)):
        character = text[index]
        if character == open_char:
            depth += 1
        elif character == close_char:
            depth -= 1
            if depth == 0:
                return text[open_index + 1 : index], index
    return None


def _split_top_level_commas(text: str) -> list[str]:
    parts: list[str] = []
    paren_depth = 0
    bracket_depth = 0
    brace_depth = 0
    start = 0
    for index, character in enumerate(text):
        if character == "(":
            paren_depth += 1
        elif character == ")" and paren_depth > 0:
            paren_depth -= 1
        elif character == "[":
            bracket_depth += 1
        elif character == "]" and bracket_depth > 0:
            bracket_depth -= 1
        elif character == "{":
            brace_depth += 1
        elif character == "}" and brace_depth > 0:
            brace_depth -= 1
        elif (
            character == ","
            and paren_depth == 0
            and bracket_depth == 0
            and brace_depth == 0
        ):
            parts.append(text[start:index])
            start = index + 1
    parts.append(text[start:])
    return parts


def _parse_cfg_predicate(expr: str) -> tuple:
    stripped = expr.strip()
    call_match = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)\s*\(", stripped)
    if call_match:
        open_paren = call_match.end() - 1
        group = _extract_balanced_group(stripped, open_paren, "(", ")")
        if group is not None and group[1] == len(stripped) - 1:
            op = call_match.group(1)
            inner = group[0]
            if op in {"all", "any"}:
                items = [
                    _parse_cfg_predicate(part)
                    for part in _split_top_level_commas(inner)
                    if part.strip()
                ]
                return (op, tuple(items))
            if op == "not":
                return ("not", _parse_cfg_predicate(inner))
    atom = " ".join(stripped.split())
    if atom in {"test", "bench"}:
        return ("var", atom)
    return ("other", atom)


def _collect_cfg_vars(node: tuple, targets: set[str], others: set[str]) -> None:
    kind = node[0]
    if kind == "var":
        targets.add(node[1])
    elif kind == "other":
        others.add(node[1])
    elif kind == "not":
        _collect_cfg_vars(node[1], targets, others)
    elif kind in {"all", "any"}:
        for child in node[1]:
            _collect_cfg_vars(child, targets, others)


def _eval_cfg_predicate(node: tuple, truth: dict[str, bool]) -> bool:
    kind = node[0]
    if kind in {"var", "other"}:
        return truth.get(node[1], False)
    if kind == "not":
        return not _eval_cfg_predicate(node[1], truth)
    if kind == "all":
        return all(_eval_cfg_predicate(child, truth) for child in node[1])
    if kind == "any":
        return any(_eval_cfg_predicate(child, truth) for child in node[1])
    return False


def _has_positive_target(node: tuple, negated: bool = False) -> bool:
    kind = node[0]
    if kind == "var":
        return not negated
    if kind == "not":
        return _has_positive_target(node[1], not negated)
    if kind in {"all", "any"}:
        return any(_has_positive_target(child, negated) for child in node[1])
    return False


def _cfg_predicate_enables_tests(expr: str) -> bool:
    ast_node = _parse_cfg_predicate(expr)
    targets: set[str] = set()
    others: set[str] = set()
    _collect_cfg_vars(ast_node, targets, others)
    if not targets:
        return False
    other_list = sorted(others)
    if len(other_list) > 12:
        return _has_positive_target(ast_node)
    for mask in range(1 << len(other_list)):
        base_env = {name: bool((mask >> bit) & 1) for bit, name in enumerate(other_list)}
        non_test_env = {**base_env, "test": False, "bench": False}
        if _eval_cfg_predicate(ast_node, non_test_env):
            continue
        for target in targets:
            enabled_env = {**non_test_env, target: True}
            if _eval_cfg_predicate(ast_node, enabled_env):
                return True
    return False


def _is_forbidden_rust_attr(attr: str) -> bool:
    stripped = attr.strip()
    if not stripped:
        return False
    head_match = re.match(
        r"^([A-Za-z_][A-Za-z0-9_]*(?:\s*::\s*[A-Za-z_][A-Za-z0-9_]*)*)\s*(.*)$",
        stripped,
        re.DOTALL,
    )
    if not head_match:
        return False
    head = re.sub(r"\s+", "", head_match.group(1))
    rest = head_match.group(2).strip()
    if head in {"test", "bench"} or head.endswith("::test") or head.endswith("::bench"):
        return rest == "" or rest.startswith("(") or rest.startswith("=")
    if head == "cfg" and rest.startswith("("):
        group = _extract_balanced_group(rest, 0, "(", ")")
        if group is not None and not rest[group[1] + 1 :].strip():
            return _cfg_predicate_enables_tests(group[0])
    if head == "cfg_attr" and rest.startswith("("):
        group = _extract_balanced_group(rest, 0, "(", ")")
        if group is not None and not rest[group[1] + 1 :].strip():
            parts = [part.strip() for part in _split_top_level_commas(group[0]) if part.strip()]
            if not parts:
                return False
            if _cfg_predicate_enables_tests(parts[0]):
                return True
            return any(_is_forbidden_rust_attr(item) for item in parts[1:])
    return False


def check_rust_source_tests(source: str, label: str) -> list[str]:
    masked, error = _mask_rust_noncode(source)
    if error:
        return [f"cannot inspect source tests in {label}: {error}"]
    for match in re.finditer(r"#\s*(?:!\s*)?\[", masked):
        group = _extract_balanced_group(masked, match.end() - 1, "[", "]")
        if group is None:
            return [f"cannot inspect source tests in {label}: unterminated Rust attribute"]
        if _is_forbidden_rust_attr(group[0]):
            return [f"source tests are not allowed: {label}"]
    return []


def _python_source_has_forbidden_tests(source: str) -> bool:
    forbidden_mods = ("unit" + "test", "py" + "test")
    forbidden_cls = "Test" + "Case"
    test_fn_prefix = "test" + "_"

    def _matches_forbidden_mod(name: str) -> bool:
        return any(name == mod or name.startswith(mod + ".") for mod in forbidden_mods)

    try:
        tree = ast.parse(source)
    except SyntaxError:
        mod_alt = "|".join(re.escape(mod) for mod in forbidden_mods)
        return bool(
            re.search(
                rf"\b(?:import|from)\s+(?:{mod_alt})\b|\b(?:{mod_alt})\.{forbidden_cls}\b|\bdef\s+{test_fn_prefix}[A-Za-z0-9_]*\s*\(",
                source,
            )
        )

    importlib_mod_aliases: set[str] = {"importlib"}
    builtins_mod_aliases: set[str] = {"builtins", "__builtins__"}
    import_fn_aliases: set[str] = {"__import__", "import_module"}

    def _alias_name(alias: ast.alias) -> str:
        return alias.asname or alias.name.split(".", 1)[0]

    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if _matches_forbidden_mod(alias.name):
                    return True
                if alias.name == "importlib":
                    importlib_mod_aliases.add(_alias_name(alias))
                elif alias.name == "builtins":
                    builtins_mod_aliases.add(_alias_name(alias))
        elif isinstance(node, ast.ImportFrom):
            mod = node.module or ""
            if _matches_forbidden_mod(mod):
                return True
            if mod == "importlib":
                for alias in node.names:
                    if alias.name == "import_module":
                        import_fn_aliases.add(alias.asname or alias.name)
            elif mod == "builtins":
                for alias in node.names:
                    if alias.name == "__import__":
                        import_fn_aliases.add(alias.asname or alias.name)
        elif isinstance(node, ast.Attribute):
            if node.attr == forbidden_cls and isinstance(node.value, ast.Name) and node.value.id in forbidden_mods:
                return True
        elif isinstance(node, ast.Name) and node.id == forbidden_cls:
            return True
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith(test_fn_prefix):
            return True

    def _target_names(target: ast.expr) -> list[str]:
        if isinstance(target, ast.Name):
            return [target.id]
        return []

    def _classify_expr(expr: ast.expr | None) -> str | None:
        if isinstance(expr, ast.Name):
            if expr.id in import_fn_aliases:
                return "import_fn"
            if expr.id in importlib_mod_aliases:
                return "importlib_mod"
            if expr.id in builtins_mod_aliases:
                return "builtins_mod"
        elif isinstance(expr, ast.Attribute) and isinstance(expr.value, ast.Name):
            if expr.value.id in importlib_mod_aliases and expr.attr == "import_module":
                return "import_fn"
            if expr.value.id in builtins_mod_aliases and expr.attr == "__import__":
                return "import_fn"
        return None

    assignments: list[tuple[list[str], ast.expr]] = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign):
            targets = [name for t in node.targets for name in _target_names(t)]
            if targets:
                assignments.append((targets, node.value))
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            targets = _target_names(node.target)
            if targets:
                assignments.append((targets, node.value))

    changed = True
    while changed:
        changed = False
        for targets, value in assignments:
            kind = _classify_expr(value)
            if kind == "import_fn":
                for name in targets:
                    if name not in import_fn_aliases:
                        import_fn_aliases.add(name)
                        changed = True
            elif kind == "importlib_mod":
                for name in targets:
                    if name not in importlib_mod_aliases:
                        importlib_mod_aliases.add(name)
                        changed = True
            elif kind == "builtins_mod":
                for name in targets:
                    if name not in builtins_mod_aliases:
                        builtins_mod_aliases.add(name)
                        changed = True

    def _is_forbidden_mod_arg(arg: ast.expr | None) -> bool:
        return (
            isinstance(arg, ast.Constant)
            and isinstance(arg.value, str)
            and _matches_forbidden_mod(arg.value)
        )

    for node in ast.walk(tree):
        if isinstance(node, ast.Call) and _classify_expr(node.func) == "import_fn":
            first_arg = node.args[0] if node.args else next(
                (kw.value for kw in node.keywords if kw.arg == "name"),
                None,
            )
            if _is_forbidden_mod_arg(first_arg):
                return True
    return False


def check_no_source_tests(repo: Path) -> list[str]:
    files, errors = _iter_active_repo_files(repo)
    for pattern in ("crates/*/tests/**/*", "scripts/tests/**/*", "scripts/codex/tests/**/*"):
        for path in sorted(repo.glob(pattern)):
            if path.is_file() and "__pycache__" not in path.parts:
                errors.append(f"source test files are not allowed: {path.relative_to(repo)}")

    for path in files:
        rel = path.relative_to(repo).as_posix()
        parts = path.relative_to(repo).parts
        in_tests_dir = "tests" in parts[:-1]
        suffix = path.suffix.lower()
        name = path.name
        # 根 tests/ 允许保留历史 JSON 证据，但禁止任何 Rust/Python 源码测试文件。
        if in_tests_dir and suffix in {".py", ".rs"}:
            errors.append(f"source test files are not allowed: {rel}")
        if suffix == ".rs":
            try:
                source = path.read_text(encoding="utf-8")
            except (OSError, UnicodeError) as error:
                errors.append(f"cannot inspect Rust source for tests: {rel}: {error}")
                continue
            errors.extend(check_rust_source_tests(source, rel))
        elif suffix == ".py":
            if name.startswith("test" + "_") or name.endswith("_" + "test.py"):
                errors.append(f"source test files are not allowed: {rel}")
            try:
                source = path.read_text(encoding="utf-8")
            except (OSError, UnicodeError) as error:
                errors.append(f"cannot inspect Python source for tests: {rel}: {error}")
                continue
            if _python_source_has_forbidden_tests(source):
                errors.append(f"Python source tests are not allowed: {rel}")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument("--require-kb-repo", action="store_true")
    args = parser.parse_args()
    repo = args.repo_root.resolve()

    documents, errors = docs_inventory.load_inventory(repo)
    errors.extend(docs_inventory.validate_inventory(repo, documents))
    errors.extend(docs_inventory.check_generated_sections(repo, documents))
    errors.extend(check_markdown_links(repo, [document.path for document in documents]))
    errors.extend(check_tracking(repo, verify_local=False))
    errors.extend(check_cli_help_map(repo))
    errors.extend(check_project_map_owner_contract(repo))
    errors.extend(check_navigation_contract(repo))
    errors.extend(check_agent_index(repo, require_kb_repo=args.require_kb_repo))
    errors.extend(check_no_stale_knowledge_repo(repo))
    errors.extend(check_no_source_tests(repo))
    if errors:
        for error in sorted(set(errors)):
            print(f"error: {error}", file=sys.stderr)
        return 1
    resolved_kb, _ = resolve_knowledge_repo()
    kb_objects_status = "verified" if resolved_kb is not None else "ci-offline"
    print(
        "PASS repository_facts "
        f"documents={len(documents)} domains={sum(len(document.domains) for document in documents)} "
        "lifecycle=ok links=ok feedback=ok cli_help_map=ok "
        f"project_map_owner=ok navigation=ok stale_refs=absent source_tests=absent kb_objects={kb_objects_status}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
