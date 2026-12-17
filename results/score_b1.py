#!/usr/bin/env python3
"""Standalone B1 scorer against PipesHub's SCIP truth/edges.jsonl."""
import json
import sys
from collections import defaultdict
from pathlib import Path

pred_path = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("results/requests.edges.jsonl")
truth_path = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("../codegraph-bench-src/truth/requests/edges.jsonl")

def load_edges(path: Path):
    by_rel = defaultdict(set)
    with path.open() as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            # Skip edges that touch test files
            if _is_test(row["from"]) or _is_test(row["to"]):
                continue
            by_rel[row["rel"]].add((row["from"], row["to"]))
    return by_rel


def _is_test(ep: str) -> bool:
    return ep.startswith("tests/") or "/tests/" in ep

pred = load_edges(pred_path)
truth = load_edges(truth_path)

all_rels = ["CALLS", "IMPORTS", "IMPORTS_FROM", "INHERITS", "IMPLEMENTS"]
total_tp = total_fp = total_fn = 0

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
    prec = (100 * tp / (tp + fp)) if (tp + fp) else 0.0
    rec = (100 * tp / (tp + fn)) if (tp + fn) else 0.0
    f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
    print(f"{rel:<14} {tp:>5} {fp:>5} {fn:>5} | {prec:>5.1f}% {rec:>5.1f}% {f1:>5.1f}%")

print("-" * 60)
prec = (100 * total_tp / (total_tp + total_fp)) if (total_tp + total_fp) else 0.0
rec = (100 * total_tp / (total_tp + total_fn)) if (total_tp + total_fn) else 0.0
f1 = (2 * prec * rec / (prec + rec)) if (prec + rec) else 0.0
print(f"{'OVERALL':<14} {total_tp:>5} {total_fp:>5} {total_fn:>5} | {prec:>5.1f}% {rec:>5.1f}% {f1:>5.1f}%")

# Show a quick sample of mismatches for CALLS so we can diagnose immediately
c_fp = sorted(pred.get("CALLS", set()) - truth.get("CALLS", set()))[:5]
c_fn = sorted(truth.get("CALLS", set()) - pred.get("CALLS", set()))[:5]
if c_fp:
    print("\nSample CALLS False Positives:")
    for s, d in c_fp:
        print(f"  FP: {s} -> {d}")
if c_fn:
    print("\nSample CALLS False Negatives:")
    for s, d in c_fn:
        print(f"  FN: {s} -> {d}")
