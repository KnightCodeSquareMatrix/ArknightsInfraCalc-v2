#!/usr/bin/env python3
"""Fail-closed probe verifying solver provenance and dirty-worktree deployment gates.

Runs locally against temporary Git repositories without touching remote hosts,
production services, or Cargo builds.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import update_solver_production as prod
import update_solver_quality as quality


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _init_temp_repo(base: Path) -> tuple[Path, str, str]:
    repo = base / "repo"
    (repo / "data").mkdir(parents=True)
    (repo / "README.md").write_text("probe\n", encoding="utf-8")
    (repo / "data" / "skill_table.json").write_text('{"ok":true}\n', encoding="utf-8")
    _git(repo, "init")
    _git(repo, "config", "user.email", "probe@example.invalid")
    _git(repo, "config", "user.name", "Probe")
    _git(repo, "add", ".")
    _git(repo, "commit", "-m", "initial")
    head = _git(repo, "rev-parse", "HEAD")
    tree = _git(repo, "rev-parse", "HEAD^{tree}")
    return repo, head, tree


def _expect_system_exit(fn, label: str, expected_substring: str) -> None:
    try:
        fn()
    except SystemExit as exc:
        msg = str(exc)
        if expected_substring not in msg:
            raise AssertionError(
                f"{label}: expected message containing {expected_substring!r}, got {msg!r}"
            ) from exc
        return
    raise AssertionError(f"{label}: expected SystemExit, but succeeded")


def verify_production_gates() -> None:
    with tempfile.TemporaryDirectory(prefix="solver-prod-gate-") as tmp:
        base = Path(tmp)
        repo, head, tree = _init_temp_repo(base)

        # 1. Clean repo succeeds.
        assert prod.ensure_clean_worktree(repo) == head

        # 2. Modified file outside crates/ (e.g., README.md) is rejected.
        (repo / "README.md").write_text("dirty\n", encoding="utf-8")
        _expect_system_exit(
            lambda: prod.ensure_clean_worktree(repo),
            "prod modified tracked file",
            "dirty",
        )
        (repo / "README.md").write_text("probe\n", encoding="utf-8")

        # 3. Untracked file is also rejected.
        untracked = repo / "untracked.tmp"
        untracked.write_text("oops\n", encoding="utf-8")
        _expect_system_exit(
            lambda: prod.ensure_clean_worktree(repo),
            "prod untracked file",
            "dirty",
        )
        untracked.unlink()
        assert prod.ensure_clean_worktree(repo) == head

        # 4. --no-build provenance verification (positive and negative cases).
        elf = base / "infra-cli"
        elf.write_bytes(b"\x7fELFmock-binary-v1")
        elf_sha = prod.sha256(elf)
        data_archive = base / "infra-cli-data.tar.gz"
        data_sha, data_manifest_sha = prod.package_runtime_data(data_archive, repo_root=repo)
        # Deterministic archive check across second run.
        data_archive_2 = base / "infra-cli-data-2.tar.gz"
        data_sha_2, data_manifest_sha_2 = prod.package_runtime_data(data_archive_2, repo_root=repo)
        assert data_sha == data_sha_2, "package_runtime_data must be deterministic"
        assert data_manifest_sha == data_manifest_sha_2

        prov_path = prod.default_provenance_path(elf)
        # Missing provenance file -> rejected.
        _expect_system_exit(
            lambda: prod.verify_artifact_provenance(
                local_elf=elf,
                provenance_path=prov_path,
                expected_executable_sha256=elf_sha,
                expected_runtime_data_sha256=data_sha,
                expected_runtime_data_manifest_sha256=data_manifest_sha,
                expected_git_commit=head,
            ),
            "prod missing provenance",
            "without verifiable provenance",
        )

        # Valid provenance -> passes.
        prod.write_artifact_provenance(
            provenance_path=prov_path,
            git_commit=head,
            git_tree_sha=tree,
            executable_sha256=elf_sha,
            runtime_data_sha256=data_sha,
            runtime_data_manifest_sha256=data_manifest_sha,
            built_at="2026-12-06T00:00:00Z",
        )
        verified = prod.verify_artifact_provenance(
            local_elf=elf,
            provenance_path=prov_path,
            expected_executable_sha256=elf_sha,
            expected_runtime_data_sha256=data_sha,
            expected_runtime_data_manifest_sha256=data_manifest_sha,
            expected_git_commit=head,
        )
        assert verified["git_commit"] == head

        # Tampered ELF sha -> rejected.
        _expect_system_exit(
            lambda: prod.verify_artifact_provenance(
                local_elf=elf,
                provenance_path=prov_path,
                expected_executable_sha256="0" * 64,
                expected_runtime_data_sha256=data_sha,
                expected_runtime_data_manifest_sha256=data_manifest_sha,
                expected_git_commit=head,
            ),
            "prod mismatched elf sha",
            "executable_sha256",
        )

        # Tampered runtime data sha -> rejected.
        _expect_system_exit(
            lambda: prod.verify_artifact_provenance(
                local_elf=elf,
                provenance_path=prov_path,
                expected_executable_sha256=elf_sha,
                expected_runtime_data_sha256="f" * 64,
                expected_runtime_data_manifest_sha256=data_manifest_sha,
                expected_git_commit=head,
            ),
            "prod mismatched data sha",
            "runtime_data_sha256",
        )

        # Dirty provenance manifest -> rejected.
        dirty_prov = json.loads(prov_path.read_text(encoding="utf-8"))
        dirty_prov["provenance"] = "experimental-dirty"
        dirty_prov["worktree_clean"] = False
        prov_path.write_text(json.dumps(dirty_prov), encoding="utf-8")
        _expect_system_exit(
            lambda: prod.verify_artifact_provenance(
                local_elf=elf,
                provenance_path=prov_path,
                expected_executable_sha256=elf_sha,
                expected_runtime_data_sha256=data_sha,
                expected_runtime_data_manifest_sha256=data_manifest_sha,
                expected_git_commit=head,
            ),
            "prod dirty provenance rejected",
            "non-verified or dirty",
        )

        # 5. Smoke policy checks.
        _expect_system_exit(
            lambda: prod.validate_smoke_policy(
                environment="production",
                skip_smoke=True,
                skip_smoke_reason="emergency override reason long enough",
                confirm_skip_smoke=True,
            ),
            "prod --skip-smoke forbidden",
            "forbidden for production",
        )
        _expect_system_exit(
            lambda: prod.validate_smoke_policy(
                environment="development",
                skip_smoke=True,
                skip_smoke_reason="short",
                confirm_skip_smoke=False,
            ),
            "dev --skip-smoke without confirm/reason",
            "--confirm-skip-smoke",
        )
        prod.validate_smoke_policy(
            environment="development",
            skip_smoke=True,
            skip_smoke_reason="dev diagnostic build without local linux elf runner",
            confirm_skip_smoke=True,
        )

        # 6. Build mode rejects foreign --local-elf (cannot mint HEAD provenance for external old ELF).
        foreign_elf = base / "stale" / "infra-cli"
        _expect_system_exit(
            lambda: prod.resolve_deploy_elf_path(
                no_build=False,
                requested_local_elf=foreign_elf,
                repo_root=repo,
                env={},
            ),
            "prod build rejects foreign --local-elf",
            "provenance can only be minted",
        )
        # --no-build allows custom path (subject to provenance verification).
        assert (
            prod.resolve_deploy_elf_path(
                no_build=True,
                requested_local_elf=foreign_elf,
                repo_root=repo,
                env={},
            )
            == foreign_elf.resolve()
        )

        # 7. build() passes explicit cwd=repo_root and pins output ELF path to cargo target.
        captured_calls: list[dict[str, object]] = []
        original_run = prod.run

        def fake_prod_run(cmd, *, stdin=None, check=True, env=None, cwd=None):
            captured_calls.append({"cmd": cmd, "cwd": cwd, "env": env})
            target_dir = Path(env["CARGO_TARGET_DIR"])
            out_elf = target_dir / "release" / "infra-cli"
            out_elf.parent.mkdir(parents=True, exist_ok=True)
            out_elf.write_bytes(b"\x7fELFbuilt-from-repo")
            return subprocess.CompletedProcess(cmd, 0)

        prod.run = fake_prod_run
        try:
            built_elf, built_commit, built_tree, _ = prod.build(repo_root=repo, env={})
            assert built_commit == head and built_tree == tree
            assert built_elf == (repo / "target" / "release" / "infra-cli").resolve()
            assert len(captured_calls) == 1
            assert captured_calls[0]["cwd"] == repo
            assert Path(captured_calls[0]["env"]["CARGO_TARGET_DIR"]).resolve() == (repo / "target").resolve()
        finally:
            prod.run = original_run

        # 8. Smoke capability check enforces both executable sha256 AND solver_git_commit.
        good_health = {"ok": True}
        good_caps = {
            "http_api_version": "v1",
            "contract_version": 2,
            "schedule_model": "isomorphic_shifts_v1",
            "features": ["solve", "schedule_import", "schedule_export"],
            "solver_executable_sha256": elf_sha,
            "solver_git_commit": head,
            "solver_built_at": "2026-12-06T00:00:00Z",
        }
        prod.verify_smoke_capabilities(
            good_health, good_caps, expected_sha256=elf_sha, expected_git_commit=head
        )
        _expect_system_exit(
            lambda: prod.verify_smoke_capabilities(
                good_health,
                {**good_caps, "solver_git_commit": "0" * 40},
                expected_sha256=elf_sha,
                expected_git_commit=head,
            ),
            "prod smoke rejects mismatched solver_git_commit",
            "git_commit",
        )
        _expect_system_exit(
            lambda: prod.verify_smoke_capabilities(
                good_health,
                {**good_caps, "solver_executable_sha256": "0" * 64},
                expected_sha256=elf_sha,
                expected_git_commit=head,
            ),
            "prod smoke rejects mismatched solver_executable_sha256",
            "fingerprint",
        )


def verify_quality_gates() -> None:
    with tempfile.TemporaryDirectory(prefix="solver-quality-gate-") as tmp:
        base = Path(tmp)
        repo, head, _ = _init_temp_repo(base)

        # Clean worktree -> verified-git, normal incoming directory.
        _, dirty, entries = quality.workspace_status(repo)
        assert not dirty and entries == []
        clean_prov = quality.resolve_quality_provenance(
            dirty=dirty,
            dirty_entries=entries,
            head_commit=head,
            experimental_dirty=False,
            built_at="2026-12-06T00:00:00Z",
        )
        assert clean_prov["provenance"] == "verified-git"
        assert clean_prov["verified_git_sha"] == head
        assert clean_prov["solver_git_commit"] == head
        clean_paths = quality.resolve_remote_handoff_paths(
            executable_sha256="a" * 64,
            provenance=clean_prov,
            timestamp_tag="20261206T000000Z",
        )
        assert "-dirty-" not in clean_paths["final"]
        assert clean_paths["final"] == f"{quality.REMOTE_INCOMING}/infra-cli"

        # Dirty worktree -> default rejected.
        (repo / "README.md").write_text("dirty change\n", encoding="utf-8")
        _, dirty, entries = quality.workspace_status(repo)
        assert dirty and len(entries) == 1
        _expect_system_exit(
            lambda: quality.resolve_quality_provenance(
                dirty=dirty,
                dirty_entries=entries,
                head_commit=head,
                experimental_dirty=False,
                built_at="2026-12-06T00:00:00Z",
            ),
            "quality dirty rejected by default",
            "DIRTY worktree",
        )

        # Dirty worktree with --experimental-dirty -> isolated -dirty- path & verified_git_sha=None.
        dirty_prov = quality.resolve_quality_provenance(
            dirty=dirty,
            dirty_entries=entries,
            head_commit=head,
            experimental_dirty=True,
            built_at="2026-12-06T00:00:00Z",
        )
        assert dirty_prov["provenance"] == "experimental-dirty"
        assert dirty_prov["verified_git_sha"] is None
        assert dirty_prov["worktree_clean"] is False
        assert dirty_prov["solver_git_commit"] == "experimental-dirty"
        dirty_paths = quality.resolve_remote_handoff_paths(
            executable_sha256="b" * 64,
            provenance=dirty_prov,
            timestamp_tag="20261206T000000Z",
        )
        assert "-dirty-" in dirty_paths["remote_dir"]
        assert "-dirty-" in dirty_paths["final"]
        assert dirty_paths["final"] != f"{quality.REMOTE_INCOMING}/infra-cli"
        assert dirty_paths["provenance_remote"].endswith("/provenance.json")

        # build_quality_elf passes explicit cwd=repo_root and pins cargo target output.
        captured_quality: list[dict[str, object]] = []
        original_q_run = quality.run

        def fake_quality_run(cmd, *, stdin=None, env=None, cwd=None):
            captured_quality.append({"cmd": cmd, "cwd": cwd, "env": env})
            target_dir = Path(env["CARGO_TARGET_DIR"])
            out_elf = target_dir / "release" / "infra-cli"
            out_elf.parent.mkdir(parents=True, exist_ok=True)
            out_elf.write_bytes(b"\x7fELFquality-built")

        quality.run = fake_quality_run
        try:
            q_elf = quality.build_quality_elf(
                repo_root=repo,
                solver_git_commit=head,
                solver_built_at="2026-12-06T00:00:00Z",
                env={},
            )
            assert q_elf == (repo / "target" / "release" / "infra-cli").resolve()
            assert len(captured_quality) == 1
            assert captured_quality[0]["cwd"] == repo
            assert Path(captured_quality[0]["env"]["CARGO_TARGET_DIR"]).resolve() == (repo / "target").resolve()
        finally:
            quality.run = original_q_run

        # Remote handoff script enforces sha256sum -c - BEFORE mv and aborts+cleans on mismatch.
        expected_sha = "c" * 64
        handoff_script = quality.build_remote_handoff_script(paths=clean_paths, expected_sha256=expected_sha)
        assert f"expected_sha256={expected_sha}" in handoff_script
        assert "sha256sum -c -" in handoff_script
        assert handoff_script.index("sha256sum -c -") < handoff_script.index('mv "$partial" "$final"')
        assert 'rm -f -- "$partial"' in handoff_script
        _expect_system_exit(
            lambda: quality.build_remote_handoff_script(paths=clean_paths, expected_sha256="not-a-sha"),
            "quality remote handoff rejects invalid sha256",
            "Invalid expected executable sha256",
        )


def main() -> int:
    verify_production_gates()
    verify_quality_gates()
    print("PASS solver_provenance_gates (production=clean+provenance+smoke_policy, quality=dirty_reject+experimental_dirty_isolation)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
