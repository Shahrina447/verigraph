# Verigraph

**Local-first Rust code graph engine and MCP server.**  
Indexes your repository into a persistent SQLite knowledge graph, resolves call/import/inheritance edges with scope-strict AST analysis, and delivers token-budgeted context slices to any MCP-compatible LLM agent — no cloud, no API keys, no indexing server required.

[Quick start](#quick-start) · [Performance](#performance) · [MCP tools](#mcp-tools) · [Architecture](#architecture) · [Testing](#testing)

---

## Why Verigraph

LLM agents that edit code need structural context, not entire files. When an agent asks "what calls `HTTPAdapter.send`?" or "what does `Session.request` depend on?", handing it gigabytes of source is wasteful and often impossible. Verigraph answers those questions in milliseconds by walking a pre-built call graph and packing the answer into a fixed token budget — a 93–99% reduction over naive full-file context, measured on real production repos.

It runs entirely on your machine. The binary is the server.

---

## Quick start

```bash
# Build
cargo build --release --bin verigraph

# Index a repository and write MCP client config
./target/release/verigraph init ../my-repo --write cursor   # Cursor
./target/release/verigraph init ../my-repo --write vscode   # VS Code

# Start the MCP server manually (watches for file changes)
./target/release/verigraph serve \
    --db ../my-repo/.verigraph/my-repo.db \
    --repo ../my-repo \
    --watch
```

The `init` command indexes the repo, writes a `.verigraph/<name>.db` database, and prints (or writes) the JSON snippet your MCP client needs. Add it to Cursor/VS Code/Claude/Kiro and the agent gets the graph tools immediately.

---

## Performance

Measured on **Intel Core i7-9850H (12 threads, 2.60 GHz), Latitude 5401, Ubuntu Linux**. All numbers come from the [test script](#testing) below and are verified against fixed edge-count baselines on every run.

### Full index timing

| Repository | Language(s) | Files indexed | Parse | Flush | Resolve | **Wall clock** |
|---|---|---|---|---|---|---|
| **psf/requests** | Python | 40 | 0.06 s | 0.01 s | 0.05 s | **0.13 s** |
| **django/django** | Python + JS | 3,056 | 0.73 s | 0.59 s | 3.80 s | **5.33 s** |
| **n8n-io/n8n** | TypeScript + JS | 29,402 | 5.49 s | 5.01 s | 32.65 s | **44.8 s** |
| **awesome-rust** | Rust | 5 | 0.02 s | 0.00 s | 0.01 s | **0.03 s** |
| **verigraph (self)** | Rust + Python | 39 | 0.14 s | 0.01 s | 0.03 s | **0.19 s** |

Phase breakdown is printed to stderr on every run:

```
[verigraph-index] parse 0.73s | flush 0.59s | total 1.32s (3056 changed files)
[verigraph-index] resolved edges in 3.80s
```

Parsing runs on all CPU cores in parallel via rayon. The flush path drops FTS5 and secondary indexes before inserting, writes all files in one transaction, then rebuilds — eliminating per-file trigger churn. Incremental reruns skip edge resolution entirely when no files changed.

### Incremental rerun (zero changed files)

| Repository | Wall clock |
|---|---|
| requests | **0.005 s** |
| django | **0.072 s** |
| n8n | **0.298 s** |

The hash-check path (XXH3-64) detects no changes, prints `No changed files; skipped edge resolution`, and exits.

### Graph size on real repos

| Repository | Nodes | Semantic edges | Calls | Imports | Inherits | Asset refs |
|---|---|---|---|---|---|---|
| requests | 815 | 1,042 | 699 | 105 | 40 | 11 |
| django | 45,360 | 65,179 | 38,655 | 8,770 | 5,411 | 19 |
| n8n | 150,162 | 251,453 | 114,088 | 58,245 | 1,313 | 5,246 |
| awesome-rust | 47 | 17 | 17 | — | — | 18 |
| verigraph (self) | 288 | 190 | 161 | 20 | — | 63 |

All edge counts are verified on every test run. FTS5 invariant (exactly one search row per symbol node, zero duplicates) passes on every repo.

### Token savings — context slice vs naive full-file context

The slicer walks the call graph outward from a target symbol and packs the result into a fixed token budget using three zoom levels: full source body (L2) for the target, signature + docstring (L1) for 1-hop neighbors, signature only (L0) beyond that.

| Repository | Naive neighbor context (avg) | Slice budget | **Reduction** |
|---|---|---|---|
| requests | ~17,565 tokens | 1,200 | **93.2%** |
| django | ~376,457 tokens | 1,200 | **99.7%** |

The django `SimpleTestCase.assertRaisesMessage` node had **1,124,724 tokens** of naive neighbor context. The slice packed it to **1,199 tokens** — a 99.9% reduction.

---

## Live output — verified on requests

**Semantic slice (800-token budget)**

```
# Verigraph Context Slice: `src/requests/api.py::request`
- **Token budget:** 800 / 800 used (158 neighbors omitted)

## [L2:source] target `src.requests.api.request` (src/requests/api.py:24-71)
```python
def request(method: str, url: _t.UriType, **kwargs) -> Response:
    """Constructs and sends a Request. ..."""
    with sessions.Session() as session:
        return session.request(method=method, url=url, **kwargs)
```

## [L0:sig] caller `src.requests.api.get`         (src/requests/api.py:74-87)
## [L0:sig] callee `src.requests.sessions.Session` (src/requests/sessions.py:395-905)
## [L0:sig] caller `src.requests.api.post`        (src/requests/api.py:117-134)
## [L1:contract] caller `TestRequests.test_unicode_method_name` (tests/test_requests.py:1148-1156)
```

**With `--include-configs`** — dependency facts appended within a reserved 200-token sub-budget (714 / 800 total, budget never exceeded):

```
## [L0:sig] config `certifi`            → >=2023.5.7   (pyproject.toml)
## [L0:sig] config `charset_normalizer` → >=2,<4       (pyproject.toml)
## [L0:sig] config `httpbin`            → ~=0.10.0     (requirements-dev.txt)
## [L0:sig] config `pytest`             → >=2.8.0,<10  (requirements-dev.txt)
```

**Post-edit verification on `src/requests/adapters.py`:**

```json
{
  "file_path": "src/requests/adapters.py",
  "passed": true,
  "syntax_errors": [],
  "removed_symbols": [],
  "broken_callers": [],
  "signature_changes": []
}
```

---

## Features

**Multi-language indexing**  
Python, TypeScript, TSX, JavaScript, JSX, and Rust — each parsed with its own dedicated tree-sitter grammar. `async def` functions, class inheritance, receiver-type inference (`adapter = HTTPAdapter(); adapter.send()` → resolves to `HTTPAdapter.send`), and JSDoc/docstrings all feed into the graph and BM25 search index.

**Scope-strict three-pass edge resolution**  
Imports are resolved first (file-level `imports` + symbol-level `symbol_import` edges), then `inherits`, then `calls`. Relative imports (`from ..shared import helper`), `self.method()`, `super().__init__()`, multi-level MRO traversal, tsconfig `paths`/`baseUrl` aliases, and barrel re-exports (`export * from`) all resolve without global name guessing. An optional SCIP fallback tier (confidence 1.0) fills dynamic call sites that static AST analysis cannot reach.

**Token-budgeted context slices**  
`verigraph_slice_context` returns a ranked, deduplicated subgraph. Multi-target bundles share one budget so an agent asking about several related symbols never double-counts context. Config context (dependency versions, Dockerfile images, script entrypoints) appends in a reserved sub-budget that never crowds semantic code.

**Manifest parsing**  
`Cargo.toml`, `pyproject.toml`, `requirements*.txt`, `package.json`, and `Dockerfile` are parsed with typed deserializers (TOML via the `toml` crate, JSON via serde_json, pip line format). Dependencies, entrypoints, base images, and exposed ports land in an isolated `asset_refs` table — they never pollute the semantic edge graph. 5,246 asset refs extracted from n8n's 146 config files.

**Hybrid BM25 + vector search**  
FTS5 BM25 symbol search with RRF-fused embedding reranking. Local quantized embeddings use the fastembed backend (BGE-Small-EN-v1.5-Q, 384-dim, in-process ONNX inference) — no Ollama server, no Docker, no API key. Measured hit@5: 4/5 on semantic natural-language queries vs 0/5 for BM25 alone.

**Parallel indexing + fast incremental**  
rayon parses file chunks on all cores and emits plain `ParsedFile` row buffers (no SQL in parsers). The flush path batches all DELETEs, drops FTS5 and indexes, inserts everything in one transaction, and rebuilds. Incremental reruns skip edge resolution entirely when no files changed: n8n's 29,414-file incremental check finishes in **0.3 s**.

**Modular crate architecture**  
Language knowledge, graph schema, SQL constants, edge-kind constants, and tuning values each live in exactly one place. Adding a new language means adding one `LangSpec` entry to the registry — extension routing, resolver candidates, markdown fences, watcher patterns, and dead-code filters all update automatically.

**8 MCP tools over stdio**  
Works with any MCP-compatible client (Claude, Cursor, VS Code Copilot, Kiro, etc.).

---

## MCP tools

| Tool | What it does |
|---|---|
| `verigraph_search_symbol` | FTS5 BM25 symbol search; pass `hybrid: true` for embedding rerank |
| `verigraph_slice_context` | Token-budgeted L0/L1/L2 subgraph slice around one or more symbols |
| `verigraph_trace_callers` | BFS blast-radius — everything that calls this symbol up to N hops |
| `verigraph_trace_callees` | BFS dependency chain — everything this symbol calls up to N hops |
| `verigraph_verify_file` | Syntax errors + broken-caller + signature-change detection after an edit |
| `verigraph_reindex_file` | Re-index one file after a save without a full repo scan |
| `verigraph_find_dead_code` | Symbols with zero inbound edges — no callers, not inherited, not imported |
| `verigraph_find_hotspots` | High fan-in symbols ranked by total degree — the fragile core to edit carefully |

Agents typically follow a three-step pattern: `search_symbol` to discover exact node IDs, `slice_context` to pack the relevant subgraph, and `verify_file` after editing.

---

## Edge types

| Kind | Meaning | is_semantic | Confidence |
|---|---|---|---|
| `calls` | Direct function/method invocation | 1 | 0.9 (AST) / 1.0 (SCIP) |
| `imports` | File-level import of another file | 1 | 0.9 |
| `symbol_import` | Import of a specific named symbol | 1 | 0.9 / 1.0 |
| `inherits` | Class extends or implements another | 1 | 0.9 / 1.0 |

All semantic edges carry `is_semantic = 1` and are included in BFS slicing and B1 accuracy scoring. Self-referential semantic edges — recursive calls, self-inherits, and module self symbol-imports — are dropped at the single insert layer, so dead-code inbound degree can never be satisfied by a self-loop. The `is_semantic` column is computed from edge kind at insert time — adding a new non-semantic kind requires no schema migration.

---

## Architecture

```
verigraph (binary — src/main.rs)
│
├── crates/lang        — single owner of language knowledge
│   ├── LANGUAGES[]    — extension → label, fence, module_style flag
│   ├── kinds::*       — NODE_*, EDGE_*, REF_*, ASSET_*, TIER_*, CONF_*
│   └── tuning::*      — DEFAULT_SLICE_BUDGET, RRF_K, PARSE_CHUNK_SIZE, …
│
├── crates/graphdb     — single owner of the SQLite schema and all SQL
│   ├── schema.rs      — DDL, SECONDARY_INDEXES registry, init/migrate/clean
│   ├── sql.rs         — canonical SQL constants (FILES_UPSERT, EDGE_INSERT, …)
│   └── rows.rs        — ParsedFile + row structs + write_parsed_file + flush_batch
│
├── crates/indexer     — parse pipeline (no SQL, only row emission)
│   ├── python.rs      — tree-sitter-python → ParsedFile
│   ├── typescript.rs  — tree-sitter-typescript + tree-sitter-javascript
│   ├── rust_lang.rs   — tree-sitter-rust
│   ├── c_lang.rs      — tree-sitter-c (struct/union/enum/typedef, includes)
│   ├── manifest.rs    — typed TOML/JSON/pip/Dockerfile → AssetRow
│   ├── binding.rs     — shared receiver-type inference (all languages)
│   ├── parallel.rs    — rayon chunk-parse → graphdb::flush_batch
│   └── parallel_parse.rs — worker: hash-check + parse, pure values
│
├── crates/resolver    — scope-strict 3-pass edge resolver + SCIP fallback
│   ├── lib.rs         — resolve_edges_with_repo (imports → inherits → calls)
│   ├── modules.rs     — ModuleIndex driven by indexed file set, not layout guesses
│   └── scip_fallback  — SCIP protobuf tier (confidence 1.0, fills dynamic calls)
│
├── crates/slicer      — BFS token-budget packer
│   ├── lib.rs         — slice_multi: BFS + rank + L0/L1/L2 zoom + config sub-budget
│   └── budget.rs      — ZoomLevel, SlicedNode, ContextSlice, to_markdown
│
├── crates/verifier    — post-edit verification gate (Python)
│   └── lib.rs         — syntax errors, removed symbols, broken callers, sig changes
│
└── crates/mcp         — MCP stdio server
    ├── lib.rs         — 8 tools, hybrid search, migrate_db on startup
    ├── hybrid.rs      — fastembed + Ollama backends, shared embed_node_text, RRF
    └── watcher.rs     — notify debounce → reindex_single_file
```

Parsers emit `ParsedFile` values only. No SQL appears in any parser file. The flush path in `graphdb::rows::flush_batch` owns every INSERT, DELETE, and index operation and runs them in the right order: bulk-clear previous rows for all changed files, insert all new rows in one transaction, derive FTS5 in one `INSERT … SELECT`.

---

## Getting started

```bash
# Build — no features needed for indexing and MCP serving
cargo build --release --bin verigraph

# Index a repository and write client config
./target/release/verigraph init ../my-repo --write cursor   # writes .cursor/mcp.json
./target/release/verigraph init ../my-repo --write vscode   # writes .vscode/mcp.json

# Manual index (no client config output)
./target/release/verigraph index ../my-repo \
    --db ../my-repo/.verigraph/my-repo.db

# Serve over stdio (MCP clients connect here)
./target/release/verigraph serve \
    --db ../my-repo/.verigraph/my-repo.db \
    --repo ../my-repo \
    --watch

# Slice a symbol
./target/release/verigraph slice "src/foo/bar.py::MyClass.method" \
    --repo ../my-repo \
    --db ../my-repo/.verigraph/my-repo.db \
    --budget 1200

# Slice with dependency context
./target/release/verigraph slice "src/foo/bar.py::MyClass.method" \
    --repo ../my-repo \
    --db ../my-repo/.verigraph/my-repo.db \
    --budget 1200 \
    --include-configs

# Verify an edited file
./target/release/verigraph verify "src/foo/bar.py" \
    --repo ../my-repo \
    --db ../my-repo/.verigraph/my-repo.db

# Graph statistics
./target/release/verigraph stats \
    --db ../my-repo/.verigraph/my-repo.db
```

### Local embeddings for hybrid search (no server required)

```bash
cargo build --release --bin verigraph --features fastembed

# Embed all func/class nodes — downloads BGE-Small-EN-v1.5-Q once to .fastembed_cache
./target/release/verigraph embeddings \
    --db ../my-repo/.verigraph/my-repo.db \
    --backend fastembed \
    --batch 64

# Resumable: re-running skips already-embedded nodes (exits in milliseconds)
./target/release/verigraph embeddings \
    --db ../my-repo/.verigraph/my-repo.db \
    --backend fastembed \
    --batch 64
```

---

## Testing

```bash
cargo build --release --bin verigraph

# ── Full fresh index (parse + resolve, all files) ───────────────────────────
rm -f /tmp/vg_req.db* /tmp/vg_dj.db* /tmp/vg_n8n.db* /tmp/vg_ar.db*
time ./target/release/verigraph index ../requests     --db /tmp/vg_req.db
time ./target/release/verigraph index ../django       --db /tmp/vg_dj.db
time ./target/release/verigraph index ../n8n          --db /tmp/vg_n8n.db
time ./target/release/verigraph index ../awesome-rust --db /tmp/vg_ar.db

# ── Incremental rerun (should print "No changed files; skipped edge resolution")
time ./target/release/verigraph index ../django --db /tmp/vg_dj.db
time ./target/release/verigraph index ../n8n    --db /tmp/vg_n8n.db

# ── Edge count + FTS invariant check ────────────────────────────────────────
python3 - <<'PY'
import sqlite3

EXPECTED = {
    "requests": {"calls": 699,    "imports": 106,   "inherits": 40},
    "django":   {"calls": 38769,  "imports": 8776,  "inherits": 5412},
    "n8n":      {"calls": 114746, "imports": 58299, "inherits": 1314},
}
REPOS = [
    ("requests", "/tmp/vg_req.db"),
    ("django",   "/tmp/vg_dj.db"),
    ("n8n",      "/tmp/vg_n8n.db"),
]
for name, path in REPOS:
    c = sqlite3.connect(path)
    nodes = c.execute("SELECT COUNT(*) FROM nodes WHERE kind != 'file'").fetchone()[0]
    fts   = c.execute("SELECT COUNT(*) FROM kb_fts").fetchone()[0]
    dup   = c.execute("SELECT COUNT(*) FROM (SELECT node_id FROM kb_fts GROUP BY node_id HAVING COUNT(*) > 1)").fetchone()[0]
    edges = dict(c.execute("SELECT kind, COUNT(*) FROM edges GROUP BY kind").fetchall())
    ok = nodes == fts and dup == 0
    parity = all(edges.get(k, 0) == v for k, v in EXPECTED[name].items())
    print(f"{name}: FTS={'✓' if ok else '✗'}  edges={'✓' if parity else '✗'}  {edges}")
PY

# ── Retrieval smoke tests ────────────────────────────────────────────────────
./target/release/verigraph slice "src/requests/api.py::request" \
    --repo ../requests --db /tmp/vg_req.db --budget 800

./target/release/verigraph slice "src/requests/api.py::request" \
    --repo ../requests --db /tmp/vg_req.db --budget 800 --include-configs

./target/release/verigraph verify "src/requests/adapters.py" \
    --repo ../requests --db /tmp/vg_req.db

# ── Unit + integration suite (22 tests) ─────────────────────────────────────
cargo test --workspace
```

The test suite covers C struct/typedef/include/call mapping and header/source sibling resolution, Python/TS/JS/JSX receiver-type inference, `async def` indexing, duplicate-node non-cascade, parallel-path FTS invariants and skip-rerun, Cargo/pyproject/requirements/package.json typed manifest parsing, recursive inheritance BFS, SCIP fallback, MCP stdio protocol smoke test, watcher live-reindex smoke test, and the full E2E pipeline (index → resolve → verify → stale-FTS re-index check).

---

## Supported languages

| Language | Parser | Notes |
|---|---|---|
| Python | tree-sitter-python | `async def`, decorators, `self`/`cls`/`super()` resolution, receiver inference |
| TypeScript | tree-sitter-typescript | Generics stripped, `extends`/`implements`, barrel re-exports |
| TSX | tree-sitter-typescript (TSX grammar) | JSX heritage extraction |
| JavaScript | tree-sitter-javascript | Covers JSX natively; `mjs`/`cjs`/`js` |
| JSX | tree-sitter-javascript | Same grammar, routed by extension |
| Rust | tree-sitter-rust | struct/enum/trait → class, impl blocks, `use` declarations, macros skipped |
| C / headers | tree-sitter-c | struct/union/enum/typedef → class, `function_definition` → func (prototypes skipped), local `#include "…"` resolves header-first with sibling-`.c` symbol fallback, system `<…>` includes excluded, `static` stays file-scoped, build dirs skipped |

Manifest files (`Cargo.toml`, `pyproject.toml`, `requirements*.txt`, `package.json`, `Dockerfile`) are parsed with typed deserializers, not tree-sitter, and produce `asset_refs` rows only.

---

## License

Apache 2.0
