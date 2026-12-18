"""
Token-savings ratio: naive full-file context vs verigraph slice --budget 1200.
Uses the same ~4 chars/token estimator as crates/slicer/src/budget.rs.
Saves results/token_savings.csv.

Usage (from ~/verigraph):
    cargo build --bin verigraph
    python3 results/token_savings.py
"""
import csv
import json
import os
import sqlite3
import subprocess
from pathlib import Path

REPO = Path.home() / "codegraph-bench/repos/requests"
DB   = Path("requests.db")
BUDGET = 1200

def est_tokens(text: str) -> int:
    return (len(text) + 3) // 4 if text else 0

conn = sqlite3.connect(DB)

# Top 10 most-connected func nodes in src/ (kind = 'func' in verigraph schema)
targets = conn.execute("""
    SELECT n.id, n.file_path, COUNT(e.src_id) AS deg
    FROM nodes n
    JOIN edges e ON (e.src_id = n.id OR e.dst_id = n.id)
    WHERE n.kind = 'func'
      AND n.file_path LIKE 'src/%'
    GROUP BY n.id
    ORDER BY deg DESC
    LIMIT 10
""").fetchall()

if not targets:
    print("No func nodes found — make sure requests.db is indexed.")
    raise SystemExit(1)

rows = []
for node_id, rel_path, deg in targets:
    # 1. Naive: target file + all unique 1-hop neighbor files
    neighbor_files = {rel_path}
    for (nf,) in conn.execute("""
        SELECT DISTINCT n2.file_path
        FROM edges e
        JOIN nodes n2 ON (
            (e.src_id = ? AND n2.id = e.dst_id) OR
            (e.dst_id = ? AND n2.id = e.src_id)
        )
        WHERE n2.file_path LIKE 'src/%'
    """, (node_id, node_id)):
        neighbor_files.add(nf)

    naive_tokens = sum(
        est_tokens((REPO / f).read_text(errors="ignore"))
        for f in neighbor_files if (REPO / f).exists()
    )

    # 2. Verigraph slice
    out = subprocess.check_output([
        "cargo", "run", "--quiet", "--bin", "verigraph", "--",
        "slice", node_id,
        "--repo", str(REPO),
        "--db", str(DB),
        "--budget", str(BUDGET),
        "--hops", "2",
        "--json",
    ], text=True)
    data = json.loads(out)
    slice_tokens = data["used_tokens"]
    reduction = (1 - slice_tokens / naive_tokens) * 100 if naive_tokens else 0

    rows.append({
        "node_id":        node_id,
        "degree":         deg,
        "neighbor_files": len(neighbor_files),
        "naive_tokens":   naive_tokens,
        "slice_tokens":   slice_tokens,
        "reduction_pct":  round(reduction, 1),
        "nodes_packed":   len(data["nodes"]),
        "nodes_omitted":  data["dropped_neighbors"],
    })
    print(f"{node_id:60s} | naive={naive_tokens:6d} | slice={slice_tokens:4d} | saved={reduction:5.1f}%")

os.makedirs("results", exist_ok=True)
out_path = Path("results/token_savings.csv")
with open(out_path, "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=rows[0].keys())
    w.writeheader()
    w.writerows(rows)

avg_saved = sum(r["reduction_pct"] for r in rows) / len(rows)
print(f"\nSaved to {out_path} | Average token reduction: {avg_saved:.1f}%")
