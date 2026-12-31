#[cfg(any(feature = "embeddings", feature = "fastembed"))]
pub mod hybrid;
mod watcher;

use anyhow::Result;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Parameter types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SliceParams {
    /// Single target node ID (kept for backward compatibility)
    #[serde(default)]
    pub node_id: Option<String>,
    /// Multiple target node IDs for one deduplicated, shared-budget bundle
    #[serde(default)]
    pub node_ids: Option<Vec<String>>,
    /// Append config/manifest refs (asset_refs) belonging to the target files
    /// within a small sub-budget, after the semantic subgraph is packed.
    #[serde(default)]
    pub include_configs: bool,
    #[serde(default = "default_budget")]
    pub budget: usize,
    #[serde(default = "default_hops")]
    pub hops: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyParams {
    /// Relative path to the edited source file inside the repository
    pub file_path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    /// Symbol name or partial qualified name to search (FTS5 query)
    pub query: String,
    /// Maximum number of results to return
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Enable local embedding reranking when embeddings are available
    #[serde(default)]
    pub hybrid: Option<bool>,
    /// Ollama embeddings endpoint
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Embedding model name (e.g. "nomic-embed-text" for Ollama, "BGESmallENV15Q"
    /// for the local fastembed backend). Defaults to whichever model already has
    /// vectors stored in the database.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TraceParams {
    /// Node ID to trace from
    pub node_id: String,
    /// Maximum hop depth
    #[serde(default = "default_trace_depth")]
    pub depth: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReindexParams {
    /// Relative file path inside the repository to re-index
    pub file_path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeadCodeParams {
    /// Optional path prefix filter (e.g. "src/requests/")
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Maximum number of results to return
    #[serde(default = "default_analysis_limit")]
    pub limit: usize,
    /// Exclude test files (paths containing "tests/" or "test_")
    #[serde(default = "default_true")]
    pub exclude_tests: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HotspotParams {
    /// Optional path prefix filter (e.g. "src/requests/")
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Maximum number of results to return
    #[serde(default = "default_analysis_limit")]
    pub limit: usize,
    /// Minimum total degree (inbound + outbound) to include
    #[serde(default)]
    pub min_degree: usize,
}

fn default_budget() -> usize {
    lang::tuning::DEFAULT_SLICE_BUDGET
}
fn default_hops() -> usize {
    lang::tuning::DEFAULT_SLICE_HOPS
}
fn default_limit() -> usize {
    lang::tuning::DEFAULT_SEARCH_LIMIT
}
fn default_analysis_limit() -> usize {
    lang::tuning::DEFAULT_ANALYSIS_LIMIT
}
fn default_trace_depth() -> usize {
    lang::tuning::DEFAULT_TRACE_DEPTH
}
fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Result types for new tools
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
struct SearchHit {
    node_id: String,
    kind: String,
    qualified_name: String,
    file_path: String,
    start_line: i64,
}

#[derive(Serialize)]
struct TraceNode {
    node_id: String,
    qualified_name: String,
    file_path: String,
    hop: usize,
}

#[derive(Serialize)]
struct GraphStats {
    files: i64,
    nodes: i64,
    edges: i64,
    unresolved: i64,
    resolution_rate: f64,
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct VerigraphServer {
    conn: Arc<Mutex<Connection>>,
    repo_root: PathBuf,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl VerigraphServer {
    pub fn new(db_path: PathBuf, repo_root: PathBuf) -> Result<Self> {
        let conn = Connection::open(&db_path)?;
        let has_schema: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='files')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !has_schema {
            eprintln!(
                "[verigraph] warning: '{}' has no indexed tables (run `verigraph index {} --db {}`)",
                db_path.display(),
                repo_root.display(),
                db_path.display()
            );
        } else if let Err(error) = slicer::schema::migrate_db(&conn) {
            // Older databases may predate edges.is_semantic / asset_refs; slice
            // and trace tools query those columns, so migrate before serving.
            eprintln!("[verigraph] schema migration failed: {error}");
        }
        // Read-path tuning: mmap + 64 MB page cache + memory temp store so
        // warm trace/search queries stay off disk (sub-millisecond targets).
        if let Err(error) = graphdb::tune_read_connection(&conn) {
            eprintln!("[verigraph] read-path tuning failed: {error}");
        }
        if let Err(error) = graphdb::snapshot_verification_baseline(&conn) {
            eprintln!("[verigraph] verification baseline startup snapshot failed: {error}");
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            repo_root,
            tool_router: Self::tool_router(),
        })
    }

    #[tool(
        description = "Return indexed file, node, edge, and unresolved-reference counts plus the resolved call/inheritance reference rate."
    )]
    async fn verigraph_stats(&self) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let stats =
            graph_stats(&conn).map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&stats)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 1: slice context (existing)
    // -----------------------------------------------------------------------
    #[tool(
        description = "Return a token-budgeted 3-level zoom (L0/L1/L2) subgraph context slice around a Python, TypeScript, JavaScript/JSX, or Rust symbol node."
    )]
    async fn verigraph_slice_context(
        &self,
        Parameters(params): Parameters<SliceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let mut targets = params.node_ids.unwrap_or_default();
        if let Some(single) = params.node_id
            && !targets.contains(&single)
        {
            targets.insert(0, single);
        }
        if targets.is_empty() {
            return Err(McpError::invalid_params(
                "provide node_id or node_ids",
                None,
            ));
        }
        let slice = slicer::slice_multi(
            &conn,
            &self.repo_root,
            &targets,
            params.budget,
            params.hops,
            params.include_configs,
        )
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            slice.to_markdown(),
        )]))
    }

    // -----------------------------------------------------------------------
    // Tool 2: verify file (existing)
    // -----------------------------------------------------------------------
    #[tool(
        description = "Verify an edited Python, JavaScript, or TypeScript file against the indexed graph. Returns structured diagnostics for removed or renamed symbols, incompatible call arity, syntax errors, and broken local imports without mutating the index."
    )]
    async fn verigraph_verify_file(
        &self,
        Parameters(params): Parameters<VerifyParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let report = verifier::verify_file(&conn, &self.repo_root, &params.file_path)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        description = "Start a fresh verification baseline from the live graph. Call this once when beginning a new edit task so later verify_file calls compare against this state."
    )]
    async fn verigraph_reset_verification_baseline(&self) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        graphdb::reset_verification_baseline(&conn)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            r#"{"status":"baseline_reset"}"#,
        )]))
    }

    // -----------------------------------------------------------------------
    // Tool 3: FTS5 symbol search — agents don't need exact node IDs
    // -----------------------------------------------------------------------
    #[tool(
        description = "Search for a symbol by name or partial qualified name using full-text search. Returns node IDs, kinds, and file locations. Use this before slice_context when you don't know the exact node ID."
    )]
    async fn verigraph_search_symbol(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;

        #[cfg(any(feature = "embeddings", feature = "fastembed"))]
        let (fts_hits, mut hits) = search_symbol_hits(&conn, &params.query, params.limit)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        #[cfg(not(any(feature = "embeddings", feature = "fastembed")))]
        let (_, hits) = search_symbol_hits(&conn, &params.query, params.limit)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        #[cfg(any(feature = "embeddings", feature = "fastembed"))]
        if params.hybrid == Some(true) {
            // Which embedding models already have vectors in this database?
            let available_models: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT DISTINCT model FROM node_embeddings")
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?
            };

            if !available_models.is_empty() {
                // Model precedence: explicit request > local fastembed rows >
                // Ollama rows > anything else already embedded.
                let mut candidates: Vec<String> = Vec::new();
                #[cfg(feature = "fastembed")]
                candidates.push(hybrid::FASTEMBED_MODEL.to_string());
                candidates.push(hybrid::OLLAMA_MODEL_DEFAULT.to_string());
                candidates.extend(available_models.iter().cloned());
                let model_name: String = params
                    .model
                    .clone()
                    .filter(|m| available_models.contains(m))
                    .or_else(|| {
                        candidates
                            .into_iter()
                            .find(|candidate| available_models.contains(candidate))
                    })
                    .unwrap_or_else(|| hybrid::OLLAMA_MODEL_DEFAULT.to_string());

                let mut query_vec: Option<Vec<f32>> = None;

                #[cfg(feature = "fastembed")]
                if query_vec.is_none() && model_name == hybrid::FASTEMBED_MODEL {
                    match hybrid::embed_query_fastembed(&params.query) {
                        Ok(vector) => query_vec = Some(vector),
                        Err(error) => {
                            eprintln!("[verigraph] fastembed query failed: {error}");
                        }
                    }
                }

                #[cfg(feature = "embeddings")]
                if query_vec.is_none() {
                    let skip_local_model = {
                        #[cfg(feature = "fastembed")]
                        {
                            model_name == hybrid::FASTEMBED_MODEL
                        }
                        #[cfg(not(feature = "fastembed"))]
                        {
                            false
                        }
                    };
                    if !skip_local_model {
                        query_vec = ollama_query_vector(
                            params.endpoint.as_deref(),
                            &model_name,
                            &params.query,
                        );
                    }
                }

                if let Some(query_vector) = query_vec {
                    if let Ok(vec_ids) =
                        hybrid::vector_top_k_for_model(&conn, &query_vector, 25, &model_name)
                    {
                        let fts_ids: Vec<String> =
                            fts_hits.iter().map(|hit| hit.node_id.clone()).collect();
                        let ranked = hybrid::rrf_fuse(&fts_ids, &vec_ids, params.limit);
                        let mut fused = Vec::with_capacity(ranked.len());
                        for (node_id, _) in ranked {
                            if let Ok(hit) = conn.query_row(
                                "SELECT id, kind, qualified_name, file_path, start_line
                                 FROM nodes WHERE id = ?1",
                                params![node_id],
                                |r| {
                                    Ok(SearchHit {
                                        node_id: r.get(0)?,
                                        kind: r.get(1)?,
                                        qualified_name: r.get(2)?,
                                        file_path: r.get(3)?,
                                        start_line: r.get(4)?,
                                    })
                                },
                            ) {
                                fused.push(hit);
                            }
                        }
                        if !fused.is_empty() {
                            hits = fused;
                        }
                    }
                }
            }
        }

        let json = serde_json::to_string_pretty(&hits)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 4: trace callers (blast-radius — who calls this symbol?)
    // -----------------------------------------------------------------------
    #[tool(
        description = "Trace all callers of a symbol up to N hops. Use for blast-radius analysis: find everything that breaks if this symbol changes."
    )]
    async fn verigraph_trace_callers(
        &self,
        Parameters(params): Parameters<TraceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let nodes = trace_direction(&conn, &params.node_id, params.depth, "inbound")
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&nodes)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 5: trace callees (dependency chain — what does this symbol call?)
    // -----------------------------------------------------------------------
    #[tool(
        description = "Trace all callees of a symbol up to N hops. Use for dependency analysis: find everything this symbol depends on."
    )]
    async fn verigraph_trace_callees(
        &self,
        Parameters(params): Parameters<TraceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let nodes = trace_direction(&conn, &params.node_id, params.depth, "outbound")
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&nodes)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 6: reindex a single file on-the-fly
    // -----------------------------------------------------------------------
    #[tool(
        description = "Re-index a single indexed source file (Python, TS/TSX, JS/JSX, Rust, or manifest) after an edit, updating the code graph without a full repo scan. Run this after saving a file to keep the graph current."
    )]
    async fn verigraph_reindex_file(
        &self,
        Parameters(params): Parameters<ReindexParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;

        let reindexed = reindex_single_file(&conn, &self.repo_root, &params.file_path)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let status = if reindexed { "reindexed" } else { "unchanged" };
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{{\"status\":\"{status}\",\"file\":\"{}\" }}",
            params.file_path
        ))]))
    }

    // -----------------------------------------------------------------------
    // Tool 7: dead-code detection
    // -----------------------------------------------------------------------
    #[tool(
        description = "Find potentially dead (unreferenced) functions and classes with zero inbound calls or inherits, excluding common entry points like dunder methods, main, and tests."
    )]
    async fn verigraph_find_dead_code(
        &self,
        Parameters(params): Parameters<DeadCodeParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("database lock poisoned", None))?;

        let prefix_pattern = params
            .path_prefix
            .as_deref()
            .map(|p| format!("{}%", p))
            .unwrap_or_else(|| "%".to_string());

        let sql = format!(
            r#"SELECT n.id, n.kind, n.qualified_name, n.file_path, n.start_line,
                   (SELECT COUNT(*) FROM edges e WHERE e.src_id = n.id AND e.kind = '{calls}') AS outbound
            FROM nodes n
            WHERE n.kind IN ('{func}', '{class}')
              AND n.file_path LIKE ?1
              AND (?2 = 0 OR ({exclusion}))
              AND NOT EXISTS (
                  SELECT 1 FROM edges e
                  WHERE e.dst_id = n.id
                    AND e.kind IN ('{calls}', '{inherits}', '{symbol_import}')
              )
              AND n.name NOT LIKE '\_\_%\_\_' ESCAPE '\'
              AND n.name NOT LIKE 'test\_%' ESCAPE '\'
              AND n.name NOT IN ('main', 'setup', 'teardown')
            ORDER BY n.file_path, n.start_line
            LIMIT ?3"#,
            calls = lang::kinds::EDGE_CALLS,
            func = lang::kinds::NODE_FUNC,
            class = lang::kinds::NODE_CLASS,
            inherits = lang::kinds::EDGE_INHERITS,
            symbol_import = lang::kinds::EDGE_SYMBOL_IMPORT,
            exclusion = graphdb::sql::TEST_PATH_EXCLUSION,
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let rows = stmt
            .query_map(
                params![
                    prefix_pattern,
                    if params.exclude_tests { 1 } else { 0 },
                    params.limit as i64
                ],
                |r| {
                    Ok(serde_json::json!({
                        "id": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "qualified_name": r.get::<_, String>(2)?,
                        "file_path": r.get::<_, String>(3)?,
                        "start_line": r.get::<_, i64>(4)?,
                        "outbound_calls": r.get::<_, i64>(5)?,
                    }))
                },
            )
            .map_err(|e| McpError::internal_error(e.to_string(), None))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let payload = serde_json::json!({
            "count": rows.len(),
            "dead_code_candidates": rows
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 8: hotspot ranking
    // -----------------------------------------------------------------------
    #[tool(
        description = "Rank architectural hotspots (high fan-in / high-degree functions and classes) so agents can identify fragile core symbols before making edits."
    )]
    async fn verigraph_find_hotspots(
        &self,
        Parameters(params): Parameters<HotspotParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("database lock poisoned", None))?;

        let prefix_pattern = params
            .path_prefix
            .as_deref()
            .map(|p| format!("{}%", p))
            .unwrap_or_else(|| "%".to_string());

        let sql = format!(
            r#"WITH inbound AS (
                SELECT dst_id AS id, COUNT(*) AS cnt
                FROM edges
                WHERE kind IN ('{calls}', '{inherits}')
                GROUP BY dst_id
            ),
            outbound AS (
                SELECT src_id AS id, COUNT(*) AS cnt
                FROM edges
                WHERE kind IN ('{calls}', '{inherits}')
                GROUP BY src_id
            )
            SELECT n.id, n.kind, n.qualified_name, n.file_path, n.start_line,
                   COALESCE(i.cnt, 0) AS fan_in,
                   COALESCE(o.cnt, 0) AS fan_out,
                   COALESCE(i.cnt, 0) + COALESCE(o.cnt, 0) AS total_degree
            FROM nodes n
            LEFT JOIN inbound i ON i.id = n.id
            LEFT JOIN outbound o ON o.id = n.id
            WHERE n.kind IN ('{func}', '{class}')
              AND n.file_path LIKE ?1
              AND (COALESCE(i.cnt, 0) + COALESCE(o.cnt, 0)) >= ?2
            ORDER BY fan_in DESC, total_degree DESC
            LIMIT ?3"#,
            calls = lang::kinds::EDGE_CALLS,
            inherits = lang::kinds::EDGE_INHERITS,
            func = lang::kinds::NODE_FUNC,
            class = lang::kinds::NODE_CLASS,
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let rows = stmt
            .query_map(
                params![
                    prefix_pattern,
                    params.min_degree as i64,
                    params.limit as i64
                ],
                |r| {
                    Ok(serde_json::json!({
                        "id": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "qualified_name": r.get::<_, String>(2)?,
                        "file_path": r.get::<_, String>(3)?,
                        "start_line": r.get::<_, i64>(4)?,
                        "fan_in": r.get::<_, i64>(5)?,
                        "fan_out": r.get::<_, i64>(6)?,
                        "total_degree": r.get::<_, i64>(7)?,
                    }))
                },
            )
            .map_err(|e| McpError::internal_error(e.to_string(), None))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let payload = serde_json::json!({
            "count": rows.len(),
            "hotspots": rows
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

fn graph_stats(conn: &Connection) -> rusqlite::Result<GraphStats> {
    let files = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
    let nodes = conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?;
    let edges = conn.query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))?;
    let unresolved = conn.query_row(
        "SELECT COUNT(*) FROM unresolved_refs WHERE resolved_node_id IS NULL",
        [],
        |r| r.get(0),
    )?;
    let resolved_refs = conn.query_row(
        "SELECT
             (SELECT COUNT(*) FROM edge_call_sites WHERE kind = ?1)
           + (SELECT COUNT(*) FROM edges WHERE kind = ?2)",
        params![lang::kinds::EDGE_CALLS, lang::kinds::EDGE_INHERITS],
        |r| r.get::<_, i64>(0),
    )?;
    let unresolved_refs = conn.query_row(
        "SELECT COUNT(*) FROM unresolved_refs
         WHERE resolved_node_id IS NULL AND kind IN (?1, ?2)",
        params![lang::kinds::REF_CALLS, lang::kinds::REF_INHERITS],
        |r| r.get::<_, i64>(0),
    )?;
    let total_refs = resolved_refs + unresolved_refs;
    Ok(GraphStats {
        files,
        nodes,
        edges,
        unresolved,
        resolution_rate: if total_refs == 0 {
            0.0
        } else {
            resolved_refs as f64 / total_refs as f64
        },
    })
}

// ---------------------------------------------------------------------------
// BFS helper for caller/callee tracing
// ---------------------------------------------------------------------------
#[cfg(feature = "embeddings")]
fn ollama_query_vector(endpoint: Option<&str>, model: &str, query: &str) -> Option<Vec<f32>> {
    match hybrid::fetch_embeddings(endpoint, model, &[query]) {
        Ok(mut vectors) => vectors.pop(),
        Err(error) => {
            eprintln!("[verigraph] embedding query failed: {error}");
            None
        }
    }
}

fn trace_direction(
    conn: &Connection,
    start_id: &str,
    max_depth: usize,
    direction: &str, // "inbound" or "outbound"
) -> Result<Vec<TraceNode>> {
    use std::collections::{HashSet, VecDeque};

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut results: Vec<TraceNode> = Vec::new();

    visited.insert(start_id.to_string());
    queue.push_back((start_id.to_string(), 0));

    while let Some((node_id, hop)) = queue.pop_front() {
        if hop >= max_depth {
            continue;
        }

        let calls_kind = lang::kinds::EDGE_CALLS;
        let sql = if direction == "inbound" {
            format!(
                "SELECT n.id, n.qualified_name, n.file_path
             FROM edges e JOIN nodes n ON n.id = e.src_id
             WHERE e.dst_id = ?1 AND e.kind = '{calls_kind}' AND e.is_semantic = 1
               AND e.confidence >= 0.80"
            )
        } else {
            format!(
                "SELECT n.id, n.qualified_name, n.file_path
             FROM edges e JOIN nodes n ON n.id = e.dst_id
             WHERE e.src_id = ?1 AND e.kind = '{calls_kind}' AND e.is_semantic = 1
               AND e.confidence >= 0.80"
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let neighbors: Vec<(String, String, String)> = stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (nid, qname, file_path) in neighbors {
            if visited.insert(nid.clone()) {
                results.push(TraceNode {
                    node_id: nid.clone(),
                    qualified_name: qname,
                    file_path,
                    hop: hop + 1,
                });
                queue.push_back((nid, hop + 1));
            }
        }
    }

    Ok(results)
}

fn search_symbol_hits(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> rusqlite::Result<(Vec<SearchHit>, Vec<SearchHit>)> {
    let fts_query = format!("{}*", query.replace('"', ""));
    let fts_result = {
        let mut stmt = conn.prepare(
            "SELECT n.id, n.kind, n.qualified_name, n.file_path, n.start_line
             FROM kb_fts f
             JOIN nodes n ON n.id = f.node_id
             WHERE kb_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2",
        )?;
        stmt.query_map(
            params![fts_query, lang::tuning::FTS_FUSION_CANDIDATES],
            |r| {
                Ok(SearchHit {
                    node_id: r.get(0)?,
                    kind: r.get(1)?,
                    qualified_name: r.get(2)?,
                    file_path: r.get(3)?,
                    start_line: r.get(4)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()
    };
    let fts_hits = match fts_result {
        Ok(hits) => hits,
        Err(error) if is_malformed_fts_query(&error) => {
            eprintln!("[verigraph] FTS query rejected ({error}); falling back to LIKE");
            Vec::new()
        }
        Err(error) => return Err(error),
    };

    let hits = if fts_hits.is_empty() {
        let pattern = format!("%{query}%");
        let mut stmt = conn.prepare(
            "SELECT id, kind, qualified_name, file_path, start_line
             FROM nodes
             WHERE name LIKE ?1 OR qualified_name LIKE ?1
             ORDER BY length(qualified_name)
             LIMIT ?2",
        )?;
        stmt.query_map(params![pattern, limit as i64], |r| {
            Ok(SearchHit {
                node_id: r.get(0)?,
                kind: r.get(1)?,
                qualified_name: r.get(2)?,
                file_path: r.get(3)?,
                start_line: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        fts_hits.clone()
    };

    Ok((fts_hits, hits))
}

fn is_malformed_fts_query(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.to_ascii_lowercase().contains("fts5")
    )
}

// ---------------------------------------------------------------------------
// ServerHandler
// ---------------------------------------------------------------------------
#[tool_handler(router = self.tool_router)]
impl ServerHandler for VerigraphServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(
                "Local-first Rust Code Graph MCP: symbol search, context slicing, caller/callee tracing, single-file reindex, and post-edit verification.",
            )
    }
}

fn validate_repo_relative_path(repo_root: &Path, rel_path: &str) -> Result<String> {
    use std::path::Component;

    let rel = Path::new(rel_path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        anyhow::bail!("file_path must be relative to the repository");
    }

    let canonical_root = std::fs::canonicalize(repo_root)
        .map_err(|error| anyhow::anyhow!("canonicalizing repository: {error}"))?;
    let candidate = canonical_root.join(rel);
    let canonical_candidate = std::fs::canonicalize(&candidate)
        .map_err(|error| anyhow::anyhow!("canonicalizing file: {error}"))?;
    let relative = canonical_candidate
        .strip_prefix(&canonical_root)
        .map_err(|_| anyhow::anyhow!("file_path escapes the repository"))?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

/// Check XXH3 hash and re-index/re-resolve a single source or manifest file if changed.
/// Returns `Ok(true)` if re-indexed, `Ok(false)` if unchanged.
pub(crate) fn reindex_single_file(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
) -> Result<bool> {
    let rel_path = validate_repo_relative_path(repo_root, rel_path)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let changed = indexer::index_file(conn, repo_root, &rel_path, now)?;
    if changed {
        resolver::resolve_edges_with_repo(conn, Some(repo_root))?;
        graphdb::snapshot_verification_baseline_for_file(conn, &rel_path)?;
    }

    Ok(changed)
}

/// Remove all indexed graph/FTS records for a deleted source or manifest file.
pub(crate) fn remove_deleted_file_with_repo(
    conn: &Connection,
    rel_path: &str,
    repo_root: Option<&Path>,
) -> Result<()> {
    clear_file_records(conn, rel_path)?;
    resolver::resolve_edges_with_repo(conn, repo_root)?;
    Ok(())
}

fn clear_file_records(conn: &Connection, rel_path: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM kb_fts WHERE node_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
        params![rel_path],
    )?;
    conn.execute(
        "DELETE FROM edges WHERE src_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
        params![rel_path],
    )?;
    conn.execute("DELETE FROM files WHERE file_path = ?1", params![rel_path])?;
    Ok(())
}

/// Start the Verigraph MCP server over stdio.
pub async fn run_stdio(db_path: PathBuf, repo_root: PathBuf, watch: bool) -> Result<()> {
    let server = VerigraphServer::new(db_path, repo_root.clone())?;
    let _watcher = if watch {
        Some(watcher::spawn_watcher(repo_root, Arc::clone(&server.conn))?)
    } else {
        None
    };
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reindex_rejects_paths_outside_repository() {
        let root = std::env::temp_dir().join(format!("verigraph-path-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("inside.py"), "def inside():\n    pass\n").unwrap();

        assert!(validate_repo_relative_path(&root, "../outside.py").is_err());
        assert!(validate_repo_relative_path(&root, "/tmp/outside.py").is_err());
        assert_eq!(
            validate_repo_relative_path(&root, "./inside.py").unwrap(),
            "inside.py"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn add_file(conn: &Connection, path: &str) {
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES (?1, 'hash', 'python', 0, 0)",
            params![path],
        )
        .unwrap();
    }

    fn add_node(conn: &Connection, id: &str, name: &str, path: &str) {
        conn.execute(
            "INSERT INTO nodes (
                id, kind, name, qualified_name, file_path, start_line, end_line,
                start_byte, end_byte, kb_l0_sig, kb_l1_contract
             ) VALUES (?1, 'func', ?2, ?2, ?3, 1, 1, 0, 0, '', '')",
            params![id, name, path],
        )
        .unwrap();
    }

    #[test]
    fn graph_stats_counts_resolved_and_unresolved_references() {
        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        add_file(&conn, "src/app.py");
        add_node(&conn, "src/app.py::caller", "caller", "src/app.py");
        add_node(&conn, "src/app.py::callee", "callee", "src/app.py");
        conn.execute(
            "INSERT INTO edges (src_id, dst_id, kind, confidence, source_tier, is_semantic)
             VALUES ('src/app.py::caller', 'src/app.py::callee', 'calls', 0.95, 'ast_scope', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_call_sites (src_id, dst_id, kind, call_line, call_expr)
             VALUES ('src/app.py::caller', 'src/app.py::callee', 'calls', 3, 'callee()')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line)
             VALUES ('src/app.py::caller', 'missing', 'calls', 'src/app.py', 4)",
            [],
        )
        .unwrap();

        let stats = graph_stats(&conn).unwrap();
        assert_eq!(
            (stats.files, stats.nodes, stats.edges, stats.unresolved),
            (1, 2, 1, 1)
        );
        assert_eq!(stats.resolution_rate, 0.5);
    }

    #[test]
    fn malformed_special_character_fts_query_falls_back_to_like() {
        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        add_file(&conn, "src/cpp.py");
        add_node(&conn, "src/cpp.py::C++", "C++", "src/cpp.py");
        conn.execute(
            "INSERT INTO kb_fts (node_id, name, qualified_name) VALUES (?1, ?2, ?2)",
            params!["src/cpp.py::C++", "C++"],
        )
        .unwrap();

        let (fts_hits, hits) = search_symbol_hits(&conn, "C++", 5).unwrap();

        assert!(fts_hits.is_empty());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].node_id, "src/cpp.py::C++");
    }

    #[test]
    fn deleting_file_resolves_remaining_refs_and_refreshes_call_counts() {
        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        for path in ["src/caller.py", "src/one.py", "src/two.py"] {
            add_file(&conn, path);
        }
        add_node(&conn, "src/caller.py::caller", "caller", "src/caller.py");
        add_node(&conn, "src/one.py::helper", "helper", "src/one.py");
        add_node(&conn, "src/two.py::helper", "helper", "src/two.py");
        conn.execute(
            "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line)
             VALUES ('src/caller.py::caller', 'helper', 'calls', 'src/caller.py', 2)",
            [],
        )
        .unwrap();

        resolver::resolve_edges(&conn).unwrap();
        let initial_edges: i64 = conn
            .query_row("SELECT COUNT(*) FROM edges WHERE kind = 'calls'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(initial_edges, 0, "the duplicate targets must be ambiguous");

        remove_deleted_file_with_repo(&conn, "src/two.py", None).unwrap();

        let edge: String = conn
            .query_row(
                "SELECT dst_id FROM edges
                 WHERE src_id = 'src/caller.py::caller' AND kind = 'calls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(edge, "src/one.py::helper");
        let caller_outbound: i64 = conn
            .query_row(
                "SELECT outbound_count FROM nodes WHERE id = 'src/caller.py::caller'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let target_inbound: i64 = conn
            .query_row(
                "SELECT inbound_count FROM nodes WHERE id = 'src/one.py::helper'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(caller_outbound, 1);
        assert_eq!(target_inbound, 1);
    }

    #[test]
    fn deletion_with_repo_root_preserves_tsconfig_alias_resolution() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let root = std::env::temp_dir().join(format!(
            "verigraph-alias-delete-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src/barrel")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("src/barrel/math.ts"),
            "export function add(a: number, b: number): number { return a + b; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/barrel/index.ts"),
            "export * from './math';\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/app.ts"),
            "import { add } from '@app/barrel';\nexport function run(): number { return add(1, 2); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/unrelated.ts"), "export const unused = 1;\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        indexer::index_repository(&conn, &root).unwrap();
        resolver::resolve_edges_with_repo(&conn, Some(&root)).unwrap();
        let before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM edges
                 WHERE kind='calls' AND src_id='src/app.ts::run'
                   AND dst_id='src/barrel/math.ts::add'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(before, 1);

        remove_deleted_file_with_repo(&conn, "src/unrelated.ts", Some(&root)).unwrap();

        let after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM edges
                 WHERE kind='calls' AND src_id='src/app.ts::run'
                   AND dst_id='src/barrel/math.ts::add'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trace_propagates_row_collection_errors() {
        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        add_file(&conn, "src/caller.py");
        add_file(&conn, "src/callee.py");
        add_node(&conn, "src/caller.py::caller", "caller", "src/caller.py");
        add_node(&conn, "src/callee.py::callee", "callee", "src/callee.py");
        conn.execute(
            "UPDATE nodes SET qualified_name = X'00' WHERE id = 'src/callee.py::callee'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edges (src_id, dst_id, kind, confidence, source_tier, is_semantic)
             VALUES ('src/caller.py::caller', 'src/callee.py::callee', 'calls', 1.0, 'ast_scope', 1)",
            [],
        )
        .unwrap();

        assert!(trace_direction(&conn, "src/caller.py::caller", 1, "outbound").is_err());
    }
}
