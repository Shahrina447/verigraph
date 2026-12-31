# Verigraph

Verigraph is a local Rust code graph indexer and MCP server. It parses source files into a SQLite graph, resolves selected import, inheritance, and call relationships, and provides tools for symbol search, context slicing, tracing, and post-edit checks. Indexing and serving run locally; the MCP transport uses stdio.

## Current scope

- **Indexed source:** Python (`.py`); TypeScript (`.ts`, `.tsx`); JavaScript (`.js`, `.mjs`, `.cjs`, `.jsx`); Rust (`.rs`); and C (`.c`, `.h`). Parsing is tree-sitter based.
- **Manifest data:** `Cargo.toml`, `pyproject.toml`, `package.json`, `Dockerfile`, and files named `requirements*.txt` are indexed as configuration assets.
- **Storage:** SQLite, including FTS5 for symbol search. Application data contains a central `registry.db` plus one graph database per canonical repository under `repos/repo-<hash>.db`. Linux uses `$XDG_DATA_HOME/verigraph` or `~/.local/share/verigraph`, macOS uses `~/Library/Application Support/verigraph`, and Windows uses `%LOCALAPPDATA%\verigraph\data`. Cache directories are not used for the active database. Pass `--db PATH` to override the project database location.
- **Serving:** an MCP server over stdio. There is no HTTP graph API in this repository.
- **Web UI:** `ui/` contains a Next.js starter page and unconnected graph-viewer components. It is not currently a usable Verigraph UI. The components import `@xyflow/react`, which is absent from `ui/package.json` and its lockfile.
- **Verification:** the verifier parses Python, JavaScript, JSX, TypeScript, and TSX files. It compares an edited file with a preserved baseline snapshot to report syntax issues, removed or renamed symbols, call-arity and constructor changes, keyword-parameter incompatibilities, and broken local imports. It does not itself run tests or update the index.

The implementation is static analysis, not a compiler or language server. Dynamic dispatch, reflection, generated code, macro expansion, and unresolved or ambiguous references can result in missing or approximate graph edges. SCIP can add resolved facts when an external `.scip` index is supplied.

## Build

Requirements: a Rust toolchain that supports edition 2024. The workspace builds the CLI binary named `verigraph`.

```sh
cargo build --release --bin verigraph
```

Optional features:

| Feature | Effect |
|---|---|
| `fastembed` | Adds the in-process fastembed backend and the `embeddings` command. The model is downloaded/cached when first used. |
| `embeddings` | Adds the Ollama HTTP embedding backend and the `embeddings` command. Requires a reachable local Ollama endpoint for embedding operations. |
| `exact-tokens` | Uses `cl100k_base` tokenization in the slicer. Without it, token counts use a character-length heuristic (`ceil(bytes / 4)`). |

For example, build with local embeddings enabled:

```sh
cargo build --release --bin verigraph --features fastembed
```

## Quick start

Index a repository and print an MCP client configuration:

```sh
./target/release/verigraph init /path/to/repository
```

By default this creates the repository's SQLite database in OS application data, outside the target repository, and registers it in the central registry. To write a client config file directly:

```sh
./target/release/verigraph init /path/to/repository --write cursor
./target/release/verigraph init /path/to/repository --write vscode
```

The `init` command writes `.cursor/mcp.json` or `.vscode/mcp.json` respectively. It indexes and resolves the repository before printing or writing configuration. It does not accept a SCIP index argument.

To index and serve manually:

```sh
./target/release/verigraph index /path/to/repository

./target/release/verigraph serve \
  --repo /path/to/repository \
  --watch
```

Both commands resolve the same default application-data database from the repository path. Use `--db /path/to/database.db` on both commands when you want a custom project database location.

`serve` expects an existing database. It performs schema migration before starting but does not run a repository index on startup. MCP clients start this process and communicate with it through stdio.

## CLI commands

| Command | Purpose |
|---|---|
| `init [REPO] [--db PATH] [--write cursor\|vscode]` | Index a repository, resolve edges, and print or write client configuration. `REPO` defaults to `.`. |
| `projects` | List repositories and project database paths in the local Verigraph registry. |
| `index REPO [--db PATH] [--scip FILE]` | Incrementally index files, resolve static edges when files changed, and optionally apply SCIP resolution. |
| `serve --repo PATH [--db PATH] [--scip FILE] [--watch]` | Run the MCP stdio server; optionally apply SCIP facts on startup and watch for file changes. |
| `slice NODE_ID --repo PATH [--db PATH] [--budget N] [--hops N] [--json] [--include-configs]` | Print a token-budgeted graph context slice as Markdown or JSON. |
| `verify FILE --repo PATH [--db PATH]` | Run cross-language post-edit verification against the indexed state. |
| `stats [--repo PATH] [--db PATH]` | Print file, node, edge, import, unresolved-reference, asset, and kind counts for the repository (default `.`). |
| `count-tokens INPUT` | Count `cl100k_base` tokens in a text file; requires a build with `--features exact-tokens`. |
| `export-bench [--repo PATH] [--db PATH] [--out PATH]` | Export graph edges as JSON for evaluation workflows. |
| `embeddings [--repo PATH] [--db PATH] [--backend fastembed\|ollama] [--batch N]` | Build embeddings for the repository database. This command is only available in builds with `fastembed` or `embeddings`. |

When `--db` is omitted, commands use the same per-repository database under OS application data. The repository hash is derived from the canonical repository path, so different clones remain separate. `stats`, `export-bench`, and `embeddings` use the current directory as the repository unless `--repo` is supplied. An explicit `--db` path remains available for existing databases and custom workflows. For the full option list, use `verigraph --help` or `verigraph <command> --help`.

## MCP tools

The server registers these ten tools:

| Tool | Behavior |
|---|---|
| `verigraph_stats` | Returns file/node/edge/unresolved counts and the resolved call/inheritance reference rate. |
| `verigraph_search_symbol` | Searches names and qualified names with FTS5, with a `LIKE` fallback. Optional vector reranking is available in an embeddings-enabled build when compatible vectors exist in the database. |
| `verigraph_slice_context` | Returns a one- or multi-target subgraph context bundle, packed into a shared token budget. Optional config assets use a reserved part of the budget. |
| `verigraph_verify_file` | Checks an edited Python, JavaScript, or TypeScript file against a preserved baseline snapshot and reports checked-node/call-site coverage. |
| `verigraph_reset_verification_baseline` | Starts a fresh verification baseline from the live graph for a new edit task. |
| `verigraph_trace_callers` | Traverses inbound call edges up to the requested depth. |
| `verigraph_trace_callees` | Traverses outbound call edges up to the requested depth. |
| `verigraph_reindex_file` | Re-indexes one supported source or manifest file and resolves graph edges if it changed. |
| `verigraph_find_dead_code` | Lists possible unreferenced functions/classes after excluding common entry points and, by default, test paths. Treat results as candidates, not proof of dead code. |
| `verigraph_find_hotspots` | Ranks functions/classes by call/inheritance fan-in and total degree. |

A typical agent flow is to search for a symbol, use its returned node ID with `slice_context`, then call `verigraph_reset_verification_baseline` at the start of an edit task. Make edits, use `verify_file` for supported source checks, or `reindex_file` to refresh the live graph. Verification uses baseline definitions and call sites plus live callers; reindexing or watch updates do not automatically replace the baseline. Re-run the reset tool for each independent task.

## Indexing and resolution

### Source parsing

The `lang` crate owns extension routing and shared node, edge, and tuning constants. Language parsers emit `ParsedFile` row buffers; they do not write SQL. The indexer walks files using the `ignore` crate, hashes file contents with XXH3-64, and skips unchanged content. Multi-file parse work is parallelized with Rayon; the database flush is performed by a single writer in a transaction.

The parsers extract file and symbol nodes, signatures/contracts, imports, unresolved references, and source byte spans. Those spans allow the slicer to retrieve full target source from the repository at slice time. Manifest parsers emit asset-reference rows rather than semantic code edges.

### Edge resolution

Static resolution proceeds in passes: imports, inheritance, then calls. Resolution is based on indexed files and language-specific module candidates instead of unrestricted global name matching. Implemented handling includes Python relative imports and receiver inference, TS/JS path aliases and barrel exports, Rust module candidates, and C local header includes with sibling source fallback. SCIP can supplement the graph from a supplied SCIP protobuf index.

Edges store a kind, confidence, source tier, and semantic flag. The semantic edge kinds are `calls`, `imports`, `symbol_import`, and `inherits`. A resolved edge is evidence from static indexing; it is not a guarantee that every runtime relationship is represented.

### Incremental behavior and file removal

`index` re-parses files whose content hash changed, removes stale rows for files that were deleted or are no longer indexable, and skips edge resolution when no files changed.

The watcher monitors supported source extensions and handled manifests, debounces filesystem events, reindexes changed files, and refreshes graph resolution after removals. It is intended for local development and does not provide a durable filesystem event log. If the operating system cannot allocate file watches, `serve --watch` reports an error instead of starting without watch support.

## Context slicing

The slicer traverses incoming and outgoing semantic relationships around target symbols, ranks nearby nodes, and packs them into the requested budget:

- **L2:** the target's full source span when available and within budget.
- **L1:** signature plus docstring/contract for nearby nodes.
- **L0:** signature only for more distant nodes or when space is tight.

Multiple targets share one budget and duplicate nodes are visited once. `--include-configs` adds related manifest facts while reserving a sub-budget for them. By default the token count is estimated using `ceil(UTF-8 byte length / 4)`, not an exact model tokenizer. Build with `--features exact-tokens` to use `cl100k_base`; the same build exposes `count-tokens` for exact full-file baselines. `results/budget_sweep.py` runs the 1,200/2,400/4,800-token sweep for requests, Django, and Excalidraw, reporting token savings and candidate-node coverage (`packed / (packed + omitted)`). The selected tokenizer can differ from the model used by a consuming agent.

## Embedding search

Embedding support is optional and separate from the default FTS5 search.

```sh
# Local fastembed model; build first with --features fastembed
./target/release/verigraph embeddings --db /path/to/repository.db --backend fastembed

# Ollama; build first with --features embeddings
./target/release/verigraph embeddings --db /path/to/repository.db --backend ollama
```

The MCP search tool only attempts vector reranking when invoked with `hybrid: true` and the database contains stored embeddings. Fastembed uses an in-process model. Ollama mode calls the local embedding endpoint (default `http://127.0.0.1:11434/api/embed`). The first fastembed use may require model download and cache setup.

## Workspace map

| Path | Responsibility |
|---|---|
| `src/main.rs` | CLI definition and command dispatch. |
| `crates/lang` | Language registry, graph constants, and shared tuning values. |
| `crates/indexer` | Tree-sitter parsing, manifest parsing, content hashing, parallel indexing, and single-file reindex support. |
| `crates/graphdb` | SQLite schema, migrations, SQL, row writers, and batch flush. |
| `crates/resolver` | Module indexing, static edge resolution, and SCIP fallback. |
| `crates/slicer` | Graph traversal, budget selection, token counting, and Markdown output. |
| `crates/verifier` | Python/JavaScript/TypeScript syntax and graph-diff checks with resettable verification baselines. |
| `crates/mcp` | MCP tools, optional hybrid search, and filesystem watcher. |
| `ui/` | Incomplete Next.js starter and graph-viewer prototype; not currently integrated with the Rust server. |
| `results/` | Evaluation scripts and checked-in CSV/report artifacts. |

## Development and evaluation

Run the Rust workspace suite with:

```sh
cargo test --workspace
```

The repository's evaluation scripts and recorded outputs are under `results/`. Benchmark numbers depend on the repository snapshot, machine, enabled features, and database state; regenerate them before treating old result files as current performance claims. This README does not publish fixed indexing or retrieval scores.

Use [results/BENCHMARK_PROVENANCE.md](/home/abdullah/D_Drive/verigraph/results/BENCHMARK_PROVENANCE.md) to distinguish historical mixed artifacts from rerun provenance, and [results/confidence_calibration.csv](/home/abdullah/D_Drive/verigraph/results/confidence_calibration.csv) for stored confidence-tier measurements.

`results/score_b1.py` writes a `.metadata.json` sidecar for every B1 score. It records prediction/truth checksums, scoring metrics, platform/Python, and the Verigraph source revision. Supply `--repo`, `--db`, `--binary`, and `--features` to record the input repository revision, database and available SQLite WAL/SHM checksums, executable checksum, and build features:

```sh
python3 results/score_b1.py results/requests.edges.jsonl \
  ../codegraph-bench-src/truth/requests/edges.jsonl \
  --repo ../codegraph-bench/repos/requests \
  --db requests.db \
  --binary target/release/verigraph \
  --features default
```

## Limitations to keep in mind

- Static analysis cannot reliably resolve all dynamic, reflective, generated, or runtime-dependent behavior.
- `--watch` keeps the live graph current, but it does not automatically replace the verification baseline; call `verigraph_reset_verification_baseline` once per independent edit task.
- `verify` and `verigraph_verify_file` support Python, JavaScript, JSX, TypeScript, and TSX syntax/graph checks; constructor and keyword compatibility behavior is strongest for Python and static call-graph coverage remains approximate.
- Token budgets use a byte-based heuristic unless built with `exact-tokens`.
- No HTTP API or working browser graph application is currently implemented; the `ui/` directory is a prototype.
- Dead-code and hotspot output depends on graph completeness and should guide investigation rather than be treated as authoritative.

## License

Verigraph is licensed under Apache-2.0. See [LICENSE](./LICENSE).
