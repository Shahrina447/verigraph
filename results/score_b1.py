#!/usr/bin/env python3
"""Standalone B1 scorer against PipesHub's SCIP truth/edges.jsonl."""
import argparse
import hashlib
import json
import platform
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("pred", nargs="?", type=Path, default=Path("results/requests.edges.jsonl"))
parser.add_argument(
    "truth",
    nargs="?",
    type=Path,
    default=Path("../codegraph-bench-src/truth/requests/edges.jsonl"),
)
parser.add_argument("--repo", type=Path, help="Repository snapshot used to produce predictions")
parser.add_argument("--db", type=Path, help="Database used to produce predictions")
parser.add_argument("--binary", type=Path, help="Verigraph executable used for indexing")
parser.add_argument(
    "--features",
    nargs="+",
    default=["unspecified"],
    help="Enabled Cargo features, for example: default or fastembed",
)
parser.add_argument("--metadata-out", type=Path, help="Metadata sidecar path")
args = parser.parse_args()

pred_path = args.pred
truth_path = args.truth


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def file_metadata(path: Path) -> dict:
    resolved = path.resolve()
    return {
        "path": resolved.name,
        "size_bytes": resolved.stat().st_size,
        "sha256": sha256(resolved),
    }


def database_metadata(path: Path) -> dict:
    result = file_metadata(path)
    result["sqlite_sidecars"] = {}
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{path}{suffix}")
        if sidecar.exists():
            result["sqlite_sidecars"][suffix[1:]] = file_metadata(sidecar)
    return result


def git_metadata(path: Path) -> dict:
    root = path.resolve()
    revision = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    dirty = bool(
        subprocess.check_output(
            ["git", "-C", str(root), "status", "--porcelain"], text=True
        ).strip()
    )
    return {"path": root.name, "revision": revision, "dirty": dirty}


def load_edges(path: Path):
    by_rel = defaultdict(set)
    with path.open() as stream:
        for line in stream:
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            if _is_test(row["from"]) or _is_test(row["to"]):
                continue
            by_rel[row["rel"]].add((row["from"], row["to"]))
    return by_rel


def _is_test(endpoint: str) -> bool:
    return endpoint.startswith("tests/") or "/tests/" in endpoint


pred = load_edges(pred_path)
truth = load_edges(truth_path)
all_rels = ["CALLS", "IMPORTS", "IMPORTS_FROM", "INHERITS", "IMPLEMENTS"]
total_tp = total_fp = total_fn = 0
scores = {}

print(f"{'REL':<14} {'TP':>5} {'FP':>5} {'FN':>5} | {'PREC':>6} {'REC':>6} {'F1':>6}")
print("-" * 60)
for rel in all_rels:
    t = truth.get(rel, set())
    p = pred.get(rel, set())
    if not t and not p:
        continue
    tp = len(p & t)
    fp = len(p - t)
    fn = len(t - p)
    total_tp += tp
    total_fp += fp
    total_fn += fn
    prec = (tp / (tp + fp)) if (tp + fp) else 0.0
    rec = (tp / (tp + fn)) if (tp + fn) else 0.0
    f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
    scores[rel] = {"tp": tp, "fp": fp, "fn": fn, "precision": prec, "recall": rec, "f1": f1}
    print(
        f"{rel:<14} {tp:>5} {fp:>5} {fn:>5} | "
        f"{100 * prec:>5.1f}% {100 * rec:>5.1f}% {100 * f1:>5.1f}%"
    )

print("-" * 60)
prec = (total_tp / (total_tp + total_fp)) if (total_tp + total_fp) else 0.0
rec = (total_tp / (total_tp + total_fn)) if (total_tp + total_fn) else 0.0
f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
scores["overall"] = {
    "tp": total_tp,
    "fp": total_fp,
    "fn": total_fn,
    "precision": prec,
    "recall": rec,
    "f1": f1,
}
print(
    f"{'OVERALL':<14} {total_tp:>5} {total_fp:>5} {total_fn:>5} | "
    f"{100 * prec:>5.1f}% {100 * rec:>5.1f}% {100 * f1:>5.1f}%"
)

metadata = {
    "generated_at_utc": datetime.now(timezone.utc).isoformat(),
    "scorer": Path(sys.argv[0]).name,
    "metrics": scores,
    "inputs": {
        "prediction": file_metadata(pred_path),
        "truth": file_metadata(truth_path),
        "database": database_metadata(args.db) if args.db else None,
        "repository": git_metadata(args.repo) if args.repo else None,
        "binary": file_metadata(args.binary) if args.binary else None,
    },
    "environment": {
        "platform": platform.platform(),
        "architecture": platform.machine(),
        "python": platform.python_version(),
        "features": args.features,
        "verigraph_source": git_metadata(Path(__file__).resolve().parent.parent),
    },
}
metadata_path = args.metadata_out or pred_path.with_name(f"{pred_path.name}.metadata.json")
metadata_path.parent.mkdir(parents=True, exist_ok=True)
metadata_path.write_text(json.dumps(metadata, indent=2) + "\n")
print(f"\nReproducibility metadata: {metadata_path}")

call_fps = sorted(pred.get("CALLS", set()) - truth.get("CALLS", set()))[:5]
call_fns = sorted(truth.get("CALLS", set()) - pred.get("CALLS", set()))[:5]
if call_fps:
    print("\nSample CALLS False Positives:")
    for src, dst in call_fps:
        print(f"  FP: {src} -> {dst}")
if call_fns:
    print("\nSample CALLS False Negatives:")
    for src, dst in call_fns:
        print(f"  FN: {src} -> {dst}")
