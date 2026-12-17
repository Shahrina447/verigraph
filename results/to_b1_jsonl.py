"""
Convert results/<name>_edges.json -> results/<name>.edges.jsonl
in the format expected by cg_eval.score_tool.

Each output line has: rel, from, to, confidence

The input edges now carry src_file, src_kind, dst_file, dst_kind so we can
build precise endpoints without guessing.

Usage:
    python results/to_b1_jsonl.py results/requests_edges.json
    python results/to_b1_jsonl.py results/requests_edges.json --out results/requests.edges.jsonl
"""

import argparse
import json
import sys
from pathlib import Path


def sym_from_qname(qname: str, file_path: str) -> str:
    """Strip the file-module prefix from a qualified name, returning just the symbol part."""
    # qname looks like "src.requests.adapters.HTTPAdapter.send"
    # file_path looks like "src/requests/adapters.py"
    mod_prefix = file_path.removesuffix(".py").replace("/", ".")
    if qname.startswith(mod_prefix + "."):
        return qname[len(mod_prefix) + 1:]
    # Fallback: last component
    return qname.split(".")[-1]


def node_kind_to_scorer_kind(node_kind: str, sym: str) -> str:
    """Map verigraph node kind + symbol shape to the scorer's kind label."""
    if node_kind == "class":
        return "class"
    if node_kind == "file":
        return None  # file-level endpoints have no :: suffix
    # func: method if the symbol contains a dot (Class.method), else function
    if "." in sym:
        return "method"
    return "function"


def make_endpoint(qname: str, file_path: str, node_kind: str) -> str:
    """Build a scorer endpoint string from verigraph fields."""
    if node_kind == "file":
        return file_path

    sym = sym_from_qname(qname, file_path)
    kind_label = node_kind_to_scorer_kind(node_kind, sym)
    if kind_label is None:
        return file_path
    return f"{file_path}::{kind_label}:{sym}"


def convert(input_path: Path, output_path: Path) -> int:
    with input_path.open(encoding="utf-8") as f:
        edges = json.load(f)

    if not isinstance(edges, list):
        print(f"ERROR: expected a JSON array in {input_path}", file=sys.stderr)
        return 1

    rel_map = {
        "calls":         "CALLS",
        "imports":       "IMPORTS_FROM",
        "symbol_import": "IMPORTS",
        "inherits":      "INHERITS",
        "implements":    "IMPLEMENTS",
    }

    out_edges = []
    skipped = 0

    for e in edges:
        kind = e.get("kind", "")
        rel = rel_map.get(kind)
        if rel is None:
            skipped += 1
            continue

        confidence = e.get("confidence", 0.9)
        has_rich = "src_file" in e and "src_kind" in e

        if has_rich:
            # IMPORTS_FROM → file-to-file; IMPORTS → file-to-symbol
            if rel == "IMPORTS_FROM":
                from_ep = e["src_file"]
                to_ep   = e["dst_file"]
            elif rel == "IMPORTS":
                from_ep = e["src_file"]
                to_ep   = make_endpoint(e["dst"], e["dst_file"], e["dst_kind"])
            else:
                from_ep = make_endpoint(e["src"], e["src_file"], e["src_kind"])
                to_ep   = make_endpoint(e["dst"], e["dst_file"], e["dst_kind"])
        else:
            from_ep = e["src"]
            to_ep   = e["dst"]

        out_edges.append({"rel": rel, "from": from_ep, "to": to_ep, "confidence": confidence})

    with output_path.open("w", encoding="utf-8") as out:
        for edge in out_edges:
            out.write(json.dumps(edge, ensure_ascii=False) + "\n")

    print(f"Wrote {len(out_edges)} edges -> {output_path} (skipped {skipped} unknown kinds)")
    return 0


def main() -> None:
    parser = argparse.ArgumentParser(description="Convert verigraph edges JSON to scorer JSONL")
    parser.add_argument("input", type=Path, help="Path to *_edges.json file")
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="Output .jsonl path (default: same dir, <stem>.edges.jsonl)",
    )
    args = parser.parse_args()

    input_path: Path = args.input
    if not input_path.exists():
        print(f"ERROR: file not found: {input_path}", file=sys.stderr)
        sys.exit(1)

    output_path: Path = args.out or input_path.parent / (
        input_path.stem.removesuffix("_edges") + ".edges.jsonl"
    )

    sys.exit(convert(input_path, output_path))


if __name__ == "__main__":
    main()
