#!/usr/bin/env python3
"""用同一批网站请求对照本机求解器。详见 --help。"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import csv
from dataclasses import dataclass, field
from http.client import HTTPConnection, HTTPException
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


METHODS = {"http.jobs", "http.solve", "plan.compute"}
CONTRACT = 2
SOLVE_TIMEOUT_MS = 30_000
TOLERANCE = 1e-6
EFFICIENCY = ("trade", "manufacture", "power", "trade_plus_manufacture")
PRODUCTION = ("lmd", "pure_gold", "battle_records", "orundum", "originium_shards", "equivalent_gold")
IDENTITY = ("solver_git_commit", "solver_executable_sha256", "data_fingerprint")
RESULT_FIELDS = (*IDENTITY, *EFFICIENCY, *PRODUCTION, "elapsed_ms", "http_status", "error")
LISTENING = re.compile(rb"http-serve listening on http://127\.0\.0\.1:(\d+)\s")


@dataclass
class Case:
    path: Path
    line: int
    array_item: int = 0
    body: bytes | None = None
    error: str = ""


@dataclass
class Result:
    metrics: dict = field(default_factory=dict)
    elapsed_ms: float | None = None
    http_status: int | None = None
    error: str = ""


def input_records(path):
    # A single JSON document may be pretty-printed. JSONL retains physical line numbers.
    if path.suffix.lower() != ".jsonl":
        source = path.read_text(encoding="utf-8-sig")
        try:
            value = json.loads(source)
        except ValueError:
            pass
        else:
            if isinstance(value, list):
                for index, item in enumerate(value, 1):
                    yield 0, index, item, ""
                if not value:
                    yield 1, 0, None, "input_empty"
            else:
                yield 1 + source[:len(source) - len(source.lstrip())].count("\n"), 0, value, ""
            return
    with path.open("rb") as source:
        has_records = False
        for line, raw in enumerate(source, 1):
            try:
                text = raw.decode("utf-8-sig" if line == 1 else "utf-8")
            except UnicodeError:
                has_records = True
                yield line, 0, None, "input_invalid_utf8"
                continue
            if text.strip():
                has_records = True
                try:
                    value = json.loads(text)
                except ValueError:
                    yield line, 0, None, "input_invalid_json"
                else:
                    yield line, 0, value, ""
        if not has_records:
            yield 1, 0, None, "input_empty"


def solve_body(record):
    if not isinstance(record, dict):
        raise ValueError
    if "method" in record:
        method = record["method"]
        if not isinstance(method, str):
            raise ValueError
        if method not in METHODS:
            return None
        record = record.get("params")
    if not isinstance(record, dict):
        raise ValueError
    if "request" in record and "layout" not in record:
        record = record["request"]
    if not isinstance(record, dict) or not isinstance(record.get("layout"), dict):
        raise ValueError
    if not isinstance(record.get("operbox"), list):
        raise ValueError
    options = record.get("options", {})
    if not isinstance(options, dict):
        raise ValueError
    payload = {
        "contract_version": CONTRACT,
        "layout": record["layout"],
        "operbox": record["operbox"],
        "options": {**options, "assert_invariants": True},
    }
    if "labels" in record:
        payload["labels"] = record["labels"]
    return json.dumps(payload, ensure_ascii=True, separators=(",", ":"), allow_nan=False).encode()


def load_cases(paths, limit):
    cases = []
    counts = Counter()
    for path in paths:
        counts["files"] += 1
        try:
            for line, item, value, error in input_records(path):
                body = None
                if not error:
                    try:
                        body = solve_body(value)
                    except (ValueError, RecursionError):
                        error = "input_invalid_payload"
                    else:
                        if body is None:
                            counts["non_solve"] += 1
                            continue
                counts["invalid" if error else "eligible"] += 1
                cases.append(Case(path, line, item, body, error))
                if body is not None and counts["eligible"] == limit:
                    counts["limit_reached"] = 1
                    return cases, counts
        except (OSError, UnicodeError, RecursionError):
            counts["invalid"] += 1
            cases.append(Case(path, 0, error="input_unreadable"))
    return cases, counts


def request(port, path, body=None, timeout=2):
    conn = HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {"Content-Type": "application/json"} if body is not None else {}
        conn.request("POST" if body is not None else "GET", path, body, headers)
        response = conn.getresponse()
        raw = response.read()
        try:
            value = json.loads(raw)
        except (ValueError, UnicodeError, RecursionError):
            value = None
        return response.status, value
    finally:
        conn.close()


def capabilities(port):
    status, caps = request(port, "/v1/capabilities")
    if status != 200 or not isinstance(caps, dict):
        raise ValueError("capabilities_response")
    features = caps.get("features")
    if (caps.get("http_api_version") != "v1" or caps.get("contract_version") != CONTRACT
            or not isinstance(features, list) or "solve" not in features):
        raise ValueError("capabilities_incompatible")
    for key in IDENTITY:
        pattern = r"[0-9a-fA-F]{7,64}" if key == "solver_git_commit" else r"[0-9a-fA-F]{64}"
        value = caps.get(key)
        if not isinstance(value, str) or re.fullmatch(pattern, value) is None:
            raise ValueError(f"capabilities_invalid_{key}")
    return {key: caps[key] for key in IDENTITY}


def startup_error(log, returncode):
    try:
        with log.open("rb") as reader:
            reader.seek(max(0, log.stat().st_size - 16_384))
            tail = reader.read(16_384).lower()
    except OSError:
        tail = b""
    if re.search(rb"unknown command [\"']http-serve[\"']", tail):
        return "unsupported_http_serve"
    if b"unknown http-serve flag " in tail:
        return "unsupported_http_flag"
    if b"missing required catalog " in tail:
        return "missing_data_catalog"
    if b"error: data directory " in tail:
        return "invalid_data_dir"
    return f"server_exit_{returncode}"


@contextmanager
def serve(binary, data, jobs):
    # The kernel chooses the port. Read the address emitted by this process after bind.
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(("INFRA_", "ARKNIGHTS_INFRA_", "SOLVER_"))}
    with tempfile.TemporaryDirectory(prefix="solver-compare-") as temporary:
        directory = Path(temporary)
        log = directory / "server.log"
        args = [str(binary), "http-serve", "--bind", "127.0.0.1:0", "--data-dir", str(data),
                "--job-spool-dir", str(directory / "spool"), "--slow-concurrency", str(jobs),
                "--slow-threads", str(jobs), "--solve-timeout-ms", str(SOLVE_TIMEOUT_MS)]
        with log.open("wb") as output:
            proc = subprocess.Popen(args, cwd=directory, env=env, stdin=subprocess.DEVNULL,
                                    stdout=output, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 30
            with log.open("rb") as reader:
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        raise RuntimeError(startup_error(log, proc.returncode))
                    offset = reader.tell()
                    line = reader.readline()
                    match = LISTENING.search(line)
                    if match:
                        port = int(match[1])
                        yield port, capabilities(port)
                        return
                    if not line.endswith(b"\n"):
                        reader.seek(offset)
                        time.sleep(0.05)
            raise RuntimeError("server_start_timeout")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def number(value):
    if type(value) not in (int, float) or not math.isfinite(value):
        raise ValueError
    return value


def solve(port, case):
    if case.error:
        return Result(error=case.error)
    started = time.monotonic()
    result = Result()
    try:
        result.http_status, value = request(port, "/v1/solve", case.body, SOLVE_TIMEOUT_MS / 1000 + 10)
        error = value.get("error") if isinstance(value, dict) else None
        top_code = value.get("code") if isinstance(value, dict) else None
        nested_code = error.get("code") if isinstance(error, dict) else None
        code = next((item for item in (top_code, nested_code)
                     if isinstance(item, str) and re.fullmatch(r"[A-Z][A-Z0-9_]{0,79}", item)), None)
        if code is not None:
            result.error = code
        elif result.http_status != 200:
            result.error = f"http_{result.http_status}"
        elif error is not None:
            result.error = "invalid_error_response"
        elif value["contract_version"] != CONTRACT:
            result.error = "invalid_response_contract"
        else:
            daily = value["schedule"]["daily"]
            metrics = {key: number(daily[key]) for key in EFFICIENCY[:3]}
            metrics["trade_plus_manufacture"] = number(metrics["trade"] + metrics["manufacture"])
            production = daily["production"]
            metrics.update({key: number(production[key]) for key in PRODUCTION[:-1]})
            if production.get("equivalent_gold") is not None:
                metrics["equivalent_gold"] = number(production["equivalent_gold"])
            result.metrics = metrics
    except TimeoutError:
        result.error = "client_timeout"
    except (OSError, HTTPException):
        result.error = "transport_error"
    except (KeyError, TypeError, ValueError, OverflowError, AttributeError):
        result.error = "invalid_solve_response"
    result.elapsed_ms = round((time.monotonic() - started) * 1000, 2)
    return result


def run_solver(name, binary, data, jobs, cases):
    results = []
    identity = {}
    try:
        with ThreadPoolExecutor(max_workers=jobs) as pool, serve(binary, data, jobs) as (port, identity):
            for case_index, result in enumerate(pool.map(lambda case: solve(port, case), cases), 1):
                results.append(result)
                if case_index % 100 == 0 or case_index == len(cases):
                    print(f"[{name}] {case_index}/{len(cases)}", file=sys.stderr, flush=True)
        return identity, results
    except (RuntimeError, ValueError) as error:
        failure = str(error)
    except (OSError, HTTPException) as error:
        failure = f"server_unavailable_{type(error).__name__}"
    hint = ""
    if failure.startswith("server_exit_"):
        hint = "。可在本机单独运行该版本的 http-serve，检查可执行文件和 DATA 路径。"
    print(f"[{name}] {failure}{hint}", file=sys.stderr, flush=True)
    results.extend(Result(error=case.error or failure) for case in cases[len(results):])
    return identity, results


def comparison_row(case, baseline, candidate, base_identity, identity, before, after):
    row = {"case_path": str(case.path), "line": case.line or None, "array_item": case.array_item or None,
           "baseline": baseline, "candidate": candidate}
    for prefix, build_identity, result in (("baseline", base_identity, before), ("candidate", identity, after)):
        values = dict(build_identity, **result.metrics, elapsed_ms=result.elapsed_ms,
                      http_status=result.http_status, error=result.error)
        row.update({f"{prefix}_{key}": value for key, value in values.items()})
    if before.error or after.error:
        row["comparison"] = "input_error" if case.error else "failed"
    else:
        for key in (*EFFICIENCY, *PRODUCTION):
            if key in before.metrics and key in after.metrics:
                row[f"delta_{key}"] = after.metrics[key] - before.metrics[key]
        delta = row["delta_trade_plus_manufacture"]
        if delta > TOLERANCE:
            row["comparison"] = "improved"
        elif delta < -TOLERANCE:
            row["comparison"] = "regressed"
        else:
            row["comparison"] = "unchanged"
    return row


def positive(value):
    parsed = int(value)
    if parsed < 1:
        raise argparse.ArgumentTypeError("必须为正整数")
    return parsed


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""示例
  python scripts/compare_solver_efficiency.py --input ./saved-requests --solver old ./old/infra-cli.exe ./old/data --solver new ./new/infra-cli.exe ./new/data --output ./comparison.csv --limit 1000 --jobs 2

目录递归读取 serve-request.jsonl。也可直接给 JSON 或 JSONL 文件。
每个版本启动一次，逐份重放同一请求，统一使用契约 2 并启用不变量检查。
求解器须支持当前 http-serve 的 v1 HTTP 协议和契约 2。
CSV 使用 UTF-8 BOM，每个请求对每个候选版本一行。首个版本为基准。
差值为候选减基准。
贸易与制造效率之和的绝对差不超过 1e-6 记为持平。效率差只反映输出，
不证明机制正确或已找到最优解。失败样本不参与效率比较。
退出码 0 表示入选请求全部完成，仍可能有回退。1 表示有失败或无可比较输入，2 表示命令或文件错误。
""",
    )
    parser.add_argument("--input", required=True, type=Path, help="网站请求文件或目录")
    parser.add_argument("--solver", required=True, action="append", nargs=3, metavar=("NAME", "BIN", "DATA"),
                        help="版本名、本机可执行文件、对应数据目录，至少指定两次")
    parser.add_argument("--output", required=True, type=Path, help="新建 CSV 路径，须尚不存在")
    parser.add_argument("--limit", type=positive, help="重放前 N 份有效请求，默认全量")
    parser.add_argument("--jobs", type=positive, default=1, help="每个版本的并发请求数，默认 1")
    args = parser.parse_args()
    if len(args.solver) < 2 or len({item[0] for item in args.solver}) != len(args.solver):
        parser.error("至少指定两个求解器，且版本名不能重复")
    try:
        source = args.input.resolve(strict=True)
        output = args.output.absolute()
        if output.exists() or output.is_symlink():
            parser.error("输出文件已存在")
        solvers = [(name, Path(binary).resolve(strict=True), Path(data).resolve(strict=True))
                   for name, binary, data in args.solver]
        if any(not binary.is_file() or not data.is_dir() for _, binary, data in solvers):
            parser.error("BIN 必须是文件，DATA 必须是目录")
        if source.is_dir():
            paths = sorted(path for path in source.rglob("serve-request.jsonl") if path.is_file())
            if output.name == "serve-request.jsonl" and output.resolve().is_relative_to(source):
                parser.error("输出文件名不能与请求目录中的输入文件匹配规则冲突")
        elif source.is_file():
            paths = [source]
        else:
            parser.error("输入必须是文件或目录")
        cases, counts = load_cases(paths, args.limit)
        eligible = counts["eligible"]
        limit_note = "，已达入选上限并停止读取" if counts["limit_reached"] else ""
        print(f"已检查 {counts['files']}/{len(paths)} 个输入文件，入选请求 {eligible}，"
              f"非求解跳过 {counts['non_solve']}，输入错误 {counts['invalid']}{limit_note}", flush=True)

        fields = ["case_path", "line", "array_item", "baseline", "candidate", "comparison"]
        fields.extend(f"{prefix}_{key}" for prefix in ("baseline", "candidate") for key in RESULT_FIELDS)
        fields.extend(f"delta_{key}" for key in (*EFFICIENCY, *PRODUCTION))
        incomplete = not eligible or bool(counts["invalid"])
        with output.open("x", encoding="utf-8-sig", newline="") as report:
            writer = csv.DictWriter(report, fields)
            writer.writeheader()
            report.flush()
            if not cases:
                return 1
            fallback = ({}, [Result(error=case.error) for case in cases]) if not eligible else None
            baseline, *candidates = solvers
            base_identity, base_results = run_solver(*baseline, args.jobs, cases) if eligible else fallback
            for candidate in candidates:
                identity, results = run_solver(*candidate, args.jobs, cases) if eligible else fallback
                summary = Counter()
                for case, before, after in zip(cases, base_results, results):
                    row = comparison_row(case, baseline[0], candidate[0], base_identity, identity, before, after)
                    writer.writerow({key: round(value, 9) if isinstance(value, float) else value
                                     for key, value in row.items()})
                    summary[row["comparison"]] += 1
                    summary["baseline_failed"] += bool(before.error and not case.error)
                    summary["candidate_failed"] += bool(after.error and not case.error)
                report.flush()
                comparable = summary["improved"] + summary["unchanged"] + summary["regressed"]
                print(f"[{candidate[0]} vs {baseline[0]}] 可比 {comparable}，提高 {summary['improved']}，"
                      f"持平 {summary['unchanged']}，下降 {summary['regressed']}，失败 {summary['failed']}"
                      f"（基准 {summary['baseline_failed']}，候选 {summary['candidate_failed']}），"
                      f"输入错误 {summary['input_error']}", flush=True)
                incomplete |= bool(summary["failed"])
    except (OSError, RuntimeError, ValueError) as error:
        parser.error(str(error))
    return int(incomplete)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("已中断，CSV 可能只包含部分结果。", file=sys.stderr)
        sys.exit(130)
