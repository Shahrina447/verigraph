#!/usr/bin/env python3
"""Convert verigraph SQLite DB edges to PipesHub B1 edges.jsonl format."""
import json
import sqlite3
import sys
from pathlib import Path

db_path = sys.argv[1] if len(sys.argv) > 1 else "requests.db"
out_path = sys.argv[2] if len(sys.argv) > 2 else "results/requests.edges.jsonl"

conn = sqlite3.connect(db_path)
conn.row_factory = sqlite3.Row

def format_endpoint(node_id: str, kind: str, file_path: str) -> str:
    if kind == "file":
        return file_path
    sym = node_id.split("::", 1)[1] if "::" in node_id else node_id
    if kind == "func":
        b1_kind = "method" if "." in sym else "function"
    elif kind == "class":
        b1_kind = "class"
    elif kind in ("interface", "type"):
        # SCIP records TS interfaces/type aliases as "class:" in B1 ground truth
        b1_kind = "class"
    elif kind == "field":
        b1_kind = "field"
    else:
        b1_kind = kind
    return f"{file_path}::{b1_kind}:{sym}"

rows = conn.execute("""
    SELECT
        e.kind AS rel,
        e.confidence AS confidence,
        s.id AS src_id, s.kind AS src_kind, s.file_path AS src_path,
        d.id AS dst_id, d.kind AS dst_kind, d.file_path AS dst_path
    FROM edges e
    JOIN nodes s ON s.id = e.src_id
    JOIN nodes d ON d.id = e.dst_id
    WHERE e.is_semantic = 1
""").fetchall()

rel_map = {
    "calls": "CALLS",
    "imports": "IMPORTS_FROM",
    "symbol_import": "IMPORTS",
    "inherits": "INHERITS",
    "implements": "IMPLEMENTS",
}

Path(out_path).parent.mkdir(parents=True, exist_ok=True)
count = 0
with open(out_path, "w") as f:
    for r in rows:
        rel = rel_map.get(r["rel"].lower())
        if not rel:
            continue
        f.write(json.dumps({
            "rel": rel,
            "from": format_endpoint(r["src_id"], r["src_kind"], r["src_path"]),
            "to": format_endpoint(r["dst_id"], r["dst_kind"], r["dst_path"]),
            "confidence": r["confidence"],
        }) + "\n")
        count += 1

print(f"Wrote {count} edges -> {out_path}")
