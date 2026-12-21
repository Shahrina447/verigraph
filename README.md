# Verigraph

**Local-first code graph engine and MCP server.**  
Indexes your repository into a SQLite knowledge graph, resolves call/import/inheritance edges with scope-strict AST analysis, and serves a token-budgeted context slice to any MCP-compatible LLM agent — no cloud, no API keys, no indexing server required.

---

## Why it exists

LLM agents that edit code need to know *what calls what* without being handed entire files. Verigraph answers queries like "what does `HTTPAdapter.send` call, and who calls it?" in milliseconds, packing the answer into a token-budgeted Markdown slice instead of the multi-megabyte file dump a naive RAG system would produce.

---

## Benchmarks — measured on real repositories

All numbers were recorded on an **Intel Core i7-9850H (12 threads, 2.60 GHz), Latitude 5401, Ubuntu Linux** using the commands in the [test script](#testing) below. Every edge count was verified against a fixed expected baseline; every FTS invariant (exactly one search row per symbol node, zero duplicates) passed on every repo.

### Indexing speed

| Repository | Language(s) | Files | Full index + resolve | Incremental rerun |
|---|---|---|---|---|
| **psf/requests** | Python | 40 | **0.13 s** | 0.005 s |
| **django/django** | Python + JS | 3,056 | **5.33 s** | 0.072 s |
| **n8n-io/n8n** | TypeScript + JS | 29,414 | **44.8 s** | 0.298 s |
| **awesome-rust** | Rust | 5 | **0.03 s** | — |
| **verigraph (self)** | Rust + Python | 39 | **0.19 s** | — |

Phase breakdown printed to stderr on every run, e.g. for django:

```
[verigraph-index] parse 0.73s | flush 0.59s | total 1.32s (3056 changed files)
[verigraph-index] resolved edges in 3.80s
```

Parsing runs on all CPU cores in parallel (rayon). The SQLite flush drops FTS5 and secondary indexes before inserting, inserts all files in one transaction, then rebuilds — eliminating per-file trigger churn. Incremental reruns skip edge resolution entirely when no files changed.

### Graph size on real repos

| Repository | Nodes | Semantic edges | Calls | Imports | Inherits | Asset refs |
|---|---|---|---|---|---|---|
| requests | 815 | 1,043 | 699 | 106 | 40 | 11 |
| django | 45,360 | 65,300 | 38,769 | 8,776 | 5,412 | 19 |
| n8n | 150,210 | 252,221 | 114,746 | 58,299 | 1,314 | 5,246 |
| awesome-rust | 47 | 17 | 17 | — | — | 18 |
| verigraph | 288 | 190 | 161 | 20 | — | 63 |

### Token savings — context slice vs naive full-file context

The slicer packs a BFS subgraph centered on the target symbol into a fixed token budget using a three-level zoom: full source body (L2) for the target, signature + docstring (L1) for 1-hop neighbors, signature only (L0) beyond that. Measured on the most-connected symbols in each repo:

| Repository | Naive neighbor context (avg) | Slice budget | Avg reduction |
|---|---|---|---|
| requests | ~17,565 tokens | 1,200 | **93.2%** |
| django | ~376,457 tokens | 1,200 | **99.7%** |

The django `SimpleTestCase.assertRaisesMessage` node had 1,124,724 tokens of naive neighbor context; the slice packed it to 1,199 tokens — a **99.9% reduction**.

### Live verification output — `requests` smoke test

```
# Verigraph Context Slice: `src/requests/api.py::request`
- **Token budget:** 800 / 800 used (158 neighbors omitted)

## [L2:source] target `src.requests.api.request` (src/requests/api.py:24-71)
...full function body with docstring...

## [L0:sig] caller `src.requests.api.get`      (src/requests/api.py:74-87)
## [L0:sig] callee `src.requests.sessions.Session` (src/requests/sessions.py:395-905)
## [L0:sig] caller `src.requests.api.post`     (src/requests/api.py:117-134)
```

With `--include-configs` the slice appends dependency facts from `pyproject.toml` and `requirements-dev.txt` within a reserved 200-token sub-budget (714 / 800 total — budget never exceeded):

```
## [L0:sig] config `certifi`   → >=2023.5.7  (pyproject.toml)
## [L0:sig] config `pytest`    → >=2.8.0,<10 (requirements-dev.txt)
```

Post-edit verification on `src/requests/adapters.py`:

```json
{ "passed": true, "syntax_errors": [], "removed_symbols": [],
  "broken_callers": [], "signature_changes": [] }
```

---

## Features

**Multi-language indexing**
Python, TypeScript, TSX, JavaScript, JSX, Rust — parsed with dedicated tree-sitter grammars. `async def`, class inheritance, receiver-type inference (`adapter = HTTPAdapter(); adapter.send()` → resolves to `HTTPAdapter.send`), and JSDoc/docstrings all feed into the graph and BM25 search index.

**Scope-strict edge resolution**
Three-pass resolver: imports first (file-level `imports` + symbol-level `symbol_import` edges), then `inherits`, then `calls`. Relative imports (`from ..shared import helper`), `self.method()`, `super().__init__()`, multi-level MRO traversal, tsconfig `paths`/`baseUrl` aliases, and barrel re-exports (`export * from`) all resolve without global name guessing. Optional SCIP fallback tier (confidence 1.0) fills dynamic call sites that static AST analysis cannot reach.

**Token-budgeted context slices**
`verigraph_slice_context` returns a ranked, deduplicated subgraph. Multi-target bundles share one budget so agents asking about several symbols at once never double-count. Config context (dependency versions, Dockerfile images, script entrypoints) appends in a separate sub-budget and never crowds semantic code.

**Manifest parsing**
`Cargo.toml`, `pyproject.toml`, `requirements*.txt`, `package.json`, and `Dockerfile` are parsed with typed deserializers (TOML, serde_json, pip line format). Dependencies, entrypoints, base images, and exposed ports land in an isolated `asset_refs` table — they never pollute the semantic edge graph. 5,246 asset refs on n8n's 146 package.json and Dockerfile files.

**Hybrid BM25 + vector search**
FTS5 BM25 search with an RRF-fused embedding rerank. Local quantized embeddings via fastembed (BGE-Small-EN-v1.5-Q, 384 dim, in-process ONNX — no Ollama server required). Measured hit@5: 4/5 on both repos tested, vs 0/5 for BM25 alone on semantic queries.

**Incremental re-index + live watcher**
XXH3-64 content hashing skips unchanged files. The file watcher debounces saves across all indexed languages and manifests and re-resolves only when something actually changed. Incremental rerun of the full n8n repo (29,414 files, zero changes): **0.3 s**.

**8 MCP tools**
`verigraph_search_symbol`, `verigraph_slice_context`, `verigraph_trace_callers`, `verigraph_trace_callees`, `verigraph_verify_file`, `verigraph_reindex_file`, `verigraph_find_dead_code`, `verigraph_find_hotspots` — all accessible to any MCP-compatible agent (Claude, Cursor, VS Code Copilot, etc.).

---

## Architecture

```
verigraph (binary)
├── crates/lang        — language registry, node/edge kind constants, all tuning values
├── crates/graphdb     — SQLite schema, canonical SQL, row types, flush_batch writer
├── crates/indexer     — parallel parse pipeline → ParsedFile row buffers
│   ├── python.rs      — tree-sitter-python
│   ├── typescript.rs  — tree-sitter-typescript + tree-sitter-javascript
│   ├── rust_lang.rs   — tree-sitter-rust
│   ├── manifest.rs    — Cargo/pyproject/requirements/package.json/Dockerfile
│   └── parallel.rs    — rayon chunk-parse → graphdb::flush_batch
├── crates/resolver    — scope-strict 3-pass resolver + SCIP fallback
│   └── modules.rs     — ModuleIndex (file-set driven, no hardcoded layout guesses)
├── crates/slicer      — BFS token-budget packer, L0/L1/L2 zoom, config sub-budget
├── crates/verifier    — post-edit syntax + broken-caller gate (Python)
└── crates/mcp         — rmcp stdio server, hybrid search, fastembed/Ollama backends
```

Parsers emit plain `ParsedFile` value structs (no SQL). The flush path holds all SQL: three bulk DELETEs clear the previous state for every changed file at once, then one transaction inserts all files → nodes → imports → refs → assets, drops FTS5, rebuilds it in one `INSERT … SELECT`, and recreates secondary indexes. This keeps both the parse phase (parallel) and the flush phase (serial SQLite) fast at any repo size.

---

## Getting started

```bash
# Build (plain — no embedding features)
cargo build --release --bin verigraph

# Index a repo and get the MCP client config
./target/release/verigraph init ../my-repo --write cursor
# or for VS Code:
./target/release/verigraph init ../my-repo --write vscode

# Index only (no config output)
./target/release/verigraph index ../my-repo --db my-repo.db

# Start the MCP server manually
./target/release/verigraph serve --db my-repo.db --repo ../my-repo --watch

# Slice a symbol
./target/release/verigraph slice "src/foo/bar.py::MyClass.my_method" \
    --repo ../my-repo --db my-repo.db --budget 1200

# Verify an edited file
./target/release/verigraph verify "src/foo/bar.py" \
    --repo ../my-repo --db my-repo.db

# Check graph stats
./target/release/verigraph stats --db my-repo.db
```

### With local embeddings (no server required)

```bash
cargo build --release --bin verigraph --features fastembed

./target/release/verigraph embeddings \
    --db my-repo.db --backend fastembed --batch 64
# Model downloads once to ./.fastembed_cache; subsequent runs skip embedded nodes.
```

---

## MCP tool reference

| Tool | Purpose |
|---|---|
| `verigraph_search_symbol` | FTS5 BM25 symbol search with optional embedding rerank (`hybrid: true`) |
| `verigraph_slice_context` | Token-budgeted L0/L1/L2 subgraph slice around one or more symbols |
| `verigraph_trace_callers` | BFS blast-radius: everything that calls this symbol up to N hops |
| `verigraph_trace_callees` | BFS dependency chain: everything this symbol calls up to N hops |
| `verigraph_verify_file` | Syntax errors + broken-caller + signature-change detection after an edit |
| `verigraph_reindex_file` | Re-index a single file without a full repo scan |
| `verigraph_find_dead_code` | Symbols with zero inbound edges (no callers, not inherited, not imported) |
| `verigraph_find_hotspots` | High fan-in symbols ranked by total degree — fragile core symbols to edit carefully |

---

## Testing

```bash
# Build
cargo build --release --bin verigraph

# Full fresh index across all repos
rm -f /tmp/vg_req.db* /tmp/vg_dj.db* /tmp/vg_n8n.db*
time ./target/release/verigraph index ../requests     --db /tmp/vg_req.db
time ./target/release/verigraph index ../django       --db /tmp/vg_dj.db
time ./target/release/verigraph index ../n8n          --db /tmp/vg_n8n.db

# Incremental rerun (should print "No changed files; skipped edge resolution")
time ./target/release/verigraph index ../django --db /tmp/vg_dj.db

# Parity + FTS invariant check
python3 scripts/check_parity.py  # or see test script in CONTRIBUTING

# Unit + integration suite (20 tests)
cargo test --workspace
```

The test suite covers: Python/TS/JS/JSX receiver type inference, async function indexing, duplicate-node non-cascade, parallel-path FTS invariants and skip-rerun, Cargo/pyproject/requirements/package.json manifest typed parsing, recursive inheritance resolution, SCIP fallback, MCP stdio protocol, and the full E2E pipeline (index → resolve → verify → re-index stale FTS check).

---

## Edge types

| Kind | Meaning | Confidence |
|---|---|---|
| `calls` | Direct function/method call | 0.9 (AST) / 1.0 (SCIP) |
| `imports` | File imports another file | 0.9 |
| `symbol_import` | File imports a specific symbol | 0.9 / 1.0 |
| `inherits` | Class extends/implements another | 0.9 / 1.0 |

All semantic edges carry `is_semantic = 1`. Non-semantic edges (future: `references`, `configures`) will carry `is_semantic = 0` and are excluded from B1 accuracy scoring and BFS slicing by default.

---

## License

Apache 2.0
