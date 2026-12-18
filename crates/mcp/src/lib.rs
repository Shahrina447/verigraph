use anyhow::Result;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData as McpError, ServerHandler, ServiceExt,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Parameter types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SliceParams {
    /// Node ID (e.g. src/requests/adapters.py::HTTPAdapter.send)
    pub node_id: String,
    #[serde(default = "default_budget")]
    pub budget: usize,
    #[serde(default = "default_hops")]
    pub hops: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyParams {
    /// Relative path to the edited Python file inside the repository
    pub file_path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    /// Symbol name or partial qualified name to search (FTS5 query)
    pub query: String,
    /// Maximum number of results to return
    #[serde(default = "default_limit")]
    pub limit: usize,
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

fn default_budget() -> usize { 1200 }
fn default_hops() -> usize { 2 }
fn default_limit() -> usize { 10 }
fn default_trace_depth() -> usize { 3 }

// ---------------------------------------------------------------------------
// Result types for new tools
// ---------------------------------------------------------------------------

#[derive(Serialize)]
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

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct VerigraphServer {
    conn: Arc<Mutex<Connection>>,
    repo_root: PathBuf,
    db_path: PathBuf,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl VerigraphServer {
    pub fn new(db_path: PathBuf, repo_root: PathBuf) -> Result<Self> {
        let conn = Connection::open(&db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            repo_root,
            db_path,
            tool_router: Self::tool_router(),
        })
    }

    // -----------------------------------------------------------------------
    // Tool 1: slice context (existing)
    // -----------------------------------------------------------------------
    #[tool(description = "Return a token-budgeted 3-level zoom (L0/L1/L2) subgraph context slice around a Python symbol node.")]
    async fn verigraph_slice_context(
        &self,
        Parameters(params): Parameters<SliceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let slice = slicer::slice_context(
            &conn, &self.repo_root, &params.node_id, params.budget, params.hops,
        ).map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(slice.to_markdown())]))
    }

    // -----------------------------------------------------------------------
    // Tool 2: verify file (existing)
    // -----------------------------------------------------------------------
    #[tool(description = "Verify an edited Python file for syntax errors and broken callers against the indexed code graph.")]
    async fn verigraph_verify_file(
        &self,
        Parameters(params): Parameters<VerifyParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;
        let report = verifier::verify_python_file(&conn, &self.repo_root, &params.file_path)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 3: FTS5 symbol search — agents don't need exact node IDs
    // -----------------------------------------------------------------------
    #[tool(description = "Search for a symbol by name or partial qualified name using full-text search. Returns node IDs, kinds, and file locations. Use this before slice_context when you don't know the exact node ID.")]
    async fn verigraph_search_symbol(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;

        // Try FTS5 first; fall back to LIKE if FTS query is invalid
        let hits: Vec<SearchHit> = {
            let fts_query = format!("{}*", params.query.replace('"', ""));
            let mut stmt = conn.prepare(
                "SELECT n.id, n.kind, n.qualified_name, n.file_path, n.start_line
                 FROM kb_fts f
                 JOIN nodes n ON n.id = f.node_id
                 WHERE kb_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            ).map_err(|e| McpError::internal_error(e.to_string(), None))?;

            let rows = stmt.query_map(
                params![fts_query, params.limit as i64],
                |r| Ok(SearchHit {
                    node_id: r.get(0)?,
                    kind: r.get(1)?,
                    qualified_name: r.get(2)?,
                    file_path: r.get(3)?,
                    start_line: r.get(4)?,
                }),
            ).map_err(|e| McpError::internal_error(e.to_string(), None))?;

            rows.filter_map(|r| r.ok()).collect()
        };

        // If FTS returned nothing, fall back to substring match
        let hits = if hits.is_empty() {
            let pattern = format!("%{}%", params.query);
            let mut stmt = conn.prepare(
                "SELECT id, kind, qualified_name, file_path, start_line
                 FROM nodes
                 WHERE name LIKE ?1 OR qualified_name LIKE ?1
                 ORDER BY length(qualified_name)
                 LIMIT ?2",
            ).map_err(|e| McpError::internal_error(e.to_string(), None))?;
            stmt.query_map(params![pattern, params.limit as i64], |r| {
                Ok(SearchHit {
                    node_id: r.get(0)?,
                    kind: r.get(1)?,
                    qualified_name: r.get(2)?,
                    file_path: r.get(3)?,
                    start_line: r.get(4)?,
                })
            }).map_err(|e| McpError::internal_error(e.to_string(), None))?
            .filter_map(|r| r.ok()).collect()
        } else {
            hits
        };

        let json = serde_json::to_string_pretty(&hits)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    // -----------------------------------------------------------------------
    // Tool 4: trace callers (blast-radius — who calls this symbol?)
    // -----------------------------------------------------------------------
    #[tool(description = "Trace all callers of a symbol up to N hops. Use for blast-radius analysis: find everything that breaks if this symbol changes.")]
    async fn verigraph_trace_callers(
        &self,
        Parameters(params): Parameters<TraceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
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
    #[tool(description = "Trace all callees of a symbol up to N hops. Use for dependency analysis: find everything this symbol depends on.")]
    async fn verigraph_trace_callees(
        &self,
        Parameters(params): Parameters<TraceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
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
    #[tool(description = "Re-index a single Python file after an edit, updating the code graph without a full repo scan. Run this after saving a file to keep the graph current.")]
    async fn verigraph_reindex_file(
        &self,
        Parameters(params): Parameters<ReindexParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock()
            .map_err(|_| McpError::internal_error("lock poisoned", None))?;

        let full_path = self.repo_root.join(&params.file_path);
        let bytes = std::fs::read(&full_path)
            .map_err(|e| McpError::internal_error(format!("read file: {e}"), None))?;

        let hash = format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&bytes));

        // Check if file actually changed
        let existing_hash: Option<String> = conn.query_row(
            "SELECT content_hash FROM files WHERE file_path = ?1",
            params![params.file_path],
            |r| r.get(0),
        ).optional().map_err(|e| McpError::internal_error(e.to_string(), None))?;

        if existing_hash.as_deref() == Some(&hash) {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                format!("{{\"status\":\"unchanged\",\"file\":\"{}\" }}", params.file_path)
            )]));
        }

        // Explicitly delete edges whose src_id belongs to nodes in this file
        // (the FK cascade on files→nodes→edges covers dst-side deletions,
        //  but outgoing edges from this file to external nodes survive cascade)
        conn.execute(
            "DELETE FROM edges WHERE src_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
            params![params.file_path],
        ).map_err(|e| McpError::internal_error(e.to_string(), None))?;

        // Delete stale data (cascade clears nodes/imports/unresolved_refs)
        conn.execute("DELETE FROM files WHERE file_path = ?1", params![params.file_path])
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;

        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES (?1, ?2, 'python', ?3, ?4)",
            params![params.file_path, hash, bytes.len() as i64, now],
        ).map_err(|e| McpError::internal_error(e.to_string(), None))?;

        indexer::python::parse_python_file(&conn, &params.file_path, &bytes)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        resolver::resolve_edges(&conn)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(
            format!("{{\"status\":\"reindexed\",\"file\":\"{}\" }}", params.file_path)
        )]))
    }
}

// ---------------------------------------------------------------------------
// BFS helper for caller/callee tracing
// ---------------------------------------------------------------------------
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

        let sql = if direction == "inbound" {
            "SELECT n.id, n.qualified_name, n.file_path
             FROM edges e JOIN nodes n ON n.id = e.src_id
             WHERE e.dst_id = ?1 AND e.kind = 'calls'"
        } else {
            "SELECT n.id, n.qualified_name, n.file_path
             FROM edges e JOIN nodes n ON n.id = e.dst_id
             WHERE e.src_id = ?1 AND e.kind = 'calls'"
        };

        let mut stmt = conn.prepare(sql)?;
        let neighbors: Vec<(String, String, String)> = stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(|r| r.ok())
            .collect();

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

/// Start the Verigraph MCP server over stdio.
pub async fn run_stdio(db_path: PathBuf, repo_root: PathBuf) -> Result<()> {
    let server = VerigraphServer::new(db_path, repo_root)?;
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
