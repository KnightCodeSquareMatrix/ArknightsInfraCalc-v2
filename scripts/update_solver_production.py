#!/usr/bin/env python3
"""Build and deploy the Linux infra-cli to the live website server.

This is the single deployment entry for the shared-solver architecture:

    python3 scripts/update_solver_production.py

The script fixes the production target by default. It performs, in order:

1. Build the current worktree with SOLVER_GIT_COMMIT / SOLVER_BUILT_AT
   injected, after verifying that the entire repository worktree is clean (no
   modified, staged, or untracked files) and emitting a verifiable provenance
   manifest alongside the ELF.
2. Smoke-test the local ELF over `http-serve --bind 127.0.0.1:0`
   (`/healthz` + `/v1/capabilities` contract_version=2, executable fingerprint).
   `--skip-smoke` is forbidden for production deployments.
3. Package committed runtime data deterministically, excluding Bake tables and
   Box bundles, and update the GitHub Environment approval variable.
4. Upload the ELF and data, replace shared/bin/infra-cli, its SHA-256 sidecar
   and shared/bin-data on the server (the previous artifacts are backed up).
5. Derive a release archive from the active release (helper-owned paths
   excluded) and activate it through the server deployment helper
   (/usr/local/sbin/arknights-infra-deploy), which re-injects the solver
   into the new release, restarts website and plan worker, and rolls back
   automatically on failure.

Optional overrides:

    python3 scripts/update_solver_production.py --environment development
    python3 scripts/update_solver_production.py --local-elf /some/path/infra-cli
    python3 scripts/update_solver_production.py --ssh-target root@1.2.3.4
    python3 scripts/update_solver_production.py --public-health-url https://...
    python3 scripts/update_solver_production.py --no-build --provenance /path/to/infra-cli.provenance.json
    python3 scripts/update_solver_production.py --skip-github

On helper failure the script restores the previous shared solver pair on the
server and reverts the GitHub variable to its prior value, leaving the system
in the exact pre-deployment state.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import selectors
import shlex
import subprocess
import sys
import tarfile
import textwrap
import time
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Mapping

ROOT = Path(__file__).resolve().parents[1]
COMMIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
PROVENANCE_SCHEMA_VERSION = 1

SSH_TARGET = "root@114.66.55.78"
REPOSITORY = "Closure-RIIC/RIIC-Web"
ENV_VAR_NAME = "DEPLOY_APPROVED_SOLVER_SHA256"
LOCAL_ELF = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "release" / "infra-cli"

ENVIRONMENTS = {
    "production": {
        "gh_environment": "production",
        "app_root": "/opt/arknights-infra",
        "service": "arknights-infra",
        "solver_service": "arknights-infra-solver.service",
        "port": 4175,
        "debug_tools": "0",
        "rate_limit": "1",
    },
    "development": {
        "gh_environment": "development",
        "app_root": "/opt/arknights-infra-dev",
        "service": "arknights-infra-dev",
        "solver_service": "arknights-infra-dev-solver.service",
        "port": 4275,
        "debug_tools": "0",
        "rate_limit": "1",
    },
}


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run(
    cmd: list[str],
    *,
    stdin: str | None = None,
    check: bool = True,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess:
    print(f"\n$ {shlex.join(cmd)}")
    return subprocess.run(cmd, input=stdin, text=True, check=check, env=env, cwd=cwd)


def resolve_cargo_elf_path(
    repo_root: Path = ROOT,
    env: Mapping[str, str] | None = None,
) -> Path:
    effective_env = os.environ if env is None else env
    cargo_target = effective_env.get("CARGO_TARGET_DIR", "").strip()
    target_dir = Path(cargo_target).expanduser() if cargo_target else (repo_root / "target")
    return (target_dir / "release" / "infra-cli").resolve()


def resolve_deploy_elf_path(
    *,
    no_build: bool,
    requested_local_elf: Path | None,
    repo_root: Path = ROOT,
    env: Mapping[str, str] | None = None,
) -> Path:
    built_elf = resolve_cargo_elf_path(repo_root=repo_root, env=env)
    if no_build:
        return (requested_local_elf.expanduser().resolve() if requested_local_elf is not None else built_elf)
    if requested_local_elf is not None:
        requested = requested_local_elf.expanduser().resolve()
        if requested != built_elf:
            raise SystemExit(
                f"Refusing --local-elf={requested} during build mode: provenance can only be minted "
                f"for this build's fixed cargo output ({built_elf}). Pass --no-build with a verified "
                "provenance manifest to deploy a prebuilt ELF."
            )
    return built_elf


def ensure_elf(path: Path) -> None:
    with path.open("rb") as f:
        magic = f.read(4)
    if magic != b"\x7fELF":
        raise SystemExit(f"{path} is not a Linux ELF. Do not upload infra-cli.exe.")


def ensure_clean_worktree(repo_root: Path = ROOT) -> str:
    """Refuse to build or deploy from a dirty repository worktree (full repo check)."""
    status = subprocess.run(
        ["git", "status", "--porcelain=v1", "--untracked-files=normal"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    )
    dirty_lines = [line for line in status.stdout.splitlines() if line.strip()]
    if dirty_lines:
        preview = "; ".join(dirty_lines[:5])
        suffix = f" (+{len(dirty_lines) - 5} more)" if len(dirty_lines) > 5 else ""
        raise SystemExit(
            f"Repository worktree is dirty ({preview}{suffix}); commit or remove all uncommitted "
            "changes before building or deploying a solver artifact."
        )
    commit = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=repo_root,
        text=True,
        capture_output=True,
        check=True,
    ).stdout.strip()
    if not COMMIT_SHA_RE.fullmatch(commit):
        raise SystemExit(f"Invalid Git HEAD commit SHA: {commit!r}")
    return commit


def default_provenance_path(local_elf: Path) -> Path:
    return local_elf.with_name(f"{local_elf.name}.provenance.json")


def write_artifact_provenance(
    *,
    provenance_path: Path,
    git_commit: str,
    git_tree_sha: str,
    executable_sha256: str,
    runtime_data_sha256: str,
    runtime_data_manifest_sha256: str,
    built_at: str,
) -> dict[str, object]:
    record: dict[str, object] = {
        "schema_version": PROVENANCE_SCHEMA_VERSION,
        "provenance": "verified-git",
        "worktree_clean": True,
        "git_commit": git_commit,
        "git_tree_sha": git_tree_sha,
        "executable_sha256": executable_sha256,
        "runtime_data_sha256": runtime_data_sha256,
        "runtime_data_manifest_sha256": runtime_data_manifest_sha256,
        "built_at": built_at,
    }
    provenance_path.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return record


def verify_artifact_provenance(
    *,
    local_elf: Path,
    provenance_path: Path,
    expected_executable_sha256: str,
    expected_runtime_data_sha256: str,
    expected_runtime_data_manifest_sha256: str,
    expected_git_commit: str | None = None,
) -> dict[str, object]:
    """Fail-closed provenance check required for --no-build deployments."""
    if not provenance_path.is_file():
        raise SystemExit(
            f"--no-build refuses bare ELF without verifiable provenance manifest: {provenance_path}"
        )
    try:
        payload = json.loads(provenance_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise SystemExit(f"Invalid provenance manifest {provenance_path}: {exc}") from exc
    if not isinstance(payload, dict):
        raise SystemExit(f"Provenance manifest must be a JSON object: {provenance_path}")
    if payload.get("schema_version") != PROVENANCE_SCHEMA_VERSION:
        raise SystemExit(
            f"Unsupported provenance schema_version in {provenance_path}: {payload.get('schema_version')!r}"
        )
    if payload.get("provenance") != "verified-git" or payload.get("worktree_clean") is not True:
        raise SystemExit(
            f"Refusing non-verified or dirty artifact provenance in {provenance_path}: "
            f"provenance={payload.get('provenance')!r}, worktree_clean={payload.get('worktree_clean')!r}"
        )
    git_commit = payload.get("git_commit")
    if not isinstance(git_commit, str) or not COMMIT_SHA_RE.fullmatch(git_commit):
        raise SystemExit(f"Provenance manifest missing valid 40-char git_commit: {provenance_path}")
    if expected_git_commit is not None and git_commit != expected_git_commit:
        raise SystemExit(
            f"Provenance git_commit ({git_commit}) does not match repository HEAD ({expected_git_commit})."
        )
    recorded_elf_sha = payload.get("executable_sha256")
    if not isinstance(recorded_elf_sha, str) or not SHA256_RE.fullmatch(recorded_elf_sha):
        raise SystemExit(f"Provenance manifest missing valid executable_sha256: {provenance_path}")
    if recorded_elf_sha != expected_executable_sha256:
        raise SystemExit(
            f"Provenance executable_sha256 ({recorded_elf_sha}) does not match ELF {local_elf} "
            f"({expected_executable_sha256})."
        )
    recorded_data_sha = payload.get("runtime_data_sha256")
    recorded_manifest_sha = payload.get("runtime_data_manifest_sha256")
    if not isinstance(recorded_data_sha, str) or not SHA256_RE.fullmatch(recorded_data_sha):
        raise SystemExit(f"Provenance manifest missing valid runtime_data_sha256: {provenance_path}")
    if not isinstance(recorded_manifest_sha, str) or not SHA256_RE.fullmatch(recorded_manifest_sha):
        raise SystemExit(
            f"Provenance manifest missing valid runtime_data_manifest_sha256: {provenance_path}"
        )
    if recorded_data_sha != expected_runtime_data_sha256:
        raise SystemExit(
            f"Provenance runtime_data_sha256 ({recorded_data_sha}) does not match current runtime data "
            f"archive ({expected_runtime_data_sha256})."
        )
    if recorded_manifest_sha != expected_runtime_data_manifest_sha256:
        raise SystemExit(
            f"Provenance runtime_data_manifest_sha256 ({recorded_manifest_sha}) does not match current "
            f"runtime data manifest ({expected_runtime_data_manifest_sha256})."
        )
    return payload


def validate_smoke_policy(
    *,
    environment: str,
    skip_smoke: bool,
    skip_smoke_reason: str,
    confirm_skip_smoke: bool,
) -> None:
    if not skip_smoke:
        return
    if environment == "production":
        raise SystemExit(
            "--skip-smoke is forbidden for production deployments; remove --skip-smoke."
        )
    if not confirm_skip_smoke or len(skip_smoke_reason.strip()) < 10:
        raise SystemExit(
            f"--skip-smoke in {environment} requires both --confirm-skip-smoke and "
            "--skip-smoke-reason (at least 10 characters)."
        )


def package_runtime_data(output: Path, *, repo_root: Path = ROOT) -> tuple[str, str]:
    """Ship the committed data deterministically and return (archive_sha256, manifest_sha256)."""
    source = subprocess.run(
        ["git", "archive", "--format=tar", "HEAD:data"],
        cwd=repo_root, capture_output=True, check=True,
    ).stdout
    commit = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=repo_root,
        capture_output=True, text=True, check=True,
    ).stdout.strip()
    checksums: list[str] = []
    with tarfile.open(fileobj=io.BytesIO(source), mode="r:") as archive:
        members = sorted(archive.getmembers(), key=lambda item: item.name)
        with output.open("wb") as raw_out, gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w:") as bundle:
                for member in members:
                    if member.name == "baked" or member.name.startswith("baked/"):
                        continue
                    if member.name == "fixtures/box-bundles" or member.name.startswith("fixtures/box-bundles/"):
                        continue
                    # Only the engine's standard fixture is a runtime dependency.
                    # Collected accounts also exist under legacy fixture paths.
                    if member.name.startswith("fixtures/") and not member.name.startswith("fixtures/243/"):
                        continue
                    if member.name == "feedback_regression_seeds" or member.name.startswith("feedback_regression_seeds/"):
                        continue
                    if member.isdir():
                        continue
                    if not member.isfile():
                        raise SystemExit(f"Runtime data must be regular files: {member.name}")
                    extracted = archive.extractfile(member)
                    if extracted is None:
                        raise SystemExit(f"Unable to extract runtime data member: {member.name}")
                    content = extracted.read()
                    entry = tarfile.TarInfo(member.name)
                    entry.mode = 0o644
                    entry.mtime = 0
                    entry.size = len(content)
                    bundle.addfile(entry, io.BytesIO(content))
                    checksums.append(f"{hashlib.sha256(content).hexdigest()}  {member.name}\n")
                commit_bytes = (commit + "\n").encode()
                entry = tarfile.TarInfo(".solver-data-commit")
                entry.mode = 0o644
                entry.mtime = 0
                entry.size = len(commit_bytes)
                bundle.addfile(entry, io.BytesIO(commit_bytes))
                checksums.append(f"{hashlib.sha256(commit_bytes).hexdigest()}  .solver-data-commit\n")
                manifest_bytes = "".join(checksums).encode()
                entry = tarfile.TarInfo(".solver-data.sha256")
                entry.mode = 0o644
                entry.mtime = 0
                entry.size = len(manifest_bytes)
                bundle.addfile(entry, io.BytesIO(manifest_bytes))
    manifest_sha256 = hashlib.sha256(manifest_bytes).hexdigest()
    archive_sha256 = sha256(output)
    print(f"Runtime data: commit={commit} files={len(checksums) - 1} archive={output}")
    return archive_sha256, manifest_sha256


def confirmed_remote_solver_sha256(ssh_target: str, environment: str) -> str:
    """Check file consistency after the deployment has reported a completed rollback."""
    app_root = ENVIRONMENTS[environment]["app_root"]
    script = textwrap.dedent(f"""
        set -euo pipefail
        app_root={shlex.quote(app_root)}
        release=$(readlink -f "$app_root/current")
        kind=$(node -p 'JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).kind' "$release/.release-artifact.json")
        case "$kind" in
          riic-web-tanstack-start) runtime="$release/.output" ;;
          riic-web-standalone) runtime="$release/.next/standalone" ;;
          *) exit 1 ;;
        esac
        digest=$(sha256sum "$app_root/shared/bin/infra-cli" | cut -d ' ' -f 1)
        test "$(cat "$app_root/shared/bin/infra-cli.sha256")" = "$digest"
        test "$(sha256sum "$runtime/bin/infra-cli" | cut -d ' ' -f 1)" = "$digest"
        grep -Fx "INFRA_CLI_EXPECTED_SHA256=$digest" "$runtime/.env.production.local" >/dev/null
        printf '%s\\n' "$digest"
    """)
    probe = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", ssh_target, "bash", "-s"],
        input=script, capture_output=True, text=True, timeout=30, check=True,
    )
    return probe.stdout.strip()


def gh_environment_variable(gh_environment: str, value: str | None) -> str:
    url = (
        f"repos/{REPOSITORY}/environments/{gh_environment}/variables/{ENV_VAR_NAME}"
    )
    if value is None:
        result = subprocess.run(
            ["gh", "api", url, "--jq", ".value"], text=True, capture_output=True, check=True
        )
        return result.stdout.strip()
    subprocess.run(["gh", "api", "--method", "PATCH", url, "-f", f"value={value}"], check=True)
    return value


def verify_smoke_capabilities(
    health: dict[str, object],
    caps: dict[str, object],
    *,
    expected_sha256: str,
    expected_git_commit: str,
) -> dict[str, bool]:
    features = caps.get("features")
    checks = {
        "health_ok": health.get("ok") is True,
        "http_api_version": caps.get("http_api_version") == "v1",
        "contract_version": caps.get("contract_version") == 2,
        "schedule_model": caps.get("schedule_model") == "isomorphic_shifts_v1",
        "schedule_import": isinstance(features, list) and "schedule_import" in features,
        "schedule_export": isinstance(features, list) and "schedule_export" in features,
        "fingerprint": caps.get("solver_executable_sha256") == expected_sha256,
        "git_commit": caps.get("solver_git_commit") == expected_git_commit,
    }
    print(f"Smoke capabilities: {json.dumps(checks, indent=2)}")
    print(
        f"  git_commit={caps.get('solver_git_commit')} "
        f"expected_git_commit={expected_git_commit} "
        f"built_at={caps.get('solver_built_at')}"
    )
    if not all(checks.values()):
        failed = [name for name, passed in checks.items() if not passed]
        raise SystemExit(
            f"Local http-serve smoke test failed checks ({', '.join(failed)}); refusing to deploy."
        )
    return checks


def smoke_test(local_elf: Path, expected_sha256: str, expected_git_commit: str) -> None:
    proc = subprocess.Popen(
        [str(local_elf), "http-serve", "--bind", "127.0.0.1:0", "--no-bake"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        base_url: str | None = None
        deadline = time.monotonic() + 20.0
        assert proc.stderr is not None
        stderr_fd = proc.stderr.fileno()
        os.set_blocking(stderr_fd, False)
        selector = selectors.DefaultSelector()
        selector.register(stderr_fd, selectors.EVENT_READ)
        buf = b""
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                events = selector.select(timeout=remaining)
                if not events:
                    if proc.poll() is not None:
                        break
                    continue
                try:
                    chunk = os.read(stderr_fd, 4096)
                except BlockingIOError:
                    continue
                if not chunk:
                    if proc.poll() is not None:
                        break
                    continue
                buf += chunk
                while b"\n" in buf:
                    raw_line, buf = buf.split(b"\n", 1)
                    line = raw_line.decode("utf-8", errors="replace")
                    match = re.search(r"listening on (http://127\.0\.0\.1:\d+)", line)
                    if match:
                        base_url = match.group(1)
                        break
                if base_url is not None:
                    break
        finally:
            selector.close()
        if base_url is None:
            raise SystemExit("Local http-serve smoke test failed to bind listener.")

        with urllib.request.urlopen(f"{base_url}/healthz", timeout=10) as resp:
            health = json.loads(resp.read().decode("utf-8"))
        with urllib.request.urlopen(f"{base_url}/v1/capabilities", timeout=10) as resp:
            caps = json.loads(resp.read().decode("utf-8"))

        verify_smoke_capabilities(
            health,
            caps,
            expected_sha256=expected_sha256,
            expected_git_commit=expected_git_commit,
        )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def remote_deploy_script(
    *,
    environment: str,
    local_elf_sha256: str,
    local_data_sha256: str,
    public_health_url: str,
) -> str:
    cfg = ENVIRONMENTS[environment]
    app_root = cfg["app_root"]
    service = cfg["service"]
    port = cfg["port"]
    debug_tools = cfg["debug_tools"]
    rate_limit = cfg["rate_limit"]
    remote_tmp = "/root/infra-cli.new"
    trusted_bin = f"{app_root}/shared/bin"
    trusted_solver = f"{trusted_bin}/infra-cli"
    sidecar = f"{trusted_bin}/infra-cli.sha256"
    helper = "/usr/local/sbin/arknights-infra-deploy"
    repository = REPOSITORY
    public_health_arg = public_health_url or ""

    return textwrap.dedent(
        f"""
        set -euo pipefail

        app_root={shlex.quote(app_root)}
        solver_service={shlex.quote(cfg["solver_service"])}
        trusted_bin={shlex.quote(trusted_bin)}
        trusted_solver={shlex.quote(trusted_solver)}
        sidecar={shlex.quote(sidecar)}
        remote_tmp={shlex.quote(remote_tmp)}
        expected_sha256={shlex.quote(local_elf_sha256)}
        remote_data_tmp=/root/infra-cli-data.tar.gz
        expected_data_sha256={shlex.quote(local_data_sha256)}
        trusted_data="$app_root/shared/bin-data"
        shared_data_link="$trusted_bin/data"
        shared_data_link_created=0
        public_health_arg={shlex.quote(public_health_arg)}

        echo "=== 0. upload sanity ==="
        test -f "$remote_tmp"
        test "$(sha256sum "$remote_tmp" | cut -d ' ' -f 1)" = "$expected_sha256"
        test "$(od -An -tx1 -N4 "$remote_tmp" | tr -d ' \\n')" = "7f454c46"
        test "$(sha256sum "$remote_data_tmp" | cut -d ' ' -f 1)" = "$expected_data_sha256"

        echo "=== 1. read active release identity ==="
        current_release=$(readlink -f "$app_root/current")
        case "$current_release" in
          "$app_root"/releases/*) ;;
          *) echo "current 指向了 release 根目录之外：$current_release" >&2; exit 1 ;;
        esac
        manifest="$current_release/.release-artifact.json"
        test -f "$manifest"
        release_sha=$(node -e 'const m=JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8"));process.stdout.write(m.releaseSha)' "$manifest")
        release_tree_sha=$(node -e 'const m=JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8"));process.stdout.write(m.releaseTreeSha)' "$manifest")
        artifact_kind=$(node -e 'const m=JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8"));process.stdout.write(m.kind)' "$manifest")
        case "$artifact_kind" in
          riic-web-tanstack-start) runtime_subdir=.output ;;
          riic-web-standalone) runtime_subdir=.next/standalone ;;
          *) echo "Unsupported release artifact kind: $artifact_kind" >&2; exit 1 ;;
        esac
        [[ "$release_sha" =~ ^[0-9a-f]{{40}}$ ]]
        [[ "$release_tree_sha" =~ ^[0-9a-f]{{40}}$ ]]
        echo "release_sha=$release_sha"
        echo "release_tree_sha=$release_tree_sha"
        archive=/tmp/arknights-infra-{environment}-"$release_sha".tar.gz

        echo "=== 2. back up current shared solver pair ==="
        old_sha=$(sha256sum "$trusted_solver" | cut -d ' ' -f 1)
        ts=$(date -u +%Y%m%dT%H%M%SZ)
        backup_dir="$app_root/shared/solver-backups/$ts-$old_sha"
        test ! -e "$backup_dir"
        install -d -m 0700 -o root -g root "$backup_dir"
        cp -a "$trusted_solver" "$backup_dir/infra-cli"
        cp -a "$sidecar" "$backup_dir/infra-cli.sha256"
        echo "backup_dir=$backup_dir"

        restore_complete=0
        data_installed=0
        restore_shared() {{
          echo "Restoring previous shared solver pair from $backup_dir." >&2
          install -m 0755 -o root -g root "$backup_dir/infra-cli" "$trusted_bin/infra-cli.new"
          printf '%s\\n' "$old_sha" > "$sidecar.new"
          chmod 0644 "$sidecar.new"
          mv -Tf "$trusted_bin/infra-cli.new" "$trusted_solver"
          mv -Tf "$sidecar.new" "$sidecar"
          test "$(sha256sum "$trusted_solver" | cut -d ' ' -f 1)" = "$old_sha"
          test "$(cat "$sidecar")" = "$old_sha"
          if [[ -d "$backup_dir/bin-data" ]]; then
            if [[ -e "$trusted_data" ]]; then
              mv -T "$trusted_data" "$backup_dir/failed-bin-data"
            fi
            mv -T "$backup_dir/bin-data" "$trusted_data"
          elif [[ "$data_installed" == "1" ]]; then
            mv -T "$trusted_data" "$backup_dir/failed-bin-data"
          fi
          if [[ "$shared_data_link_created" == "1" ]]; then
            rm -- "$shared_data_link"
          fi
          if systemctl cat "$solver_service" >/dev/null 2>&1; then
            systemctl restart "$solver_service" || true
          fi
          echo "restored_shared_sha=$old_sha" >&2
        }}
        # Exit 76 is emitted only after this foreground deployment has restored
        # the previous shared artifacts and is terminating. SSH loss is 255.
        trap 'if [[ "$restore_complete" == "0" && -f "$backup_dir/infra-cli" ]]; then restore_shared; exit 76; fi' EXIT

        data_stage="$app_root/shared/.bin-data-$ts-$expected_sha256"
        test ! -e "$data_stage"
        install -d -m 0755 -o root -g root "$data_stage"
        tar -xzf "$remote_data_tmp" -C "$data_stage" --no-same-owner --no-same-permissions
        (cd "$data_stage" && sha256sum --check --quiet .solver-data.sha256)

        echo "=== 3. atomic shared solver replacement ==="
        if [[ -e "$trusted_data" ]]; then
          test -d "$trusted_data"
          test ! -L "$trusted_data"
          mv -T "$trusted_data" "$backup_dir/bin-data"
        fi
        mv -T "$data_stage" "$trusted_data"
        data_installed=1
        if [[ -L "$shared_data_link" ]]; then
          test "$(readlink -f "$shared_data_link")" = "$trusted_data"
        else
          test ! -e "$shared_data_link"
          ln -s ../bin-data "$shared_data_link"
          shared_data_link_created=1
        fi
        install -m 0755 -o root -g root "$remote_tmp" "$trusted_bin/infra-cli.new"
        printf '%s\\n' "$expected_sha256" > "$sidecar.new"
        chmod 0644 "$sidecar.new"
        mv -Tf "$trusted_bin/infra-cli.new" "$trusted_solver"
        mv -Tf "$sidecar.new" "$sidecar"
        test "$(sha256sum "$trusted_solver" | cut -d ' ' -f 1)" = "$expected_sha256"
        test "$(cat "$sidecar")" = "$expected_sha256"
        stat -c "solver %a %U:%G" "$trusted_solver"
        stat -c "sidecar %a %U:%G" "$sidecar"
        if systemctl cat "$solver_service" >/dev/null 2>&1; then
          systemctl restart "$solver_service"
          systemctl is-active --quiet "$solver_service"
        fi

        echo "=== 4. derive release archive from active release ==="
        rm -f "$archive"
        # TanStack releases may have a legacy .next/cache created at runtime.
        # The v7 helper rejects any .next root in a TanStack archive.
        extra_excludes=()
        if [[ "$artifact_kind" == "riic-web-tanstack-start" ]]; then
          extra_excludes+=(--exclude="./.next")
        fi
        tar -C "$current_release" --sort=name --owner=0 --group=0 --numeric-owner --format=gnu \
          --exclude="./.release-sha" \
          --exclude="./.next/cache" \
          --exclude="./.next/standalone/.next/cache" \
          --exclude="./.next/standalone/.env*" \
          --exclude="./.next/standalone/bin" \
          --exclude="./.output/.env*" \
          --exclude="./.output/bin" \
          --exclude="./.output/.next/cache" \
          "${{extra_excludes[@]}}" \
          -cf - . | gzip --best --no-name > "$archive"
        gzip -t "$archive"
        if tar -tzf "$archive" | grep -E "^\\./\\.release-sha$|^\\./(\\.next/standalone|\\.output)/(bin(/|$)|\\.env)" >/dev/null; then
          echo "Release archive contains helper-owned paths." >&2
          exit 1
        fi

        echo "=== 5. activate through the deployment helper ==="
        if ! {helper} {environment} "$release_sha" "$archive" \\
            "$app_root" {service} arkinfra {port} "$public_health_arg" \\
            {debug_tools} {rate_limit} {repository} "$expected_sha256" "$release_tree_sha"; then
          echo "Deployment helper failed; the shared solver pair will be restored on exit." >&2
          exit 1
        fi
        restore_complete=1

        echo "=== 6. final consistency check ==="
        current_release=$(readlink -f "$app_root/current")
        installed_solver="$current_release/$runtime_subdir/bin/infra-cli"
        env_file="$current_release/$runtime_subdir/.env.production.local"
        test -f "$installed_solver"
        test -f "$env_file"
        test "$(sha256sum "$trusted_solver" | cut -d ' ' -f 1)" = "$expected_sha256"
        test "$(cat "$sidecar")" = "$expected_sha256"
        test "$(sha256sum "$installed_solver" | cut -d ' ' -f 1)" = "$expected_sha256"
        installed_data="$current_release/$runtime_subdir/bin/data"
        test "$(readlink -f "$shared_data_link")" = "$trusted_data"
        cmp "$trusted_data/.solver-data.sha256" "$installed_data/.solver-data.sha256"
        (cd "$trusted_data" && sha256sum --check --quiet .solver-data.sha256)
        (cd "$installed_data" && sha256sum --check --quiet .solver-data.sha256)
        grep -Fx "INFRA_CLI_EXPECTED_SHA256=$expected_sha256" "$env_file" >/dev/null
        echo "shared=$(sha256sum "$trusted_solver" | cut -d ' ' -f 1)"
        echo "sidecar=$(cat "$sidecar")"
        echo "release_solver=$(sha256sum "$installed_solver" | cut -d ' ' -f 1)"
        echo "runtime_data_commit=$(cat "$installed_data/.solver-data-commit")"
        echo "env_fingerprint=$(grep -F 'INFRA_CLI_EXPECTED_SHA256=' "$env_file" | cut -d= -f2)"
        systemctl is-active --quiet {service}
        health=$(curl -fsS --max-time 5 http://127.0.0.1:{port}/api/health)
        echo "$health" | node -e '
          let input = "";
          process.stdin.on("data", (chunk) => input += chunk);
          process.stdin.on("end", () => {{
            const body = JSON.parse(input);
            const queue = body?.data?.taskQueue;
            if (body?.success !== true
              || body?.data?.plannerReady !== true
              || queue?.ready !== true
              || queue?.releaseMatched !== true) process.exit(1);
          }});
        '
        echo "health=ready"
        echo "deployed_release=$current_release"
        """
    )


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--environment",
        choices=sorted(ENVIRONMENTS),
        default="production",
        help="target environment (default: production)",
    )
    parser.add_argument("--ssh-target", default=SSH_TARGET, help="ssh target host")
    parser.add_argument(
        "--local-elf",
        type=Path,
        default=None,
        help="local Linux infra-cli ELF to deploy (custom path allowed only with --no-build and verified provenance)",
    )
    parser.add_argument(
        "--public-health-url",
        default="",
        help="optional public HTTPS health URL checked after activation",
    )
    parser.add_argument(
        "--provenance",
        type=Path,
        default=None,
        help="path to provenance manifest JSON (defaults to <local-elf>.provenance.json; required with --no-build)",
    )
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="skip cargo build and deploy an existing ELF only when its provenance manifest verifies",
    )
    parser.add_argument(
        "--skip-smoke",
        action="store_true",
        help="non-production only emergency override (forbidden in production; requires --confirm-skip-smoke and --skip-smoke-reason)",
    )
    parser.add_argument(
        "--confirm-skip-smoke",
        action="store_true",
        help="explicit confirmation required alongside --skip-smoke in non-production environments",
    )
    parser.add_argument(
        "--skip-smoke-reason",
        default="",
        help="audit reason (min 10 chars) required alongside --skip-smoke in non-production environments",
    )
    parser.add_argument(
        "--skip-github",
        action="store_true",
        help="do not update the GitHub Environment approval variable",
    )
    return parser.parse_args(argv)


def build(
    *,
    repo_root: Path = ROOT,
    env: Mapping[str, str] | None = None,
) -> tuple[Path, str, str, str]:
    commit = ensure_clean_worktree(repo_root)
    tree_sha = subprocess.run(
        ["git", "rev-parse", "HEAD^{tree}"], cwd=repo_root, text=True, capture_output=True, check=True
    ).stdout.strip()
    built_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    built_elf = resolve_cargo_elf_path(repo_root=repo_root, env=env)
    target_dir = built_elf.parent.parent
    build_env = {
        **(dict(os.environ) if env is None else dict(env)),
        "CARGO_TARGET_DIR": str(target_dir),
        "SOLVER_GIT_COMMIT": commit,
        "SOLVER_BUILT_AT": built_at,
    }
    print(f"[BUILD] cwd={repo_root} target_dir={target_dir} git_commit={commit} tree={tree_sha} built_at={built_at}")
    run(
        ["cargo", "build", "--locked", "--release", "-p", "infra-cli"],
        env=build_env,
        cwd=repo_root,
    )
    if not built_elf.is_file():
        raise SystemExit(f"build did not produce {built_elf}")
    return built_elf, commit, tree_sha, built_at


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    cfg = ENVIRONMENTS[args.environment]
    validate_smoke_policy(
        environment=args.environment,
        skip_smoke=args.skip_smoke,
        skip_smoke_reason=args.skip_smoke_reason,
        confirm_skip_smoke=args.confirm_skip_smoke,
    )

    head_commit = ensure_clean_worktree(ROOT)

    local_elf = resolve_deploy_elf_path(
        no_build=args.no_build,
        requested_local_elf=args.local_elf,
        repo_root=ROOT,
    )
    provenance_path = (
        args.provenance.expanduser().resolve()
        if args.provenance is not None
        else default_provenance_path(local_elf)
    )
    build_meta: tuple[str, str, str] | None = None
    if not args.no_build:
        built_elf, commit, tree_sha, built_at = build(repo_root=ROOT)
        local_elf = built_elf
        build_meta = (commit, tree_sha, built_at)
    elif not local_elf.is_file():
        raise SystemExit(f"local ELF does not exist: {local_elf}")
    ensure_elf(local_elf)

    expected_sha256 = sha256(local_elf)
    local_data = local_elf.with_name("infra-cli-data.tar.gz")
    expected_data_sha256, expected_data_manifest_sha256 = package_runtime_data(local_data, repo_root=ROOT)

    if build_meta is not None:
        commit, tree_sha, built_at = build_meta
        expected_git_commit = commit
        write_artifact_provenance(
            provenance_path=provenance_path,
            git_commit=commit,
            git_tree_sha=tree_sha,
            executable_sha256=expected_sha256,
            runtime_data_sha256=expected_data_sha256,
            runtime_data_manifest_sha256=expected_data_manifest_sha256,
            built_at=built_at,
        )
    else:
        verified = verify_artifact_provenance(
            local_elf=local_elf,
            provenance_path=provenance_path,
            expected_executable_sha256=expected_sha256,
            expected_runtime_data_sha256=expected_data_sha256,
            expected_runtime_data_manifest_sha256=expected_data_manifest_sha256,
            expected_git_commit=head_commit,
        )
        expected_git_commit = str(verified["git_commit"])
        print(
            f"Verified provenance: manifest={provenance_path} "
            f"git_commit={expected_git_commit} built_at={verified.get('built_at')}"
        )

    print(f"Environment: {args.environment}")
    print(f"Local ELF: {local_elf}")
    print(f"Local sha256: {expected_sha256}")

    if not args.skip_smoke:
        smoke_test(local_elf, expected_sha256, expected_git_commit)
    else:
        print(f"[WARN] Smoke test skipped in {args.environment}: {args.skip_smoke_reason.strip()}")

    previous_sha256 = ""
    if not args.skip_github:
        previous_sha256 = gh_environment_variable(cfg["gh_environment"], None)
        print(f"GitHub {cfg['gh_environment']} {ENV_VAR_NAME}: {previous_sha256} -> {expected_sha256}")
        gh_environment_variable(cfg["gh_environment"], expected_sha256)

    remote_started = False
    try:
        run(["scp", str(local_elf), f"{args.ssh_target}:/root/infra-cli.new"])
        run(["scp", str(local_data), f"{args.ssh_target}:/root/infra-cli-data.tar.gz"])
        script = remote_deploy_script(
            environment=args.environment,
            local_elf_sha256=expected_sha256,
            local_data_sha256=expected_data_sha256,
            public_health_url=args.public_health_url,
        )
        remote_started = True
        run(["ssh", args.ssh_target, "bash", "-s"], stdin=script)
    except subprocess.CalledProcessError as error:
        if previous_sha256 and not args.skip_github:
            remote_sha256 = previous_sha256 if not remote_started else ""
            if remote_started and error.returncode == 76:
                try:
                    remote_sha256 = confirmed_remote_solver_sha256(args.ssh_target, args.environment)
                except (subprocess.SubprocessError, OSError) as error:
                    print(f"Cannot confirm remote activation state: {error}")
            if remote_sha256 == previous_sha256:
                print(f"Remote rollback confirmed; reverting GitHub {ENV_VAR_NAME} to {previous_sha256}")
                gh_environment_variable(cfg["gh_environment"], previous_sha256)
            else:
                print("Keeping the new GitHub approval: completed remote rollback was not confirmed.")
        raise

    if args.public_health_url:
        import urllib.request

        with urllib.request.urlopen(args.public_health_url, timeout=30) as response:
            payload = json.load(response)
        if payload.get("success") is not True or payload.get("data", {}).get("plannerReady") is not True:
            raise SystemExit(f"public health check failed: {args.public_health_url}")

    print(f"[RESULT] {args.environment} solver deployed: {expected_sha256}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as exc:
        raise SystemExit(exc.returncode) from exc
