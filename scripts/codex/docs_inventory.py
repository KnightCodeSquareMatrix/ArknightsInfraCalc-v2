#!/usr/bin/env python3
"""Parse, validate, and render the repository documentation inventory."""

from __future__ import annotations

import argparse
import posixpath
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable

import doc_layout


SCHEMA_VERSION = 6
META_KEYS = {
    "文档角色",
    "生命周期状态",
    "领域键",
    "当前真源",
    "摘要",
    "生成器",
    "替代项",
    "历史原因",
    "快照日期",
    "代码范围",
    "代码锚点",
    "关联链路",
    "核验基线",
    "机制依赖",
    "知识库桥接",
    "所属工作流",
}
ROLES = {
    "canonical",
    "current-reference",
    "active-change",
    "decision",
    "generated-reference",
    "evidence",
    "archive",
}
ROLE_ALIASES: dict[str, str] = {}
ROLE_STATES = {
    "canonical": {"current"},
    "current-reference": {"current"},
    "active-change": {"proposal", "ready-on-request", "in-progress", "blocked"},
    "decision": {"proposed", "accepted", "superseded"},
    "generated-reference": {"generated"},
    "evidence": {"current", "closed"},
    "archive": {"completed", "superseded", "historical"},
}
GENERATED_SECTIONS = {
    "canonical": ("<!-- BEGIN GENERATED CANONICAL -->", "<!-- END GENERATED CANONICAL -->"),
    "catalog": ("<!-- BEGIN GENERATED DOCUMENT CATALOG -->", "<!-- END GENERATED DOCUMENT CATALOG -->"),
}
META_RE = re.compile(r"^>\s*([^：:]+)[：:]\s*(.*?)\s*$")
H1_RE = re.compile(r"^#\s+(.+?)\s*$")


class InventoryError(ValueError):
    pass


@dataclass(frozen=True)
class Document:
    path: str
    title: str
    metadata: dict[str, str]
    text: str

    @property
    def role(self) -> str:
        raw = self.metadata.get("文档角色", "")
        return ROLE_ALIASES.get(raw, raw)

    @property
    def status(self) -> str:
        return self.metadata.get("生命周期状态", "")

    @property
    def domains(self) -> list[str]:
        return split_values(self.metadata.get("领域键", ""))

    @property
    def owners(self) -> list[str]:
        return [
            value
            for value in split_values(self.metadata.get("当前真源", ""))
            if value == "self" or value.startswith("docs/") or value.endswith(".md")
        ]


def split_values(value: str) -> list[str]:
    if not value:
        return []
    values: list[str] = []
    for item in re.split(r"[；;、,]", value):
        item = item.strip()
        if not item:
            continue
        link_match = re.fullmatch(r"\[[^]]+\]\(([^)]+)\)", item)
        if link_match:
            item = link_match.group(1)
        item = item.strip().strip("`").replace("\\", "/")
        values.append(item)
    return values


def split_structured_values(value: str) -> list[str]:
    """Split metadata lists without splitting separators inside `{...}` globs."""
    values: list[str] = []
    current: list[str] = []
    depth = 0
    for character in value:
        if character == "{":
            depth += 1
        elif character == "}" and depth:
            depth -= 1
        if character in ";；、," and depth == 0:
            item = "".join(current).strip()
            if item:
                values.append(item.strip("`").replace("\\", "/"))
            current = []
        else:
            current.append(character)
    item = "".join(current).strip()
    if item:
        values.append(item.strip("`").replace("\\", "/"))
    return values


def _validate_repo_refs(repo: Path, document: Document) -> list[str]:
    errors: list[str] = []
    repo_root = repo.resolve()
    if document.role == "archive":
        archive_snapshot_dirs = (
            "docs/ARCHIVE/audits/",
            "docs/ARCHIVE/done/",
            "docs/ARCHIVE/plans/",
            "docs/ARCHIVE/superseded/",
            "docs/ARCHIVE/legacy-v2-docs/",
        )
        if not document.path.startswith(archive_snapshot_dirs):
            for value in split_values(document.metadata.get("替代项", "")):
                if re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:", value):
                    continue
                looks_like_repo_path = (
                    value.startswith(("docs/", "crates/", "scripts/", "data/", "contracts/", ".agents/"))
                    or value in {"AGENTS.md", "CLAUDE.md", "README.md", "CONTRIBUTING.md"}
                    or "/" in value
                    or value.endswith(".md")
                )
                if not looks_like_repo_path:
                    continue
                if not _is_repo_path(value):
                    errors.append(f"archive replacement path must be repository-relative: {document.path}: {value}")
                    continue
                resolved = (repo_root / value).resolve(strict=False)
                if not resolved.is_relative_to(repo_root) or not resolved.exists():
                    errors.append(f"archive replacement target does not exist: {document.path}: {value}")
        return errors
    if (
        document.path in doc_layout.CORE_DOCS
        and document.path not in doc_layout.CORE_HUB_DOCS
        and document.role in {"canonical", "current-reference"}
    ):
        if not (document.metadata.get("代码范围") or document.metadata.get("代码锚点")):
            errors.append(f"core technical document requires 代码范围 or 代码锚点: {document.path}")

    def code_candidates(value: str) -> list[Path]:
        candidates = [repo / value]
        if not value.startswith("crates/"):
            candidates.extend(
                [repo / "crates/infra-core/src" / value, repo / "crates/infra-cli/src" / value]
            )
        return candidates

    def expand_braces(value: str) -> list[str]:
        if "{" not in value or "}" not in value:
            return [value]
        prefix, tail = value.split("{", 1)
        options, suffix = tail.split("}", 1)
        expanded: list[str] = []
        for option in options.split(","):
            for rest in expand_braces(suffix):
                expanded.append(f"{prefix}{option}{rest}")
        return expanded

    def single_code_exists(value: str) -> bool:
        if any(char in value for char in "*?["):
            return any(any(candidate.parent.glob(candidate.name)) for candidate in code_candidates(value))
        return any(candidate.exists() for candidate in code_candidates(value))

    def code_exists(value: str) -> bool:
        return all(single_code_exists(expanded) for expanded in expand_braces(value))

    for value in split_structured_values(document.metadata.get("代码范围", "")):
        if value.startswith("/") or ".." in Path(value).parts:
            errors.append(f"code scope must be repository-relative: {document.path}: {value}")
            continue
        if "/" not in value:
            continue
        if not code_exists(value):
            errors.append(f"code scope path does not exist: {document.path}: {value}")

    for value in split_values(document.metadata.get("代码锚点", "")):
        anchors = re.split(r"\s*(?:→|->)\s*", value)
        for anchor in anchors:
            if "/" not in anchor or "::" not in anchor:
                continue
            path = anchor.split("::", 1)[0].strip().strip("`")
            if path.startswith("/") or ".." in Path(path).parts or not any(
                candidate.is_file() for candidate in code_candidates(path)
            ):
                errors.append(f"code anchor file does not exist: {document.path}: {anchor}")

    for value in split_values(document.metadata.get("关联链路", "")):
        target = Path(value)
        if value.startswith("/"):
            resolved = target
        elif value.startswith("docs/"):
            resolved = repo / target
        else:
            resolved = repo / Path(document.path).parent / target
        if value.startswith("/") or not resolved.is_file():
            errors.append(f"related chain document does not exist: {document.path}: {value}")
    return errors


def _repo_relative(repo: Path, path: Path) -> str:
    return path.resolve(strict=False).relative_to(repo.resolve()).as_posix()


def governed_markdown_paths(repo: Path) -> list[Path]:
    paths: set[Path] = set()
    legacy_prefix = doc_layout.LEGACY_ARCHIVE_ROOT + "/"
    for root_name in ("docs", "plans"):
        root = repo / root_name
        if root.is_dir():
            for path in root.rglob("*.md"):
                rel = _repo_relative(repo, path)
                if rel == doc_layout.LEGACY_ARCHIVE_ROOT or rel.startswith(legacy_prefix):
                    continue
                paths.add(path)
    feedback = repo / "feedback"
    if feedback.is_dir():
        paths.update(path for path in feedback.glob("*.md") if path.is_file())
    return sorted(paths, key=lambda path: _repo_relative(repo, path))


def parse_document(repo: Path, path: Path, text: str | None = None) -> Document:
    relative = _repo_relative(repo, path)
    source = path.read_text(encoding="utf-8") if text is None else text
    lines = source.splitlines()
    if not lines:
        raise InventoryError(f"empty Markdown document: {relative}")
    title_match = H1_RE.match(lines[0])
    if not title_match:
        raise InventoryError(f"document must start with one H1 title: {relative}")

    index = 1
    while index < len(lines) and not lines[index].strip():
        index += 1
    metadata: dict[str, str] = {}
    while index < len(lines) and lines[index].startswith(">"):
        match = META_RE.match(lines[index])
        if not match:
            raise InventoryError(f"invalid lifecycle metadata line: {relative}:{index + 1}")
        key, value = match.groups()
        key = key.strip()
        if key not in META_KEYS:
            raise InventoryError(f"unknown document metadata key {key!r}: {relative}:{index + 1}")
        if key in metadata:
            raise InventoryError(f"duplicate document metadata key {key!r}: {relative}:{index + 1}")
        metadata[key] = value.strip()
        index += 1
    if not metadata:
        raise InventoryError(f"document lacks lifecycle metadata after H1: {relative}")
    return Document(relative, title_match.group(1), metadata, source)


def load_inventory(repo: Path) -> tuple[list[Document], list[str]]:
    documents: list[Document] = []
    errors: list[str] = []
    for path in governed_markdown_paths(repo):
        try:
            documents.append(parse_document(repo, path))
        except (OSError, UnicodeError, InventoryError) as error:
            errors.append(str(error))
    return documents, errors


def _is_repo_path(value: str) -> bool:
    if not value or value.startswith(("/", "../")) or "\\" in value:
        return False
    return not any(part == ".." for part in Path(value).parts)


def _path_role_errors(document: Document) -> list[str]:
    errors: list[str] = []
    path = document.path
    role = document.role
    if path.startswith("plans/"):
        errors.append(f"root plans must not contain Markdown: {path}")
    if path.startswith("docs/ARCHIVE/"):
        expected = "current-reference" if path == doc_layout.ARCHIVE_INDEX else "archive"
        if role != expected:
            errors.append(f"archive path must use {expected} role: {path}")
    elif path.startswith("feedback/") and role not in {"evidence", "current-reference"}:
        errors.append(f"tracked feedback Markdown must be evidence/current-reference: {path}")
    elif path.startswith(doc_layout.GENERATED_ROOT + "/"):
        if role != "generated-reference":
            errors.append(f"generated index path must use generated-reference role: {path}")
    elif path == doc_layout.AGENT_INDEX_README:
        if role != "current-reference":
            errors.append(f"agent-index README must use current-reference role: {path}")
    elif path.startswith("docs/"):
        if path not in doc_layout.CORE_DOCS:
            errors.append(f"unexpected active docs path outside core whitelist: {path}")
        if role not in {"canonical", "current-reference"}:
            errors.append(f"core docs path must use canonical or current-reference role: {path}")

    if role == "archive" and not path.startswith("docs/ARCHIVE/"):
        errors.append(f"archive role is only allowed under docs/ARCHIVE: {path}")
    if role == "evidence" and not path.startswith("feedback/"):
        errors.append(f"evidence role requires a named evidence root: {path}")
    if role in {"canonical", "generated-reference"} and not path.startswith("docs/"):
        errors.append(f"{role} role is only allowed in docs current paths: {path}")
    return errors


def validate_document(document: Document) -> list[str]:
    errors: list[str] = []
    role = document.role
    status = document.status
    if role not in ROLES:
        return [f"invalid document role {role!r}: {document.path}"]
    if status not in ROLE_STATES[role]:
        errors.append(f"invalid lifecycle status {status!r} for {role}: {document.path}")
    if role != "canonical" and "self" in document.owners:
        errors.append(f"only canonical documents may use self as current owner: {document.path}")
    if role not in {"archive"} and not document.metadata.get("摘要"):
        errors.append(f"document summary is required: {document.path}")
    errors.extend(_path_role_errors(document))

    if role == "canonical":
        if not document.domains:
            errors.append(f"canonical document requires at least one domain key: {document.path}")
        if document.owners != ["self"]:
            errors.append(f"canonical current owner must be self: {document.path}")
    elif role in {"active-change", "decision", "generated-reference", "evidence"}:
        if not document.owners:
            errors.append(f"{role} document requires current owner links: {document.path}")
    elif role == "archive" and not (
        document.metadata.get("替代项") or document.metadata.get("历史原因")
    ):
        errors.append(f"archive document requires replacement or historical reason: {document.path}")

    if role == "generated-reference" and not document.metadata.get("生成器"):
        errors.append(f"generated-reference requires a generator: {document.path}")
    generator = document.metadata.get("生成器", "")
    if generator and (not _is_repo_path(generator) or any(char in generator for char in "*?[")):
        errors.append(f"generator must be one concrete repository path: {document.path}: {generator}")
    for owner in document.owners:
        if owner != "self" and (not _is_repo_path(owner) or any(char in owner for char in "*?[")):
            errors.append(f"current owner must be a concrete repository path: {document.path}: {owner}")
    return errors


def validate_inventory(repo: Path, documents: list[Document]) -> list[str]:
    errors: list[str] = []
    by_path = {document.path: document for document in documents}
    for document in documents:
        errors.extend(validate_document(document))
        errors.extend(_validate_repo_refs(repo, document))
        generator = document.metadata.get("生成器", "")
        if generator and not (repo / generator).is_file():
            errors.append(f"generator path does not exist: {document.path}: {generator}")
    domain_owners: dict[str, list[str]] = {}
    for document in documents:
        if document.role == "canonical":
            for domain in document.domains:
                domain_owners.setdefault(domain, []).append(document.path)
    for domain, owners in sorted(domain_owners.items()):
        if len(owners) != 1:
            errors.append(f"domain key must have exactly one canonical owner: {domain}: {owners}")
    for document in documents:
        if document.role == "archive":
            continue
        for owner in document.owners:
            if owner == "self":
                continue
            if not owner.endswith(".md"):
                continue
            target = by_path.get(owner)
            if target is None:
                errors.append(f"current owner must be a governed current document: {document.path}: {owner}")
            elif target.role not in {"canonical", "current-reference"}:
                errors.append(f"current owner is not current truth: {document.path}: {owner}")
    required_current = {
        *doc_layout.CORE_DOCS,
        doc_layout.ARCHIVE_INDEX,
        doc_layout.AGENT_INDEX_README,
    }
    for path in sorted(required_current):
        document = by_path.get(path)
        if document is None:
            errors.append(f"required documentation hub is missing: {path}")
        elif document.role not in {"current-reference", "canonical"}:
            errors.append(f"documentation hub must use current-reference or canonical role: {path}")
    return sorted(set(errors))


def render_canonical_table(documents: Iterable[Document]) -> str:
    rows: list[tuple[str, str, str]] = []
    for document in documents:
        if document.role != "canonical":
            continue
        link = Path(document.path).relative_to("docs").as_posix().replace(" ", "%20")
        for domain in document.domains:
            rows.append((domain, document.title, link))
    lines = ["| 领域键 | 权威入口 |", "|---|---|"]
    lines.extend(f"| `{domain}` | [{title}]({link}) |" for domain, title, link in sorted(rows))
    return "\n".join(lines)


def _cell(value: str) -> str:
    return value.replace("|", "\\|").replace("\n", " ")


def _relative_markdown_link(source: str, target: str) -> str:
    return (
        posixpath.relpath(target, posixpath.dirname(source))
        .replace(" ", "%20")
        .replace("(", "%28")
        .replace(")", "%29")
    )


def render_document_catalog(documents: Iterable[Document], catalog: str) -> str:
    grouped: dict[str, list[Document]] = {}
    for document in documents:
        parts = Path(document.path).parts
        if parts and parts[0] in {"docs", "feedback"}:
            if len(parts) == 2:
                group = "docs 核心文档" if parts[0] == "docs" else "feedback"
            else:
                group = f"{parts[0]}/{parts[1]}"
        else:
            group = parts[0] if parts else "其他"
        grouped.setdefault(group, []).append(document)
    lines: list[str] = []
    for group in sorted(grouped):
        lines.extend([f"## {group}", "", "| 文档 | 角色 | 状态 | 摘要 |", "|---|---|---|---|"])
        for document in sorted(grouped[group], key=lambda item: item.path):
            link = _relative_markdown_link(catalog, document.path)
            summary = _cell(document.metadata.get("摘要", "-"))
            lines.append(
                f"| [{_cell(document.title)}]({link}) | `{document.role}` | `{document.status}` | {summary} |"
            )
        lines.append("")
    return "\n".join(lines).rstrip()


def replace_generated_section(text: str, section: str, body: str) -> str:
    begin, end = GENERATED_SECTIONS[section]
    replacement = f"{begin}\n{body}\n{end}"
    pattern = re.compile(re.escape(begin) + r".*?" + re.escape(end), re.DOTALL)
    if pattern.search(text):
        return pattern.sub(replacement, text)
    raise InventoryError(f"generated section markers are missing: {section}")


def _generated_targets(repo: Path, documents: list[Document]) -> list[tuple[str, Path, str]]:
    return [
        ("canonical", repo / doc_layout.INDEX, render_canonical_table(documents)),
        ("catalog", repo / doc_layout.DOCUMENT_CATALOG, render_document_catalog(documents, doc_layout.DOCUMENT_CATALOG)),
    ]


def check_generated_sections(repo: Path, documents: list[Document]) -> list[str]:
    errors: list[str] = []
    for section, path, body in _generated_targets(repo, documents):
        try:
            text = path.read_text(encoding="utf-8")
            expected = replace_generated_section(text, section, body)
        except (OSError, UnicodeError, InventoryError) as error:
            errors.append(str(error))
            continue
        if expected != text:
            errors.append(f"generated documentation section drift: {_repo_relative(repo, path)}")
    return errors


def write_generated_sections(repo: Path, documents: list[Document]) -> None:
    for section, path, body in _generated_targets(repo, documents):
        text = path.read_text(encoding="utf-8")
        path.write_text(replace_generated_section(text, section, body), encoding="utf-8")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument("--check", action="store_true", help="run hard checks, including generated index sections")
    parser.add_argument("--report", action="store_true", help="print inventory violations only")
    parser.add_argument(
        "--write-indexes",
        action="store_true",
        help="regenerate generated sections from the current inventory",
    )
    return parser


def main() -> int:
    args = build_parser().parse_args()
    repo = args.repo_root.resolve()
    documents, errors = load_inventory(repo)
    errors.extend(validate_inventory(repo, documents))
    if args.write_indexes and not errors:
        write_generated_sections(repo, documents)
        if args.check:
            documents, reload_errors = load_inventory(repo)
            errors.extend(reload_errors)
            errors.extend(validate_inventory(repo, documents))
    if args.check:
        errors.extend(check_generated_sections(repo, documents))
    if errors:
        for error in sorted(set(errors)):
            print(f"error: {error}", file=sys.stderr)
        print(f"FAIL docs_inventory documents={len(documents)} errors={len(set(errors))}")
        return 1
    print(f"PASS docs_inventory documents={len(documents)} schema={SCHEMA_VERSION}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
