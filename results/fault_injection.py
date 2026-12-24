"""
Fault-injection test for verigraph_verify_file.

Steps:
1. Find 15 functions in requests that have ≥1 inbound call edge (real callers).
2. For each, apply one of two mutations to a scratch copy:
   - DELETE: remove the function body entirely (symbol removed)
   - RENAME_SIG: change a parameter name (signature change)
3. Run verify_python_file on the mutated file.
4. Record: detected (broken callers or sig_changes found) vs missed.
5. Also run verify on 10 UNMODIFIED files → measure False Alarm Rate.

Usage: cd ~/verigraph && python3 results/fault_injection.py
"""
import json, os, re, shutil, sqlite3, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent.parent))

REPO   = Path.home() / "codegraph-bench/repos/requests"
DB     = Path("requests.db")
VG_BIN = Path("target/release/verigraph")

conn = sqlite3.connect(DB)

# ── 1. Find functions with ≥1 inbound call edge ──────────────────────────────
targets = conn.execute("""
    SELECT n.id, n.file_path, n.name, n.qualified_name,
           n.start_line, n.end_line, n.kb_l0_sig,
           COUNT(e.src_id) AS callers
    FROM nodes n
    JOIN edges e ON e.dst_id = n.id AND e.kind = 'calls'
    WHERE n.kind = 'func'
      AND n.file_path LIKE 'src/%.py'
      AND n.end_line - n.start_line > 3
    GROUP BY n.id
    HAVING callers >= 1
    ORDER BY callers DESC
    LIMIT 15
""").fetchall()

print(f"Found {len(targets)} target functions with real callers\n")

# ── Helpers ──────────────────────────────────────────────────────────────────

def run_verify(repo_root: Path, db_path: Path, rel_path: str) -> dict:
    import subprocess
    result = subprocess.run(
        [str(VG_BIN), "verify", rel_path,
         "--repo", str(repo_root), "--db", str(db_path)],
        capture_output=True, text=True, timeout=10
    )
    try:
        return json.loads(result.stdout)
    except Exception:
        return {}

def delete_function(source: str, start_line: int, end_line: int) -> str:
    """Remove a function by replacing it with a one-liner placeholder."""
    lines = source.splitlines(keepends=True)
    if start_line < 1 or end_line > len(lines):
        return source
    # Keep everything before start and after end
    deleted = lines[:start_line - 1] + lines[end_line:]
    return "".join(deleted)

def rename_param(source: str, sig: str, start_line: int) -> str:
    """Rename first parameter in the function signature."""
    lines = source.splitlines(keepends=True)
    if start_line < 1 or start_line > len(lines):
        return source
    # Simple rename: append _BROKEN to first parameter name
    line = lines[start_line - 1]
    # Match `def name(param, ...` and rename first param
    mutated = re.sub(
        r'(def\s+\w+\s*\()(\w+)',
        lambda m: m.group(1) + m.group(2) + '_BROKEN',
        line, count=1
    )
    lines[start_line - 1] = mutated
    return "".join(lines)

# ── 2. Run fault injection ────────────────────────────────────────────────────

results = []
scratch_db = Path(tempfile.mktemp(suffix=".db"))
scratch_repo = Path(tempfile.mkdtemp(prefix="vg_fault_"))

try:
    # Copy repo and DB to scratch
    shutil.copytree(REPO, scratch_repo / "repo", symlinks=True)
    shutil.copy(DB, scratch_db)
    repo = scratch_repo / "repo"

    for i, (node_id, file_path, name, qname, start_line, end_line, sig, callers) in enumerate(targets):
        mutation = "DELETE" if i % 2 == 0 else "RENAME_SIG"
        full_path = repo / file_path
        if not full_path.exists():
            continue

        original = full_path.read_text()
        try:
            if mutation == "DELETE":
                mutated = delete_function(original, start_line, end_line)
            else:
                mutated = rename_param(original, sig, start_line)

            if mutated == original:
                continue

            full_path.write_text(mutated)
            report = run_verify(repo, scratch_db, file_path)
            full_path.write_text(original)  # restore

            detected = (
                len(report.get("broken_callers", [])) > 0 or
                len(report.get("signature_changes", [])) > 0 or
                len(report.get("removed_symbols", [])) > 0
            )

            results.append({
                "function": qname,
                "file": file_path,
                "mutation": mutation,
                "callers": callers,
                "detected": detected,
                "broken_callers": len(report.get("broken_callers", [])),
                "sig_changes": len(report.get("signature_changes", [])),
                "removed_symbols": len(report.get("removed_symbols", [])),
                "passed": report.get("passed", True),
            })
            status = "✓ DETECTED" if detected else "✗ MISSED"
            print(f"  [{mutation:10s}] {name:30s} callers={callers}  {status}")

        except Exception as e:
            full_path.write_text(original)
            print(f"  ERROR on {name}: {e}")

    # ── 3. False Alarm Rate: run verify on 10 unmodified files ──────────────
    print("\n── False Alarm Rate (unmodified files) ──")
    clean_files = conn.execute("""
        SELECT DISTINCT file_path FROM nodes
        WHERE file_path LIKE 'src/%.py'
        LIMIT 10
    """).fetchall()

    false_alarms = 0
    for (fp,) in clean_files:
        report = run_verify(repo, scratch_db, fp)
        alarm = not report.get("passed", True)
        if alarm:
            false_alarms += 1
            print(f"  FALSE ALARM: {fp}")
        else:
            print(f"  OK: {fp}")

    # ── 4. Summary ────────────────────────────────────────────────────────────
    total = len(results)
    detected = sum(1 for r in results if r["detected"])
    detection_rate = 100 * detected / total if total else 0
    fa_rate = 100 * false_alarms / len(clean_files) if clean_files else 0

    print(f"\n{'='*55}")
    print(f"  FAULT INJECTION SUMMARY")
    print(f"{'='*55}")
    print(f"  Functions tested   : {total}")
    print(f"  Detected           : {detected}")
    print(f"  Missed             : {total - detected}")
    print(f"  Detection Rate     : {detection_rate:.1f}%")
    print(f"  False Alarm Rate   : {fa_rate:.1f}%  ({false_alarms}/{len(clean_files)} clean files)")
    print(f"{'='*55}")

    # By mutation type
    for mut in ("DELETE", "RENAME_SIG"):
        sub = [r for r in results if r["mutation"] == mut]
        det = sum(1 for r in sub if r["detected"])
        print(f"  {mut:12s}: {det}/{len(sub)} detected")

    # Save
    os.makedirs("results", exist_ok=True)
    summary = {
        "total_injected": total,
        "detected": detected,
        "detection_rate_pct": round(detection_rate, 1),
        "false_alarm_rate_pct": round(fa_rate, 1),
        "by_mutation": {
            m: {
                "detected": sum(1 for r in results if r["mutation"]==m and r["detected"]),
                "total": sum(1 for r in results if r["mutation"]==m)
            }
            for m in ("DELETE", "RENAME_SIG")
        },
        "detail": results,
    }
    Path("results/fault_injection.json").write_text(json.dumps(summary, indent=2))
    print(f"\nSaved to results/fault_injection.json")

finally:
    shutil.rmtree(scratch_repo, ignore_errors=True)
    scratch_db.unlink(missing_ok=True)
