"""
B2 Scale Test: cold index home-assistant (29,195 files).
Measures wall-clock time, peak RSS (MB), and DB size (MB).

Comparison targets:
  codebase-memory-mcp : 110s, 5,000 MB RSS
  PipesHub            : 271s, <3,000 MB RSS
  Graphify            : 1,880s, 10,000 MB RSS

Usage: cd ~/verigraph && python3 results/b2_scale_test.py
"""
import json, os, resource, subprocess, time
from pathlib import Path

HA_REPO = Path.home() / "codegraph-bench/repos/home-assistant"
DB_PATH = Path("/tmp/ha_b2.db")
VG_BIN  = Path("target/release/verigraph")

# Clone if needed
if not HA_REPO.exists():
    print("Cloning home-assistant (depth=1)...")
    subprocess.run([
        "git", "clone", "--depth=1",
        "https://github.com/home-assistant/core.git",
        str(HA_REPO)
    ], check=True, timeout=600)
else:
    print(f"Using existing clone at {HA_REPO}")

# Count files
py_files = list(HA_REPO.rglob("*.py"))
ts_files = list(HA_REPO.rglob("*.ts"))
print(f"Files: {len(py_files):,} .py + {len(ts_files):,} .ts = {len(py_files)+len(ts_files):,} total")

# Remove stale DB
DB_PATH.unlink(missing_ok=True)

print("\nStarting cold index (this may take several minutes)...")
start = time.perf_counter()

proc = subprocess.run(
    [str(VG_BIN), "index", str(HA_REPO), "--db", str(DB_PATH)],
    capture_output=False,   # show live output
    timeout=3600,
)

elapsed = time.perf_counter() - start
peak_rss_mb = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024

db_size_mb = DB_PATH.stat().st_size / (1024 * 1024) if DB_PATH.exists() else 0

# Stats from DB
files_indexed = edges_indexed = nodes_indexed = 0
if DB_PATH.exists():
    import sqlite3
    c = sqlite3.connect(DB_PATH)
    files_indexed = c.execute("SELECT COUNT(*) FROM files").fetchone()[0]
    nodes_indexed = c.execute("SELECT COUNT(*) FROM nodes").fetchone()[0]
    edges_indexed = c.execute("SELECT COUNT(*) FROM edges").fetchone()[0]
    c.close()

print(f"\n{'='*60}")
print(f"  B2 SCALE TEST — home-assistant")
print(f"{'='*60}")
print(f"  {'Wall-clock time':<30} {elapsed:>8.1f}s")
print(f"  {'Peak RSS (this process)':<30} {peak_rss_mb:>8.1f} MB")
print(f"  {'DB size on disk':<30} {db_size_mb:>8.1f} MB")
print(f"  {'Files indexed':<30} {files_indexed:>8,}")
print(f"  {'Nodes':<30} {nodes_indexed:>8,}")
print(f"  {'Edges':<30} {edges_indexed:>8,}")
print(f"  {'Files/sec throughput':<30} {files_indexed/elapsed:>8.1f}")
print(f"\n  Comparison:")
print(f"  {'Tool':<25} {'Time':>8} {'RSS':>10}")
print(f"  {'-'*45}")
print(f"  {'verigraph':<25} {elapsed:>7.1f}s {peak_rss_mb:>8.1f} MB")
print(f"  {'codebase-memory-mcp':<25} {'~110s':>8} {'~5,000 MB':>10}")
print(f"  {'PipesHub':<25} {'~271s':>8} {'<3,000 MB':>10}")
print(f"  {'Graphify':<25} {'~1880s':>8} {'~10,000 MB':>10}")
print(f"{'='*60}")

os.makedirs("results", exist_ok=True)
result = {
    "repo": "home-assistant/core",
    "wall_clock_seconds": round(elapsed, 1),
    "peak_rss_mb": round(peak_rss_mb, 1),
    "db_size_mb": round(db_size_mb, 1),
    "files_indexed": files_indexed,
    "nodes": nodes_indexed,
    "edges": edges_indexed,
    "files_per_sec": round(files_indexed / elapsed, 1),
}
Path("results/b2_scale_test.json").write_text(json.dumps(result, indent=2))
print(f"\nSaved to results/b2_scale_test.json")

# Cleanup
DB_PATH.unlink(missing_ok=True)
