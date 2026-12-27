#!/usr/bin/env python3
"""
Verigraph B1 Benchmark Runner
==============================
Indexes each subject repo at its pinned commit, exports edges, scores against
the PipesHub truth, and prints a full results table matching the paper format.

Usage:
    python3 results/run_benchmark.py [OPTIONS]

Options:
    --binary PATH       Path to verigraph binary  [default: target/release/verigraph]
    --repos-dir DIR     Root dir containing subject repo checkouts  [default: /home/abdullah/D_Drive]
    --truth-dir DIR     Root dir containing truth/REPO/edges.jsonl  [default: ../codegraph-bench-src/bench/truth]
    --out-dir DIR       Output directory for DBs, JSONLs, reports    [default: results/bench_run_<timestamp>]
    --repos LIST        Comma-separated repos to run  [default: requests,django,excalidraw,redis]
    --skip-index        Re-use existing DBs (don't re-index)
    --no-pin            Skip git checkout to pinned commit (use current HEAD)
    --csv               Also write results/bench_summary.csv
    --help

Pinned commits (from codegraph-bench-src/pins.toml):
    requests   611c6162cbc4ac2020a2f91c7cfa4f3abf9bbb60
    django     d430084791a61b31cecec132bce3dca19194f7f2
    excalidraw 4c37956ba5f04ec342a9d9d5891a38f22c5b7b4e
    redis      (use current HEAD — no pin in bench truth)
"""

import argparse
import collections
import csv
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------

SCRIPT_DIR = Path(__file__).resolve().parent
VERIGRAPH_ROOT = SCRIPT_DIR.parent

PINNED_COMMITS = {
    "requests":   "611c6162cbc4ac2020a2f91c7cfa4f3abf9bbb60",
    "django":     "d430084791a61b31cecec132bce3dca19194f7f2",
    "excalidraw": "4c37956ba5f04ec342a9d9d5891a38f22c5b7b4e",
    # redis: no pin — use HEAD; include if truth file exists
}

SUPPORTED_REPOS = ["requests", "django", "excalidraw", "redis"]

# B1 relation mapping: verigraph edge kinds → truth rel names
REL_MAP = {
    "calls":         "CALLS",
    "imports":       "IMPORTS_FROM",
    "symbol_import": "IMPORTS",
    "inherits":      "INHERITS",
}

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

def run(cmd, cwd=None, capture=False, check=True):
    """Run a command, optionally capturing output."""
    result = subprocess.run(
        cmd, cwd=cwd, capture_output=capture, text=True, check=False
    )
    if check and result.returncode != 0:
        print(f"  ERROR: {' '.join(str(c) for c in cmd)}", file=sys.stderr)
        if result.stderr:
            print(result.stderr[-2000:], file=sys.stderr)
        sys.exit(1)
    return result


def git_checkout(repo_path: Path, commit: str) -> str:
    """Checkout a commit in detached HEAD state. Returns the previous HEAD."""
    r = run(["git", "rev-parse", "HEAD"], cwd=repo_path, capture=True)
    prev = r.stdout.strip()
    run(["git", "checkout", commit, "--"], cwd=repo_path)
    return prev


def git_restore(repo_path: Path, prev_head: str):
    """Restore repo to a previous HEAD (best-effort)."""
    run(["git", "checkout", prev_head, "--"], cwd=repo_path, check=False)


def format_seconds(s: float) -> str:
    if s < 60:
        return f"{s:.2f}s"
    return f"{int(s//60)}m{s%60:.0f}s"


def parse_index_log(stderr: str) -> dict:
    """Extract timing and resolution stats from verigraph stderr."""
    stats = {
        "indexed": 0, "skipped": 0, "removed": 0,
        "parse_s": 0.0, "flush_s": 0.0, "index_s": 0.0,
        "resolve_s": 0.0, "wall_s": 0.0,
        "resolved_calls": 0, "resolved_imports": 0, "resolved_inherits": 0,
        "dropped": 0, "external_skipped": 0, "builtins": 0,
        "ambiguous": 0, "unknown_receiver": 0,
        "peak_rss_mib": 0.0,
    }
    for line in stderr.splitlines():
        if "parse" in line and "flush" in line and "total" in line:
            # [verigraph-index] parse 0.78s (Rayon pool: 12 threads...) | flush 0.91s | total 1.69s
            import re
            m = re.search(r"parse (\S+)s.*flush (\S+)s.*total (\S+)s", line)
            if m:
                stats["parse_s"] = float(m.group(1))
                stats["flush_s"] = float(m.group(2))
                stats["index_s"] = float(m.group(3))
        if "resolved edges in" in line:
            import re
            m = re.search(r"resolved edges in (\S+)s", line)
            if m:
                stats["resolve_s"] = float(m.group(1))
        if line.startswith("Done! Indexed:"):
            import re
            m = re.search(r"Indexed: (\d+).*Skipped: (\d+).*Removed: (\d+)", line)
            if m:
                stats["indexed"] = int(m.group(1))
                stats["skipped"] = int(m.group(2))
                stats["removed"] = int(m.group(3))
        if line.startswith("Resolved calls:"):
            import re
            # Resolved calls: 62080 | Resolved imports: 8770 | Resolved inherits: 5917 |
            # Dropped: 123646 | External/builtin skipped: 30549 (builtins: 22028, ambiguous: 0, unknown receiver: X)
            m = re.search(r"Resolved calls: (\d+).*Resolved imports: (\d+).*Resolved inherits: (\d+).*Dropped: (\d+).*External/builtin skipped: (\d+).*builtins: (\d+), ambiguous: (\d+), unknown receiver: (\d+)", line)
            if m:
                stats["resolved_calls"]    = int(m.group(1))
                stats["resolved_imports"]  = int(m.group(2))
                stats["resolved_inherits"] = int(m.group(3))
                stats["dropped"]           = int(m.group(4))
                stats["external_skipped"]  = int(m.group(5))
                stats["builtins"]          = int(m.group(6))
                stats["ambiguous"]         = int(m.group(7))
                stats["unknown_receiver"]  = int(m.group(8))
        if "Maximum resident set size" in line:
            import re
            m = re.search(r"Maximum resident set size.*?(\d+)", line)
            if m:
                stats["peak_rss_mib"] = int(m.group(1)) / 1024
    stats["wall_s"] = stats["index_s"] + stats["resolve_s"]
    return stats


def get_db_size_mib(db_path: Path) -> float:
    total = sum(
        p.stat().st_size for p in db_path.parent.glob(db_path.name + "*")
        if p.exists()
    )
    return total / (1024 * 1024)


def to_b1_jsonl(db_path: Path, out_path: Path):
    """Convert verigraph SQLite edges to PipesHub B1 JSONL format."""
    conn = sqlite3.connect(db_path)
    conn.row_factory = sqlite3.Row

    def fmt(node_id, kind, file_path):
        if kind == "file":
            return file_path
        sym = node_id.split("::", 1)[1] if "::" in node_id else node_id
        if kind == "func":
            b1_kind = "method" if "." in sym else "function"
        elif kind in ("class", "interface", "type"):
            b1_kind = "class"
        elif kind == "field":
            b1_kind = "field"
        else:
            b1_kind = kind
        return f"{file_path}::{b1_kind}:{sym}"

    rows = conn.execute("""
        SELECT e.kind AS rel, e.confidence,
               s.id AS src_id, s.kind AS src_kind, s.file_path AS src_path,
               d.id AS dst_id, d.kind AS dst_kind, d.file_path AS dst_path
        FROM edges e
        JOIN nodes s ON s.id = e.src_id
        JOIN nodes d ON d.id = e.dst_id
        WHERE e.is_semantic = 1
    """).fetchall()

    out_path.parent.mkdir(parents=True, exist_ok=True)
    count = 0
    with open(out_path, "w") as f:
        for r in rows:
            rel = REL_MAP.get(r["rel"].lower())
            if not rel:
                continue
            f.write(json.dumps({
                "rel": rel,
                "from": fmt(r["src_id"], r["src_kind"], r["src_path"]),
                "to":   fmt(r["dst_id"], r["dst_kind"], r["dst_path"]),
                "confidence": r["confidence"],
            }) + "\n")
            count += 1
    conn.close()
    return count


def _is_test_endpoint(ep: str) -> bool:
    """Match the same filter as the reference score_b1.py scorer."""
    return ep.startswith("tests/") or "/tests/" in ep


def score_b1(pred_path: Path, truth_path: Path) -> dict:
    """
    Score predictions against truth using the same logic as results/score_b1.py:
    - Filter both sides: drop any edge where from or to starts with tests/.
    - Match key is (rel, from, to).
    - Confidence breakdown tracks per-tier TP/FP on the filtered set.
    """
    ALL_RELS = ["CALLS", "IMPORTS", "IMPORTS_FROM", "INHERITS", "IMPLEMENTS"]

    def load(path, track_conf=False):
        by_rel = collections.defaultdict(set)
        conf_map = {}  # (rel, from, to) -> confidence
        for line in path.read_text().splitlines():
            if not line.strip():
                continue
            r = json.loads(line)
            frm, to = r["from"], r["to"]
            if _is_test_endpoint(frm) or _is_test_endpoint(to):
                continue
            key = (r["rel"], frm, to)
            by_rel[r["rel"]].add(key)
            if track_conf:
                conf_map[key] = round(float(r.get("confidence", 0.95)), 2)
        return by_rel, conf_map

    truth_by_rel, _  = load(truth_path)
    pred_by_rel, conf_map = load(pred_path, track_conf=True)

    truth_all = set().union(*truth_by_rel.values())
    pred_all  = set().union(*pred_by_rel.values())

    # Confidence breakdown over filtered predictions
    conf_buckets = collections.defaultdict(lambda: {"tp": 0, "fp": 0})
    for key, conf in conf_map.items():
        if key in truth_all:
            conf_buckets[conf]["tp"] += 1
        else:
            conf_buckets[conf]["fp"] += 1

    def metrics(pred, truth):
        tp = len(pred & truth)
        fp = len(pred - truth)
        fn = len(truth - pred)
        prec = tp / (tp + fp) if (tp + fp) > 0 else 0.0
        rec  = tp / (tp + fn) if (tp + fn) > 0 else 0.0
        f1   = 2 * prec * rec / (prec + rec) if (prec + rec) > 0 else 0.0
        return {"tp": tp, "fp": fp, "fn": fn, "prec": prec, "rec": rec, "f1": f1}

    by_rel = {}
    for rel in ALL_RELS:
        t = truth_by_rel.get(rel, set())
        p = pred_by_rel.get(rel, set())
        if t or p:
            by_rel[rel] = metrics(p, t)

    # Sample FPs and FNs for CALLS (useful for debugging)
    calls_p = pred_by_rel.get("CALLS", set())
    calls_t = truth_by_rel.get("CALLS", set())
    sample_fp = [f"{frm} -> {to}" for _, frm, to in list(calls_p - calls_t)[:5]]
    sample_fn = [f"{frm} -> {to}" for _, frm, to in list(calls_t - calls_p)[:5]]

    # Overall across all rels
    total_tp = sum(m["tp"] for m in by_rel.values())
    total_fp = sum(m["fp"] for m in by_rel.values())
    total_fn = sum(m["fn"] for m in by_rel.values())
    total_p  = total_tp / (total_tp + total_fp) if (total_tp + total_fp) > 0 else 0.0
    total_r  = total_tp / (total_tp + total_fn) if (total_tp + total_fn) > 0 else 0.0
    total_f1 = 2 * total_p * total_r / (total_p + total_r) if (total_p + total_r) > 0 else 0.0

    return {
        "by_rel": by_rel,
        "overall": {"tp": total_tp, "fp": total_fp, "fn": total_fn,
                    "prec": total_p, "rec": total_r, "f1": total_f1},
        "confidence_breakdown": dict(conf_buckets),
        "truth_total": len(truth_all),
        "pred_total":  len(pred_all),
        "sample_fp_calls": sample_fp,
        "sample_fn_calls": sample_fn,
    }


def confidence_breakdown_str(breakdown: dict) -> str:
    """Format confidence breakdown as a compact string for the report."""
    tiers = {1.0: "1.00", 0.95: "0.95", 0.80: "0.80", 0.50: "0.50"}
    parts = []
    for conf in sorted(tiers, reverse=True):
        b = breakdown.get(conf, {})
        tp = b.get("tp", 0)
        fp = b.get("fp", 0)
        total = tp + fp
        if total > 0:
            prec = tp / total * 100
            parts.append(f"{tiers[conf]}: {total} ({prec:.0f}%P)")
    return " | ".join(parts)


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

def parse_args():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--binary", default=str(VERIGRAPH_ROOT / "target/release/verigraph"))
    p.add_argument("--repos-dir", default="/home/abdullah/D_Drive")
    p.add_argument("--truth-dir", default=str(VERIGRAPH_ROOT.parent / "codegraph-bench-src/bench/truth"))
    p.add_argument("--out-dir", default=None)
    p.add_argument("--repos", default="requests,django,excalidraw")
    p.add_argument("--skip-index", action="store_true")
    p.add_argument("--no-pin", action="store_true")
    p.add_argument("--csv", action="store_true")
    return p.parse_args()


def run_repo(
    repo_name: str,
    binary: Path,
    repo_path: Path,
    truth_path: Path,
    out_dir: Path,
    skip_index: bool,
    no_pin: bool,
) -> dict:
    db_path   = out_dir / f"{repo_name}.db"
    jsonl_path = out_dir / f"{repo_name}.jsonl"

    result = {
        "repo": repo_name,
        "commit": "unknown",
        "pinned": not no_pin and repo_name in PINNED_COMMITS,
    }

    # ── 1. Checkout pinned commit ──────────────────────────────────────────
    prev_head = None
    if not no_pin and repo_name in PINNED_COMMITS:
        pin = PINNED_COMMITS[repo_name]
        print(f"  Checking out {pin[:12]}...")
        prev_head = git_checkout(repo_path, pin)
        result["commit"] = pin[:12]
    else:
        r = run(["git", "rev-parse", "HEAD"], cwd=repo_path, capture=True)
        result["commit"] = r.stdout.strip()[:12]

    try:
        # ── 2. Index ──────────────────────────────────────────────────────
        if skip_index and db_path.exists():
            print(f"  Skipping index (--skip-index), reusing {db_path.name}")
            index_stats = {}
            result["index_stats"] = index_stats
        else:
            if db_path.exists():
                db_path.unlink()

            print(f"  Indexing {repo_name}...")
            wall_start = time.monotonic()
            proc = run(
                [str(binary), "index", str(repo_path), "--db", str(db_path)],
                capture=True, check=True,
            )
            wall_elapsed = time.monotonic() - wall_start

            combined = proc.stdout + "\n" + proc.stderr
            index_stats = parse_index_log(combined)
            index_stats["wall_s"] = wall_elapsed
            result["index_stats"] = index_stats

            db_size = get_db_size_mib(db_path)
            result["db_size_mib"] = db_size

            print(
                f"  Indexed {index_stats['indexed']} files in "
                f"{format_seconds(index_stats['index_s'])} "
                f"| resolved {format_seconds(index_stats['resolve_s'])} "
                f"| DB {db_size:.1f} MiB"
            )
            print(
                f"  Calls resolved: {index_stats['resolved_calls']:,} "
                f"| dropped: {index_stats['dropped']:,} "
                f"| unknown_receiver: {index_stats['unknown_receiver']:,}"
            )

        # ── 3. Export to JSONL ─────────────────────────────────────────────
        print(f"  Exporting edges...")
        edge_count = to_b1_jsonl(db_path, jsonl_path)
        result["edge_count"] = edge_count
        print(f"  Exported {edge_count:,} semantic edges")

        # ── 4. Score ──────────────────────────────────────────────────────
        if truth_path.exists():
            print(f"  Scoring against {truth_path.name}...")
            scores = score_b1(jsonl_path, truth_path)
            result["scores"] = scores
            o = scores["overall"]
            print(
                f"  OVERALL  P={o['prec']*100:.1f}%  R={o['rec']*100:.1f}%  "
                f"F1={o['f1']*100:.1f}%  "
                f"TP={o['tp']:,}  FP={o['fp']:,}  FN={o['fn']:,}"
            )
            if scores.get("sample_fp_calls"):
                print(f"  Sample CALLS FP: {scores['sample_fp_calls'][0]}")
            if scores.get("sample_fn_calls"):
                print(f"  Sample CALLS FN: {scores['sample_fn_calls'][0]}")
        else:
            print(f"  No truth file at {truth_path} — skipping scoring")
            result["scores"] = None

        # ── 5. Save per-repo JSON ──────────────────────────────────────────
        report_path = out_dir / f"{repo_name}_report.json"
        report_path.write_text(json.dumps(result, indent=2, default=str))

    finally:
        if prev_head:
            print(f"  Restoring {repo_name} to {prev_head[:12]}...")
            git_restore(repo_path, prev_head)

    return result


def print_summary_table(results: list[dict]):
    """Print the full table matching the paper format."""
    SEP = "─"
    WIDE = 160

    print()
    print("=" * WIDE)
    print("  VERIGRAPH B1 BENCHMARK RESULTS")
    print(f"  Generated: {datetime.now(timezone.utc).strftime('%Y-%m-%d %H:%M UTC')}")
    print("=" * WIDE)

    # ── Indexing & Resolution table ────────────────────────────────────────
    print()
    print("  INDEXING & RESOLUTION")
    print(f"  {'Repo':<14} {'Commit':<13} {'Indexed/Skip':<14} {'Parse/Flush/Index':<20} {'Resolve':<10} {'DB MiB':<10} {'Calls Res.':<12} {'Dropped (rate)':<18} {'Ext.Skip (bi)':<18} {'Imp/Inh'}")
    print("  " + SEP * (WIDE - 2))

    for r in results:
        s = r.get("index_stats", {})
        sc = r.get("scores")
        if not s:
            continue
        indexed  = s.get("indexed", 0)
        skipped  = s.get("skipped", 0)
        parse_s  = s.get("parse_s", 0)
        flush_s  = s.get("flush_s", 0)
        index_s  = s.get("index_s", 0)
        res_s    = s.get("resolve_s", 0)
        db_mib   = r.get("db_size_mib", 0)
        rc       = s.get("resolved_calls", 0)
        dropped  = s.get("dropped", 0)
        ext_skip = s.get("external_skipped", 0)
        builtins = s.get("builtins", 0)
        ambig    = s.get("ambiguous", 0)
        unk_recv = s.get("unknown_receiver", 0)
        rim      = s.get("resolved_imports", 0)
        rih      = s.get("resolved_inherits", 0)
        total_attempted = rc + dropped
        drop_rate = dropped / total_attempted * 100 if total_attempted > 0 else 0

        timing = f"{parse_s:.2f}/{flush_s:.2f}/{index_s:.2f}s"
        idx_sk = f"{indexed}/{skipped}"
        dropped_str = f"{dropped:,} ({drop_rate:.1f}%)"
        ext_str = f"{ext_skip:,} ({builtins:,}bi)"

        print(
            f"  {r['repo']:<14} {r['commit']:<13} {idx_sk:<14} {timing:<20} "
            f"{res_s:.2f}s     {db_mib:<10.1f} {rc:<12,} {dropped_str:<18} {ext_str:<18} {rim:,}/{rih:,}"
        )

    # ── B1 Scores table ───────────────────────────────────────────────────
    print()
    print("  B1 EDGE RECALL SCORES  (Precision / Recall / F1)")
    hdr = f"  {'Repo':<14} {'Overall F1':>11} {'P':>7} {'R':>7} {'TP':>7} {'FP':>7} {'FN':>7}"
    for rel in ["CALLS", "IMPORTS", "IMPORTS_FROM", "INHERITS"]:
        hdr += f"  {rel:<14}"
    print(hdr)
    print("  " + SEP * (WIDE - 2))

    for r in results:
        sc = r.get("scores")
        if not sc:
            print(f"  {r['repo']:<14} {'no truth':>11}")
            continue
        o = sc["overall"]
        row = (
            f"  {r['repo']:<14} "
            f"{o['f1']*100:>10.1f}% "
            f"{o['prec']*100:>6.1f}% "
            f"{o['rec']*100:>6.1f}% "
            f"{o['tp']:>7,} "
            f"{o['fp']:>7,} "
            f"{o['fn']:>7,}"
        )
        for rel in ["CALLS", "IMPORTS", "IMPORTS_FROM", "INHERITS"]:
            m = sc["by_rel"].get(rel, {})
            if m:
                row += f"  {m['f1']*100:4.1f}% {m['prec']*100:4.1f}%P {m['rec']*100:4.1f}%R"
            else:
                row += f"  {'N/A':<14}"
        print(row)

    # ── Confidence breakdown ───────────────────────────────────────────────
    print()
    print("  CONFIDENCE TIER BREAKDOWN  (edges at each tier / precision at that tier)")
    print(f"  {'Repo':<14} {'1.00 (SCIP)':<22} {'0.95 (exact/typed)':<22} {'0.80 (pkg)':<22} {'0.50 (global)':<22}")
    print("  " + SEP * (WIDE - 2))

    for r in results:
        sc = r.get("scores")
        if not sc:
            continue
        bd = sc.get("confidence_breakdown", {})
        row = f"  {r['repo']:<14}"
        for conf in [1.0, 0.95, 0.80, 0.50]:
            b = bd.get(conf, {})
            tp, fp = b.get("tp", 0), b.get("fp", 0)
            total = tp + fp
            if total > 0:
                prec = tp / total * 100
                row += f"  {total:>6,} edges / {prec:4.1f}% P    "
            else:
                row += f"  {'—':>6}                 "
        print(row)

    # ── Ambiguous / unknown_receiver drill-down ────────────────────────────
    print()
    print("  RESOLUTION DROP ANALYSIS")
    print(f"  {'Repo':<14} {'Total Attempts':>16} {'Resolved':>10} {'Res. Rate':>10} {'Ext/Builtin':>12} {'Ambiguous':>10} {'Unknown Recv':>13}")
    print("  " + SEP * (WIDE - 2))

    for r in results:
        s = r.get("index_stats", {})
        if not s:
            continue
        rc      = s.get("resolved_calls", 0)
        dropped = s.get("dropped", 0)
        ext     = s.get("external_skipped", 0)
        ambig   = s.get("ambiguous", 0)
        unk     = s.get("unknown_receiver", 0)
        total   = rc + dropped
        rate    = rc / total * 100 if total > 0 else 0
        print(
            f"  {r['repo']:<14} {total:>16,} {rc:>10,} {rate:>9.1f}% "
            f"{ext:>12,} {ambig:>10,} {unk:>13,}"
        )

    print()
    print("=" * WIDE)
    print()


def write_csv(results: list[dict], csv_path: Path):
    fieldnames = [
        "repo", "commit", "pinned",
        "indexed", "skipped",
        "parse_s", "flush_s", "index_s", "resolve_s", "wall_s",
        "db_size_mib",
        "resolved_calls", "resolved_imports", "resolved_inherits",
        "dropped", "drop_rate_pct",
        "external_skipped", "builtins", "ambiguous", "unknown_receiver",
        "edge_count",
        "overall_p", "overall_r", "overall_f1", "overall_tp", "overall_fp", "overall_fn",
        "calls_p", "calls_r", "calls_f1",
        "imports_p", "imports_r", "imports_f1",
        "imports_from_p", "imports_from_r", "imports_from_f1",
        "inherits_p", "inherits_r", "inherits_f1",
        "conf_100_total", "conf_100_prec",
        "conf_095_total", "conf_095_prec",
        "conf_080_total", "conf_080_prec",
        "conf_050_total", "conf_050_prec",
    ]

    rows = []
    for r in results:
        s = r.get("index_stats", {})
        sc = r.get("scores") or {}
        o = sc.get("overall", {})
        br = sc.get("by_rel", {})
        bd = sc.get("confidence_breakdown", {})

        rc      = s.get("resolved_calls", 0)
        dropped = s.get("dropped", 0)
        total   = rc + dropped
        drop_rate = dropped / total * 100 if total > 0 else 0

        def conf_row(c):
            b = bd.get(c, {})
            tp, fp = b.get("tp", 0), b.get("fp", 0)
            tot = tp + fp
            prec = tp / tot * 100 if tot > 0 else 0
            return tot, prec

        c100 = conf_row(1.0)
        c095 = conf_row(0.95)
        c080 = conf_row(0.80)
        c050 = conf_row(0.50)

        def rel_m(rel_name):
            m = br.get(rel_name, {})
            return m.get("prec", 0)*100, m.get("rec", 0)*100, m.get("f1", 0)*100

        rows.append({
            "repo":    r["repo"],
            "commit":  r["commit"],
            "pinned":  r["pinned"],
            "indexed": s.get("indexed", 0),
            "skipped": s.get("skipped", 0),
            "parse_s": s.get("parse_s", 0),
            "flush_s": s.get("flush_s", 0),
            "index_s": s.get("index_s", 0),
            "resolve_s": s.get("resolve_s", 0),
            "wall_s":  s.get("wall_s", 0),
            "db_size_mib": r.get("db_size_mib", 0),
            "resolved_calls":    rc,
            "resolved_imports":  s.get("resolved_imports", 0),
            "resolved_inherits": s.get("resolved_inherits", 0),
            "dropped":           dropped,
            "drop_rate_pct":     drop_rate,
            "external_skipped":  s.get("external_skipped", 0),
            "builtins":          s.get("builtins", 0),
            "ambiguous":         s.get("ambiguous", 0),
            "unknown_receiver":  s.get("unknown_receiver", 0),
            "edge_count":        r.get("edge_count", 0),
            "overall_p":  o.get("prec", 0)*100,
            "overall_r":  o.get("rec", 0)*100,
            "overall_f1": o.get("f1", 0)*100,
            "overall_tp": o.get("tp", 0),
            "overall_fp": o.get("fp", 0),
            "overall_fn": o.get("fn", 0),
            "calls_p": rel_m("CALLS")[0], "calls_r": rel_m("CALLS")[1], "calls_f1": rel_m("CALLS")[2],
            "imports_p": rel_m("IMPORTS")[0], "imports_r": rel_m("IMPORTS")[1], "imports_f1": rel_m("IMPORTS")[2],
            "imports_from_p": rel_m("IMPORTS_FROM")[0], "imports_from_r": rel_m("IMPORTS_FROM")[1], "imports_from_f1": rel_m("IMPORTS_FROM")[2],
            "inherits_p": rel_m("INHERITS")[0], "inherits_r": rel_m("INHERITS")[1], "inherits_f1": rel_m("INHERITS")[2],
            "conf_100_total": c100[0], "conf_100_prec": c100[1],
            "conf_095_total": c095[0], "conf_095_prec": c095[1],
            "conf_080_total": c080[0], "conf_080_prec": c080[1],
            "conf_050_total": c050[0], "conf_050_prec": c050[1],
        })

    csv_path.parent.mkdir(parents=True, exist_ok=True)
    with open(csv_path, "w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=fieldnames)
        writer.writeheader()
        writer.writerows(rows)
    print(f"  CSV written → {csv_path}")


def main():
    args = parse_args()

    binary = Path(args.binary)
    if not binary.exists():
        print(f"ERROR: binary not found at {binary}")
        print(f"  Run: cargo build --release --bin verigraph")
        sys.exit(1)

    repos_dir = Path(args.repos_dir)
    truth_dir = Path(args.truth_dir)

    ts = datetime.now().strftime("%Y%m%d_%H%M%S")
    out_dir = Path(args.out_dir) if args.out_dir else SCRIPT_DIR / f"bench_run_{ts}"
    out_dir.mkdir(parents=True, exist_ok=True)

    repo_names = [r.strip() for r in args.repos.split(",") if r.strip()]

    # Print run header
    print()
    print("=" * 70)
    print("  VERIGRAPH BENCHMARK")
    print(f"  Binary:  {binary}")
    print(f"  Output:  {out_dir}")
    print(f"  Repos:   {', '.join(repo_names)}")
    print(f"  Pinned:  {not args.no_pin}")
    print("=" * 70)
    print()

    all_results = []

    for repo_name in repo_names:
        repo_path  = repos_dir / repo_name
        truth_path = truth_dir / repo_name / "edges.jsonl"

        if not repo_path.exists():
            print(f"[{repo_name}] SKIP — repo not found at {repo_path}")
            continue

        print(f"[{repo_name}]")
        try:
            result = run_repo(
                repo_name=repo_name,
                binary=binary,
                repo_path=repo_path,
                truth_path=truth_path,
                out_dir=out_dir,
                skip_index=args.skip_index,
                no_pin=args.no_pin,
            )
            all_results.append(result)
        except Exception as exc:
            print(f"  ERROR: {exc}")
            import traceback; traceback.print_exc()
        print()

    if not all_results:
        print("No results collected.")
        sys.exit(1)

    # Print summary table
    print_summary_table(all_results)

    # Save combined JSON
    summary_path = out_dir / "summary.json"
    summary_path.write_text(json.dumps(all_results, indent=2, default=str))
    print(f"  Full results → {summary_path}")

    # CSV
    if args.csv:
        write_csv(all_results, SCRIPT_DIR / "bench_summary.csv")

    return 0


if __name__ == "__main__":
    sys.exit(main())
