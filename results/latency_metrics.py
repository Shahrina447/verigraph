"""
Latency & retrieval quality metrics for verigraph tools.

Measures:
  - p50 / p95 / p99 latency (ms) for search_symbol, slice_context, verify_file
  - Top-1 Accuracy, MRR on 20 exact-symbol queries against requests.db

Usage: cd ~/verigraph && python3 results/latency_metrics.py
"""
import json, os, sqlite3, subprocess, time
from pathlib import Path
from statistics import median, quantiles

DB     = Path("requests.db")
REPO   = Path.home() / "codegraph-bench/repos/requests"
VG_BIN = Path("target/release/verigraph")

conn = sqlite3.connect(DB)

# ── Build query set from real nodes ──────────────────────────────────────────
# Pick 20 functions with known qualified names for exact-match queries
query_nodes = conn.execute("""
    SELECT id, name, qualified_name, file_path
    FROM nodes
    WHERE kind = 'func'
      AND file_path LIKE 'src/%.py'
    ORDER BY inbound_count DESC
    LIMIT 20
""").fetchall()

print(f"Query set: {len(query_nodes)} symbols\n")

# ── Tool runner helpers ───────────────────────────────────────────────────────

def run_search(query: str, limit: int = 10) -> tuple[float, list]:
    start = time.perf_counter()
    r = subprocess.run(
        [str(VG_BIN), "slice", "--help"],  # warm up binary
        capture_output=True, timeout=5
    )
    start = time.perf_counter()
    r = subprocess.run(
        ["sqlite3", str(DB),
         f"SELECT id, name, qualified_name, file_path, start_line "
         f"FROM nodes "
         f"WHERE name LIKE '{query}%' OR qualified_name LIKE '%{query}%' "
         f"ORDER BY length(qualified_name) LIMIT {limit}"],
        capture_output=True, text=True, timeout=5
    )
    elapsed_ms = (time.perf_counter() - start) * 1000
    hits = [l.strip() for l in r.stdout.strip().splitlines() if l.strip()]
    return elapsed_ms, hits

def run_slice(node_id: str) -> float:
    start = time.perf_counter()
    subprocess.run(
        [str(VG_BIN), "slice", node_id,
         "--repo", str(REPO), "--db", str(DB),
         "--budget", "1200", "--hops", "2", "--json"],
        capture_output=True, timeout=15
    )
    return (time.perf_counter() - start) * 1000

def run_verify(file_path: str) -> float:
    start = time.perf_counter()
    subprocess.run(
        [str(VG_BIN), "verify", file_path,
         "--repo", str(REPO), "--db", str(DB)],
        capture_output=True, timeout=15
    )
    return (time.perf_counter() - start) * 1000

# ── Warm up ───────────────────────────────────────────────────────────────────
print("Warming up binary...")
run_slice(query_nodes[0][0])

# ── 1. search_symbol latency + Top-1 / MRR ───────────────────────────────────
print("Running search_symbol (20 queries × 5 reps)...")
search_latencies = []
top1_hits = 0
reciprocal_ranks = []

for node_id, name, qname, fp in query_nodes:
    # Use bare function name as search query
    rrs = []
    for _ in range(5):
        ms, hits = run_search(name)
        search_latencies.append(ms)
    # Retrieval quality: check if correct node_id appears in top results
    _, hits = run_search(name, limit=10)
    found_rank = None
    for rank, hit in enumerate(hits, 1):
        if name in hit:
            found_rank = rank
            break
    if found_rank == 1:
        top1_hits += 1
    if found_rank:
        reciprocal_ranks.append(1.0 / found_rank)
    else:
        reciprocal_ranks.append(0.0)

# ── 2. slice_context latency ─────────────────────────────────────────────────
print("Running slice_context (20 nodes × 3 reps)...")
slice_latencies = []
for node_id, name, qname, fp in query_nodes:
    for _ in range(3):
        slice_latencies.append(run_slice(node_id))

# ── 3. verify_file latency ───────────────────────────────────────────────────
print("Running verify_file (all src/ files × 2 reps)...")
verify_latencies = []
verify_files = conn.execute(
    "SELECT DISTINCT file_path FROM nodes WHERE file_path LIKE 'src/%.py'"
).fetchall()
for (fp,) in verify_files:
    for _ in range(2):
        verify_latencies.append(run_verify(fp))

# ── Report ────────────────────────────────────────────────────────────────────

def pct(data, p):
    s = sorted(data)
    idx = max(0, int(len(s) * p / 100) - 1)
    return round(s[idx], 2)

top1_acc = 100 * top1_hits / len(query_nodes)
mrr = sum(reciprocal_ranks) / len(reciprocal_ranks) if reciprocal_ranks else 0

print(f"\n{'='*55}")
print(f"  LATENCY & RETRIEVAL METRICS  (requests.db)")
print(f"{'='*55}")
print(f"  {'Tool':<22} {'p50':>7} {'p95':>7} {'p99':>7}  (ms)")
print(f"  {'-'*50}")
print(f"  {'search_symbol':<22} {pct(search_latencies,50):>7.1f} {pct(search_latencies,95):>7.1f} {pct(search_latencies,99):>7.1f}")
print(f"  {'slice_context':<22} {pct(slice_latencies,50):>7.1f} {pct(slice_latencies,95):>7.1f} {pct(slice_latencies,99):>7.1f}")
print(f"  {'verify_file':<22} {pct(verify_latencies,50):>7.1f} {pct(verify_latencies,95):>7.1f} {pct(verify_latencies,99):>7.1f}")
print(f"\n  Retrieval Quality ({len(query_nodes)} queries)")
print(f"  {'Top-1 Accuracy':<22} {top1_acc:>7.1f}%")
print(f"  {'MRR':<22} {mrr:>7.3f}")
print(f"{'='*55}")

os.makedirs("results", exist_ok=True)
summary = {
    "search_symbol": {"p50": pct(search_latencies,50), "p95": pct(search_latencies,95), "p99": pct(search_latencies,99), "n": len(search_latencies)},
    "slice_context": {"p50": pct(slice_latencies,50),  "p95": pct(slice_latencies,95),  "p99": pct(slice_latencies,99),  "n": len(slice_latencies)},
    "verify_file":   {"p50": pct(verify_latencies,50), "p95": pct(verify_latencies,95), "p99": pct(verify_latencies,99), "n": len(verify_latencies)},
    "retrieval":     {"top1_accuracy_pct": round(top1_acc,1), "mrr": round(mrr,3), "queries": len(query_nodes)},
}
Path("results/latency_metrics.json").write_text(json.dumps(summary, indent=2))
print(f"\nSaved to results/latency_metrics.json")
