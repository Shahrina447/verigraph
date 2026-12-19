#!/usr/bin/env python3
"""Head-to-head comparison: FTS5/BM25 (hybrid=false) vs RRF + BGESmallENV15Q (hybrid=true)."""
import json
import subprocess
import time

SUITES = [
    (
        "requests",
        "../requests/.verigraph/requests.db",
        "../requests",
        [
            ("where is TLS certificate verification handled?", "cert_verify"),
            ("how are cookies converted from a dict to a jar?", "cookiejar_from_dict"),
            ("HTTP basic authentication header encoding", "HTTPBasicAuth"),
            ("retry or send a prepared request over an adapter", "HTTPAdapter.send"),
            ("bypass proxy rules for local hosts", "should_bypass_proxies"),
        ],
    ),
    (
        "django",
        "../django/.verigraph/django.db",
        "../django",
        [
            ("CSRF token validation middleware", "CsrfViewMiddleware"),
            ("reverse URL lookup from view name to path", "reverse"),
            ("mark HTML string as safe from escaping", "mark_safe"),
            ("run a management command programmatically", "call_command"),
            ("redirect user response helper", "HttpResponseRedirect"),
        ],
    ),
]

def run_suite(name, db_path, repo_path, queries):
    proc = subprocess.Popen(
        ["verigraph", "serve", "--db", db_path, "--repo", repo_path],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    def rpc(msg_id, method, params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        return json.loads(proc.stdout.readline())

    rpc(1, "initialize", {
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "bench-hybrid", "version": "0.1"},
    })

    print(f"\n=== {name} ===")
    print(f"{'Query':<48} | {'Expected':<22} | {'BM25':>6} | {'Hybrid':>6} | {'ms(B/H)':>11}")
    print("-" * 105)

    req_id = 2
    bm25_hits = hybrid_hits = 0
    for q, target in queries:
        results = {}
        times = {}
        for mode in (False, True):
            t0 = time.perf_counter()
            resp = rpc(req_id, "tools/call", {
                "name": "verigraph_search_symbol",
                "arguments": {"query": q, "hybrid": mode, "limit": 5},
            })
            times[mode] = (time.perf_counter() - t0) * 1000
            req_id += 1
            text = resp.get("result", {}).get("content", [{}])[0].get("text", "[]")
            items = json.loads(text)
            rank = next(
                (i + 1 for i, it in enumerate(items) if target in it.get("node_id", "") or target in it.get("qualified_name", "")),
                None,
            )
            results[mode] = rank

        if results[False] is not None: bm25_hits += 1
        if results[True] is not None: hybrid_hits += 1
        b_str = f"@{results[False]}" if results[False] else "miss"
        h_str = f"@{results[True]}" if results[True] else "miss"
        print(f"{q:<48} | {target:<22} | {b_str:>6} | {h_str:>6} | {times[False]:>4.0f}/{times[True]:<4.0f}ms")

    print(f"Hit@5: BM25 {bm25_hits}/{len(queries)} | Hybrid {hybrid_hits}/{len(queries)}")
    proc.terminate()
    proc.wait(timeout=3)

for suite in SUITES:
    run_suite(*suite)
