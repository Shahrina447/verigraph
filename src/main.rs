use anyhow::Result;
use clap::{Parser, Subcommand};
use rusqlite::Connection;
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
                "Resolved calls: {} | Resolved imports: {} | Dropped (ext/ambiguous): {}",
                r_stats.resolved_calls,
                r_stats.resolved_imports,
                r_stats.dropped_external_or_ambiguous
            );
        }
    }

    Ok(())
}