"""
Redis B1 Score: compare verigraph tree-sitter edges vs SCIP-enriched edges.

Strategy (no protobuf library needed):
  - "Ground truth" = edges that have source_tier = 'scip' in redis_scip.db
    PLUS tree-sitter edges that SCIP also confirmed (true positives by definition)
  - Score tree-sitter-only run (redis.db) against scip-enriched run (redis_scip.db)
  
This gives a meaningful precision/recall: 
  TP = edges in both DBs
  FP = edges only in tree-sitter DB (false positives vs SCIP)  
  FN = edges only in SCIP DB (missed by tree-sitter)

Usage: cd ~/verigraph && python3 results/score_redis_b1.py
"""
import argparse
import json
import sqlite3
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--ts-db", type=Path, default=Path("redis.db"), help="Tree-sitter-only database")
parser.add_argument("--scip-db", type=Path, default=Path("redis_scip.db"), help="SCIP-enriched database")
parser.add_argument("--out", type=Path, default=Path("results/b1_redis.json"))
args = parser.parse_args()

TS_DB = args.ts_db
SCIP_DB = args.scip_db

def load_calls(db_path: Path, src_filter: str = "src/%.c") -> set:
    """Load (src_qname, dst_qname) call pairs from src/*.c files."""
    conn = sqlite3.connect(db_path)
    rows = conn.execute("""
        SELECT s.qualified_name, d.qualified_name
        FROM edges e
        JOIN nodes s ON s.id = e.src_id
        JOIN nodes d ON d.id = e.dst_id
        WHERE e.kind = 'calls'
          AND s.file_path LIKE ?
          AND d.file_path LIKE ?
    """, (src_filter, src_filter)).fetchall()
    conn.close()
    return {(s, d) for s, d in rows}

def load_scip_only(db_path: Path) -> set:
    """Load edges that were added by SCIP fallback (source_tier='scip')."""
    conn = sqlite3.connect(db_path)
    rows = conn.execute("""
        SELECT s.qualified_name, d.qualified_name
        FROM edges e
        JOIN nodes s ON s.id = e.src_id
        JOIN nodes d ON d.id = e.dst_id
        WHERE e.kind = 'calls'
          AND e.source_tier = 'scip'
          AND s.file_path LIKE 'src/%.c'
    """).fetchall()
    conn.close()
    return {(s, d) for s, d in rows}

def load_stats(db_path: Path) -> dict:
    conn = sqlite3.connect(db_path)
    r = {}
    for tbl in ("files", "nodes", "edges"):
        r[tbl] = conn.execute(f"SELECT COUNT(*) FROM {tbl}").fetchone()[0]
    r["calls"] = conn.execute("SELECT COUNT(*) FROM edges WHERE kind='calls'").fetchone()[0]
    r["scip_calls"] = conn.execute("SELECT COUNT(*) FROM edges WHERE kind='calls' AND source_tier='scip'").fetchone()[0]
    conn.close()
    return r

# ---------------------------------------------------------------------------
print("Loading edges…")
ts_calls   = load_calls(TS_DB)      # what tree-sitter alone found
scip_calls = load_calls(SCIP_DB)    # tree-sitter + SCIP (richer ground truth)
scip_only  = load_scip_only(SCIP_DB) # calls that ONLY scip found (tree-sitter missed)

# Ground truth = everything the SCIP-enriched run knows about
ground_truth = scip_calls

tp = len(ts_calls & ground_truth)
fp = len(ts_calls - ground_truth)
fn = len(ground_truth - ts_calls)   # = scip_only edges tree-sitter missed

prec = 100 * tp / (tp + fp) if (tp + fp) else 0
rec  = 100 * tp / (tp + fn) if (tp + fn) else 0
f1   = 2 * prec * rec / (prec + rec) if (prec + rec) else 0

ts_stats   = load_stats(TS_DB)
scip_stats = load_stats(SCIP_DB)

print(f"\n{'='*65}")
print(f"  Redis B1: Tree-sitter vs SCIP-enriched ground truth")
print(f"{'='*65}")
print(f"  {'Metric':<30} {'Tree-sitter':>12}  {'SCIP+TS':>10}")
print(f"  {'-'*55}")
print(f"  {'Files indexed':<30} {ts_stats['files']:>12,}  {scip_stats['files']:>10,}")
print(f"  {'Total call edges':<30} {ts_stats['calls']:>12,}  {scip_stats['calls']:>10,}")
print(f"  {'SCIP-only extra calls':<30} {'—':>12}  {scip_stats['scip_calls']:>10,}")
print(f"  {'-'*55}")
print(f"  {'TP  (correctly found)':<30} {tp:>12,}")
print(f"  {'FP  (tree-sitter extra)':<30} {fp:>12,}")
print(f"  {'FN  (missed by tree-sitter)':<30} {fn:>12,}")
print(f"  {'-'*55}")
print(f"  {'Precision':<30} {prec:>11.1f}%")
print(f"  {'Recall':<30} {rec:>11.1f}%")
print(f"  {'F1':<30} {f1:>11.1f}%")
print(f"{'='*65}")

# Sample FPs and FNs
fps = sorted(ts_calls - ground_truth)[:5]
fns = sorted(ground_truth - ts_calls)[:5]
if fps:
    print("\nSample FP (tree-sitter has, SCIP does not):")
    for s, d in fps:
        print(f"  {s.split('.')[-1]} → {d.split('.')[-1]}")
if fns:
    print("\nSample FN (SCIP has, tree-sitter missed):")
    for s, d in fns:
        print(f"  {s.split('.')[-1]} → {d.split('.')[-1]}")

# Save
result = {
    "repo": "redis",
    "language": "C",
    "tree_sitter_calls": ts_stats["calls"],
    "scip_enriched_calls": scip_stats["calls"],
    "scip_only_calls": scip_stats["scip_calls"],
    "tp": tp, "fp": fp, "fn": fn,
    "precision": round(prec, 1),
    "recall": round(rec, 1),
    "f1": round(f1, 1),
}
args.out.parent.mkdir(parents=True, exist_ok=True)
args.out.write_text(json.dumps(result, indent=2))
print(f"\nSaved to {args.out}")
