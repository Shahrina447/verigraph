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
    }

    Ok(())
}