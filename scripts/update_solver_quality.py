#!/usr/bin/env python3
"""Build and push infra-cli to the remote Quality runner.

Implements docs/接口与导出契约.md & docs/质量与验证规范.md (embeddedData hot-path, no bake):

    python3 scripts/update_solver_quality.py

By default, dirty worktrees are rejected fail-closed so unverified builds can never
impersonate a committed Git SHA. Pass `--experimental-dirty` to build an isolated
experimental candidate explicitly marked `provenance: "experimental-dirty"`,
`verified_git_sha: null`, and staged into a `-dirty-` isolated directory.

The runner only installs and archives the ELF. Job creation is intentionally
left to an explicit, separate Quality API request.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Mapping

ROOT = Path(__file__).resolve().parents[1]
LOCAL_ELF = ROOT / "target" / "release" / "infra-cli"
REMOTE_TARGET = "root@114.66.55.78"
REMOTE_INCOMING = "/var/lib/arknights-infra-quality/solver-incoming"
REMOTE_DIRTY_BASE = "/var/lib/arknights-infra-quality/solver-experimental"
COMMIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
EXPERIMENTAL_DIRTY_COMMIT_LABEL = "experimental-dirty"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def ensure_elf(path: Path) -> None:
    with path.open("rb") as f:
        magic = f.read(4)
    if magic != b"\x7fELF":
        raise SystemExit(f"{path} is not a Linux ELF. Do not upload infra-cli.exe.")


def run(
    cmd: list[str],
    *,
    stdin: str | None = None,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
) -> None:
    print(f"\n$ {shlex.join(cmd)}")
    subprocess.run(cmd, input=stdin, text=True, check=True, env=env, cwd=cwd)


def resolve_built_elf_path(
    *,
    repo_root: Path = ROOT,
    env: Mapping[str, str] | None = None,
) -> Path:
    effective_env = os.environ if env is None else env
    cargo_target = effective_env.get("CARGO_TARGET_DIR", "").strip()
    target_dir = Path(cargo_target).expanduser() if cargo_target else (repo_root / "target")
    return (target_dir / "release" / "infra-cli").resolve()


def build_quality_elf(
    *,
    repo_root: Path = ROOT,
    solver_git_commit: str,
    solver_built_at: str,
    env: Mapping[str, str] | None = None,
) -> Path:
    local_elf = resolve_built_elf_path(repo_root=repo_root, env=env)
    target_dir = local_elf.parent.parent
    build_env = {
        **(dict(os.environ) if env is None else dict(env)),
        "CARGO_TARGET_DIR": str(target_dir),
        "SOLVER_GIT_COMMIT": solver_git_commit,
        "SOLVER_BUILT_AT": solver_built_at,
    }
    run(
        ["cargo", "build", "--release", "-p", "infra-cli"],
        env=build_env,
        cwd=repo_root,
    )
    if not local_elf.is_file():
        raise SystemExit(f"cargo build did not produce {local_elf}")
    return local_elf


def build_remote_handoff_script(*, paths: dict[str, str], expected_sha256: str) -> str:
    if not SHA256_RE.fullmatch(expected_sha256):
        raise SystemExit(f"Invalid expected executable sha256: {expected_sha256!r}")
    return (
        "set -euo pipefail\n"
        f"partial={shlex.quote(paths['partial'])}\n"
        f"final={shlex.quote(paths['final'])}\n"
        f"lock={shlex.quote(paths['lock'])}\n"
        f"expected_sha256={shlex.quote(expected_sha256)}\n"
        "for attempt in $(seq 1 30); do\n"
        "  if mkdir \"$lock\" 2>/dev/null; then break; fi\n"
        "  if [ \"$attempt\" -eq 30 ]; then exit 75; fi\n"
        "  sleep 1\n"
        "done\n"
        "trap 'rmdir \"$lock\"' EXIT\n"
        "test -f \"$partial\"\n"
        "test ! -e \"$final\"\n"
        "if ! printf '%s  %s\\n' \"$expected_sha256\" \"$partial\" | sha256sum -c -; then\n"
        "  rm -f -- \"$partial\"\n"
        "  echo \"Remote sha256 mismatch for $partial; aborted handoff.\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "chown arkinfra:arkinfra \"$partial\"\n"
        "chmod 750 \"$partial\"\n"
        "mv \"$partial\" \"$final\"\n"
        "ls -la \"$(dirname \"$final\")\"\n"
    )


def checkpoint(name: str, detail: str) -> None:
    print(f"\n[{name}] {detail}")


def workspace_status(repo_root: Path = ROOT) -> tuple[str, bool, list[str]]:
    branch_proc = subprocess.run(
        ["git", "status", "--short", "--branch"],
        cwd=repo_root,
        text=True,
        capture_output=True,
        check=True,
    )
    branch_lines = branch_proc.stdout.splitlines()
    branch = branch_lines[0] if branch_lines else "unknown branch"

    porcelain_proc = subprocess.run(
        ["git", "status", "--porcelain=v1", "--untracked-files=normal"],
        cwd=repo_root,
        text=True,
        capture_output=True,
        check=True,
    )
    dirty_entries = [line for line in porcelain_proc.stdout.splitlines() if line.strip()]
    return branch, bool(dirty_entries), dirty_entries


def current_commit(repo_root: Path = ROOT) -> str:
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=repo_root,
        text=True,
        capture_output=True,
        check=True,
    )
    commit = result.stdout.strip()
    if not COMMIT_SHA_RE.fullmatch(commit):
        raise SystemExit(f"Invalid Git HEAD commit SHA: {commit!r}")
    return commit


def resolve_quality_provenance(
    *,
    dirty: bool,
    dirty_entries: list[str],
    head_commit: str,
    experimental_dirty: bool,
    built_at: str,
) -> dict[str, object]:
    """Fail-closed unless clean or explicitly flagged --experimental-dirty."""
    if dirty and not experimental_dirty:
        preview = "; ".join(dirty_entries[:5])
        suffix = f" (+{len(dirty_entries) - 5} more)" if len(dirty_entries) > 5 else ""
        raise SystemExit(
            f"Refusing to build quality solver from DIRTY worktree ({preview}{suffix}). "
            "Commit changes first, or pass --experimental-dirty to build an isolated "
            "experimental-dirty bundle (verified_git_sha=null)."
        )
    if dirty:
        return {
            "schema_version": 1,
            "provenance": "experimental-dirty",
            "worktree_clean": False,
            "verified_git_sha": None,
            "solver_git_commit": EXPERIMENTAL_DIRTY_COMMIT_LABEL,
            "base_head_hint": head_commit,
            "built_at": built_at,
        }
    return {
        "schema_version": 1,
        "provenance": "verified-git",
        "worktree_clean": True,
        "verified_git_sha": head_commit,
        "solver_git_commit": head_commit,
        "built_at": built_at,
    }


def resolve_remote_handoff_paths(
    *,
    executable_sha256: str,
    provenance: dict[str, object],
    timestamp_tag: str,
) -> dict[str, str]:
    if provenance["provenance"] == "experimental-dirty":
        isolated_dir = f"{REMOTE_DIRTY_BASE}/{timestamp_tag}-dirty-{executable_sha256[:12]}"
        return {
            "remote_dir": isolated_dir,
            "partial": f"{isolated_dir}/infra-cli.{executable_sha256}.partial",
            "final": f"{isolated_dir}/infra-cli",
            "provenance_remote": f"{isolated_dir}/provenance.json",
            "lock": f"{isolated_dir}/.infra-cli-upload.lock",
        }
    return {
        "remote_dir": REMOTE_INCOMING,
        "partial": f"{REMOTE_INCOMING}/infra-cli.{executable_sha256}.partial",
        "final": f"{REMOTE_INCOMING}/infra-cli",
        "provenance_remote": "",
        "lock": f"{REMOTE_INCOMING}/.infra-cli-upload.lock",
    }


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ssh-target", default=REMOTE_TARGET)
    parser.add_argument(
        "--experimental-dirty",
        action="store_true",
        help="explicitly allow building from a dirty worktree into an isolated -dirty- directory with verified_git_sha=null",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    remote_target = args.ssh_target

    checkpoint("1/5 WORKSPACE", f"repository={ROOT}")
    branch, dirty, dirty_entries = workspace_status(ROOT)
    print(f"  {branch}")
    print(f"  state={'DIRTY' if dirty else 'CLEAN'}")

    solver_built_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    head_commit = current_commit(ROOT)
    provenance = resolve_quality_provenance(
        dirty=dirty,
        dirty_entries=dirty_entries,
        head_commit=head_commit,
        experimental_dirty=args.experimental_dirty,
        built_at=solver_built_at,
    )
    solver_git_commit = str(provenance["solver_git_commit"])

    checkpoint("2/5 BUILD", "cargo build --release -p infra-cli")
    print(f"  provenance={provenance['provenance']}")
    print(f"  verified_git_sha={provenance['verified_git_sha']}")
    print(f"  solver_git_commit={solver_git_commit}")
    print(f"  built_at={solver_built_at}")
    local_elf = build_quality_elf(
        repo_root=ROOT,
        solver_git_commit=solver_git_commit,
        solver_built_at=solver_built_at,
    )
    ensure_elf(local_elf)
    executable_sha256 = sha256(local_elf)
    provenance["executable_sha256"] = executable_sha256

    local_provenance = local_elf.with_name(f"{local_elf.name}.quality-provenance.json")
    local_provenance.write_text(json.dumps(provenance, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    checkpoint("3/5 ARTIFACT", "Linux ELF verified")
    print(f"  path={local_elf}")
    print(f"  sha256={executable_sha256}")
    print(f"  provenance_file={local_provenance}")

    timestamp_tag = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    paths = resolve_remote_handoff_paths(
        executable_sha256=executable_sha256,
        provenance=provenance,
        timestamp_tag=timestamp_tag,
    )
    checkpoint("4/5 PUSH", f"target={remote_target} dir={paths['remote_dir']}")

    if provenance["provenance"] == "experimental-dirty":
        run(
            [
                "ssh",
                remote_target,
                f"install -d -m 750 -o arkinfra -g arkinfra {shlex.quote(paths['remote_dir'])}",
            ]
        )
        run(["scp", str(local_provenance), f"{remote_target}:{paths['provenance_remote']}"])

    run(["scp", str(local_elf), f"{remote_target}:{paths['partial']}"])
    remote_script = build_remote_handoff_script(paths=paths, expected_sha256=executable_sha256)
    run(["ssh", remote_target, "bash", "-s"], stdin=remote_script)

    checkpoint("5/5 HANDOFF", f"ELF atomically handed off ({provenance['provenance']}); no job created")
    print("\n[RESULT] HANDED OFF")
    print(f"  provenance={provenance['provenance']}")
    print(f"  verified_git_sha={provenance['verified_git_sha']}")
    print(f"  sha256={executable_sha256}")
    print(f"  remote_final={paths['final']}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as exc:
        raise SystemExit(exc.returncode) from exc
