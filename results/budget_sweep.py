"""Compare exact-token context savings across three benchmark repositories.

Build first with `cargo build --release --features exact-tokens`, then run:
`python3 results/budget_sweep.py`.
"""

import argparse
import csv
import json
import sqlite3
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REPOS = Path.home() / "codegraph-bench/repos"

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--binary", type=Path, default=ROOT / "target/release/verigraph")
parser.add_argument("--repos", type=Path, default=DEFAULT_REPOS)
parser.add_argument("--db-dir", type=Path, default=ROOT)
parser.add_argument("--budgets", type=int, nargs="+", default=[1200, 2400, 4800])
parser.add_argument("--limit", type=int, default=10)
parser.add_argument("--out", type=Path, default=ROOT / "results/budget_sweep.csv")
args = parser.parse_args()

DATASETS = ("requests", "django", "excalidraw")


def exact_tokens(path: Path) -> int:
    return int(subprocess.check_output(
        [str(args.binary), "count-tokens", str(path)], text=True
    ).strip())


def run() -> None:
    rows = []
    for dataset in DATASETS:
        repo = args.repos / dataset
        db = args.db_dir / f"{dataset}.db"
        if not repo.is_dir() or not db.is_file():
            raise FileNotFoundError(f"missing benchmark repo or DB: {repo}, {db}")

        conn = sqlite3.connect(db)
        if dataset == "requests":
            path_filter = "AND n.file_path LIKE 'src/%'"
            neighbor_filter = "AND n2.file_path LIKE 'src/%'"
        elif dataset == "django":
            path_filter = (
                "AND n.file_path LIKE 'django/%' "
                "AND n.file_path NOT LIKE 'django/test/%' "
                "AND n.file_path NOT LIKE 'tests/%' "
                "AND n.file_path NOT LIKE '%/tests/%' "
                "AND n.file_path NOT LIKE '%/migrations/%'"
            )
            neighbor_filter = (
                "AND n2.file_path LIKE 'django/%' "
                "AND n2.file_path NOT LIKE 'django/test/%' "
                "AND n2.file_path NOT LIKE 'tests/%' "
                "AND n2.file_path NOT LIKE '%/tests/%' "
                "AND n2.file_path NOT LIKE '%/migrations/%'"
            )
        else:
            path_filter = (
                "AND n.file_path LIKE 'packages/%' "
                "AND n.file_path NOT LIKE '%/tests/%'"
            )
            neighbor_filter = (
                "AND n2.file_path LIKE 'packages/%' "
                "AND n2.file_path NOT LIKE '%/tests/%'"
            )
        targets = conn.execute(f"""
            SELECT n.id, n.file_path, COUNT(*) AS degree
            FROM nodes n JOIN edges e ON e.src_id = n.id OR e.dst_id = n.id
            WHERE n.kind = 'func' {path_filter}
            GROUP BY n.id ORDER BY degree DESC LIMIT ?
        """, (args.limit,)).fetchall()
        if not targets:
            raise RuntimeError(f"no connected function targets found in {db}")

        for node_id, rel_path, degree in targets:
            neighbor_files = {rel_path}
            neighbor_files.update(path for (path,) in conn.execute(f"""
                SELECT DISTINCT n2.file_path
                FROM edges e JOIN nodes n2 ON
                    (e.src_id = ? AND n2.id = e.dst_id) OR
                    (e.dst_id = ? AND n2.id = e.src_id)
                WHERE 1 = 1 {neighbor_filter}
            """, (node_id, node_id)))
            full_context_tokens = sum(
                exact_tokens(repo / path)
                for path in neighbor_files
                if (repo / path).is_file()
            )

            for budget in args.budgets:
                output = subprocess.check_output([
                    str(args.binary), "slice", node_id,
                    "--repo", str(repo), "--db", str(db),
                    "--budget", str(budget), "--hops", "2", "--json",
                ], text=True)
                sliced = json.loads(output)
                used = sliced["used_tokens"]
                packed = len(sliced["nodes"])
                candidates = packed + sliced["dropped_neighbors"]
                rows.append({
                    "dataset": dataset,
                    "node_id": node_id,
                    "degree": degree,
                    "budget": budget,
                    "full_context_tokens": full_context_tokens,
                    "slice_tokens": used,
                    "reduction_pct": round(
                        (1 - used / full_context_tokens) * 100
                        if full_context_tokens else 0, 1
                    ),
                    "context_completeness_pct": round(
                        packed / candidates * 100 if candidates else 0, 1
                    ),
                    "nodes_packed": packed,
                    "nodes_omitted": sliced["dropped_neighbors"],
                })
                print(
                    f"{dataset:10s} {node_id:55s} budget={budget:4d} "
                    f"saved={rows[-1]['reduction_pct']:5.1f}%"
                )
        conn.close()

    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", newline="") as output:
        writer = csv.DictWriter(output, fieldnames=rows[0].keys(), lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
    print(f"Wrote {len(rows)} rows to {args.out}")


if __name__ == "__main__":
    run()
