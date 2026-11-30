#!/usr/bin/env python3
"""Validate tracked feedback ledger metadata against local-only bundles."""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import unquote

import doc_layout


CASE_ID_RE = re.compile(r"^FB-\d{8}-\d{6}$")
DIGEST_RE = re.compile(r"^[0-9a-f]{64}$")
MARKERS = ("<!-- BEGIN GENERATED LOCAL EVIDENCE -->", "<!-- END GENERATED LOCAL EVIDENCE -->")
LOCAL_RE = re.compile(r"^`local-evidence:([^`]+)`$")

EVIDENCE_MARKERS = (
    "<!-- BEGIN GENERATED SOLVE-FAILURE EVIDENCE -->",
    "<!-- END GENERATED SOLVE-FAILURE EVIDENCE -->",
)
EVIDENCE_FAMILY_RE = re.compile(r"^\d{4}-\d{2}-\d{2}-[a-z0-9-]+$")
EVIDENCE_STATUSES = {"intake", "reproduced", "localized", "fixing", "closed", "regressed", "blocked"}


@dataclass(frozen=True)
class Case:
    case_id: str
    status: str
    source: str
    closure: str


def _resolve_contained_path(root: Path, relative: str) -> Path | None:
    """Resolve `relative` strictly inside `root` (rejecting absolute paths, `\\`, `..` escapes, and `root` itself)."""
    if not relative or "\\" in relative or Path(relative).is_absolute():
        return None
    resolved_root = root.resolve()
    resolved = (resolved_root / relative).resolve(strict=False)
    if not resolved.is_relative_to(resolved_root) or resolved == resolved_root:
        return None
    return resolved


def bundle_digest(path: Path) -> str:
    digest = hashlib.sha256()
    digest.update(b"feedback-bundle-v1\0")
    files = sorted((item for item in path.rglob("*") if item.is_file()), key=lambda item: item.relative_to(path).as_posix())
    for item in files:
        relative = item.relative_to(path).as_posix()
        digest.update(relative.encode("utf-8"))
        digest.update(b"\0")
        digest.update(item.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def parse_cases(text: str) -> list[Case]:
    cases: list[Case] = []
    in_ledger = False
    for line in text.splitlines():
        if line == "## Case Ledger":
            in_ledger = True
            continue
        if in_ledger and line.startswith("## "):
            break
        if not in_ledger or not line.startswith("| FB-"):
            continue
        columns = [column.strip() for column in line.strip().strip("|").split("|")]
        if len(columns) != 5:
            raise ValueError(f"feedback case row must contain five columns: {line}")
        cases.append(Case(columns[0], columns[1], columns[3], columns[4]))
    return cases


def parse_generated_ledger(text: str) -> dict[str, tuple[str, str]]:
    begin, end = MARKERS
    if text.count(begin) != 1 or text.count(end) != 1 or text.find(begin) >= text.find(end):
        raise ValueError("feedback local-evidence generated markers are missing or out of order")
    body = text.split(begin, 1)[1].split(end, 1)[0]
    ledger: dict[str, tuple[str, str]] = {}
    for line in body.splitlines():
        if not line.startswith("| FB-"):
            continue
        columns = [column.strip() for column in line.strip().strip("|").split("|")]
        if len(columns) != 3:
            raise ValueError(f"feedback digest row must contain three columns: {line}")
        if columns[0] in ledger:
            raise ValueError(f"duplicate feedback digest row: {columns[0]}")
        ledger[columns[0]] = (columns[1].strip("`"), columns[2].strip("`"))
    return ledger


def check_tracking(repo: Path, *, verify_local: bool) -> list[str]:
    path = repo / "feedback/TRACKING.md"
    text = path.read_text(encoding="utf-8")
    errors: list[str] = []
    try:
        cases = parse_cases(text)
        ledger = parse_generated_ledger(text)
    except ValueError as error:
        return [str(error)]
    case_ids = [case.case_id for case in cases]
    if len(case_ids) != len(set(case_ids)):
        errors.append("feedback case IDs must be unique")
    if set(case_ids) != set(ledger):
        errors.append("feedback generated digest ledger must cover every case exactly once")
    repo_root = repo.resolve()
    docs_root = (repo_root / doc_layout.DOCS_ROOT).resolve()
    archive_root = (repo_root / doc_layout.ARCHIVE_ROOT).resolve()
    feedback_root = (repo_root / "feedback").resolve()
    for case in cases:
        if not CASE_ID_RE.fullmatch(case.case_id):
            errors.append(f"invalid feedback case ID: {case.case_id}")
        source_match = LOCAL_RE.fullmatch(case.source)
        if source_match is None:
            errors.append(f"feedback source must use local-evidence identifier: {case.case_id}")
            continue
        digest, availability = ledger.get(case.case_id, ("", ""))
        if not DIGEST_RE.fullmatch(digest):
            errors.append(f"invalid feedback bundle digest: {case.case_id}")
        if availability != "local-only":
            errors.append(f"feedback availability must be local-only: {case.case_id}")
        if case.status not in {"closed", "duplicate-covered"}:
            raw_targets = re.findall(
                r"(?<![A-Za-z0-9_/.:-])docs(?:/|%2[fF])"
                r"(?:(?!\s+docs(?:/|%2[fF])|\.(?:md|MD)\b)"
                r"[^\n\r<>`\"'|,;，。、；：！？【】「」『』])+"
                r"\.(?:md|MD)(?![A-Za-z0-9_])",
                case.closure,
            )
            if not raw_targets:
                errors.append(f"open feedback must link an active documentation owner: {case.case_id}")
            for raw_target in raw_targets:
                target = unquote(raw_target)
                resolved_target = (repo_root / target).resolve(strict=False)
                if (
                    not resolved_target.is_relative_to(docs_root)
                    or resolved_target == docs_root
                    or resolved_target == archive_root
                    or resolved_target.is_relative_to(archive_root)
                    or not resolved_target.is_file()
                ):
                    errors.append(f"open feedback has invalid active documentation target: {case.case_id}: {target}")
        bundle = _resolve_contained_path(feedback_root, source_match.group(1))
        if bundle is None:
            errors.append(f"local feedback bundle escapes feedback/: {case.case_id}: {source_match.group(1)}")
        elif verify_local:
            if not bundle.is_dir():
                errors.append(f"local feedback bundle is unavailable: {case.case_id}: {bundle}")
            elif bundle_digest(bundle) != digest:
                errors.append(f"local feedback bundle digest drift: {case.case_id}")
    errors.extend(check_evidence_tracking(repo, verify_local=verify_local))
    return errors


def check_evidence_tracking(repo: Path, *, verify_local: bool) -> list[str]:
    """Validate solve-failure ledger in `evidence/TRACKING.md`."""
    path = repo / "evidence/TRACKING.md"
    if not path.is_file():
        return ["missing solve-failure evidence ledger: evidence/TRACKING.md"]
    text = path.read_text(encoding="utf-8")
    errors: list[str] = []
    evidence_root = (repo.resolve() / "evidence").resolve()

    manual_families: dict[str, tuple[str, str]] = {}
    in_manual = False
    for line in text.splitlines():
        if line.startswith("## 族清单"):
            in_manual = True
            continue
        if in_manual and line.startswith("## "):
            break
        if not in_manual or not line.startswith("| `"):
            continue
        columns = [column.strip() for column in line.strip().strip("|").split("|")]
        if len(columns) != 4:
            errors.append(f"evidence ledger row must contain four columns: {line}")
            continue
        family = columns[0].strip("`")
        status = columns[1]
        replay_ref = columns[3].strip("`")
        if not EVIDENCE_FAMILY_RE.fullmatch(family):
            errors.append(f"invalid solve-failure family ID: {family}")
        if family in manual_families:
            errors.append(f"duplicate solve-failure family row: {family}")
        manual_families[family] = (status, replay_ref)
        if status not in EVIDENCE_STATUSES:
            errors.append(f"invalid solve-failure status for {family}: {status}")
        family_dir = _resolve_contained_path(evidence_root, family)
        if family_dir is None:
            errors.append(f"solve-failure family directory escapes evidence/: {family}")
        expected_prefix = f"evidence/{family}/"
        if not replay_ref.startswith(expected_prefix):
            errors.append(
                f"solve-failure evidence reference must stay under {expected_prefix}: {family}: {replay_ref}"
            )
        elif family_dir is not None:
            rel_under_family = replay_ref[len(expected_prefix) :]
            replay_path = _resolve_contained_path(family_dir, rel_under_family)
            if replay_path is None:
                errors.append(f"solve-failure evidence path escapes evidence/: {family}: {replay_ref}")
            elif verify_local and not replay_path.is_file():
                errors.append(f"local solve-failure replay file is unavailable: {family}: {replay_path}")
        if family_dir is not None and verify_local and not family_dir.is_dir():
            errors.append(f"local solve-failure family directory is unavailable: {family}: {family_dir}")

    begin, end = EVIDENCE_MARKERS
    if text.count(begin) != 1 or text.count(end) != 1 or text.find(begin) >= text.find(end):
        errors.append("solve-failure generated markers are missing or out of order in evidence/TRACKING.md")
        return errors
    body = text.split(begin, 1)[1].split(end, 1)[0]
    generated_counts: dict[str, int] = {}
    for line in body.splitlines():
        if not line.startswith("| `"):
            continue
        columns = [column.strip() for column in line.strip().strip("|").split("|")]
        if len(columns) != 4:
            errors.append(f"solve-failure generated row must contain four columns: {line}")
            continue
        family = columns[0].strip("`")
        run_count = columns[1]
        if not EVIDENCE_FAMILY_RE.fullmatch(family):
            errors.append(f"invalid solve-failure generated family ID: {family}")
        if family in generated_counts:
            errors.append(f"duplicate solve-failure generated row: {family}")
        if not run_count.isdigit() or int(run_count) <= 0:
            errors.append(f"invalid solve-failure run count for {family}: {run_count}")
            generated_counts[family] = -1
        else:
            generated_counts[family] = int(run_count)

    if set(manual_families) != set(generated_counts):
        errors.append("evidence/TRACKING.md manual family ledger and generated index must cover the same families")

    if verify_local:
        disk_counts: dict[str, int] = {}
        if evidence_root.is_dir():
            for entry in sorted(evidence_root.iterdir()):
                if not entry.is_dir():
                    continue
                raw_root = entry / "raw-runs"
                runs = (
                    sum(1 for item in raw_root.iterdir() if item.is_dir())
                    if raw_root.is_dir()
                    else 0
                )
                if runs > 0:
                    disk_counts[entry.name] = runs

        for family, actual_runs in sorted(disk_counts.items()):
            if family not in generated_counts:
                errors.append(
                    f"local solve-failure family missing from evidence/TRACKING.md: {family} (runs={actual_runs})"
                )
            elif generated_counts[family] > 0 and actual_runs != generated_counts[family]:
                errors.append(
                    f"local solve-failure run count drift for {family}: ledger={generated_counts[family]} actual={actual_runs}"
                )
            replay_script = evidence_root / family / "replay.sh"
            if not replay_script.is_file():
                errors.append(f"local solve-failure replay.sh is unavailable: {family}: {replay_script}")

        for family, expected_runs in sorted(generated_counts.items()):
            if expected_runs > 0 and family not in disk_counts:
                errors.append(
                    f"local solve-failure family has no local raw-runs under evidence/: {family} (ledger={expected_runs})"
                )
    return errors


def _render_ledger(repo: Path, cases: list[Case]) -> str:
    feedback_root = (repo.resolve() / "feedback").resolve()
    lines = [
        MARKERS[0],
        "| ID | Bundle SHA-256 | Availability |",
        "|---|---|---|",
    ]
    for case in cases:
        match = LOCAL_RE.fullmatch(case.source)
        if match is None:
            raise ValueError(f"case source is not normalized: {case.case_id}")
        bundle = _resolve_contained_path(feedback_root, match.group(1))
        if bundle is None:
            raise ValueError(f"local feedback bundle escapes feedback/: {case.case_id}: {match.group(1)}")
        if not bundle.is_dir():
            raise ValueError(f"local feedback bundle is unavailable: {case.case_id}: {bundle}")
        lines.append(f"| {case.case_id} | `{bundle_digest(bundle)}` | `local-only` |")
    lines.append(MARKERS[1])
    return "\n".join(lines)


def write_tracking(repo: Path) -> None:
    path = repo / "feedback/TRACKING.md"
    text = path.read_text(encoding="utf-8")
    folder_re = re.compile(r"\[folder\]\(([^)]+)\)")
    text = folder_re.sub(lambda match: f"`local-evidence:{match.group(1)}`", text)
    cases = parse_cases(text)
    rendered = _render_ledger(repo, cases)
    begin, end = MARKERS
    if begin in text and end in text:
        text = re.sub(re.escape(begin) + r".*?" + re.escape(end), rendered, text, flags=re.DOTALL)
    else:
        marker = "## Closure Buckets"
        if marker not in text:
            raise ValueError("cannot place generated feedback ledger")
        text = text.replace(marker, f"## Local Evidence Digests\n\n{rendered}\n\n{marker}", 1)
    path.write_text(text, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument("--write", action="store_true")
    parser.add_argument("--verify-local", action="store_true")
    args = parser.parse_args()
    repo = args.repo_root.resolve()
    try:
        if args.write:
            write_tracking(repo)
        errors = check_tracking(repo, verify_local=args.verify_local)
    except (OSError, UnicodeError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1
    print(f"PASS feedback_evidence local={'verified' if args.verify_local else 'not-checked'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
