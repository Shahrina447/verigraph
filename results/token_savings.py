"""
Token-savings ratio: naive full-file context vs verigraph slice --budget 1200.
Uses cl100k_base counts for both the full-file baseline and the Verigraph slice.
Saves results/token_savings.csv.

Usage (from ~/verigraph):
    cargo build --release --features exact-tokens
    python3 results/token_savings.py
"""
import csv
import argparse
import json
import sqlite3
import subprocess
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--repo", type=Path, default=Path("../requests"))
parser.add_argument("--db", type=Path, default=Path("../requests/.verigraph/requests.db"))
parser.add_argument("--binary", type=Path, default=Path("target/release/verigraph"))
parser.add_argument("--out", type=Path, default=Path("results/token_savings.csv"))
parser.add_argument("--path-like", default="src/%", help="SQL LIKE filter for source paths; use %% for all")
parser.add_argument("--exclude-like", action="append", default=[], help="Exclude file paths matching this SQL LIKE pattern")
parser.add_argument("--limit", type=int, default=10)
parser.add_argument("--budget", type=int, default=1200)
parser.add_argument("--hops", type=int, default=2)
args = parser.parse_args()

def exact_tokens(path: Path) -> int:
    return int(subprocess.check_output(
        [str(args.binary), "count-tokens", str(path)], text=True
    ).strip())

conn = sqlite3.connect(args.db)

# Top most-connected function nodes for the selected source paths.
path_filters = ["n.file_path LIKE ?"]
path_params = [args.path_like]
for pattern in args.exclude_like:
    path_filters.append("n.file_path NOT LIKE ?")
    path_params.append(pattern)
targets = conn.execute("""
    SELECT n.id, n.file_path, COUNT(e.src_id) AS deg
    FROM nodes n
    JOIN edges e ON (e.src_id = n.id OR e.dst_id = n.id)
    WHERE n.kind = 'func'
      AND """ + " AND ".join(path_filters) + """
    GROUP BY n.id
    ORDER BY deg DESC
    LIMIT ?
""", (*path_params, args.limit)).fetchall()

if not targets:
    print(f"No function nodes found in {args.db} for {args.path_like!r}.")
    raise SystemExit(1)

rows = []
for node_id, rel_path, deg in targets:
    # 1. Naive: target file + all unique 1-hop neighbor files
    neighbor_filters = ["n2.file_path LIKE ?"]
    neighbor_params = [args.path_like]
    for pattern in args.exclude_like:
        neighbor_filters.append("n2.file_path NOT LIKE ?")
        neighbor_params.append(pattern)
    neighbor_files = {rel_path}
    for (nf,) in conn.execute("""
        SELECT DISTINCT n2.file_path
        FROM edges e
        JOIN nodes n2 ON (
            (e.src_id = ? AND n2.id = e.dst_id) OR
            (e.dst_id = ? AND n2.id = e.src_id)
        )
        WHERE """ + " AND ".join(neighbor_filters), (node_id, node_id, *neighbor_params)):
        neighbor_files.add(nf)

    naive_tokens = sum(
        exact_tokens(args.repo / f)
        for f in neighbor_files if (args.repo / f).exists()
    )

    # 2. Verigraph slice
    out = subprocess.check_output([
        str(args.binary),
        "slice", node_id,
        "--repo", str(args.repo),
        "--db", str(args.db),
        "--budget", str(args.budget),
        "--hops", str(args.hops),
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

args.out.parent.mkdir(parents=True, exist_ok=True)
out_path = args.out
with open(out_path, "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=rows[0].keys(), lineterminator="\n")
    w.writeheader()
    w.writerows(rows)

avg_saved = sum(r["reduction_pct"] for r in rows) / len(rows)
print(f"\nSaved to {out_path} | Average token reduction: {avg_saved:.1f}%")
