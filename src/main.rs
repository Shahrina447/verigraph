use anyhow::Result;
use clap::{Parser, Subcommand};
use rusqlite::Connection;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "verigraph", about = "Local-first Rust Code Graph MCP")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Index a repository into a local SQLite KB/KG database
    Index {
        /// Path to the repository root
        repo: PathBuf,
        /// Path to the output SQLite database
        #[arg(long, default_value = "verigraph.db")]
        db: PathBuf,
    },
    /// Export resolved edges to canonical JSON for PipesHub B1 evaluation
    ExportBench {
        /// Path to the SQLite database
        #[arg(long, default_value = "requests.db")]
        db: PathBuf,
        /// Path to the output JSON file
        #[arg(long, default_value = "results/requests_edges.json")]
        out: PathBuf,
    },
    /// Print node/edge counts from an indexed database
    Stats {
        /// Path to the SQLite database
        #[arg(long, default_value = "verigraph.db")]
        db: PathBuf,
    },
    /// Start the Verigraph MCP server over stdio
    Serve {
        /// Path to the SQLite database
        #[arg(long, default_value = "requests.db")]
        db: PathBuf,
        /// Path to the repository root (for L2 byte-span slicing and verification)
        #[arg(long)]
        repo: PathBuf,
    },
    /// Verify a Python file for syntax errors and broken callers against the graph
    Verify {
        /// Relative file path inside the repo (e.g. src/requests/adapters.py)
        file: String,
        /// Path to the repository root
        #[arg(long)]
        repo: PathBuf,
        /// Path to the SQLite database
        #[arg(long, default_value = "requests.db")]
        db: PathBuf,
    },
    /// Slice a token-budgeted subgraph context around a symbol node
    Slice {
        /// Node ID (e.g. "src/requests/adapters.py::HTTPAdapter.send")
        node_id: String,
        /// Path to the repository root (for L2 source slicing)
        #[arg(long)]
        repo: PathBuf,
        /// Path to the SQLite database
        #[arg(long, default_value = "verigraph.db")]
        db: PathBuf,
        /// Token budget
        #[arg(long, default_value_t = 1200)]
        budget: usize,
        /// Max BFS hop distance
        #[arg(long, default_value_t = 2)]
        hops: usize,
        /// Output JSON instead of Markdown
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct BenchEdge {
    src: String,
    src_file: String,
    src_kind: String,
    dst: String,
    dst_file: String,
    dst_kind: String,
    kind: String,
    line: Option<i64>,
    confidence: f64,
    source_tier: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Index { repo, db } => {
            if let Some(parent) = db.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }

            let conn = Connection::open(&db)?;
            indexer::init_schema(&conn)?;

            // Pass 1: Extract files, nodes, imports, and unresolved_refs
            let stats = indexer::index_repository(&conn, &repo)?;
            println!(
                "Done! Indexed: {} | Skipped: {} -> {}",
                stats.indexed,
                stats.skipped,
                db.display()
            );

            // Pass 2: Scope-strict edge resolution (no global name guessing)
            let r_stats = resolver::resolve_edges(&conn)?;
            println!(
                "Resolved calls: {} | Resolved imports: {} | Resolved inherits: {} | Dropped: {}",
                r_stats.resolved_calls,
                r_stats.resolved_imports,
                r_stats.resolved_inherits,
                r_stats.dropped_external_or_ambiguous
            );
        }
        Commands::ExportBench { db, out } => {
            let conn = Connection::open(&db)?;
            let mut stmt = conn.prepare(
                "SELECT s.qualified_name, s.file_path, s.kind,
                        d.qualified_name, d.file_path, d.kind,
                        e.kind, e.call_line, e.confidence, e.source_tier
                 FROM edges e
                 JOIN nodes s ON s.id = e.src_id
                 JOIN nodes d ON d.id = e.dst_id
                 ORDER BY e.kind, s.qualified_name, d.qualified_name",
            )?;

            let edges: Vec<BenchEdge> = stmt
                .query_map([], |r| {
                    Ok(BenchEdge {
                        src: r.get(0)?,
                        src_file: r.get(1)?,
                        src_kind: r.get(2)?,
                        dst: r.get(3)?,
                        dst_file: r.get(4)?,
                        dst_kind: r.get(5)?,
                        kind: r.get(6)?,
                        line: r.get(7)?,
                        confidence: r.get(8)?,
                        source_tier: r.get(9)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }

            let json = serde_json::to_string_pretty(&edges)?;
            fs::write(&out, json)?;
            println!("Exported {} edges -> {}", edges.len(), out.display());
        }
        Commands::Stats { db } => {
            let conn = Connection::open(&db)?;
            let files: i64 =
                conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
            let nodes: i64 =
                conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?;
            let edges: i64 =
                conn.query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))?;
            let imports: i64 =
                conn.query_row("SELECT COUNT(*) FROM imports", [], |r| r.get(0))?;
            let unresolved: i64 =
                conn.query_row("SELECT COUNT(*) FROM unresolved_refs", [], |r| r.get(0))?;

            println!("Database: {}", db.display());
            println!("  files      : {files}");
            println!("  nodes      : {nodes}");
            println!("  edges      : {edges}");
            println!("  imports    : {imports}");
            println!("  unresolved : {unresolved}");

            let mut stmt = conn.prepare(
                "SELECT kind, COUNT(*) FROM edges GROUP BY kind ORDER BY kind",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            println!("  edges by kind:");
            for row in rows {
                let (kind, count) = row?;
                println!("    {kind:<16}: {count}");
            }

            let mut stmt2 = conn.prepare(
                "SELECT kind, COUNT(*) FROM nodes GROUP BY kind ORDER BY kind",
            )?;
            let rows2 = stmt2
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            println!("  nodes by kind:");
            for row in rows2 {
                let (kind, count) = row?;
                println!("    {kind:<16}: {count}");
            }
        }
        Commands::Serve { db, repo } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(mcp::run_stdio(db, repo))?;
        }
        Commands::Verify { file, repo, db } => {
            let conn = Connection::open(&db)?;
            let report = verifier::verify_python_file(&conn, &repo, &file)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Slice { node_id, repo, db, budget, hops, json } => {
            let conn = Connection::open(&db)?;
            let slice = slicer::slice_context(&conn, &repo, &node_id, budget, hops)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&slice)?);
            } else {
                print!("{}", slice.to_markdown());
            }
        }
    }

    Ok(())
}
