#!/usr/bin/env python3
"""Reproduce the 30-case post-edit verification benchmark on pinned repositories."""

from __future__ import annotations

import argparse
import json
import math
import re
import select
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BINARY = ROOT / "target" / "release" / "verigraph"
DEFAULT_DB_DIR = Path("/tmp/verigraph_linux_eval_pinned")
DEFAULT_REPOS = Path("/home/shahrina-khan/codegraph-bench/repos")

REPOSITORIES = {
    "requests": {
        "commit": "611c6162cbc4ac2020a2f91c7cfa4f3abf9bbb60",
        "db": "requests.db",
    },
    "django": {
        "commit": "d430084791a61b31cecec132bce3dca19194f7f2",
        "db": "django.db",
    },
    "excalidraw": {
        "commit": "4c37956ba5f04ec342a9d9d5891a38f22c5b7b4e",
        "db": "excalidraw.db",
    },
}

# Each repository contributes two cases from each breakage class and two clean
# controls. Breakages total 24 (6 per class); controls total 6.
CASES = [
    ("requests", "removed", "src/requests/_types.py", "is_prepared"),
    ("requests", "removed", "src/requests/_internal_utils.py", "unicode_is_ascii"),
    ("requests", "renamed", "src/requests/auth.py", "_basic_auth_str", "_basic_auth_str_v2"),
    ("requests", "renamed", "src/requests/utils.py", "get_auth_from_url", "get_auth_from_url_v2"),
    ("requests", "arity", "src/requests/_internal_utils.py", "to_native_string"),
    ("requests", "arity", "src/requests/utils.py", "select_proxy"),
    ("requests", "broken_import", "src/requests/api.py",
     "from .models import Response", "from .models import MissingResponse"),
    ("requests", "broken_import", "src/requests/sessions.py",
     "from ._types import is_prepared as _is_prepared",
     "from ._types import MissingPrepared as _is_prepared"),
    ("requests", "clean_comment", "src/requests/api.py"),
    ("requests", "clean_local", "src/requests/api.py",
     "with sessions.Session() as session:",
     "with sessions.Session() as active_session:",
     "return session.request(method=method, url=url, **kwargs)",
     "return active_session.request(method=method, url=url, **kwargs)"),

    ("django", "removed", "django/utils/translation/__init__.py", "get_language"),
    ("django", "removed", "django/utils/hashable.py", "make_hashable"),
    ("django", "renamed", "django/utils/safestring.py", "mark_safe", "mark_safe_v2"),
    ("django", "renamed", "django/utils/module_loading.py", "import_string", "import_string_v2"),
    ("django", "arity", "django/utils/regex_helper.py", "_lazy_re_compile"),
    ("django", "arity", "django/utils/encoding.py", "force_bytes"),
    ("django", "broken_import", "django/urls/base.py",
     "from .exceptions import NoReverseMatch",
     "from .exceptions import MissingReverseMatch"),
    ("django", "broken_import", "django/utils/encoding.py",
     "from django.utils.functional import Promise",
     "from django.utils.functional import MissingPromise"),
    ("django", "clean_comment", "django/urls/base.py"),
    ("django", "clean_local", "django/urls/base.py", "resolved_url", "resolved_target"),

    ("excalidraw", "removed", "packages/element/src/typeChecks.ts", "isFrameLikeElement"),
    ("excalidraw", "removed", "packages/excalidraw/shortcut.ts", "getShortcutKey"),
    ("excalidraw", "renamed", "packages/element/src/typeChecks.ts", "isTextElement", "isTextElementV2"),
    ("excalidraw", "renamed", "packages/common/src/colors.ts", "isTransparent", "isTransparentV2"),
    ("excalidraw", "arity", "packages/excalidraw/shortcut.ts", "getShortcutKey"),
    ("excalidraw", "arity", "packages/math/src/utils.ts", "clamp"),
    ("excalidraw", "broken_import", "packages/excalidraw/components/Actions.tsx",
     'import { useExcalidrawContainer } from "./App";',
     'import { MissingExcalidrawContainer } from "./App";'),
    ("excalidraw", "broken_import", "packages/excalidraw/components/Actions.tsx",
     'import { getTargetElements } from "../scene";',
     'import { getMissingTargetElements } from "../scene";'),
    ("excalidraw", "clean_comment", "packages/excalidraw/components/Actions.tsx"),
    ("excalidraw", "clean_local", "packages/excalidraw/components/Actions.tsx",
     "isRTL", "isRightToLeft"),
]


def json_rpc(process: subprocess.Popen[str], payload: dict[str, Any], request_id: int | None) -> dict[str, Any] | None:
    assert process.stdin is not None
    process.stdin.write(json.dumps(payload) + "\n")
    process.stdin.flush()
    if request_id is None:
        return None

    assert process.stdout is not None
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        ready, _, _ = select.select([process.stdout], [], [], max(0, deadline - time.monotonic()))
        if not ready:
            break
        line = process.stdout.readline()
        if not line:
            break
        message = json.loads(line)
        if message.get("id") == request_id:
            return message
    stderr = ""
    if process.stderr is not None:
        ready, _, _ = select.select([process.stderr], [], [], 0)
        if ready:
            stderr = process.stderr.readline()
    raise RuntimeError(f"MCP request {request_id} timed out or ended early: {stderr}")


def invoke_verifier(binary: Path, database: Path, worktree: Path, file_path: str) -> dict[str, Any]:
    process = subprocess.Popen(
        [str(binary), "serve", "--db", str(database), "--repo", str(worktree)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    try:
        response = json_rpc(
            process,
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "bench_verify_file", "version": "1.0"},
                },
            },
            1,
        )
        if "error" in response:
            raise RuntimeError(f"MCP initialization failed: {response['error']}")
        json_rpc(
            process,
            {"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}},
            None,
        )
        result = json_rpc(
            process,
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "verigraph_verify_file",
                    "arguments": {"file_path": file_path},
                },
            },
            2,
        )
        if "error" in result:
            raise RuntimeError(f"MCP tool call failed: {result['error']}")
        content = result["result"]["content"]
        report = json.loads(next(block["text"] for block in content if block.get("type") == "text"))
        required = ("status", "diagnostics", "latency_ms", "coverage")
        missing = [key for key in required if key not in report]
        if missing:
            raise RuntimeError(f"verifier returned an incomplete report: {report}")
        coverage = report["coverage"]
        if not isinstance(coverage, dict):
            raise RuntimeError(f"verifier coverage is not an object: {coverage}")
        for key in ("indexed_nodes_checked", "call_sites_checked", "status", "message"):
            if key not in coverage:
                raise RuntimeError(f"verifier coverage missing '{key}': {coverage}")
        return report
    finally:
        if process.stdin:
            process.stdin.close()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.terminate()
            process.wait(timeout=5)
        if process.stderr:
            process.stderr.close()
        if process.stdout:
            process.stdout.close()


def target_span(database: Path, file_path: str, symbol: str) -> tuple[int, int, str]:
    import sqlite3

    with sqlite3.connect(database) as conn:
        rows = conn.execute(
            "SELECT start_line, end_line, id FROM nodes "
            "WHERE file_path = ? AND name = ? AND kind IN ('func','class','interface','type')",
            (file_path, symbol),
        ).fetchall()
    if len(rows) != 1:
        raise RuntimeError(f"Expected one indexed definition for {file_path}::{symbol}, found {rows}")
    return rows[0]


def expected_site(database: Path, file_path: str, symbol: str) -> tuple[str, int] | None:
    import sqlite3

    with sqlite3.connect(database) as conn:
        target = conn.execute(
            "SELECT id FROM nodes WHERE file_path = ? AND name = ? "
            "AND kind IN ('func','class','interface','type')",
            (file_path, symbol),
        ).fetchall()
        if len(target) == 1:
            sites = conn.execute(
                "SELECT n.file_path, cs.call_line FROM edge_call_sites cs "
                "JOIN edges e ON e.src_id=cs.src_id AND e.dst_id=cs.dst_id AND e.kind=cs.kind "
                "JOIN nodes n ON n.id=cs.src_id "
                "WHERE cs.dst_id=? AND cs.kind='calls' AND e.confidence>=0.80 "
                "ORDER BY n.file_path, cs.call_line LIMIT 1",
                (target[0][0],),
            ).fetchone()
            if sites:
                return sites[0], sites[1]
    return None


def import_site(database: Path, file_path: str, statement: str) -> tuple[str, int] | None:
    import sqlite3

    match = imported_symbol(statement)
    if not match:
        return None
    with sqlite3.connect(database) as conn:
        row = conn.execute(
            "SELECT line FROM imports WHERE file_path=? AND symbol_name=? ORDER BY line LIMIT 1",
            (file_path, match.group(1)),
        ).fetchone()
    return (file_path, row[0]) if row else None


def imported_symbol(statement: str) -> re.Match[str] | None:
    return re.search(r"\bimport\s+(?:\{\s*)?([A-Za-z_]\w*)", statement)


def case_id(case: tuple[Any, ...]) -> str:
    repo, operation, _, *args = case
    if operation in ("removed", "renamed", "arity"):
        key = args[0]
    elif operation == "broken_import":
        match = imported_symbol(args[0])
        key = match.group(1) if match else "import"
    elif operation == "clean_comment":
        key = "comment"
    else:
        key = "local"
    return f"{repo}-{operation}-{key}"


def apply_case(worktree: Path, database: Path, case: tuple[Any, ...]) -> tuple[str, tuple[str, int] | None, str]:
    repo, operation, file_path, *args = case
    path = worktree / file_path
    text = path.read_text(encoding="utf-8")
    expected: tuple[str, int] | None = None

    if operation == "removed":
        start, end, _ = target_span(database, file_path, args[0])
        lines = text.splitlines(keepends=True)
        del lines[start - 1 : end]
        path.write_text("".join(lines), encoding="utf-8")
        expected = expected_site(database, file_path, args[0])
    elif operation == "renamed":
        symbol, replacement = args
        start, _, _ = target_span(database, file_path, symbol)
        lines = text.splitlines(keepends=True)
        pattern = re.compile(rf"\b{re.escape(symbol)}\b")
        updated, count = pattern.subn(replacement, lines[start - 1], count=1)
        if count != 1:
            raise RuntimeError(f"Could not rename declaration {symbol} at {file_path}:{start}")
        lines[start - 1] = updated
        path.write_text("".join(lines), encoding="utf-8")
        expected = expected_site(database, file_path, symbol)
    elif operation == "arity":
        symbol = args[0]
        start, _, _ = target_span(database, file_path, symbol)
        lines = text.splitlines(keepends=True)
        line = lines[start - 1]
        open_paren = line.find("(")
        if open_paren < 0:
            raise RuntimeError(f"No one-line parameter list for {file_path}::{symbol}")
        parameter = "verigraph_required: unknown, " if file_path.endswith((".ts", ".tsx")) else "verigraph_required, "
        lines[start - 1] = line[: open_paren + 1] + parameter + line[open_paren + 1 :]
        path.write_text("".join(lines), encoding="utf-8")
        expected = expected_site(database, file_path, symbol)
    elif operation == "broken_import":
        before, after = args
        if text.count(before) != 1:
            raise RuntimeError(f"Expected a single import statement in {file_path}: {before!r}")
        path.write_text(text.replace(before, after, 1), encoding="utf-8")
        expected = import_site(database, file_path, before)
    elif operation == "clean_comment":
        comment = "// seeded verifier control\n" if file_path.endswith((".ts", ".tsx", ".js", ".jsx")) else "# seeded verifier control\n"
        path.write_text(comment + text, encoding="utf-8")
    elif operation == "clean_local":
        if len(args) == 4:
            first_old, first_new, second_old, second_new = args
            if text.count(first_old) != 1 or text.count(second_old) != 1:
                raise RuntimeError(f"Could not locate the local binding in {file_path}")
            text = text.replace(first_old, first_new, 1).replace(second_old, second_new, 1)
        else:
            old, new = args
            count = len(re.findall(rf"\b{re.escape(old)}\b", text))
            if count < 2:
                raise RuntimeError(f"Expected a local binding and use of {old} in {file_path}, found {count}")
            text = re.sub(rf"\b{re.escape(old)}\b", new, text)
        path.write_text(text, encoding="utf-8")
    else:
        raise ValueError(f"Unknown benchmark operation {operation}")
    return operation, expected, file_path


def expected_diagnostic_kind(operation: str) -> str | None:
    return {
        "removed": "removed_callee",
        "renamed": "renamed_export",
        "arity": "arity_mismatch",
        "broken_import": "broken_import",
    }.get(operation)


def run_case(binary: Path, repos_dir: Path, db_dir: Path, case: tuple[Any, ...]) -> dict[str, Any]:
    repo_name = case[0]
    repo_info = REPOSITORIES[repo_name]
    source_repo = repos_dir / repo_name
    database = db_dir / repo_info["db"]
    operation = case[1]
    expected_kind = expected_diagnostic_kind(operation)
    current_case_id = case_id(case)

    with tempfile.TemporaryDirectory(prefix=f"verigraph-{current_case_id}-") as temp_dir:
        worktree = Path(temp_dir) / "checkout"
        subprocess.run(
            ["git", "-C", str(source_repo), "worktree", "add", "--detach", "--quiet",
             str(worktree), repo_info["commit"]],
            check=True,
            capture_output=True,
            text=True,
        )
        try:
            _, expected, file_path = apply_case(worktree, database, case)
            report = invoke_verifier(binary, database, worktree, file_path)
        finally:
            subprocess.run(
                ["git", "-C", str(source_repo), "worktree", "remove", "--force", str(worktree)],
                check=False,
                capture_output=True,
                text=True,
            )

    diagnostics = report["diagnostics"]
    is_breakage = expected_kind is not None
    detected = any(diagnostic.get("kind") == expected_kind for diagnostic in diagnostics) if is_breakage else False
    exact = bool(expected) and any(
        diagnostic.get("file") == expected[0] and diagnostic.get("line") == expected[1]
        for diagnostic in diagnostics
    )
    if is_breakage:
        outcome = "TP" if detected else "FN"
    else:
        outcome = "FP" if report["status"] != "pass" or diagnostics else "TN"
    return {
        "case_id": current_case_id,
        "repo": repo_name,
        "expected_class": expected_kind or "clean",
        "outcome": outcome,
        "exact_site": exact,
        "expected_site": {"file": expected[0], "line": expected[1]} if expected else None,
        "latency_ms": report["latency_ms"],
        "status": report["status"],
        "coverage": report["coverage"],
        "diagnostic_kinds": sorted({d.get("kind", "") for d in diagnostics}),
        "diagnostics": diagnostics,
    }


def percentile95(values: list[float]) -> float:
    return sorted(values)[math.ceil(0.95 * len(values)) - 1] if values else 0


def summarize(results: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    repo_rows = []
    for repo in REPOSITORIES:
        rows = [r for r in results if r["repo"] == repo]
        breaks = [r for r in rows if r["expected_class"] != "clean"]
        clean = [r for r in rows if r["expected_class"] == "clean"]
        tp = sum(r["outcome"] == "TP" for r in breaks)
        fn = sum(r["outcome"] == "FN" for r in breaks)
        fp = sum(r["outcome"] == "FP" for r in clean)
        tn = sum(r["outcome"] == "TN" for r in clean)
        latencies = [r["latency_ms"] for r in rows]
        repo_rows.append({
            "Repo": repo,
            "Cases (Break/Clean)": f"{len(breaks)}/{len(clean)}",
            "TP": tp,
            "FN": fn,
            "FP": fp,
            "TN": tn,
            "Detection Rate (Recall)": f"{tp / len(breaks):.1%}" if breaks else "n/a",
            "FPR": f"{fp / len(clean):.1%}" if clean else "n/a",
            "Exact Call-Site Hit %": f"{sum(r['exact_site'] for r in breaks) / len(breaks):.1%}" if breaks else "n/a",
            "Median Latency (ms)": round(statistics.median(latencies), 2) if latencies else 0,
            "p95 Latency (ms)": round(percentile95(latencies), 2),
        })

    classes = [
        ("removed_callee", "Removed Callee"),
        ("renamed_export", "Renamed Export"),
        ("arity_mismatch", "Arity Mismatch"),
        ("broken_import", "Broken Import"),
    ]
    class_rows = []
    for expected, label in classes:
        rows = [r for r in results if r["expected_class"] == expected]
        class_rows.append({
            "Breakage Class": label,
            "Cases": len(rows),
            "TP": sum(r["outcome"] == "TP" for r in rows),
            "FN": sum(r["outcome"] == "FN" for r in rows),
            "Exact Site Hits": sum(r["exact_site"] for r in rows),
        })
    return repo_rows, class_rows


def print_table(rows: list[dict[str, Any]]) -> None:
    if not rows:
        return
    columns = list(rows[0])
    widths = {column: max(len(column), *(len(str(row[column])) for row in rows)) for column in columns}
    print("| " + " | ".join(column.ljust(widths[column]) for column in columns) + " |")
    print("|-" + "-|-".join("-" * widths[column] for column in columns) + "-|")
    for row in rows:
        print("| " + " | ".join(str(row[column]).ljust(widths[column]) for column in columns) + " |")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=DEFAULT_BINARY)
    parser.add_argument("--repos-dir", type=Path, default=DEFAULT_REPOS)
    parser.add_argument("--db-dir", type=Path, default=DEFAULT_DB_DIR)
    parser.add_argument("--output", type=Path, default=None, help="write all case records as JSON")
    parser.add_argument("--only", action="append", default=[], help="run only the exact case ID")
    args = parser.parse_args()

    if not args.binary.is_file():
        raise SystemExit(f"verigraph binary not found: {args.binary}")
    selected = CASES
    if args.only:
        selected = [case for case in CASES if case_id(case) in args.only]
        missing = set(args.only) - {case_id(case) for case in selected}
        if missing:
            raise SystemExit(f"unknown case IDs: {', '.join(sorted(missing))}")

    results = []
    for number, case in enumerate(selected, 1):
        print(f"[{number}/{len(selected)}] {case_id(case)}", flush=True)
        results.append(run_case(args.binary, args.repos_dir, args.db_dir, case))

    repo_rows, class_rows = summarize(results)
    print("\nPaper summary")
    print_table(repo_rows)
    print("\nBreakage-class summary")
    print_table(class_rows)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print(f"\nWrote case-level results to {args.output}")


if __name__ == "__main__":
    main()
