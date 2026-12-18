use anyhow::Result;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData as McpError, ServerHandler, ServiceExt,
};
use rusqlite::Connection;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SliceParams {
    /// Node ID to slice around (e.g. src/requests/adapters.py::HTTPAdapter.send)
    pub node_id: String,
    /// Maximum token budget for the returned context pack
    #[serde(default = "default_budget")]
    pub budget: usize,
    /// Maximum BFS hop distance from the target node
    #[serde(default = "default_hops")]
    pub hops: usize,
}

fn default_budget() -> usize {
    1200
}

fn default_hops() -> usize {
    2
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyParams {
    /// Relative path to the edited Python file inside the repository
    pub file_path: String,
}

#[derive(Clone)]
pub struct VerigraphServer {
    conn: Arc<Mutex<Connection>>,
    repo_root: PathBuf,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl VerigraphServer {
    pub fn new(db_path: PathBuf, repo_root: PathBuf) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            repo_root,
            tool_router: Self::tool_router(),
        })
    }

    #[tool(description = "Return a token-budgeted 3-level zoom (L0/L1/L2) subgraph context slice around a Python symbol node.")]
    async fn verigraph_slice_context(
        &self,
        Parameters(params): Parameters<SliceParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("database lock poisoned", None))?;
        let slice = slicer::slice_context(
            &conn,
            &self.repo_root,
            &params.node_id,
            params.budget,
            params.hops,
        )
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(
            slice.to_markdown(),
        )]))
    }

    #[tool(description = "Verify an edited Python file for tree-sitter syntax errors and broken callers against the indexed SQLite code graph.")]
    async fn verigraph_verify_file(
        &self,
        Parameters(params): Parameters<VerifyParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| McpError::internal_error("database lock poisoned", None))?;
        let report =
            verifier::verify_python_file(&conn, &self.repo_root, &params.file_path)
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for VerigraphServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(
                "Local-first Rust Code Graph MCP server providing token-budgeted context slicing and post-edit verification.",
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
