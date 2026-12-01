#!/usr/bin/env python3
"""Batch-check persistent operboxes through the Rust rotation invariant gate."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Iterable
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from decimal import (
    MAX_EMAX,
    MIN_EMIN,
    Decimal,
    DecimalException,
    Inexact,
    Overflow as DecimalOverflow,
    Rounded,
    Underflow,
    localcontext,
)
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
GROUPS = {
    "representative": ROOT / "data/fixtures/box-bundles/collected/collected_operboxes",
    "high-owned": ROOT / "data/fixtures/box-bundles/high-owned",
}
REPOSITORY_BOX_DIR = "data/fixtures/collected_operboxes/collected_operboxes"
HIGH_OWNED_MIN = 300
SHA256_HEX_RE = re.compile(r"[0-9a-f]{64}")
_MISSING = object()
_MISSING_TEXT = "<missing>"
MAX_EXACT_DELTA_PREC = 100_000
MAX_ROTATION_DURATION_MINUTES = ((1 << 63) - 1) // ((1 << 31) + 1)

COMMON_RUNTIME_DATA_FILES: dict[str, str] = {
    "operator_instances.json": "operator_instances.json",
    "skill_table.json": "skill_table.json",
    "orchestration_rules.json": "orchestration_rules.json",
    "producer_rules.json": "producer_rules.json",
    "mood_model.json": "mood_model.json",
    "standalone_roster.json": "standalone_roster.json",
    "trade_segments.json": "trade_segments.json",
    "trade_shortcuts.json": "trade_shortcuts.json",
    "support_skill_registry.json": "support_skill_registry.json",
}
TIMED_ONLY_RUNTIME_DATA_FILES: dict[str, str] = {
    "operbox_full_e2.json": "fixtures/243/operbox_full_e2.json",
    "schedule_export.json": "fixtures/243/schedule_export.json",
}
AUTO_RUNTIME_DATA_FILES: dict[str, str] = dict(COMMON_RUNTIME_DATA_FILES)
RUNTIME_DATA_FILES: dict[str, str] = {
    **COMMON_RUNTIME_DATA_FILES,
    **TIMED_ONLY_RUNTIME_DATA_FILES,
}
ALWAYS_EMBEDDED_RUNTIME_KEYS: frozenset[str] = frozenset({"support_skill_registry.json"})
EMBEDDED_DATA_FILES: frozenset[str] = frozenset({
    "operator_instances.json",
    "skill_table.json",
    "producer_rules.json",
    "mood_model.json",
    "standalone_roster.json",
    "orchestration_rules.json",
    "trade_segments.json",
    "trade_shortcuts.json",
    "training_recommendations.json",
    "training_advice_knowledge.json",
    "fixtures/243/layout.json",
    "fixtures/243/operbox_full_e2.json",
    "fixtures/243/schedule_export.json",
    "support_skill_registry.json",
})
REQUIRED_SUMMARY_KEYS: tuple[str, ...] = (
    "rotation",
    "rotation_mode",
    "box_source",
    "no_fiammetta",
    "enable_support_combinations",
    "resolved_inputs",
    "boxes",
    "total",
    "checked",
    "completed",
    "failed",
    "failures",
)


def _reject_json_constant(value: str) -> Any:
    raise ValueError(f"invalid JSON constant: {value}")


def _reject_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj: dict[str, Any] = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON key: {key!r}")
        obj[key] = value
    return obj


def _strict_json_loads(
    text: str,
    *,
    preserve_decimal: bool = False,
    parse_float: Any = None,
) -> Any:
    kwargs: dict[str, Any] = {
        "parse_constant": _reject_json_constant,
        "object_pairs_hook": _reject_duplicate_keys,
    }
    if parse_float is not None:
        kwargs["parse_float"] = parse_float
    elif preserve_decimal:
        kwargs["parse_float"] = Decimal
    try:
        return json.loads(text, **kwargs)
    except (DecimalException, RecursionError) as error:
        raise ValueError(f"invalid JSON payload: {error}") from error


def _parse_summary_float(raw: str) -> Decimal | float:
    try:
        return Decimal(raw)
    except DecimalException:
        try:
            return float(raw)
        except (ValueError, OverflowError):
            return float("-inf") if raw.lstrip().startswith("-") else float("inf")


def _iter_json_dumps(obj: Any) -> str:
    """显式栈迭代 JSON 序列化器（等价于 ensure_ascii=False, indent=2, allow_nan=False）。"""
    parts: list[str] = []
    stack: list[tuple[Any, ...]] = [("val", obj, 0)]
    while stack:
        frame = stack.pop()
        if frame[0] == "raw":
            parts.append(frame[1])
            continue
        _, item, depth = frame
        if item is None:
            parts.append("null")
        elif type(item) is bool:
            parts.append("true" if item else "false")
        elif isinstance(item, int):
            parts.append(str(item))
        elif isinstance(item, float):
            if not math.isfinite(item):
                raise ValueError(f"Out of range float values are not JSON compliant: {item!r}")
            parts.append(repr(item))
        elif isinstance(item, Decimal):
            scalar = _decimal_to_json_scalar(item)
            if isinstance(scalar, float):
                if not math.isfinite(scalar):
                    raise ValueError(f"Out of range float values are not JSON compliant: {scalar!r}")
                parts.append(repr(scalar))
            else:
                parts.append(json.dumps(scalar, ensure_ascii=False, allow_nan=False))
        elif isinstance(item, str):
            parts.append(json.dumps(item, ensure_ascii=False, allow_nan=False))
        elif isinstance(item, list):
            if not item:
                parts.append("[]")
                continue
            parts.append("[\n")
            child_indent = "  " * (depth + 1)
            close_indent = "  " * depth
            stack.append(("raw", f"\n{close_indent}]"))
            for idx in range(len(item) - 1, -1, -1):
                if idx < len(item) - 1:
                    stack.append(("raw", ",\n"))
                stack.append(("val", item[idx], depth + 1))
                stack.append(("raw", child_indent))
        elif isinstance(item, dict):
            for key in item:
                if not isinstance(key, str):
                    raise TypeError(f"JSON object keys must be str, got {type(key).__name__}")
            if not item:
                parts.append("{}")
                continue
            parts.append("{\n")
            child_indent = "  " * (depth + 1)
            close_indent = "  " * depth
            stack.append(("raw", f"\n{close_indent}}}"))
            items_list = list(item.items())
            for idx in range(len(items_list) - 1, -1, -1):
                key, val = items_list[idx]
                if idx < len(items_list) - 1:
                    stack.append(("raw", ",\n"))
                stack.append(("val", val, depth + 1))
                encoded_key = json.dumps(key, ensure_ascii=False, allow_nan=False)
                stack.append(("raw", f"{child_indent}{encoded_key}: "))
        else:
            raise TypeError(f"Object of type {type(item).__name__} is not JSON serializable")
    return "".join(parts)


def _format_canonical_decimal(value: Decimal) -> str:
    if not value.is_finite():
        raise ValueError(f"non-finite JSON decimal: {value!r}")
    sign, digits, exponent = value.as_tuple()
    if not isinstance(exponent, int):
        raise ValueError(f"non-finite JSON decimal: {value!r}")
    digits_str = "".join(str(d) for d in digits).lstrip("0")
    if not digits_str:
        return "0"
    stripped = digits_str.rstrip("0")
    exp = exponent + (len(digits_str) - len(stripped))
    adjusted = exp + len(stripped) - 1
    prefix = "-" if sign else ""
    if abs(adjusted) > 10000:
        mantissa = stripped[0] if len(stripped) == 1 else f"{stripped[0]}.{stripped[1:]}"
        exp_sign = "+" if adjusted >= 0 else ""
        return f"{prefix}{mantissa}E{exp_sign}{adjusted}"
    if exp >= 0:
        return f"{prefix}{stripped}" + ("0" * exp)
    dot_pos = len(stripped) + exp
    if dot_pos > 0:
        return f"{prefix}{stripped[:dot_pos]}.{stripped[dot_pos:]}"
    return f"{prefix}0." + ("0" * (-dot_pos)) + stripped


def _canonical_json_bytes(obj: Any) -> bytes:
    parts: list[bytes] = []
    stack: list[tuple[str, Any]] = [("val", obj)]
    while stack:
        kind, item = stack.pop()
        if kind == "raw":
            parts.append(item)
            continue
        if item is None:
            parts.append(b"null")
        elif isinstance(item, bool):
            parts.append(b"true" if item else b"false")
        elif isinstance(item, int):
            parts.append(str(item).encode("utf-8"))
        elif isinstance(item, Decimal):
            parts.append(_format_canonical_decimal(item).encode("utf-8"))
        elif isinstance(item, float):
            if not math.isfinite(item):
                raise ValueError(f"non-finite JSON float: {item!r}")
            parts.append(_format_canonical_decimal(Decimal(repr(item))).encode("utf-8"))
        elif isinstance(item, str):
            parts.append(json.dumps(item, ensure_ascii=False, allow_nan=False).encode("utf-8"))
        elif isinstance(item, list):
            parts.append(b"[")
            stack.append(("raw", b"]"))
            for idx in range(len(item) - 1, -1, -1):
                stack.append(("val", item[idx]))
                if idx > 0:
                    stack.append(("raw", b","))
        elif isinstance(item, dict):
            for key in item:
                if not isinstance(key, str):
                    raise TypeError(f"JSON object keys must be strings, got {type(key).__name__}")
            parts.append(b"{")
            stack.append(("raw", b"}"))
            sorted_items = sorted(item.items(), key=lambda kv: kv[0])
            for idx in range(len(sorted_items) - 1, -1, -1):
                key, value = sorted_items[idx]
                encoded_key = json.dumps(key, ensure_ascii=False, allow_nan=False).encode("utf-8")
                stack.append(("val", value))
                stack.append(("raw", encoded_key + b":"))
                if idx > 0:
                    stack.append(("raw", b","))
        else:
            raise TypeError(f"unsupported JSON type: {type(item).__name__}")
    return b"".join(parts)


def _decimal_to_json_scalar(value: Decimal) -> float | str:
    if not value.is_finite():
        raise ValueError(f"non-finite JSON decimal: {value!r}")
    try:
        as_float = float(value)
    except OverflowError:
        as_float = math.inf
    if math.isfinite(as_float) and Decimal(repr(as_float)) == value:
        return as_float
    return _format_canonical_decimal(value)


def _jsonify_decimals(obj: Any) -> Any:
    if obj is _MISSING:
        return _MISSING_TEXT
    if isinstance(obj, Decimal):
        return _decimal_to_json_scalar(obj)
    if not isinstance(obj, (list, dict)):
        return obj
    root: Any = [] if isinstance(obj, list) else {}
    stack: list[tuple[Any, Any]] = [(obj, root)]
    while stack:
        src, dst = stack.pop()
        if isinstance(src, list):
            for item in src:
                if item is _MISSING:
                    dst.append(_MISSING_TEXT)
                elif isinstance(item, Decimal):
                    dst.append(_decimal_to_json_scalar(item))
                elif isinstance(item, list):
                    child_list: list[Any] = []
                    dst.append(child_list)
                    stack.append((item, child_list))
                elif isinstance(item, dict):
                    child_dict: dict[str, Any] = {}
                    dst.append(child_dict)
                    stack.append((item, child_dict))
                else:
                    dst.append(item)
        else:
            for key, value in src.items():
                if value is _MISSING:
                    dst[key] = _MISSING_TEXT
                elif isinstance(value, Decimal):
                    dst[key] = _decimal_to_json_scalar(value)
                elif isinstance(value, list):
                    child_list = []
                    dst[key] = child_list
                    stack.append((value, child_list))
                elif isinstance(value, dict):
                    child_dict = {}
                    dst[key] = child_dict
                    stack.append((value, child_dict))
                else:
                    dst[key] = value
    return root


def _json_number_to_float(value: Any) -> float | str | Any:
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, float)):
        return value
    if isinstance(value, Decimal):
        return _decimal_to_json_scalar(value)
    return value


def _is_valid_sha256(value: Any) -> bool:
    return isinstance(value, str) and SHA256_HEX_RE.fullmatch(value) is not None


class BatchProgress:
    """A recorded snapshot, not a process-liveness probe."""

    def __init__(self, output: Path | None, total: int, interval: float):
        self.output = output
        self.started = time.monotonic()
        self.last_print = self.started
        self.interval = interval
        self.lock = threading.Lock()
        self.value = {
            "schema_version": 1, "state": "running", "phase": "build",
            "total": total, "checked": 0, "completed": 0,
            "failure_counts": {k: 0 for k in ("invariant", "solver", "input", "timeout")},
            "last_result": None, "exit_code": None, "error": None, "changed": None,
            "started_at": datetime.now(timezone.utc).isoformat(),
            "output_dir": str(output.resolve()) if output else None,
            "summary_path": str((output / "summary.json").resolve()) if output else None,
        }
        self.update()

    def _write(self) -> None:
        self.value["updated_at"] = datetime.now(timezone.utc).isoformat()
        self.value["elapsed_seconds"] = round(time.monotonic() - self.started, 3)
        if self.output:
            temporary = None
            try:
                with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=self.output,
                                                 prefix=".progress-", delete=False) as handle:
                    temporary = Path(handle.name)
                    json.dump(self.value, handle, ensure_ascii=False, indent=2, allow_nan=False)
                    handle.write("\n")
                os.replace(temporary, self.output / "progress.json")
            finally:
                if temporary and temporary.exists():
                    temporary.unlink()

    def update(self, **values) -> None:
        with self.lock:
            self.value.update(values)
            self._write()

    def record(self, result: tuple[str, str, str, str]) -> None:
        category, group, name, _ = result
        with self.lock:
            self.value["checked"] += 1
            if category == "completed":
                self.value["completed"] += 1
            else:
                self.value["failure_counts"][category] += 1
            self.value["last_result"] = {"category": category, "group": group, "box": name}
            self._write()
            now = time.monotonic()
            if now - self.last_print >= self.interval:
                self.last_print = now
                print(f"progress={self.value['checked']}/{self.value['total']} "
                      f"completed={self.value['completed']} "
                      f"failed={sum(self.value['failure_counts'].values())}", flush=True)


def read_progress(directory: Path) -> dict:
    value = _strict_json_loads((directory / "progress.json").read_text(encoding="utf-8"))
    if (not isinstance(value, dict) or value.get("schema_version") != 1 or
            value.get("state") not in {"running", "completed", "failed"} or
            value.get("phase") not in {"build", "solve", "compare", "finished"}):
        raise ValueError("unsupported progress schema/state/phase")
    for key in ("total", "checked", "completed"):
        if type(value.get(key)) is not int or value[key] < 0:
            raise ValueError(f"invalid progress {key}")
    counts = value.get("failure_counts")
    if (not isinstance(counts, dict) or set(counts) != {"invariant", "solver", "input", "timeout"}
            or any(type(v) is not int or v < 0 for v in counts.values()) or
            value["checked"] != value["completed"] + sum(counts.values()) or
            not value["completed"] <= value["checked"] <= value["total"]):
        raise ValueError("inconsistent progress counters")
    if value["state"] == "running" and value.get("exit_code") is not None:
        raise ValueError("running progress cannot have a final exit_code")
    if value["state"] != "running" and type(value.get("exit_code")) is not int:
        raise ValueError("terminal progress requires exit_code")
    if value["state"] == "completed" and (value["phase"] != "finished" or
            value["checked"] != value["total"] or sum(counts.values()) or value["exit_code"] != 0):
        raise ValueError("completed progress must be a complete successful batch")
    if value["state"] == "failed" and value["exit_code"] == 0:
        raise ValueError("failed progress requires nonzero exit_code")
    elapsed = value.get("elapsed_seconds")
    if type(elapsed) not in (int, float) or not math.isfinite(elapsed) or elapsed < 0:
        raise ValueError("invalid elapsed_seconds")
    if not isinstance(value.get("updated_at"), str):
        raise ValueError("missing updated_at")
    return value


# 每次运行都会变化的耗时字段，比较前剔除。
VOLATILE_KEYS = {"elapsed"}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def executable_name() -> str:
    return "infra-cli.exe" if sys.platform == "win32" else "infra-cli"


def resolve_cargo_target_dir() -> Path:
    raw = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if not raw:
        return ROOT / "target"
    target_dir = Path(raw)
    return target_dir if target_dir.is_absolute() else (ROOT / target_dir)


def resolve_explicit_binary(raw: str | Path) -> Path:
    path = Path(raw)
    resolved = path.resolve()
    if sys.platform == "win32" and not resolved.exists() and resolved.suffix.lower() != ".exe":
        exe_candidate = Path(str(path) + ".exe").resolve()
        if exe_candidate.is_file():
            return exe_candidate
    return resolved


def normalize_sha256_hex(raw: str) -> str:
    cleaned = raw.strip().lower()
    if len(cleaned) != 64 or any(ch not in "0123456789abcdef" for ch in cleaned):
        raise ValueError(f"invalid SHA-256 hex digest: {raw!r}")
    return cleaned


def build_release_binary() -> Path:
    proc = subprocess.run(
        ["cargo", "build", "--release", "-p", "infra-cli", "--message-format=json"],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        check=True,
    )
    built_path: Path | None = None
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get("reason") == "compiler-artifact":
            target = message.get("target") or {}
            if target.get("name") == "infra-cli" and "bin" in (target.get("kind") or []):
                executable = message.get("executable")
                if isinstance(executable, str) and executable:
                    built_path = Path(executable)
    if built_path is None or not built_path.is_file():
        raise RuntimeError(
            "cargo build --release -p infra-cli --message-format=json "
            "did not emit an existing executable for target 'infra-cli'"
        )
    return built_path


def resolve_and_verify_binary(args) -> tuple[Path, str]:
    if not args.skip_build:
        built_binary = build_release_binary()
        if args.binary is not None:
            explicit = resolve_explicit_binary(args.binary)
            if explicit.resolve() != built_binary.resolve():
                raise ValueError(
                    f"--binary ({explicit.resolve()}) does not match built Cargo artifact "
                    f"({built_binary.resolve()})"
                )
            binary = explicit
        else:
            binary = built_binary
    else:
        if args.binary is not None:
            binary = resolve_explicit_binary(args.binary)
        else:
            binary = resolve_cargo_target_dir() / "release" / executable_name()

    if not binary.is_file():
        raise FileNotFoundError(f"infra-cli binary not found: {binary}")

    actual_sha256 = sha256_file(binary)
    if args.binary_sha256 is not None:
        expected_sha256 = normalize_sha256_hex(args.binary_sha256)
        if actual_sha256 != expected_sha256:
            raise ValueError(
                f"binary sha256 mismatch: expected {expected_sha256}, "
                f"got {actual_sha256} ({binary.resolve()})"
            )

    print(f"binary={binary.resolve()} sha256={actual_sha256}", flush=True)
    return binary, actual_sha256


def is_auto_rotation(rotation: str) -> bool:
    trimmed = rotation.strip()
    mode = trimmed.split("@", 1)[0].strip() if "@" in trimmed else trimmed
    return mode.lower() == "auto"


def runtime_data_files_for_rotation(rotation: str) -> dict[str, str]:
    return AUTO_RUNTIME_DATA_FILES if is_auto_rotation(rotation) else RUNTIME_DATA_FILES


def expected_artifacts(rotation: str) -> tuple[str, ...]:
    return ("rotation",) if is_auto_rotation(rotation) else ("profile", "rotation", "maa")


def resolve_data_file(rel_path: str, binary: Path) -> Path | None:
    if "ARKNIGHTS_INFRA_DATA_DIR" in os.environ:
        env_dir = os.environ["ARKNIGHTS_INFRA_DATA_DIR"]
        base_dir = Path(env_dir) if env_dir else ROOT
        if not base_dir.is_absolute():
            base_dir = ROOT / base_dir
        candidate = base_dir / rel_path
        if candidate.is_file():
            return candidate
        raise FileNotFoundError(
            f"ARKNIGHTS_INFRA_DATA_DIR is set, but {candidate} was not found"
        )

    roots: list[Path] = []
    exe_dir = binary.resolve().parent
    for candidate_root in (exe_dir / "data", exe_dir.parent / "data", ROOT / "data"):
        if candidate_root not in roots:
            roots.append(candidate_root)

    searched: list[str] = []
    for data_root in roots:
        candidate = data_root / rel_path
        searched.append(str(candidate))
        if candidate.is_file():
            return candidate
    if rel_path in EMBEDDED_DATA_FILES:
        return None
    raise FileNotFoundError(f"data file {rel_path} not found; searched {', '.join(searched)}")


def _embedded_record(binary_sha256: str) -> dict[str, Any]:
    return {
        "source": "embedded",
        "path": None,
        "sha256": None,
        "binary_sha256": binary_sha256,
    }


def resolve_runtime_inputs(args, binary: Path, binary_sha256: str) -> dict[str, Any]:
    if args.layout is not None:
        layout_path = args.layout if args.layout.is_absolute() else (ROOT / args.layout)
        if not layout_path.is_file():
            raise FileNotFoundError(f"layout file not found: {layout_path}")
        layout_info: dict[str, Any] = {
            "source": "file",
            "path": str(layout_path.resolve()),
            "sha256": sha256_file(layout_path),
            "explicit": True,
        }
    else:
        resolved_layout = resolve_data_file("fixtures/243/layout.json", binary)
        if resolved_layout is None:
            raise FileNotFoundError("default layout fixtures/243/layout.json not found on disk")
        layout_info = {
            "source": "file",
            "path": str(resolved_layout.resolve()),
            "sha256": sha256_file(resolved_layout),
            "explicit": False,
        }

    runtime_data: dict[str, dict[str, Any]] = {}
    for label, rel_path in runtime_data_files_for_rotation(args.rotation).items():
        if label in ALWAYS_EMBEDDED_RUNTIME_KEYS:
            runtime_data[label] = _embedded_record(binary_sha256)
            continue
        try:
            resolved = resolve_data_file(rel_path, binary)
        except FileNotFoundError:
            if rel_path == "fixtures/243/schedule_export.json":
                fallback = ROOT / "data/fixtures/243/schedule_export.json"
                if fallback.is_file():
                    resolved = fallback
                else:
                    raise
            else:
                raise
        if resolved is None:
            runtime_data[label] = _embedded_record(binary_sha256)
        else:
            runtime_data[label] = {
                "source": "file",
                "path": str(resolved.resolve()),
                "sha256": sha256_file(resolved),
            }

    return {
        "layout": layout_info,
        "runtime_data": runtime_data,
    }


def _load_canonical_artifact(path: Path) -> tuple[str, Any]:
    if not path.is_file():
        raise FileNotFoundError(f"missing artifact: {path}")
    data = _strict_json_loads(path.read_text(encoding="utf-8"), preserve_decimal=True)
    digest_input = (
        {key: value for key, value in data.items() if key not in VOLATILE_KEYS}
        if isinstance(data, dict)
        else data
    )
    digest = hashlib.sha256(_canonical_json_bytes(digest_input)).hexdigest()[:16]
    return digest, data


def canonical_sha(path: Path) -> str:
    """规范化后的内容哈希：强制 UTF-8 + JSON 合法校验，保留数值精度、拒绝重复键并去掉易变字段后按键排序。"""
    digest, _ = _load_canonical_artifact(path)
    return digest


def box_digests(
    output: Path,
    artifacts: tuple[str, ...] = ("profile", "rotation", "maa"),
    *,
    strict: bool = True,
) -> dict[str, str | None]:
    if strict:
        return {name: canonical_sha(output / f"{name}.json") for name in artifacts}
    digests: dict[str, str | None] = {}
    for name in artifacts:
        path = output / f"{name}.json"
        if not path.is_file():
            digests[name] = None
            continue
        try:
            digests[name] = canonical_sha(path)
        except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError):
            digests[name] = "INVALID_JSON"
    return digests


def _load_json_dict(path: Path, label: str) -> dict[str, Any]:
    if not path.is_file():
        raise FileNotFoundError(f"missing {label}: {path}")
    data = _strict_json_loads(
        path.read_text(encoding="utf-8"),
        parse_float=_parse_summary_float,
    )
    if not isinstance(data, dict):
        raise ValueError(f"{label} must be a JSON object: {path}")
    return data


def _validate_runtime_record(
    entry: Any,
    label: str,
    name: str,
    errors: list[str],
    summary_binary_sha256: Any = None,
    *,
    allowed_sources: frozenset[str] = frozenset({"embedded", "file"}),
) -> None:
    if not isinstance(entry, dict):
        errors.append(f"{label} summary.json {name} must be an object")
        return
    source = entry.get("source")
    if not isinstance(source, str) or source not in allowed_sources:
        errors.append(
            f"{label} summary.json {name} has unsupported or disallowed source: "
            f"{source!r} (allowed: {sorted(allowed_sources)})"
        )
        return
    if source == "embedded":
        if entry.get("path") is not None or entry.get("sha256") is not None:
            errors.append(f"{label} summary.json {name} embedded entry must have path=None and sha256=None")
        entry_bin_sha = entry.get("binary_sha256")
        if not _is_valid_sha256(entry_bin_sha):
            errors.append(f"{label} summary.json {name} embedded entry missing valid binary_sha256")
        elif not _is_valid_sha256(summary_binary_sha256):
            errors.append(
                f"{label} summary.json missing valid top-level binary_sha256 required by embedded {name}"
            )
        elif entry_bin_sha != summary_binary_sha256:
            errors.append(
                f"{label} summary.json {name} embedded binary_sha256 ({entry_bin_sha}) "
                f"does not match top-level binary_sha256 ({summary_binary_sha256})"
            )
        return
    path_val = entry.get("path")
    if not isinstance(path_val, str) or not path_val.strip():
        errors.append(f"{label} summary.json {name} missing non-empty path")
    if not _is_valid_sha256(entry.get("sha256")):
        errors.append(f"{label} summary.json {name} missing valid 64-hex sha256")


def _validate_run_summary(run_dir: Path, label: str) -> tuple[dict[str, Any], list[str]]:
    errors: list[str] = []
    summary = _load_json_dict(run_dir / "summary.json", f"{label} summary.json")
    for required in REQUIRED_SUMMARY_KEYS:
        if required not in summary:
            errors.append(f"{label} summary.json missing required field: {required}")
    if errors:
        return summary, errors

    rotation = summary.get("rotation")
    rotation_mode = summary.get("rotation_mode")
    box_source = summary.get("box_source")
    if not isinstance(rotation, str) or not rotation.strip():
        errors.append(f"{label} summary.json rotation must be a non-empty string")
    else:
        expected_mode = "auto" if is_auto_rotation(rotation) else "timed"
        if rotation_mode != expected_mode:
            errors.append(
                f"{label} summary.json rotation_mode={rotation_mode!r} does not match rotation={rotation!r}"
            )
    if not isinstance(box_source, str) or not box_source.strip():
        errors.append(f"{label} summary.json box_source must be a non-empty string")
    for flag in ("no_fiammetta", "enable_support_combinations"):
        if not isinstance(summary.get(flag), bool):
            errors.append(f"{label} summary.json {flag} must be a bool")

    summary_binary_sha256 = summary.get("binary_sha256")
    if summary_binary_sha256 is not None and not _is_valid_sha256(summary_binary_sha256):
        errors.append(f"{label} summary.json invalid top-level binary_sha256: {summary_binary_sha256!r}")

    resolved_inputs = summary.get("resolved_inputs")
    if not isinstance(resolved_inputs, dict):
        errors.append(f"{label} summary.json resolved_inputs must be an object")
    else:
        _validate_runtime_record(
            resolved_inputs.get("layout"),
            label,
            "resolved_inputs.layout",
            errors,
            summary_binary_sha256=summary_binary_sha256,
            allowed_sources=frozenset({"file"}),
        )
        runtime_data = resolved_inputs.get("runtime_data")
        if not isinstance(runtime_data, dict):
            errors.append(f"{label} summary.json resolved_inputs.runtime_data must be an object")
        else:
            if isinstance(rotation, str) and rotation.strip():
                expected_keys = set(runtime_data_files_for_rotation(rotation).keys())
                actual_keys = set(runtime_data.keys())
                if actual_keys != expected_keys:
                    missing_keys = sorted(expected_keys - actual_keys)
                    extra_keys = sorted(actual_keys - expected_keys)
                    errors.append(
                        f"{label} summary.json resolved_inputs.runtime_data keys mismatch: "
                        f"missing={missing_keys} extra={extra_keys}"
                    )
            for rt_key, rt_val in runtime_data.items():
                allowed_rt_sources = (
                    frozenset({"embedded"})
                    if rt_key in ALWAYS_EMBEDDED_RUNTIME_KEYS
                    else frozenset({"embedded", "file"})
                )
                _validate_runtime_record(
                    rt_val,
                    label,
                    f"resolved_inputs.runtime_data[{rt_key}]",
                    errors,
                    summary_binary_sha256=summary_binary_sha256,
                    allowed_sources=allowed_rt_sources,
                )

    boxes = summary.get("boxes")
    if not isinstance(boxes, list) or not boxes:
        errors.append(f"{label} summary.json boxes must be a non-empty list")
        return summary, errors

    manifest_keys: set[tuple[str, str]] = set()
    for idx, entry in enumerate(boxes):
        if not isinstance(entry, dict):
            errors.append(f"{label} summary.json boxes[{idx}] must be an object")
            continue
        group = entry.get("group")
        box = entry.get("box")
        filename = entry.get("filename")
        path_val = entry.get("path")
        input_sha = entry.get("input_sha256")
        missing_str = [
            k for k, v in (("group", group), ("box", box), ("filename", filename), ("path", path_val))
            if not isinstance(v, str) or not v.strip()
        ]
        if missing_str:
            errors.append(f"{label} summary.json boxes[{idx}] invalid/empty {','.join(missing_str)}")
        if not _is_valid_sha256(input_sha):
            errors.append(f"{label} summary.json boxes[{idx}] invalid input_sha256: {input_sha!r}")
        if not missing_str:
            key = (group, box)
            if key in manifest_keys:
                errors.append(f"{label} summary.json duplicate box entry: {group}/{box}")
            manifest_keys.add(key)

    total_count = summary.get("total")
    checked = summary.get("checked")
    completed = summary.get("completed")
    failed_count = summary.get("failed")
    failures = summary.get("failures")

    bad_counts = [
        k for k, v in (
            ("total", total_count),
            ("checked", checked),
            ("completed", completed),
            ("failed", failed_count),
        )
        if type(v) is not int or v < 0
    ]
    if bad_counts:
        errors.append(
            f"{label} summary.json {', '.join(bad_counts)} must be non-negative integers"
        )
    else:
        if checked != len(boxes) or completed != len(boxes) or total_count != len(boxes):
            errors.append(
                f"{label} incomplete batch: total={total_count} checked={checked} "
                f"completed={completed} expected={len(boxes)}"
            )
        if failed_count != 0:
            errors.append(f"{label} batch has failed={failed_count}")

    if not isinstance(failures, dict):
        errors.append(f"{label} summary.json failures must be a dict")
    else:
        non_list_keys = [k for k, v in failures.items() if not isinstance(v, list)]
        if non_list_keys:
            errors.append(
                f"{label} summary.json failures values must be lists (invalid keys: {non_list_keys})"
            )
        else:
            failure_items = sum(len(v) for v in failures.values())
            if failure_items != 0:
                errors.append(
                    f"{label} batch has failures: failed={failed_count} items={failure_items}"
                )
    return summary, errors


def _scan_box_dirs(run_dir: Path) -> set[tuple[str, str]]:
    found: set[tuple[str, str]] = set()
    for group_dir in sorted(run_dir.iterdir()):
        if not group_dir.is_dir():
            continue
        for box_dir in sorted(group_dir.iterdir()):
            if box_dir.is_dir():
                found.add((group_dir.name, box_dir.name))
    return found


def _coerce_timing_float(value: Any, label: str, warnings: list[str] | None = None) -> float | None:
    if value is None:
        return None
    try:
        return _to_finite_float(value, label)
    except (ValueError, TypeError, OverflowError) as error:
        if warnings is not None:
            warnings.append(f"{label}: {error}")
        return None


def _extract_timing_map(
    run_dir: Path,
    summary: dict[str, Any],
    warnings: list[str] | None = None,
    side: str = "",
) -> dict[tuple[str, str], float]:
    timings: dict[tuple[str, str], float] = {}
    prefix = f"{side} " if side else ""
    boxes = summary.get("boxes")
    if not isinstance(boxes, list):
        return timings
    for entry in boxes:
        if not isinstance(entry, dict):
            continue
        group = entry.get("group")
        box = entry.get("box")
        if not isinstance(group, str) or not isinstance(box, str):
            continue
        if "elapsed_seconds" in entry and entry.get("elapsed_seconds") is not None:
            parsed = _coerce_timing_float(
                entry.get("elapsed_seconds"),
                f"{prefix}{group}/{box} summary elapsed_seconds",
                warnings,
            )
            if parsed is not None:
                timings[(group, box)] = parsed
            continue
        timing_file = run_dir / group / box / "timing.json"
        if timing_file.is_file():
            try:
                payload = _strict_json_loads(
                    timing_file.read_text(encoding="utf-8"),
                    parse_float=_parse_summary_float,
                )
            except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError, OverflowError) as error:
                if warnings is not None:
                    warnings.append(f"{prefix}{group}/{box} timing.json unreadable: {error}")
                continue
            val = payload.get("elapsed_seconds") if isinstance(payload, dict) else None
            parsed = _coerce_timing_float(
                val,
                f"{prefix}{group}/{box} timing.json elapsed_seconds",
                warnings,
            )
            if parsed is not None:
                timings[(group, box)] = parsed
    return timings


def _p95(values: list[float]) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    index = max(0, math.ceil(0.95 * len(ordered)) - 1)
    return ordered[index]


def _safe_wall_seconds(value: Any, label: str = "batch_wall_seconds", warnings: list[str] | None = None) -> float | None:
    return _coerce_timing_float(value, label, warnings)


def _sum_timing_values(values: list[float], label: str, warnings: list[str]) -> float | None:
    if not values:
        return None
    try:
        dec_total = sum((Decimal(repr(v)) for v in values), Decimal(0))
        float_total = float(dec_total)
    except (DecimalException, OverflowError, ValueError) as error:
        warnings.append(f"{label} sum overflow/error: {error}")
        return None
    if not math.isfinite(float_total):
        warnings.append(f"{label} sum is non-finite")
        return None
    rounded = round(float_total, 6)
    if not math.isfinite(rounded):
        warnings.append(f"{label} rounded sum is non-finite")
        return None
    return rounded


def _build_timing_comparison(
    current_dir: Path,
    previous_dir: Path,
    curr_summary: dict[str, Any],
    prev_summary: dict[str, Any],
    keys: list[tuple[str, str]],
) -> dict[str, Any]:
    timing_warnings: list[str] = []
    curr_map = _extract_timing_map(current_dir, curr_summary, timing_warnings, "current")
    prev_map = _extract_timing_map(previous_dir, prev_summary, timing_warnings, "previous")
    per_box: list[dict[str, Any]] = []
    curr_vals: list[float] = []
    prev_vals: list[float] = []
    for group, box in keys:
        c_val = curr_map.get((group, box))
        p_val = prev_map.get((group, box))
        if c_val is not None:
            curr_vals.append(c_val)
        if p_val is not None:
            prev_vals.append(p_val)
        delta: float | None = None
        if c_val is not None and p_val is not None:
            raw_delta = c_val - p_val
            if math.isfinite(raw_delta):
                delta = round(raw_delta, 6)
            else:
                timing_warnings.append(f"box {group}/{box} timing delta non-finite")
        per_box.append({
            "group": group,
            "box": box,
            "current_seconds": c_val,
            "previous_seconds": p_val,
            "delta_seconds": delta,
        })

    curr_total = _sum_timing_values(curr_vals, "current_total_seconds", timing_warnings)
    prev_total = _sum_timing_values(prev_vals, "previous_total_seconds", timing_warnings)
    total_delta: float | None = None
    if curr_total is not None and prev_total is not None:
        raw_total_delta = curr_total - prev_total
        if math.isfinite(raw_total_delta):
            total_delta = round(raw_total_delta, 6)
        else:
            timing_warnings.append("total_delta_seconds non-finite")

    curr_mean: float | None = None
    if curr_vals and curr_total is not None:
        raw_curr_mean = curr_total / len(curr_vals)
        if math.isfinite(raw_curr_mean):
            curr_mean = round(raw_curr_mean, 6)
        else:
            timing_warnings.append("current_mean_seconds non-finite")

    prev_mean: float | None = None
    if prev_vals and prev_total is not None:
        raw_prev_mean = prev_total / len(prev_vals)
        if math.isfinite(raw_prev_mean):
            prev_mean = round(raw_prev_mean, 6)
        else:
            timing_warnings.append("previous_mean_seconds non-finite")

    mean_delta: float | None = None
    if curr_mean is not None and prev_mean is not None:
        raw_mean_delta = curr_mean - prev_mean
        if math.isfinite(raw_mean_delta):
            mean_delta = round(raw_mean_delta, 6)
        else:
            timing_warnings.append("mean_delta_seconds non-finite")

    curr_p95: float | None = None
    if curr_vals:
        raw_curr_p95 = _p95(curr_vals)
        if math.isfinite(raw_curr_p95):
            curr_p95 = round(raw_curr_p95, 6)
        else:
            timing_warnings.append("current_p95_seconds non-finite")

    prev_p95: float | None = None
    if prev_vals:
        raw_prev_p95 = _p95(prev_vals)
        if math.isfinite(raw_prev_p95):
            prev_p95 = round(raw_prev_p95, 6)
        else:
            timing_warnings.append("previous_p95_seconds non-finite")

    p95_delta: float | None = None
    if curr_p95 is not None and prev_p95 is not None:
        raw_p95_delta = curr_p95 - prev_p95
        if math.isfinite(raw_p95_delta):
            p95_delta = round(raw_p95_delta, 6)
        else:
            timing_warnings.append("p95_delta_seconds non-finite")

    return {
        "current_total_seconds": curr_total,
        "previous_total_seconds": prev_total,
        "total_delta_seconds": total_delta,
        "current_wall_seconds": _safe_wall_seconds(
            curr_summary.get("batch_wall_seconds"), "current.batch_wall_seconds", timing_warnings
        ),
        "previous_wall_seconds": _safe_wall_seconds(
            prev_summary.get("batch_wall_seconds"), "previous.batch_wall_seconds", timing_warnings
        ),
        "current_mean_seconds": curr_mean,
        "previous_mean_seconds": prev_mean,
        "mean_delta_seconds": mean_delta,
        "current_p95_seconds": curr_p95,
        "previous_p95_seconds": prev_p95,
        "p95_delta_seconds": p95_delta,
        "timing_warnings": timing_warnings,
        "per_box": per_box,
    }


def _is_finite_number(value: Any) -> bool:
    if isinstance(value, bool):
        return False
    if isinstance(value, int):
        return True
    if isinstance(value, float):
        return math.isfinite(value)
    if isinstance(value, Decimal):
        return value.is_finite()
    return False


def _to_finite_float(value: Any, label: str) -> float:
    if isinstance(value, bool):
        raise ValueError(f"{label} must be a finite number, got {value!r}")
    try:
        if isinstance(value, Decimal):
            if not value.is_finite():
                raise ValueError(f"{label} must be a finite number, got {value!r}")
            converted = float(value)
        elif isinstance(value, (int, float)):
            converted = float(value)
        else:
            raise ValueError(f"{label} must be a finite number, got {value!r}")
        if not math.isfinite(converted):
            raise ValueError(f"{label} is not a finite float: {value!r}")
    except (ValueError, TypeError, OverflowError) as error:
        if isinstance(error, ValueError):
            raise
        raise ValueError(f"{label} overflows float: {value!r}") from error
    return converted


def _rust_round_nonneg(value: float) -> float:
    floor_val = math.floor(value)
    return float(floor_val + 1 if (value - floor_val) >= 0.5 else floor_val)


def _rust_round(value: float) -> float:
    if value >= 0.0:
        return _rust_round_nonneg(value)
    return -_rust_round_nonneg(-value)


def _parse_efficiency_millis(value: Any, label: str) -> int:
    """对齐 efficiency.rs:137-146 的千分位反序列化与取整逻辑。"""
    val = _to_finite_float(value, label)
    scaled_raw = val * 1000.0
    if not math.isfinite(scaled_raw):
        raise ValueError(f"{label} efficiency out of range: {value!r}")
    scaled = _rust_round(scaled_raw)
    if not math.isfinite(scaled) or scaled < -2147483648.0 or scaled > 2147483647.0:
        raise ValueError(f"{label} efficiency out of range: {value!r}")
    return int(scaled)


def _validate_auto_shift_hours(shift_hours: Any) -> tuple[float, float, float]:
    """对齐 rotation_types.rs:131-181 的 validate_rotation_duration_hours 规则。"""
    if not isinstance(shift_hours, list) or len(shift_hours) != 2:
        raise ValueError(
            f"auto rotation timing.shift_hours must be a 2-element list, got {shift_hours!r}"
        )
    max_minutes_float = float(MAX_ROTATION_DURATION_MINUTES)
    parsed_hours: list[float] = []
    cycle_hours = 0.0
    cycle_minutes = 0
    for idx, raw_hours in enumerate(shift_hours):
        hours = _to_finite_float(raw_hours, f"timing.shift_hours[{idx}]")
        if hours <= 0.0:
            raise ValueError(
                f"rotation_duration_input: shift {idx + 1} must be finite and positive, got {raw_hours!r}"
            )
        scaled = hours * 60.0
        if not math.isfinite(scaled):
            raise ValueError(
                f"rotation_duration_input: shift {idx + 1} minutes exceed arithmetic safety limit"
            )
        minutes = _rust_round_nonneg(scaled)
        if not math.isfinite(minutes) or minutes > max_minutes_float:
            raise ValueError(
                f"rotation_duration_input: shift {idx + 1} minutes exceed arithmetic safety limit"
            )
        if minutes < 1.0:
            raise ValueError(
                f"rotation_duration_input: shift {idx + 1} must round to at least one minute"
            )
        cycle_minutes += int(minutes)
        if cycle_minutes > MAX_ROTATION_DURATION_MINUTES:
            raise ValueError(
                "rotation_duration_input: cycle minutes exceed arithmetic safety limit"
            )
        cycle_hours += hours
        parsed_hours.append(hours)
    if not math.isfinite(cycle_hours) or cycle_hours <= 0.0:
        raise ValueError("rotation_duration_input: cycle duration must be finite and positive")
    scaled_cycle = cycle_hours * 60.0
    if not math.isfinite(scaled_cycle):
        raise ValueError("rotation_duration_input: cycle minutes exceed arithmetic safety limit")
    rounded_cycle_minutes = _rust_round_nonneg(scaled_cycle)
    if not math.isfinite(rounded_cycle_minutes) or rounded_cycle_minutes > max_minutes_float:
        raise ValueError("rotation_duration_input: cycle minutes exceed arithmetic safety limit")
    return parsed_hours[0], parsed_hours[1], cycle_hours


TRADE_BREAKDOWN_FIELDS: tuple[str, ...] = (
    "trade_paper_efficiency",
    "trade_occupancy_efficiency",
    "trade_total_efficiency",
    "trade_unit_output_multiplier",
)
MANUFACTURE_BREAKDOWN_FIELDS: tuple[str, ...] = (
    "manufacture_total_efficiency",
    "manufacture_occupancy_efficiency",
)


def _has_valid_efficiency_breakdown(
    eff: dict[str, Any],
    required_fields: tuple[str, ...],
    context_label: str,
) -> tuple[bool, str | None]:
    for field in required_fields:
        if field not in eff:
            return False, f"{context_label} missing required breakdown field {field!r}"
        millis = _parse_efficiency_millis(eff[field], f"{context_label}.{field}")
        if millis == 0:
            return (
                False,
                f"{context_label}.{field} must be non-zero at Efficiency millis scale",
            )
    return True, None


def _validate_efficiency_breakdown(
    eff: dict[str, Any],
    required_fields: tuple[str, ...],
    context_label: str,
) -> None:
    ok, reason = _has_valid_efficiency_breakdown(eff, required_fields, context_label)
    if not ok:
        raise ValueError(reason or f"{context_label} invalid efficiency breakdown")


def _compute_auto_estimated_production(
    report: dict[str, Any],
    layout_products: dict[str, dict[str, Any]],
) -> dict[str, float]:
    """复刻 average_assignment_production (base_rotation.rs:243-289) 的权威估算公式。"""
    output = {
        "lmd": 0.0,
        "pure_gold": 0.0,
        "battle_records": 0.0,
        "orundum": 0.0,
        "originium_shards": 0.0,
    }
    if not isinstance(report, dict):
        raise ValueError("auto rotation report must be a JSON object")
    timing = report.get("timing")
    if not isinstance(timing, dict):
        raise ValueError("auto rotation timing must be a JSON object")
    h1, h2, total_hours = _validate_auto_shift_hours(timing.get("shift_hours"))
    weights = (("main", h1 / total_hours), ("backup", h2 / total_hours))

    rooms = report.get("rooms")
    if not isinstance(rooms, list):
        raise ValueError("auto rotation rooms must be a list")
    seen_room_ids: set[str] = set()
    for idx, room in enumerate(rooms):
        if not isinstance(room, dict):
            raise ValueError(f"auto rotation rooms[{idx}] must be an object")
        room_id = room.get("room_id")
        if not isinstance(room_id, str) or not room_id.strip():
            raise ValueError(f"auto rotation rooms[{idx}].room_id must be a non-empty string")
        if room_id in seen_room_ids:
            raise ValueError(f"duplicate room_id in auto rotation rooms: {room_id!r}")
        seen_room_ids.add(room_id)

        facility = room.get("facility")
        if not isinstance(facility, str) or facility not in VALID_FACILITY_KINDS:
            raise ValueError(
                f"auto rotation room {room_id!r} has missing or invalid facility={facility!r}"
            )
        product = layout_products.get(room_id)
        if facility == "trade_post":
            if product is None or "trade" not in product:
                raise ValueError(
                    f"auto rotation trade_post room {room_id!r} missing or mismatched in layout"
                )
        elif facility == "factory":
            if product is None or "factory" not in product:
                raise ValueError(
                    f"auto rotation factory room {room_id!r} missing or mismatched in layout"
                )
        elif product is not None:
            expected_fac = "trade_post" if "trade" in product else "factory"
            raise ValueError(
                f"auto rotation room {room_id!r} facility={facility!r} mismatches layout ({expected_fac})"
            )

    missing_rooms = sorted(set(layout_products) - seen_room_ids)
    if missing_rooms:
        raise ValueError(
            f"auto rotation missing layout production rooms: {', '.join(missing_rooms)}"
        )

    for slot_name, weight in weights:
        for room in rooms:
            room_id = room["room_id"]
            product = layout_products.get(room_id)
            if product is None:
                continue
            slot = room.get(slot_name)
            if not isinstance(slot, dict):
                raise ValueError(
                    f"auto rotation room {room_id!r}.{slot_name} must be an object"
                )
            if "operators" not in slot:
                raise ValueError(
                    f"auto rotation room {room_id!r}.{slot_name} missing required 'operators' list"
                )
            operators = slot["operators"]
            if not isinstance(operators, list):
                raise ValueError(
                    f"auto rotation room {room_id!r}.{slot_name}.operators must be a list"
                )
            required_fields = (
                TRADE_BREAKDOWN_FIELDS if "trade" in product else MANUFACTURE_BREAKDOWN_FIELDS
            )
            eff = slot.get("efficiency")
            if not operators:
                if eff is None:
                    continue
                if not isinstance(eff, dict):
                    raise ValueError(
                        f"auto rotation room {room_id!r}.{slot_name}.efficiency must be an object"
                    )
                has_breakdown, _ = _has_valid_efficiency_breakdown(
                    eff,
                    required_fields,
                    f"rooms[{room_id}].{slot_name}.efficiency",
                )
                if not has_breakdown:
                    continue
            else:
                if not isinstance(eff, dict):
                    raise ValueError(
                        f"auto rotation room {room_id!r}.{slot_name} has non-empty operators "
                        "but efficiency is missing/not an object"
                    )
                _validate_efficiency_breakdown(
                    eff,
                    required_fields,
                    f"rooms[{room_id}].{slot_name}.efficiency",
                )

            if "trade" in product:
                order = product["trade"]["order"]
                if "trade_output_per_day" in eff:
                    trade_out = _to_finite_float(
                        eff["trade_output_per_day"],
                        f"rooms[{room_id}].{slot_name}.efficiency.trade_output_per_day",
                    )
                else:
                    trade_out = 0.0
                delta = trade_out * weight
                if not math.isfinite(delta):
                    raise ValueError(
                        f"non-finite weighted trade output in {room_id!r}.{slot_name}"
                    )
                if order == "gold":
                    output["lmd"] += delta
                elif order == "originium":
                    output["orundum"] += delta
            elif "factory" in product:
                recipe = product["factory"]["recipe"]
                if "manufacture_output_per_day" in eff:
                    manu_out = _to_finite_float(
                        eff["manufacture_output_per_day"],
                        f"rooms[{room_id}].{slot_name}.efficiency.manufacture_output_per_day",
                    )
                else:
                    manu_out = 0.0
                delta = manu_out * weight
                if not math.isfinite(delta):
                    raise ValueError(
                        f"non-finite weighted manufacture output in {room_id!r}.{slot_name}"
                    )
                if recipe == "gold":
                    output["pure_gold"] += delta
                elif recipe == "battle_record":
                    output["battle_records"] += delta
                elif recipe == "originium":
                    output["originium_shards"] += delta
                elif recipe == "all":
                    pass

    for key, val in output.items():
        if not math.isfinite(val):
            raise ValueError(f"non-finite estimated daily production for {key}")
    return output


VALID_FACILITY_KINDS: frozenset[str] = frozenset({
    "control_center",
    "trade_post",
    "factory",
    "power_plant",
    "dormitory",
    "office",
    "meeting_room",
    "training_room",
    "workshop",
    "recycle",
})
TRADE_ROOM_KINDS: frozenset[str] = frozenset({"trade_post"})
FACTORY_ROOM_KINDS: frozenset[str] = frozenset({"factory"})
VALID_TRADE_ORDERS: frozenset[str] = frozenset({"gold", "originium"})
VALID_FACTORY_RECIPES: frozenset[str] = frozenset({"all", "gold", "battle_record", "originium"})


def _validate_trade_product(product: Any, room_id: str, layout_path: Path) -> None:
    if not isinstance(product, dict) or set(product.keys()) != {"trade"}:
        raise ValueError(f"trade room {room_id!r} requires product.trade in {layout_path}")
    trade_cfg = product.get("trade")
    if not isinstance(trade_cfg, dict):
        raise ValueError(f"trade room {room_id!r} product.trade must be an object in {layout_path}")
    order = trade_cfg.get("order")
    if order not in VALID_TRADE_ORDERS:
        raise ValueError(
            f"trade room {room_id!r} has invalid product.trade.order={order!r} in {layout_path}"
        )


def _validate_factory_product(product: Any, room_id: str, layout_path: Path) -> None:
    if not isinstance(product, dict) or set(product.keys()) != {"factory"}:
        raise ValueError(f"factory room {room_id!r} requires product.factory in {layout_path}")
    factory_cfg = product.get("factory")
    if not isinstance(factory_cfg, dict):
        raise ValueError(f"factory room {room_id!r} product.factory must be an object in {layout_path}")
    recipe = factory_cfg.get("recipe")
    if recipe not in VALID_FACTORY_RECIPES:
        raise ValueError(
            f"factory room {room_id!r} has invalid product.factory.recipe={recipe!r} in {layout_path}"
        )


def _load_layout_products(summary: dict[str, Any]) -> dict[str, dict[str, Any]]:
    if not isinstance(summary, dict):
        raise ValueError("summary must be a JSON object")
    resolved_inputs = summary.get("resolved_inputs")
    if not isinstance(resolved_inputs, dict):
        raise ValueError("summary.resolved_inputs must be an object")
    layout_info = resolved_inputs.get("layout")
    if not isinstance(layout_info, dict):
        raise ValueError("summary.resolved_inputs.layout must be an object")

    if layout_info.get("source") != "file":
        raise ValueError(
            f"resolved_inputs.layout.source must be 'file', got {layout_info.get('source')!r}"
        )
    layout_path_raw = layout_info.get("path")
    expected_sha = layout_info.get("sha256")
    if not isinstance(layout_path_raw, str) or not layout_path_raw.strip():
        raise ValueError("resolved_inputs.layout.path missing for auto diff")
    if not _is_valid_sha256(expected_sha):
        raise ValueError(f"resolved_inputs.layout.sha256 invalid: {expected_sha!r}")
    layout_path = Path(layout_path_raw)
    if not layout_path.is_file():
        raise FileNotFoundError(f"resolved layout file missing: {layout_path}")
    actual_sha = sha256_file(layout_path)
    if actual_sha != expected_sha:
        raise ValueError(
            f"resolved layout sha256 mismatch ({layout_path}): "
            f"expected {expected_sha}, got {actual_sha}"
        )

    data = _strict_json_loads(
        layout_path.read_text(encoding="utf-8"),
        preserve_decimal=True,
    )
    if not isinstance(data, dict):
        raise ValueError(f"layout JSON must be an object: {layout_path}")
    if "rooms" not in data or not isinstance(data["rooms"], list):
        raise ValueError(f"layout JSON must contain a 'rooms' list: {layout_path}")

    products: dict[str, dict[str, Any]] = {}
    seen_ids: set[str] = set()
    for idx, room in enumerate(data["rooms"]):
        if not isinstance(room, dict):
            raise ValueError(f"layout JSON rooms[{idx}] must be an object: {layout_path}")
        room_id = room.get("id")
        if not isinstance(room_id, str) or not room_id.strip():
            raise ValueError(f"layout JSON rooms[{idx}].id must be a non-empty string: {layout_path}")
        if room_id in seen_ids:
            raise ValueError(f"duplicate room id {room_id!r} in layout JSON: {layout_path}")
        seen_ids.add(room_id)

        kind = room.get("kind")
        if not isinstance(kind, str) or kind not in VALID_FACILITY_KINDS:
            raise ValueError(f"layout JSON room {room_id!r} has invalid kind {kind!r}: {layout_path}")
        product = room.get("product")
        if kind in TRADE_ROOM_KINDS:
            _validate_trade_product(product, room_id, layout_path)
            products[room_id] = product
        elif kind in FACTORY_ROOM_KINDS:
            _validate_factory_product(product, room_id, layout_path)
            products[room_id] = product
        elif kind == "recycle" and product is not None:
            raise ValueError(f"recycle room {room_id!r} must not carry product: {layout_path}")
    return products


def _values_strictly_equal(a: Any, b: Any) -> bool:
    stack: list[tuple[Any, Any]] = [(a, b)]
    while stack:
        left, right = stack.pop()
        if left is _MISSING or right is _MISSING:
            if left is not right:
                return False
            continue
        if isinstance(left, bool) or isinstance(right, bool):
            if not (type(left) is bool and type(right) is bool and left is right):
                return False
            continue
        if isinstance(left, dict) and isinstance(right, dict):
            if left.keys() != right.keys():
                return False
            for key in left:
                stack.append((left[key], right[key]))
            continue
        if isinstance(left, list) and isinstance(right, list):
            if len(left) != len(right):
                return False
            for x, y in zip(left, right):
                stack.append((x, y))
            continue
        if isinstance(left, (int, float, Decimal)) and isinstance(right, (int, float, Decimal)):
            if left != right:
                return False
            continue
        if not (type(left) is type(right) and left == right):
            return False
    return True


def _to_exact_decimal(value: int | float | Decimal) -> Decimal | None:
    if isinstance(value, int):
        return Decimal(value)
    if isinstance(value, Decimal):
        return value if value.is_finite() else None
    if isinstance(value, float):
        return Decimal(repr(value)) if math.isfinite(value) else None
    return None


def _compute_exact_delta(prev_val: int | float | Decimal, curr_val: int | float | Decimal) -> int | float | str | None:
    if type(prev_val) is int and type(curr_val) is int:
        diff_int = curr_val - prev_val
        if diff_int == 0:
            return 0
        # Keep int within safe JSON/display range (Python 3.11+ int_max_str_digits default is 4300).
        if abs(diff_int).bit_length() <= 3300:
            return diff_int
        return _format_canonical_decimal(Decimal(diff_int))

    p_dec = _to_exact_decimal(prev_val)
    c_dec = _to_exact_decimal(curr_val)
    if p_dec is None or c_dec is None:
        return None
    try:
        p_tup = p_dec.as_tuple()
        c_tup = c_dec.as_tuple()
        if not isinstance(p_tup.exponent, int) or not isinstance(c_tup.exponent, int):
            return None
        if p_dec and c_dec:
            hi = max(p_dec.adjusted(), c_dec.adjusted())
            lo = min(p_tup.exponent, c_tup.exponent)
            required_prec = max(hi - lo + 2, len(p_tup.digits), len(c_tup.digits)) + 4
            max_exp_mag = max(abs(hi), abs(lo))
        else:
            required_prec = max(len(p_tup.digits), len(c_tup.digits), 28) + 4
            non_zero = c_dec if c_dec else p_dec
            max_exp_mag = abs(non_zero.adjusted()) if non_zero else 0
        if required_prec > MAX_EXACT_DELTA_PREC:
            return None
        with localcontext() as ctx:
            ctx.prec = max(28, required_prec)
            ctx.Emax = min(MAX_EMAX, max(ctx.Emax, max_exp_mag + 1000))
            ctx.Emin = max(MIN_EMIN, min(ctx.Emin, -max_exp_mag - 1000))
            ctx.traps[Inexact] = True
            ctx.traps[Rounded] = True
            ctx.traps[DecimalOverflow] = True
            ctx.traps[Underflow] = True
            diff_dec = c_dec - p_dec
    except (DecimalException, OverflowError, ValueError):
        return None

    if not diff_dec.is_finite():
        return None
    d_tup = diff_dec.as_tuple()
    if not isinstance(d_tup.exponent, int):
        return None
    is_exact_int = (
        diff_dec == 0
        or d_tup.exponent >= 0
        or all(digit == 0 for digit in d_tup.digits[d_tup.exponent:])
    )
    if is_exact_int and abs(diff_dec.adjusted() if diff_dec else 0) <= 999:
        try:
            return int(diff_dec)
        except (OverflowError, ValueError):
            pass
    return _decimal_to_json_scalar(diff_dec)


def _collect_leaf_diffs(
    prefix: str,
    prev_val: Any,
    curr_val: Any,
    out: list[dict[str, Any]],
    *,
    strip_root_volatile: bool = False,
) -> None:
    stack: list[tuple[str, Any, Any, bool]] = [(prefix, prev_val, curr_val, strip_root_volatile)]
    while stack:
        path, p_val, c_val, strip_vol = stack.pop()
        if p_val is _MISSING and c_val is _MISSING:
            continue
        if p_val is _MISSING:
            out.append({"field": path, "previous": _MISSING_TEXT, "current": c_val, "status": "added"})
            continue
        if c_val is _MISSING:
            out.append({"field": path, "previous": p_val, "current": _MISSING_TEXT, "status": "removed"})
            continue
        if not isinstance(p_val, dict) and _values_strictly_equal(p_val, c_val):
            continue
        if isinstance(p_val, dict) and isinstance(c_val, dict):
            all_keys = sorted(set(p_val) | set(c_val))
            keys = [k for k in all_keys if not (strip_vol and k in VOLATILE_KEYS)]
            for key in reversed(keys):
                child_path = f"{path}.{key}" if path else str(key)
                stack.append((child_path, p_val.get(key, _MISSING), c_val.get(key, _MISSING), False))
            continue
        if (
            isinstance(p_val, (int, float, Decimal))
            and isinstance(c_val, (int, float, Decimal))
            and not isinstance(p_val, bool)
            and not isinstance(c_val, bool)
        ):
            entry: dict[str, Any] = {
                "field": path,
                "previous": p_val,
                "current": c_val,
            }
            delta = _compute_exact_delta(p_val, c_val)
            if delta is not None:
                entry["delta"] = delta
            out.append(entry)
            continue
        out.append({"field": path, "previous": p_val, "current": c_val})


_PLAIN_LABEL_FORBIDDEN_CHARS = frozenset('#.[:]"\\=\t\r\n')


def _is_safe_plain_id(raw_id: str) -> bool:
    return (
        bool(raw_id)
        and raw_id.isprintable()
        and not raw_id.startswith(("id:", "pos:"))
        and not any(ch in _PLAIN_LABEL_FORBIDDEN_CHARS for ch in raw_id)
    )


def _format_order_key(key: tuple[int, str, int]) -> str:
    if key[0] == 0:
        return f"id:{json.dumps(key[1], ensure_ascii=False)}#{key[2]}"
    return f"pos:{key[2]}"


def _should_use_injective_labels(keys: Iterable[tuple[int, str, int]]) -> bool:
    return any(k[0] != 0 or k[2] > 0 or not _is_safe_plain_id(k[1]) for k in keys)


def _build_item_labels(keys: Iterable[tuple[int, str, int]]) -> dict[tuple[int, str, int], str]:
    key_list = list(keys)
    if _should_use_injective_labels(key_list):
        return {k: _format_order_key(k) for k in key_list}
    return {k: k[1] for k in key_list}


def _index_dict_list(
    items: list[Any],
    id_key: str,
) -> dict[tuple[int, str, int], tuple[str, Any]]:
    """按唯一 (原始 ID, 出现序号) 保真索引列表；保留重复 ID、缺/非字符串 ID 与非 dict 元素而不静默覆盖。"""
    raw_entries: list[tuple[tuple[int, str, int], Any]] = []
    id_counts: dict[str, int] = {}
    for idx, item in enumerate(items):
        if isinstance(item, dict):
            raw_id = item.get(id_key)
            if isinstance(raw_id, str) and raw_id != "":
                occ = id_counts.get(raw_id, 0)
                id_counts[raw_id] = occ + 1
                raw_entries.append(((0, raw_id, occ), item))
                continue
        raw_entries.append(((1, "", idx), item))
    labels = _build_item_labels(key for key, _ in raw_entries)
    return {key: (labels[key], item) for key, item in raw_entries}


def _ordered_labels(indexed: dict[tuple[int, str, int], tuple[str, Any]]) -> list[str]:
    keys = list(indexed.keys())
    if _should_use_injective_labels(keys):
        return [_format_order_key(k) for k in keys]
    return [k[1] for k in keys]


def _build_order_diff(
    field: str,
    prev_indexed: dict[tuple[int, str, int], tuple[str, Any]],
    curr_indexed: dict[tuple[int, str, int], tuple[str, Any]],
) -> dict[str, Any] | None:
    prev_keys = list(prev_indexed.keys())
    curr_keys = list(curr_indexed.keys())
    if prev_keys == curr_keys:
        return None
    if _should_use_injective_labels((*prev_keys, *curr_keys)):
        prev_labels = [_format_order_key(k) for k in prev_keys]
        curr_labels = [_format_order_key(k) for k in curr_keys]
    else:
        prev_labels = [k[1] for k in prev_keys]
        curr_labels = [k[1] for k in curr_keys]
    return {
        "field": field,
        "previous": prev_labels,
        "current": curr_labels,
    }


def _diff_timed_rotation(prev: Any, curr: Any) -> dict[str, Any]:
    top_fields: list[dict[str, Any]] = []
    if not isinstance(prev, dict) or not isinstance(curr, dict):
        _collect_leaf_diffs("<root>", prev, curr, top_fields)
        return {
            "artifact": "rotation",
            "mode": "timed",
            "production_is_estimate": False,
            "top_level": top_fields,
            "shifts": [],
        }

    known_top_keys = (
        "profile",
        "peak_plan",
        "assignment_plans",
        "peak_mood_eta",
        "teams",
        "warnings",
        "daily",
    )
    extra_top_keys = sorted((set(prev) | set(curr)) - set(known_top_keys) - {"shifts"} - VOLATILE_KEYS)
    for key in (*known_top_keys, *extra_top_keys):
        _collect_leaf_diffs(key, prev.get(key, _MISSING), curr.get(key, _MISSING), top_fields)

    shift_diffs: list[dict[str, Any]] = []
    prev_shifts_raw = prev.get("shifts", _MISSING)
    curr_shifts_raw = curr.get("shifts", _MISSING)
    if (prev_shifts_raw is not _MISSING and not isinstance(prev_shifts_raw, list)) or (
        curr_shifts_raw is not _MISSING and not isinstance(curr_shifts_raw, list)
    ):
        _collect_leaf_diffs("shifts", prev_shifts_raw, curr_shifts_raw, top_fields)
        prev_shifts: list[Any] = []
        curr_shifts: list[Any] = []
    else:
        prev_shifts = [] if prev_shifts_raw is _MISSING else prev_shifts_raw
        curr_shifts = [] if curr_shifts_raw is _MISSING else curr_shifts_raw
        if (prev_shifts_raw is _MISSING) != (curr_shifts_raw is _MISSING) and not prev_shifts and not curr_shifts:
            _collect_leaf_diffs("shifts", prev_shifts_raw, curr_shifts_raw, top_fields)

    max_shifts = max(len(prev_shifts), len(curr_shifts))
    known_shift_keys = (
        "index", "plan_index", "duration_hours", "active_teams", "resting_team",
        "transition", "fiammetta", "dorm_rest", "drone",
        "weighted_trade", "weighted_manufacture", "weighted_power",
    )
    known_eff_keys = ("trade_efficiency", "manufacture_efficiency", "power_efficiency")
    for idx in range(max_shifts):
        p_shift_raw = prev_shifts[idx] if idx < len(prev_shifts) else _MISSING
        c_shift_raw = curr_shifts[idx] if idx < len(curr_shifts) else _MISSING
        shift_fields: list[dict[str, Any]] = []
        if not isinstance(p_shift_raw, dict) or not isinstance(c_shift_raw, dict):
            _collect_leaf_diffs(f"shifts[{idx}]", p_shift_raw, c_shift_raw, shift_fields)
            if shift_fields:
                shift_diffs.append({
                    "shift": f"shift[{idx}]",
                    "shift_fields": shift_fields,
                    "rooms": [],
                })
            continue

        p_shift = p_shift_raw
        c_shift = c_shift_raw
        extra_shift_keys = sorted(
            (set(p_shift) | set(c_shift)) - set(known_shift_keys) - {"efficiencies", "assignment"}
        )
        for key in (*known_shift_keys, *extra_shift_keys):
            _collect_leaf_diffs(key, p_shift.get(key, _MISSING), c_shift.get(key, _MISSING), shift_fields)

        p_eff_raw = p_shift.get("efficiencies", _MISSING)
        c_eff_raw = c_shift.get("efficiencies", _MISSING)
        if (p_eff_raw is not _MISSING and not isinstance(p_eff_raw, dict)) or (
            c_eff_raw is not _MISSING and not isinstance(c_eff_raw, dict)
        ):
            _collect_leaf_diffs("efficiencies", p_eff_raw, c_eff_raw, shift_fields)
            p_eff: dict[str, Any] = {}
            c_eff: dict[str, Any] = {}
        else:
            p_eff = {} if p_eff_raw is _MISSING else p_eff_raw
            c_eff = {} if c_eff_raw is _MISSING else c_eff_raw
            if (p_eff_raw is _MISSING) != (c_eff_raw is _MISSING) and not p_eff and not c_eff:
                _collect_leaf_diffs("efficiencies", p_eff_raw, c_eff_raw, shift_fields)
            extra_eff_keys = sorted(
                (set(p_eff) | set(c_eff)) - set(known_eff_keys) - {"room_lines"}
            )
            for key in (*known_eff_keys, *extra_eff_keys):
                _collect_leaf_diffs(f"efficiencies.{key}", p_eff.get(key, _MISSING), c_eff.get(key, _MISSING), shift_fields)

        p_assign_raw = p_shift.get("assignment", _MISSING)
        c_assign_raw = c_shift.get("assignment", _MISSING)
        if (p_assign_raw is not _MISSING and not isinstance(p_assign_raw, dict)) or (
            c_assign_raw is not _MISSING and not isinstance(c_assign_raw, dict)
        ):
            _collect_leaf_diffs("assignment", p_assign_raw, c_assign_raw, shift_fields)
            p_assign_rooms_raw: Any = []
            c_assign_rooms_raw: Any = []
        else:
            p_assign = {} if p_assign_raw is _MISSING else p_assign_raw
            c_assign = {} if c_assign_raw is _MISSING else c_assign_raw
            if (p_assign_raw is _MISSING) != (c_assign_raw is _MISSING) and not p_assign and not c_assign:
                _collect_leaf_diffs("assignment", p_assign_raw, c_assign_raw, shift_fields)
            for key in sorted((set(p_assign) | set(c_assign)) - {"rooms"}):
                _collect_leaf_diffs(
                    f"assignment.{key}",
                    p_assign.get(key, _MISSING),
                    c_assign.get(key, _MISSING),
                    shift_fields,
                )
            p_assign_rooms_raw = p_assign.get("rooms", _MISSING)
            c_assign_rooms_raw = c_assign.get("rooms", _MISSING)
            if (p_assign_rooms_raw is not _MISSING and not isinstance(p_assign_rooms_raw, list)) or (
                c_assign_rooms_raw is not _MISSING and not isinstance(c_assign_rooms_raw, list)
            ):
                _collect_leaf_diffs("assignment.rooms", p_assign_rooms_raw, c_assign_rooms_raw, shift_fields)
                p_assign_rooms_raw = []
                c_assign_rooms_raw = []
            else:
                p_assign_list = [] if p_assign_rooms_raw is _MISSING else p_assign_rooms_raw
                c_assign_list = [] if c_assign_rooms_raw is _MISSING else c_assign_rooms_raw
                if (p_assign_rooms_raw is _MISSING) != (c_assign_rooms_raw is _MISSING) and not p_assign_list and not c_assign_list:
                    _collect_leaf_diffs("assignment.rooms", p_assign_rooms_raw, c_assign_rooms_raw, shift_fields)
                p_assign_rooms_raw = p_assign_list
                c_assign_rooms_raw = c_assign_list

        p_line_rooms_raw = p_eff.get("room_lines", _MISSING)
        c_line_rooms_raw = c_eff.get("room_lines", _MISSING)
        if (p_line_rooms_raw is not _MISSING and not isinstance(p_line_rooms_raw, list)) or (
            c_line_rooms_raw is not _MISSING and not isinstance(c_line_rooms_raw, list)
        ):
            _collect_leaf_diffs("efficiencies.room_lines", p_line_rooms_raw, c_line_rooms_raw, shift_fields)
            p_line_rooms_raw = []
            c_line_rooms_raw = []
        else:
            p_line_list = [] if p_line_rooms_raw is _MISSING else p_line_rooms_raw
            c_line_list = [] if c_line_rooms_raw is _MISSING else c_line_rooms_raw
            if (p_line_rooms_raw is _MISSING) != (c_line_rooms_raw is _MISSING) and not p_line_list and not c_line_list:
                _collect_leaf_diffs("efficiencies.room_lines", p_line_rooms_raw, c_line_rooms_raw, shift_fields)
            p_line_rooms_raw = p_line_list
            c_line_rooms_raw = c_line_list

        p_assign_rooms = _index_dict_list(p_assign_rooms_raw, "room_id")
        c_assign_rooms = _index_dict_list(c_assign_rooms_raw, "room_id")
        p_line_rooms = _index_dict_list(p_line_rooms_raw, "room_id")
        c_line_rooms = _index_dict_list(c_line_rooms_raw, "room_id")

        assign_order_diff = _build_order_diff("assignment.rooms.order", p_assign_rooms, c_assign_rooms)
        if assign_order_diff is not None:
            shift_fields.append(assign_order_diff)

        line_order_diff = _build_order_diff("efficiencies.room_lines.order", p_line_rooms, c_line_rooms)
        if line_order_diff is not None:
            shift_fields.append(line_order_diff)

        all_room_keys = sorted(set(p_assign_rooms) | set(c_assign_rooms) | set(p_line_rooms) | set(c_line_rooms))
        room_labels = _build_item_labels(all_room_keys)
        room_diffs: list[dict[str, Any]] = []
        for rkey in all_room_keys:
            r_fields: list[dict[str, Any]] = []
            room_label = room_labels[rkey]
            matched_by_id = (rkey[0] == 0)
            pa = p_assign_rooms[rkey][1] if rkey in p_assign_rooms else _MISSING
            ca = c_assign_rooms[rkey][1] if rkey in c_assign_rooms else _MISSING
            if pa is not _MISSING or ca is not _MISSING:
                if not isinstance(pa, dict) or not isinstance(ca, dict):
                    _collect_leaf_diffs("assignment_room", pa, ca, r_fields)
                else:
                    known_assign_room_keys: tuple[str, ...] = (
                        ("operators", "notes") if matched_by_id else ("room_id", "operators", "notes")
                    )
                    skip_ar_keys = (
                        {"room_id", "operators", "notes"} if matched_by_id else {"room_id", "operators", "notes"}
                    )
                    extra_ar_keys = sorted((set(pa) | set(ca)) - skip_ar_keys)
                    for key in (*known_assign_room_keys, *extra_ar_keys):
                        _collect_leaf_diffs(key, pa.get(key, _MISSING), ca.get(key, _MISSING), r_fields)

            pl = p_line_rooms[rkey][1] if rkey in p_line_rooms else _MISSING
            cl = c_line_rooms[rkey][1] if rkey in c_line_rooms else _MISSING
            if pl is not _MISSING or cl is not _MISSING:
                if not isinstance(pl, dict) or not isinstance(cl, dict):
                    _collect_leaf_diffs("line", pl, cl, r_fields)
                else:
                    skip_line_keys = {"room_id"} if matched_by_id else set()
                    for key in sorted((set(pl) | set(cl)) - skip_line_keys):
                        _collect_leaf_diffs(f"line.{key}", pl.get(key, _MISSING), cl.get(key, _MISSING), r_fields)

            if r_fields:
                room_diffs.append({"room_id": room_label, "fields": r_fields})

        if shift_fields or room_diffs:
            shift_diffs.append({
                "shift": f"shift[{idx}]",
                "shift_fields": shift_fields,
                "rooms": room_diffs,
            })

    return {
        "artifact": "rotation",
        "mode": "timed",
        "production_is_estimate": False,
        "top_level": top_fields,
        "shifts": shift_diffs,
    }


def _diff_auto_rotation(
    prev: Any,
    curr: Any,
    prev_layout_products: dict[str, dict[str, Any]],
    curr_layout_products: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    top_fields: list[dict[str, Any]] = []
    if not isinstance(prev, dict) or not isinstance(curr, dict):
        _collect_leaf_diffs("<root>", prev, curr, top_fields)
        return {
            "artifact": "rotation",
            "mode": "auto",
            "production_is_estimate": True,
            "production_label": "估算",
            "estimated_daily_production": {"previous": {}, "current": {}},
            "top_level": top_fields,
            "shifts": [],
        }

    known_top_keys = (
        "mode",
        "timing",
        "complete",
        "constant_dorm_support",
        "main_assignment",
        "backup_assignment",
        "assignment_plans",
        "fiammetta",
        "warnings",
    )
    extra_top_keys = sorted((set(prev) | set(curr)) - set(known_top_keys) - {"rooms"} - VOLATILE_KEYS)
    for key in (*known_top_keys, *extra_top_keys):
        _collect_leaf_diffs(key, prev.get(key, _MISSING), curr.get(key, _MISSING), top_fields)

    prev_est = _compute_auto_estimated_production(prev, prev_layout_products)
    curr_est = _compute_auto_estimated_production(curr, curr_layout_products)
    _collect_leaf_diffs("daily.production(估算)", prev_est, curr_est, top_fields)

    prev_rooms_raw = prev.get("rooms", _MISSING)
    curr_rooms_raw = curr.get("rooms", _MISSING)
    if (prev_rooms_raw is not _MISSING and not isinstance(prev_rooms_raw, list)) or (
        curr_rooms_raw is not _MISSING and not isinstance(curr_rooms_raw, list)
    ):
        _collect_leaf_diffs("rooms", prev_rooms_raw, curr_rooms_raw, top_fields)
        prev_rooms: dict[tuple[int, str, int], tuple[str, Any]] = {}
        curr_rooms: dict[tuple[int, str, int], tuple[str, Any]] = {}
    else:
        p_rooms_list = [] if prev_rooms_raw is _MISSING else prev_rooms_raw
        c_rooms_list = [] if curr_rooms_raw is _MISSING else curr_rooms_raw
        if (prev_rooms_raw is _MISSING) != (curr_rooms_raw is _MISSING) and not p_rooms_list and not c_rooms_list:
            _collect_leaf_diffs("rooms", prev_rooms_raw, curr_rooms_raw, top_fields)
        prev_rooms = _index_dict_list(p_rooms_list, "room_id")
        curr_rooms = _index_dict_list(c_rooms_list, "room_id")

    rooms_order_diff = _build_order_diff("rooms.order", prev_rooms, curr_rooms)
    if rooms_order_diff is not None:
        top_fields.append(rooms_order_diff)

    all_room_keys = sorted(set(prev_rooms) | set(curr_rooms))
    room_labels = _build_item_labels(all_room_keys)

    comparable_rooms: list[tuple[tuple[int, str, int], str, dict[str, Any], dict[str, Any]]] = []
    for rkey in all_room_keys:
        room_label = room_labels[rkey]
        matched_by_id = (rkey[0] == 0)
        pr_room = prev_rooms[rkey][1] if rkey in prev_rooms else _MISSING
        cr_room = curr_rooms[rkey][1] if rkey in curr_rooms else _MISSING
        if not isinstance(pr_room, dict) or not isinstance(cr_room, dict):
            _collect_leaf_diffs(f"rooms.{room_label}", pr_room, cr_room, top_fields)
            continue
        skip_room_keys = {"room_id", "main", "backup"} if matched_by_id else {"main", "backup"}
        for key in sorted((set(pr_room) | set(cr_room)) - skip_room_keys):
            _collect_leaf_diffs(
                f"rooms.{room_label}.{key}",
                pr_room.get(key, _MISSING),
                cr_room.get(key, _MISSING),
                top_fields,
            )
        comparable_rooms.append((rkey, room_label, pr_room, cr_room))

    shift_diffs: list[dict[str, Any]] = []
    for slot_name in ("main", "backup"):
        room_diffs: list[dict[str, Any]] = []
        for _, room_label, pr_room, cr_room in comparable_rooms:
            pr_raw = pr_room.get(slot_name, _MISSING)
            cr_raw = cr_room.get(slot_name, _MISSING)
            r_fields: list[dict[str, Any]] = []
            if pr_raw is _MISSING and cr_raw is _MISSING:
                continue
            if not isinstance(pr_raw, dict) or not isinstance(cr_raw, dict):
                _collect_leaf_diffs(slot_name, pr_raw, cr_raw, r_fields)
            else:
                for key in sorted(set(pr_raw) | set(cr_raw)):
                    _collect_leaf_diffs(key, pr_raw.get(key, _MISSING), cr_raw.get(key, _MISSING), r_fields)
            if r_fields:
                room_diffs.append({"room_id": room_label, "fields": r_fields})
        if room_diffs:
            shift_diffs.append({"shift": slot_name, "shift_fields": [], "rooms": room_diffs})

    return {
        "artifact": "rotation",
        "mode": "auto",
        "production_is_estimate": True,
        "production_label": "估算",
        "estimated_daily_production": {"previous": prev_est, "current": curr_est},
        "top_level": top_fields,
        "shifts": shift_diffs,
    }


def _diff_profile(prev: Any, curr: Any) -> dict[str, Any]:
    top_fields: list[dict[str, Any]] = []
    if not isinstance(prev, dict) or not isinstance(curr, dict):
        _collect_leaf_diffs("<root>", prev, curr, top_fields)
        return {"artifact": "profile", "top_level": top_fields, "domains": []}

    known_top_keys = (
        "schema_version", "rotation_profile", "daily_is_estimate",
        "summary", "rotation", "baseline_rotation", "actions", "flags", "narration_hints",
    )
    extra_top_keys = sorted((set(prev) | set(curr)) - set(known_top_keys) - {"domains"} - VOLATILE_KEYS)
    for key in (*known_top_keys, *extra_top_keys):
        _collect_leaf_diffs(key, prev.get(key, _MISSING), curr.get(key, _MISSING), top_fields)

    prev_domains_raw = prev.get("domains", _MISSING)
    curr_domains_raw = curr.get("domains", _MISSING)
    if (prev_domains_raw is not _MISSING and not isinstance(prev_domains_raw, list)) or (
        curr_domains_raw is not _MISSING and not isinstance(curr_domains_raw, list)
    ):
        _collect_leaf_diffs("domains", prev_domains_raw, curr_domains_raw, top_fields)
        prev_domains: dict[tuple[int, str, int], tuple[str, Any]] = {}
        curr_domains: dict[tuple[int, str, int], tuple[str, Any]] = {}
    else:
        p_dom_list = [] if prev_domains_raw is _MISSING else prev_domains_raw
        c_dom_list = [] if curr_domains_raw is _MISSING else curr_domains_raw
        if (prev_domains_raw is _MISSING) != (curr_domains_raw is _MISSING) and not p_dom_list and not c_dom_list:
            _collect_leaf_diffs("domains", prev_domains_raw, curr_domains_raw, top_fields)
        prev_domains = _index_dict_list(p_dom_list, "id")
        curr_domains = _index_dict_list(c_dom_list, "id")

    domains_order_diff = _build_order_diff("domains.order", prev_domains, curr_domains)
    if domains_order_diff is not None:
        top_fields.append(domains_order_diff)

    domain_diffs: list[dict[str, Any]] = []
    all_domain_keys = sorted(set(prev_domains) | set(curr_domains))
    domain_labels = _build_item_labels(all_domain_keys)
    for dkey in all_domain_keys:
        dom_label = domain_labels[dkey]
        p_dom = prev_domains[dkey][1] if dkey in prev_domains else _MISSING
        c_dom = curr_domains[dkey][1] if dkey in curr_domains else _MISSING
        d_fields: list[dict[str, Any]] = []
        _collect_leaf_diffs(
            f"domain[{dom_label}]",
            p_dom,
            c_dom,
            d_fields,
        )
        if d_fields:
            domain_diffs.append({"domain_id": dom_label, "fields": d_fields})

    return {
        "artifact": "profile",
        "top_level": top_fields,
        "domains": domain_diffs,
    }


def _diff_maa(prev: Any, curr: Any) -> dict[str, Any]:
    top_fields: list[dict[str, Any]] = []
    if not isinstance(prev, dict) or not isinstance(curr, dict):
        _collect_leaf_diffs("<root>", prev, curr, top_fields)
        return {"artifact": "maa", "top_level": top_fields, "shifts": []}

    for key in sorted((set(prev) | set(curr)) - {"plans"} - VOLATILE_KEYS):
        _collect_leaf_diffs(key, prev.get(key, _MISSING), curr.get(key, _MISSING), top_fields)

    prev_plans_raw = prev.get("plans", _MISSING)
    curr_plans_raw = curr.get("plans", _MISSING)
    if (prev_plans_raw is not _MISSING and not isinstance(prev_plans_raw, list)) or (
        curr_plans_raw is not _MISSING and not isinstance(curr_plans_raw, list)
    ):
        _collect_leaf_diffs("plans", prev_plans_raw, curr_plans_raw, top_fields)
        prev_plans: list[Any] = []
        curr_plans: list[Any] = []
    else:
        prev_plans = [] if prev_plans_raw is _MISSING else prev_plans_raw
        curr_plans = [] if curr_plans_raw is _MISSING else curr_plans_raw
        if (prev_plans_raw is _MISSING) != (curr_plans_raw is _MISSING) and not prev_plans and not curr_plans:
            _collect_leaf_diffs("plans", prev_plans_raw, curr_plans_raw, top_fields)

    shift_diffs: list[dict[str, Any]] = []
    known_plan_keys = ("name", "description", "Fiammetta", "drones")
    for idx in range(max(len(prev_plans), len(curr_plans))):
        pp_raw = prev_plans[idx] if idx < len(prev_plans) else _MISSING
        cp_raw = curr_plans[idx] if idx < len(curr_plans) else _MISSING
        plan_fields: list[dict[str, Any]] = []
        if not isinstance(pp_raw, dict) or not isinstance(cp_raw, dict):
            _collect_leaf_diffs(f"plans[{idx}]", pp_raw, cp_raw, plan_fields)
            if plan_fields:
                shift_diffs.append({"shift": f"plan[{idx}]", "shift_fields": plan_fields, "rooms": []})
            continue
        pp = pp_raw
        cp = cp_raw
        extra_plan_keys = sorted((set(pp) | set(cp)) - set(known_plan_keys) - {"rooms"})
        for key in (*known_plan_keys, *extra_plan_keys):
            _collect_leaf_diffs(key, pp.get(key, _MISSING), cp.get(key, _MISSING), plan_fields)

        p_rooms_raw = pp.get("rooms", _MISSING)
        c_rooms_raw = cp.get("rooms", _MISSING)
        room_diffs: list[dict[str, Any]] = []
        if (p_rooms_raw is not _MISSING and not isinstance(p_rooms_raw, dict)) or (
            c_rooms_raw is not _MISSING and not isinstance(c_rooms_raw, dict)
        ):
            _collect_leaf_diffs("rooms", p_rooms_raw, c_rooms_raw, plan_fields)
        else:
            p_rooms = {} if p_rooms_raw is _MISSING else p_rooms_raw
            c_rooms = {} if c_rooms_raw is _MISSING else c_rooms_raw
            if (p_rooms_raw is _MISSING) != (c_rooms_raw is _MISSING) and not p_rooms and not c_rooms:
                _collect_leaf_diffs("rooms", p_rooms_raw, c_rooms_raw, plan_fields)
            for facility in sorted(set(p_rooms) | set(c_rooms)):
                f_fields: list[dict[str, Any]] = []
                _collect_leaf_diffs(
                    facility,
                    p_rooms.get(facility, _MISSING),
                    c_rooms.get(facility, _MISSING),
                    f_fields,
                )
                if f_fields:
                    room_diffs.append({"room_id": f"rooms.{facility}", "fields": f_fields})
        if plan_fields or room_diffs:
            shift_diffs.append({"shift": f"plan[{idx}]", "shift_fields": plan_fields, "rooms": room_diffs})

    return {
        "artifact": "maa",
        "top_level": top_fields,
        "shifts": shift_diffs,
    }


def _format_diff_scalar(entry: dict[str, Any], side: str) -> str:
    value = entry.get(side)
    status = entry.get("status")
    if ((side == "previous" and status == "added") or (side == "current" and status == "removed")) and value == _MISSING_TEXT:
        return _MISSING_TEXT
    return repr(value)


def _format_delta_suffix(delta: Any) -> str:
    if delta is None:
        return ""
    if isinstance(delta, bool):
        return f" (delta={delta!r})"
    if isinstance(delta, int):
        if abs(delta).bit_length() <= 3300:
            return f" (delta={delta:+d})"
        return f" (delta={delta})"
    if isinstance(delta, float):
        if math.isfinite(delta):
            return f" (delta={delta:+g})"
        return f" (delta={delta!r})"
    if isinstance(delta, str):
        if delta.startswith(("+", "-")):
            return f" (delta={delta})"
        return f" (delta=+{delta})"
    return f" (delta={delta!r})"


def _format_diff_entry(entry: dict[str, Any]) -> str:
    suffix = _format_delta_suffix(entry.get("delta"))
    prev_str = _format_diff_scalar(entry, "previous")
    curr_str = _format_diff_scalar(entry, "current")
    return f"{entry['field']}: {prev_str} -> {curr_str}{suffix}"


def _render_box_field_diff_lines(box_key: str, artifact_diffs: list[dict[str, Any]]) -> list[str]:
    lines = [f"DIFF_BOX {box_key}:"]
    for item in artifact_diffs:
        art = item["artifact"]
        tag = " [估算 / production_is_estimate=true]" if item.get("production_is_estimate") else ""
        if item.get("top_level"):
            lines.append(f"  [{art}] top_level{tag}:")
            for entry in item["top_level"]:
                lines.append(f"    {_format_diff_entry(entry)}")
        for dom in item.get("domains") or []:
            lines.append(f"  [{art}] domain={dom['domain_id']}:")
            for entry in dom["fields"]:
                lines.append(f"    {_format_diff_entry(entry)}")
        for sh in item.get("shifts") or []:
            lines.append(f"  [{art}] {sh['shift']}:")
            for entry in sh.get("shift_fields") or []:
                lines.append(f"    {_format_diff_entry(entry)}")
            for rm in sh.get("rooms") or []:
                lines.append(f"    room={rm['room_id']}:")
                for entry in rm["fields"]:
                    lines.append(f"      {_format_diff_entry(entry)}")
    return lines


def _print_box_field_diff(box_key: str, artifact_diffs: list[dict[str, Any]]) -> None:
    for line in _render_box_field_diff_lines(box_key, artifact_diffs):
        print(line, flush=True)


def _print_timing_summary(timing_comp: dict[str, Any], detailed: bool) -> None:
    print(
        "timing: "
        f"current_total={timing_comp.get('current_total_seconds')}s "
        f"previous_total={timing_comp.get('previous_total_seconds')}s "
        f"delta={timing_comp.get('total_delta_seconds')}s "
        f"current_mean={timing_comp.get('current_mean_seconds')}s "
        f"previous_mean={timing_comp.get('previous_mean_seconds')}s "
        f"current_p95={timing_comp.get('current_p95_seconds')}s "
        f"previous_p95={timing_comp.get('previous_p95_seconds')}s",
        flush=True,
    )
    for warning in timing_comp.get("timing_warnings") or []:
        print(f"TIMING_WARNING: {warning}", flush=True)
    if detailed:
        for row in timing_comp.get("per_box") or []:
            print(
                f"  TIMING {row['group']}/{row['box']}: "
                f"prev={row['previous_seconds']}s curr={row['current_seconds']}s "
                f"delta={row['delta_seconds']}s",
                flush=True,
            )


def _same_existing_file(first: Path, second: Path) -> bool:
    try:
        return os.path.samefile(first, second)
    except OSError:
        return False


def _paths_overlap(first: Path, second: Path) -> bool:
    if first == second or first.is_relative_to(second) or second.is_relative_to(first):
        return True
    return _same_existing_file(first, second)


def validate_output_paths(
    output_dir: Path | None,
    compare_to: Path | None,
    diff_summary_out: Path | None,
    *,
    protected_paths: list[Path] | tuple[Path, ...] = (),
) -> None:
    resolved_out = output_dir.resolve() if output_dir is not None else None
    resolved_cmp = compare_to.resolve() if compare_to is not None else None
    resolved_diff = diff_summary_out.resolve() if diff_summary_out is not None else None

    if resolved_out is not None and resolved_cmp is not None and _paths_overlap(resolved_out, resolved_cmp):
        raise ValueError(
            f"--output-dir ({resolved_out}) and --compare-to ({resolved_cmp}) "
            "must not be identical or nested"
        )
    if resolved_diff is not None:
        if resolved_out is not None and _paths_overlap(resolved_diff, resolved_out):
            raise ValueError(
                f"--diff-summary-out ({resolved_diff}) must not overlap --output-dir ({resolved_out})"
            )
        if resolved_cmp is not None and _paths_overlap(resolved_diff, resolved_cmp):
            raise ValueError(
                f"--diff-summary-out ({resolved_diff}) must not overlap --compare-to ({resolved_cmp})"
            )

    for raw_protected in protected_paths:
        protected = raw_protected.resolve()
        if resolved_diff is not None and _paths_overlap(resolved_diff, protected):
            raise ValueError(
                f"--diff-summary-out ({resolved_diff}) must not overlap input path ({protected})"
            )
        if resolved_out is not None and _paths_overlap(resolved_out, protected):
            raise ValueError(
                f"--output-dir ({resolved_out}) must not overlap input path ({protected})"
            )


def _compare_resolved_input_record(
    name: str,
    expected: dict[str, Any],
    actual: dict[str, Any],
    mismatches: list[str],
) -> None:
    for field in ("source", "path", "sha256", "binary_sha256", "explicit"):
        if expected.get(field) != actual.get(field):
            mismatches.append(
                f"{name}.{field} changed during batch: "
                f"expected {expected.get(field)!r}, got {actual.get(field)!r}"
            )


def _verify_batch_inputs_unchanged(
    args,
    binary: Path,
    binary_sha256: str,
    resolved_inputs: dict[str, Any],
) -> None:
    mismatches: list[str] = []
    try:
        actual_binary_sha = sha256_file(binary)
    except OSError as error:
        raise RuntimeError(
            f"batch input TOCTOU check failed: binary unreadable ({binary}): {error}"
        ) from error

    if actual_binary_sha != binary_sha256:
        mismatches.append(
            f"binary sha256 changed during batch: expected {binary_sha256}, got {actual_binary_sha}"
        )

    try:
        current_inputs = resolve_runtime_inputs(args, binary, actual_binary_sha)
    except (OSError, ValueError) as error:
        raise RuntimeError(
            f"batch input TOCTOU check failed: unable to re-resolve runtime inputs: {error}"
        ) from error

    prev_layout = resolved_inputs.get("layout")
    curr_layout = current_inputs.get("layout")
    if isinstance(prev_layout, dict) and isinstance(curr_layout, dict):
        _compare_resolved_input_record("layout", prev_layout, curr_layout, mismatches)
    elif prev_layout != curr_layout:
        mismatches.append(f"layout changed during batch: expected {prev_layout!r}, got {curr_layout!r}")

    prev_rt = resolved_inputs.get("runtime_data")
    curr_rt = current_inputs.get("runtime_data")
    if isinstance(prev_rt, dict) and isinstance(curr_rt, dict):
        for key in sorted(set(prev_rt) | set(curr_rt)):
            if key not in prev_rt:
                mismatches.append(f"runtime_data[{key}] appeared during batch: {curr_rt[key]!r}")
            elif key not in curr_rt:
                mismatches.append(f"runtime_data[{key}] disappeared during batch: {prev_rt[key]!r}")
            elif isinstance(prev_rt[key], dict) and isinstance(curr_rt[key], dict):
                _compare_resolved_input_record(
                    f"runtime_data[{key}]", prev_rt[key], curr_rt[key], mismatches
                )
            elif prev_rt[key] != curr_rt[key]:
                mismatches.append(
                    f"runtime_data[{key}] changed during batch: expected {prev_rt[key]!r}, got {curr_rt[key]!r}"
                )
    elif prev_rt != curr_rt:
        mismatches.append(f"runtime_data changed during batch: expected {prev_rt!r}, got {curr_rt!r}")

    if mismatches:
        raise RuntimeError(
            "batch input TOCTOU check failed: " + "; ".join(mismatches)
        )


def _extract_summary_input_paths(summary: Any) -> list[tuple[str, Path]]:
    if not isinstance(summary, dict):
        return []
    found: list[tuple[str, Path]] = []

    def _add(label: str, raw: Any) -> None:
        if isinstance(raw, str) and raw.strip():
            candidate = Path(raw)
            if not candidate.is_absolute():
                candidate = ROOT / candidate
            try:
                found.append((label, candidate.resolve()))
            except (OSError, ValueError):
                pass

    _add("binary", summary.get("binary"))
    _add("layout", summary.get("layout"))
    resolved_inputs = summary.get("resolved_inputs")
    if isinstance(resolved_inputs, dict):
        layout_rec = resolved_inputs.get("layout")
        if isinstance(layout_rec, dict) and layout_rec.get("source") != "embedded":
            _add("resolved_inputs.layout.path", layout_rec.get("path"))
        runtime_data = resolved_inputs.get("runtime_data")
        if isinstance(runtime_data, dict):
            for key, rec in runtime_data.items():
                if isinstance(rec, dict) and rec.get("source") != "embedded":
                    _add(f"resolved_inputs.runtime_data[{key}].path", rec.get("path"))
    boxes = summary.get("boxes")
    if isinstance(boxes, list):
        for idx, entry in enumerate(boxes):
            if isinstance(entry, dict):
                _add(f"boxes[{idx}].path", entry.get("path"))
    return found


def compare_runs(
    current: Path,
    previous: Path,
    *,
    field_diff: bool = False,
    diff_summary_out: Path | None = None,
    allow_cross_binary_embedded: bool = False,
) -> dict[str, Any]:
    """逐盒严格比较两次运行的元数据与规范化产物，输出结构化与可选字段级差分。"""
    current = current.resolve()
    previous = previous.resolve()
    if diff_summary_out is not None:
        diff_summary_out = diff_summary_out.resolve()
    validate_output_paths(current, previous, diff_summary_out)

    metadata_errors: list[str] = []
    cross_binary_embedded_accepted = False
    cross_binary_embedded_keys: list[str] = []
    curr_summary: dict[str, Any] = {}
    prev_summary: dict[str, Any] = {}
    try:
        curr_summary, curr_errs = _validate_run_summary(current, "current")
        metadata_errors.extend(curr_errs)
    except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError) as error:
        metadata_errors.append(f"current summary invalid: {error}")

    try:
        prev_summary, prev_errs = _validate_run_summary(previous, "previous")
        metadata_errors.extend(prev_errs)
    except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError) as error:
        metadata_errors.append(f"previous summary invalid: {error}")

    block_diff_summary_write = False
    if diff_summary_out is not None:
        for side, summary_obj in (("current", curr_summary), ("previous", prev_summary)):
            for field_name, protected_path in _extract_summary_input_paths(summary_obj):
                if _paths_overlap(diff_summary_out, protected_path):
                    metadata_errors.append(
                        f"--diff-summary-out ({diff_summary_out}) must not overlap "
                        f"{side} {field_name} ({protected_path})"
                    )
                    block_diff_summary_write = True
        if diff_summary_out.exists():
            for side, run_dir in (("current", current), ("previous", previous)):
                for existing_file in sorted(run_dir.rglob("*")):
                    if existing_file.is_file() and _same_existing_file(diff_summary_out, existing_file):
                        metadata_errors.append(
                            f"--diff-summary-out ({diff_summary_out}) shares inode with "
                            f"{side} file ({existing_file})"
                        )
                        block_diff_summary_write = True
                        break

    same = 0
    changed = 0
    only_current = 0
    only_previous = 0
    input_changed = 0
    artifact_errors = 0
    box_diff_records: list[dict[str, Any]] = []
    timing_comparison: dict[str, Any] = {}

    if not metadata_errors:
        for field in (
            "rotation_mode",
            "box_source",
            "no_fiammetta",
            "enable_support_combinations",
        ):
            if curr_summary.get(field) != prev_summary.get(field):
                metadata_errors.append(
                    f"metadata mismatch for {field}: "
                    f"current={curr_summary.get(field)!r} previous={prev_summary.get(field)!r}"
                )
        if str(curr_summary.get("rotation", "")).strip() != str(prev_summary.get("rotation", "")).strip():
            metadata_errors.append(
                f"metadata mismatch for rotation: "
                f"current={curr_summary.get('rotation')!r} previous={prev_summary.get('rotation')!r}"
            )

        c_inputs = curr_summary.get("resolved_inputs") or {}
        p_inputs = prev_summary.get("resolved_inputs") or {}
        c_layout = c_inputs.get("layout") or {}
        p_layout = p_inputs.get("layout") or {}
        c_layout_src = c_layout.get("source")
        p_layout_src = p_layout.get("source")
        if c_layout_src == "embedded" or p_layout_src == "embedded":
            if c_layout_src != p_layout_src:
                metadata_errors.append(
                    f"resolved layout source mismatch: current={c_layout_src} previous={p_layout_src}"
                )
            else:
                c_bin_sha = c_layout.get("binary_sha256")
                p_bin_sha = p_layout.get("binary_sha256")
                if not c_bin_sha or not p_bin_sha or c_bin_sha != p_bin_sha:
                    if (
                        allow_cross_binary_embedded
                        and _is_valid_sha256(c_bin_sha)
                        and _is_valid_sha256(p_bin_sha)
                    ):
                        cross_binary_embedded_accepted = True
                        cross_binary_embedded_keys.append("layout")
                    else:
                        metadata_errors.append(
                            f"resolved layout embedded binary_sha256 mismatch: "
                            f"current={c_bin_sha} previous={p_bin_sha}"
                        )
        else:
            c_layout_sha = c_layout.get("sha256")
            p_layout_sha = p_layout.get("sha256")
            if not c_layout_sha or c_layout_sha != p_layout_sha:
                metadata_errors.append(
                    f"resolved layout sha256 mismatch: current={c_layout_sha} previous={p_layout_sha}"
                )

        c_rt = c_inputs.get("runtime_data") or {}
        p_rt = p_inputs.get("runtime_data") or {}
        if set(c_rt) != set(p_rt) or not c_rt:
            metadata_errors.append(
                f"resolved runtime_data keys mismatch: current={sorted(c_rt)} previous={sorted(p_rt)}"
            )
        else:
            for key in sorted(c_rt):
                c_entry = c_rt.get(key) or {}
                p_entry = p_rt.get(key) or {}
                c_src = c_entry.get("source")
                p_src = p_entry.get("source")
                if c_src == "embedded" or p_src == "embedded":
                    if c_src != p_src:
                        metadata_errors.append(
                            f"runtime_data source mismatch for {key}: current={c_src} previous={p_src}"
                        )
                    else:
                        c_bin_sha = c_entry.get("binary_sha256")
                        p_bin_sha = p_entry.get("binary_sha256")
                        if not c_bin_sha or not p_bin_sha or c_bin_sha != p_bin_sha:
                            if (
                                allow_cross_binary_embedded
                                and _is_valid_sha256(c_bin_sha)
                                and _is_valid_sha256(p_bin_sha)
                            ):
                                cross_binary_embedded_accepted = True
                                cross_binary_embedded_keys.append(f"runtime_data[{key}]")
                            else:
                                metadata_errors.append(
                                    f"runtime_data embedded binary_sha256 mismatch for {key}: "
                                    f"current={c_bin_sha} previous={p_bin_sha}"
                                )
                else:
                    c_sha = c_entry.get("sha256")
                    p_sha = p_entry.get("sha256")
                    if not c_sha or c_sha != p_sha:
                        metadata_errors.append(
                            f"runtime_data sha256 mismatch for {key}: current={c_sha} previous={p_sha}"
                        )

        curr_manifest = {
            (e["group"], e["box"]): e["input_sha256"] for e in curr_summary["boxes"]
        }
        prev_manifest = {
            (e["group"], e["box"]): e["input_sha256"] for e in prev_summary["boxes"]
        }
        curr_disk = _scan_box_dirs(current)
        prev_disk = _scan_box_dirs(previous)

        missing_curr_dirs = sorted(set(curr_manifest) - curr_disk)
        extra_curr_dirs = sorted(curr_disk - set(curr_manifest))
        missing_prev_dirs = sorted(set(prev_manifest) - prev_disk)
        extra_prev_dirs = sorted(prev_disk - set(prev_manifest))
        for group, box in missing_curr_dirs:
            metadata_errors.append(f"MISSING_BOX_DIR current: {group}/{box}")
        for group, box in extra_curr_dirs:
            metadata_errors.append(f"EXTRA_BOX_DIR current: {group}/{box}")
        for group, box in missing_prev_dirs:
            metadata_errors.append(f"MISSING_BOX_DIR previous: {group}/{box}")
        for group, box in extra_prev_dirs:
            metadata_errors.append(f"EXTRA_BOX_DIR previous: {group}/{box}")

        effective_curr = set(curr_manifest) & curr_disk
        effective_prev = set(prev_manifest) & prev_disk
        only_curr_keys = sorted(effective_curr - effective_prev)
        only_prev_keys = sorted(effective_prev - effective_curr)
        only_current = len(only_curr_keys)
        only_previous = len(only_prev_keys)
        for group, box in only_curr_keys:
            print(f"ONLY_CURRENT {group}/{box}", flush=True)
        for group, box in only_prev_keys:
            print(f"ONLY_PREVIOUS {group}/{box}", flush=True)

        common_keys = sorted(effective_curr & effective_prev)
        artifacts = expected_artifacts(str(curr_summary["rotation"]))
        need_field_diff = field_diff or diff_summary_out is not None
        auto_mode = is_auto_rotation(str(curr_summary["rotation"]))
        curr_layout_products: dict[str, dict[str, Any]] = {}
        prev_layout_products: dict[str, dict[str, Any]] = {}
        layout_products_ok = True
        if need_field_diff and auto_mode:
            try:
                curr_layout_products = _load_layout_products(curr_summary)
            except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError) as error:
                metadata_errors.append(f"current layout invalid for auto field-diff: {error}")
                layout_products_ok = False
            try:
                prev_layout_products = _load_layout_products(prev_summary)
            except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError) as error:
                metadata_errors.append(f"previous layout invalid for auto field-diff: {error}")
                layout_products_ok = False

        if layout_products_ok:
            for group, box in common_keys:
                if curr_manifest[(group, box)] != prev_manifest[(group, box)]:
                    input_changed += 1
                    print(
                        f"INPUT_CHANGED {group}/{box}: "
                        f"{prev_manifest[(group, box)]} -> {curr_manifest[(group, box)]}",
                        flush=True,
                    )
                curr_box_dir = current / group / box
                prev_box_dir = previous / group / box
                try:
                    if need_field_diff:
                        curr_loaded = {
                            name: _load_canonical_artifact(curr_box_dir / f"{name}.json")
                            for name in artifacts
                        }
                        prev_loaded = {
                            name: _load_canonical_artifact(prev_box_dir / f"{name}.json")
                            for name in artifacts
                        }
                        new_digest = {name: curr_loaded[name][0] for name in artifacts}
                        old_digest = {name: prev_loaded[name][0] for name in artifacts}
                    else:
                        new_digest = box_digests(curr_box_dir, artifacts, strict=True)
                        old_digest = box_digests(prev_box_dir, artifacts, strict=True)

                    if new_digest == old_digest:
                        same += 1
                        continue

                    kinds = [k for k in artifacts if new_digest[k] != old_digest[k]]
                    art_diffs: list[dict[str, Any]] = []
                    diff_lines: list[str] = []
                    if need_field_diff:
                        for kind in kinds:
                            p_obj = prev_loaded[kind][1]
                            c_obj = curr_loaded[kind][1]
                            if kind == "rotation":
                                if auto_mode:
                                    art_diffs.append(
                                        _diff_auto_rotation(
                                            p_obj, c_obj, prev_layout_products, curr_layout_products
                                        )
                                    )
                                else:
                                    art_diffs.append(_diff_timed_rotation(p_obj, c_obj))
                            elif kind == "profile":
                                art_diffs.append(_diff_profile(p_obj, c_obj))
                            elif kind == "maa":
                                art_diffs.append(_diff_maa(p_obj, c_obj))
                        art_diffs = _jsonify_decimals(art_diffs)
                        if field_diff:
                            diff_lines = _render_box_field_diff_lines(f"{group}/{box}", art_diffs)
                except (OSError, UnicodeDecodeError, ValueError, TypeError, RecursionError) as error:
                    artifact_errors += 1
                    print(f"ARTIFACT_ERROR {group}/{box}: {error}", flush=True)
                    continue

                changed += 1
                print(f"CHANGED {group}/{box}: {','.join(kinds)}", flush=True)
                if need_field_diff:
                    box_diff_records.append({
                        "group": group,
                        "box": box,
                        "changed_artifacts": kinds,
                        "diffs": art_diffs,
                    })
                    if field_diff:
                        for line in diff_lines:
                            print(line, flush=True)

            timing_comparison = _build_timing_comparison(
                current, previous, curr_summary, prev_summary, common_keys
            )
            _print_timing_summary(timing_comparison, detailed=bool(field_diff))

    for err in metadata_errors:
        print(f"COMPARE_ERROR: {err}", flush=True)
    if cross_binary_embedded_accepted:
        print(
            "COMPARE_NOTE: cross_binary_embedded_accepted=True "
            f"keys={','.join(cross_binary_embedded_keys)}",
            flush=True,
        )

    valid = (
        not metadata_errors
        and only_current == 0
        and only_previous == 0
        and input_changed == 0
        and artifact_errors == 0
    )
    print(
        f"compare: valid={valid} same={same} changed={changed} "
        f"only_current={only_current} only_previous={only_previous} "
        f"input_changed={input_changed} artifact_errors={artifact_errors}",
        flush=True,
    )

    report = {
        "schema_version": 1,
        "current": str(current.resolve()),
        "previous": str(previous.resolve()),
        "valid": valid,
        "equivalent": bool(valid and changed == 0),
        "cross_binary_embedded_accepted": cross_binary_embedded_accepted,
        "cross_binary_embedded_keys": cross_binary_embedded_keys,
        "same": same,
        "changed": changed,
        "only_current": only_current,
        "only_previous": only_previous,
        "input_changed": input_changed,
        "artifact_errors": artifact_errors,
        "metadata_errors": metadata_errors,
        "timing_comparison": timing_comparison,
        "box_diffs": box_diff_records,
    }
    if diff_summary_out is not None and not block_diff_summary_write:
        diff_summary_out.parent.mkdir(parents=True, exist_ok=True)
        temporary: Path | None = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="w",
                encoding="utf-8",
                dir=diff_summary_out.parent,
                prefix=".diff-summary-",
                delete=False,
            ) as handle:
                temporary = Path(handle.name)
                handle.write(_iter_json_dumps(report))
                handle.write("\n")
            os.replace(temporary, diff_summary_out)
        finally:
            if temporary is not None and temporary.exists():
                temporary.unlink()
    return report


def source_state() -> dict[str, str]:
    def git(*arguments: str) -> str:
        return subprocess.run(["git", *arguments], cwd=ROOT, capture_output=True,
                              text=True).stdout
    return {
        "head": git("rev-parse", "HEAD").strip(),
        "status_sha": hashlib.sha256(git("status", "--porcelain").encode()).hexdigest()[:16],
        "diff_sha": hashlib.sha256(git("diff", "HEAD").encode()).hexdigest()[:16],
    }


def _collect_protected_input_paths(
    args,
    binary: Path | None,
    resolved_inputs: dict[str, Any] | None,
    work_paths: list[Path],
) -> list[Path]:
    paths: list[Path] = list(work_paths)
    if args.layout is not None:
        paths.append(args.layout if args.layout.is_absolute() else (ROOT / args.layout))
    if binary is not None:
        paths.append(binary)
    elif args.binary is not None:
        paths.append(resolve_explicit_binary(args.binary))
    else:
        paths.append(resolve_cargo_target_dir() / "release" / executable_name())

    if resolved_inputs is not None:
        layout_rec = resolved_inputs.get("layout") or {}
        if isinstance(layout_rec, dict) and layout_rec.get("source") != "embedded" and layout_rec.get("path"):
            paths.append(Path(layout_rec["path"]))
        for rec in (resolved_inputs.get("runtime_data") or {}).values():
            if isinstance(rec, dict) and rec.get("source") != "embedded" and rec.get("path"):
                paths.append(Path(rec["path"]))
    else:
        probe_binary = (
            resolve_explicit_binary(args.binary)
            if args.binary is not None
            else (resolve_cargo_target_dir() / "release" / executable_name())
        )
        if args.layout is None:
            try:
                resolved_layout = resolve_data_file("fixtures/243/layout.json", probe_binary)
                if resolved_layout is not None:
                    paths.append(resolved_layout)
            except FileNotFoundError:
                pass
        for label, rel_path in runtime_data_files_for_rotation(args.rotation).items():
            if label in ALWAYS_EMBEDDED_RUNTIME_KEYS:
                continue
            try:
                resolved = resolve_data_file(rel_path, probe_binary)
            except FileNotFoundError:
                if rel_path == "fixtures/243/schedule_export.json":
                    fallback = ROOT / "data/fixtures/243/schedule_export.json"
                    resolved = fallback if fallback.is_file() else None
                else:
                    resolved = None
            if resolved is not None:
                paths.append(resolved)
    return paths


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--group", choices=["representative", "high-owned", "all"], default="all")
    parser.add_argument("--box-source", choices=["persistent", "repository"], default="persistent",
                        help="persistent 使用本地持久集合；repository 使用 Git 跟踪的既有样本并按实际持有数筛选 high-owned")
    parser.add_argument("--rotation", default="3")
    parser.add_argument("--layout", type=Path)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--binary", default=None,
                        help="显式指定 infra-cli 可执行文件路径；默认根据 CARGO_TARGET_DIR 或 Cargo 构建产物自动定位")
    parser.add_argument("--binary-sha256", default=None,
                        help="可选：核验实际执行的 infra-cli 二进制 SHA-256（64 位十六进制）")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--enable-support-combinations", action="store_true")
    parser.add_argument("--no-fiammetta", action="store_true")
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--compare-to", type=Path,
                        help="与此前的 --output-dir 逐盒比较规范化后的产物")
    parser.add_argument("--field-diff", action="store_true",
                        help="配合 --compare-to 输出按 盒->班->房->字段 定位的差分与耗时明细")
    parser.add_argument("--diff-summary-out", type=Path,
                        help="配合 --compare-to 将结构化差分报告与耗时对比写入指定 JSON 文件")
    parser.add_argument("--allow-cross-binary-embedded", action="store_true",
                        help="配合 --compare-to 显式允许跨不同 binary_sha256 的 embedded 内嵌输入比对")
    parser.add_argument("--progress-interval", type=float, default=15,
                        help="进度终端输出的最小间隔秒数；progress.json 每盒完成更新")
    parser.add_argument("--status", type=Path,
                        help="只读取指定运行目录的 progress.json，不构建或求解")
    args = parser.parse_args()
    if args.status is not None:
        args.status = args.status.resolve()
    if args.output_dir is not None:
        args.output_dir = args.output_dir.resolve()
    if args.compare_to is not None:
        args.compare_to = args.compare_to.resolve()
    if args.diff_summary_out is not None:
        args.diff_summary_out = args.diff_summary_out.resolve()
    if args.binary is not None:
        args.binary = str(resolve_explicit_binary(args.binary))

    if args.status:
        try:
            print(json.dumps(read_progress(args.status), ensure_ascii=False, indent=2))
            return 0
        except (OSError, ValueError) as error:
            print(f"progress error: {error}", file=sys.stderr)
            return 2
    if args.progress_interval < 0 or not math.isfinite(args.progress_interval):
        parser.error("--progress-interval must be finite and non-negative")
    if args.compare_to and not args.output_dir:
        parser.error("--compare-to 需要同时指定 --output-dir")
    if (args.field_diff or args.diff_summary_out) and not args.compare_to:
        parser.error("--field-diff 与 --diff-summary-out 仅可配合 --compare-to 使用")

    selected_groups = list(GROUPS) if args.group == "all" else [args.group]
    try:
        pre_work_paths: list[Path] = []
        if args.box_source == "repository":
            tracked = subprocess.check_output(
                ["git", "ls-files", "-z", "--", REPOSITORY_BOX_DIR], cwd=ROOT
            ).decode("utf-8").split("\0")
            pre_work_paths = sorted(
                ROOT / path for path in tracked
                if path.endswith(".json") and not Path(path).stem.endswith("_profile")
            )
        else:
            for group in selected_groups:
                pre_work_paths.extend(
                    sorted(
                        path for path in GROUPS[group].glob("*.json")
                        if not path.stem.endswith("_profile")
                    )
                )
        validate_output_paths(
            args.output_dir,
            args.compare_to,
            args.diff_summary_out,
            protected_paths=_collect_protected_input_paths(args, None, None, pre_work_paths),
        )
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"batch error: {error}", file=sys.stderr)
        return 2
    if args.output_dir:
        args.output_dir.mkdir(parents=True, exist_ok=False)

    progress = BatchProgress(args.output_dir, 0, args.progress_interval)
    try:
        if args.box_source == "repository":
            tracked = subprocess.check_output(
                ["git", "ls-files", "-z", "--", REPOSITORY_BOX_DIR], cwd=ROOT
            ).decode("utf-8").split("\0")
            boxes = sorted(ROOT / path for path in tracked
                           if path.endswith(".json") and not Path(path).stem.endswith("_profile"))
            high_owned = [path for path in boxes
                          if sum(operator.get("own", True) for operator in
                                 _strict_json_loads(path.read_text(encoding="utf-8"))) >= HIGH_OWNED_MIN]
            sources = {"representative": boxes, "high-owned": high_owned}
        else:
            sources = {group: sorted(path for path in GROUPS[group].glob("*.json")
                                    if not path.stem.endswith("_profile"))
                       for group in selected_groups}
        missing = [group for group in selected_groups if not sources[group]]
        if missing:
            raise ValueError(f"no operboxes in requested groups: {', '.join(missing)} "
                             f"(box source: {args.box_source})")
        work = [(group, path) for group in selected_groups for path in sources[group]]
        progress.update(total=len(work))
        binary, binary_sha256 = resolve_and_verify_binary(args)
        resolved_inputs = resolve_runtime_inputs(args, binary, binary_sha256)
        validate_output_paths(
            args.output_dir,
            args.compare_to,
            args.diff_summary_out,
            protected_paths=_collect_protected_input_paths(
                args, binary, resolved_inputs, [path for _, path in work]
            ),
        )
        return run_batch(args, binary, binary_sha256, resolved_inputs, work, progress)
    except (Exception, KeyboardInterrupt) as error:
        progress.update(state="failed", error=f"{type(error).__name__}: {error}", exit_code=2)
        print(f"batch error: {error}", file=sys.stderr)
        return 2


def run_batch(
    args,
    binary: Path,
    binary_sha256: str,
    resolved_inputs: dict[str, Any],
    work: list[tuple[str, Path]],
    progress: BatchProgress,
) -> int:
    progress.update(phase="solve")

    failures: dict[str, list[tuple[str, str, str]]] = {
        "invariant": [],
        "solver": [],
        "input": [],
        "timeout": [],
    }
    total = 0
    completed = 0
    auto_mode = is_auto_rotation(args.rotation)
    artifacts = expected_artifacts(args.rotation)
    box_input_sha: dict[tuple[str, str], str] = {
        (group, box_path.name): sha256_file(box_path) for group, box_path in work
    }
    box_elapsed: dict[tuple[str, str], float] = {}
    elapsed_lock = threading.Lock()
    batch_solve_start = time.monotonic()

    def solve(item: tuple[str, Path]) -> tuple[str, str, str, str]:
        group, box_path = item
        expected_box_sha = box_input_sha[(group, box_path.name)]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            if args.output_dir:
                output = args.output_dir / group / box_path.stem
                output.mkdir(parents=True)
            command = [str(binary), "plan", "--operbox", str(box_path),
                       "--rotation", args.rotation, "--assert-invariants"]
            if not auto_mode:
                command.extend(["--profile-out", str(output / "profile.json")])
            if args.layout:
                command.extend(["--layout", str(args.layout)])
            if args.output_dir:
                command.extend(["--rotation-out", str(output / "rotation.json")])
                if not auto_mode:
                    command.extend(["--maa-out", str(output / "maa.json")])
            if args.enable_support_combinations:
                command.append("--enable-support-combinations")
            if args.no_fiammetta:
                command.append("--no-fiammetta")
            env = os.environ.copy()
            if args.jobs > 1:
                env.setdefault("RAYON_NUM_THREADS", "2")
            started = time.monotonic()
            stdout = ""
            stderr = ""
            pre_check_ok = True
            try:
                before_sha = sha256_file(box_path)
            except OSError as error:
                pre_check_ok = False
                category = "input"
                reason = f"box input unreadable before solve: {error}"
                stderr = reason + "\n"
            else:
                if before_sha != expected_box_sha:
                    pre_check_ok = False
                    category = "input"
                    reason = (
                        f"box input sha256 changed before solve: "
                        f"expected {expected_box_sha}, got {before_sha}"
                    )
                    stderr = reason + "\n"
                else:
                    try:
                        _verify_batch_inputs_unchanged(
                            args, binary, binary_sha256, resolved_inputs
                        )
                    except (OSError, RuntimeError, ValueError) as error:
                        pre_check_ok = False
                        category = "input"
                        reason = str(error)
                        stderr = reason + "\n"

            if pre_check_ok:
                try:
                    result = subprocess.run(command, cwd=ROOT, capture_output=True,
                                            text=True, encoding="utf-8", errors="replace",
                                            timeout=args.timeout, env=env)
                    stdout, stderr = result.stdout, result.stderr
                    reason = stderr.strip().splitlines()[-1] if stderr.strip() else "failed"
                    if result.returncode == 0:
                        category = "completed"
                    elif "assert-invariants" in stderr:
                        category = "invariant"
                    elif "operbox parse" in reason or "invalid type" in reason:
                        category = "input"
                    else:
                        category = "solver"
                except subprocess.TimeoutExpired as error:
                    category, reason = "timeout", f"timeout after {args.timeout}s"
                    stdout = error.stdout or ""
                    stderr = error.stderr or ""
                    if isinstance(stdout, bytes):
                        stdout = stdout.decode("utf-8", errors="replace")
                    if isinstance(stderr, bytes):
                        stderr = stderr.decode("utf-8", errors="replace")

                try:
                    after_sha = sha256_file(box_path)
                except OSError as error:
                    category = "input"
                    reason = f"box input unreadable after solve: {error}"
                    stderr = (stderr + "\n" + reason + "\n") if stderr else (reason + "\n")
                else:
                    if after_sha != expected_box_sha:
                        category = "input"
                        reason = (
                            f"box input sha256 changed during solve: "
                            f"expected {expected_box_sha}, got {after_sha}"
                        )
                        stderr = (stderr + "\n" + reason + "\n") if stderr else (reason + "\n")
                    else:
                        try:
                            _verify_batch_inputs_unchanged(
                                args, binary, binary_sha256, resolved_inputs
                            )
                        except (OSError, RuntimeError, ValueError) as error:
                            category = "input"
                            reason = str(error)
                            stderr = (stderr + "\n" + reason + "\n") if stderr else (reason + "\n")
            elapsed_seconds = round(time.monotonic() - started, 6)
            with elapsed_lock:
                box_elapsed[(group, box_path.name)] = elapsed_seconds

            if args.output_dir:
                (output / "stdout.log").write_text(stdout, encoding="utf-8")
                (output / "stderr.log").write_text(stderr, encoding="utf-8")
                (output / "command.json").write_text(
                    json.dumps(command, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
                )
                (output / "timing.json").write_text(
                    json.dumps({"elapsed_seconds": elapsed_seconds}, indent=2) + "\n",
                    encoding="utf-8",
                )
                if category == "completed":
                    try:
                        digests = box_digests(output, artifacts, strict=True)
                    except (OSError, UnicodeDecodeError, ValueError) as error:
                        category = "solver"
                        reason = f"invalid artifact: {error}"
                        digests = box_digests(output, artifacts, strict=False)
                else:
                    digests = box_digests(output, artifacts, strict=False)
                (output / "digests.json").write_text(
                    json.dumps(digests, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
                )
            return category, group, box_path.name, reason

    def tracked_solve(item):
        result = solve(item)
        progress.record(result)
        return result

    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as executor:
        for category, group, name, reason in executor.map(tracked_solve, work):
            total += 1
            if category == "completed":
                completed += 1
            else:
                failures[category].append((group, name, reason))

    _verify_batch_inputs_unchanged(args, binary, binary_sha256, resolved_inputs)

    batch_wall_seconds = round(time.monotonic() - batch_solve_start, 6)
    failed = sum(len(items) for items in failures.values())
    print(f"checked={total} completed={completed} failed={failed}")
    for category, items in failures.items():
        print(f"{category}_failures={len(items)}")
        for group, name, reason in items:
            print(f"FAIL {category} {group}/{name}: {reason}")
    if args.output_dir:
        box_manifest = [
            {
                "group": group,
                "box": box_path.stem,
                "filename": box_path.name,
                "path": str(box_path.resolve()),
                "input_sha256": box_input_sha[(group, box_path.name)],
                "elapsed_seconds": box_elapsed.get((group, box_path.name), 0.0),
            }
            for group, box_path in work
        ]
        total_elapsed_seconds = round(sum(item["elapsed_seconds"] for item in box_manifest), 6)
        (args.output_dir / "summary.json").write_text(json.dumps({
            "schema_version": 2,
            "rotation": args.rotation,
            "rotation_mode": "auto" if auto_mode else "timed",
            "box_source": args.box_source,
            "layout": str(args.layout) if args.layout else None,
            "no_fiammetta": args.no_fiammetta,
            "enable_support_combinations": args.enable_support_combinations,
            "binary": str(binary.resolve()),
            "binary_sha256": binary_sha256,
            "source": source_state(),
            "resolved_inputs": resolved_inputs,
            "total": total,
            "checked": total,
            "completed": completed,
            "failed": failed,
            "total_elapsed_seconds": total_elapsed_seconds,
            "batch_wall_seconds": batch_wall_seconds,
            "failures": {category: [
                {"group": group, "box": name, "reason": reason}
                for group, name, reason in items
            ] for category, items in failures.items()},
            "boxes": box_manifest,
        }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    changed = 0
    compare_failed = False
    if args.compare_to:
        progress.update(phase="compare")
        report = compare_runs(
            args.output_dir,
            args.compare_to,
            field_diff=args.field_diff,
            diff_summary_out=args.diff_summary_out,
            allow_cross_binary_embedded=args.allow_cross_binary_embedded,
        )
        changed = int(report["changed"])
        compare_failed = not bool(report["equivalent"])

    result = int(bool(failed) or compare_failed)
    progress.update(state="failed" if result else "completed", phase="finished",
                    exit_code=result, changed=changed)
    return result


if __name__ == "__main__":
    sys.exit(main())
