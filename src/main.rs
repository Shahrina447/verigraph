use anyhow::Result;
use clap::{Parser, Subcommand};
use rusqlite::Connection;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_DB_PATH: &str = "verigraph.db";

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
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
        /// Optional SCIP index file (.scip) for Tier 2 fallback resolution
        #[arg(long)]
        scip: Option<PathBuf>,
    },
    /// Export resolved edges to canonical JSON for PipesHub B1 evaluation
    ExportBench {
        /// Path to the SQLite database
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
        /// Path to the output JSON file
        #[arg(long, default_value = "results/requests_edges.json")]
        out: PathBuf,
    },
    /// Print node/edge counts from an indexed database
    Stats {
        /// Path to the SQLite database
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
    },
    /// Start the Verigraph MCP server over stdio
    Serve {
        /// Path to the SQLite database
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
        /// Path to the repository root (for L2 byte-span slicing and verification)
        #[arg(long)]
        repo: PathBuf,
        /// Optional SCIP index file (.scip) for Tier 2 fallback resolution on startup
        #[arg(long)]
        scip: Option<PathBuf>,
        /// Watch supported source and manifest files and re-index changes
        #[arg(long)]
        watch: bool,
    },
    /// Verify a Python file for syntax errors and broken callers against the graph
    Verify {
        /// Relative file path inside the repo (e.g. src/requests/adapters.py)
        file: String,
        /// Path to the repository root
        #[arg(long)]
        repo: PathBuf,
        /// Path to the SQLite database
        #[arg(long, default_value = DEFAULT_DB_PATH)]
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
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
        /// Token budget
        #[arg(
            long,
            default_value_t = lang::tuning::DEFAULT_SLICE_BUDGET
        )]
        budget: usize,
        /// Max BFS hop distance
        #[arg(long, default_value_t = lang::tuning::DEFAULT_SLICE_HOPS)]
        hops: usize,
        /// Output JSON instead of Markdown
        #[arg(long)]
        json: bool,
        /// Append config/manifest refs for the target file within a small sub-budget
        #[arg(long, default_value_t = false)]
        include_configs: bool,
    },
    /// Build local embeddings for semantic hybrid search.
    /// backend "fastembed" runs a quantized 384-dim ONNX model in-process;
    /// backend "ollama" calls a local Ollama /api/embed HTTP endpoint.
    #[cfg(any(feature = "embeddings", feature = "fastembed"))]
    Embeddings {
        /// Path to the SQLite database
        #[arg(long, default_value = DEFAULT_DB_PATH)]
        db: PathBuf,
        /// Embedding backend: "fastembed" or "ollama"
        #[arg(long)]
        backend: Option<String>,
        /// Ollama embeddings endpoint (ollama backend only)
        #[cfg(feature = "embeddings")]
        #[arg(long, default_value = "http://127.0.0.1:11434/api/embed")]
        endpoint: String,
        /// Embedding model name (ollama backend only)
        #[cfg(feature = "embeddings")]
        #[arg(long, default_value = "nomic-embed-text")]
        model: String,
        /// Nodes to embed per batch
        #[arg(long, default_value_t = 64)]
        batch: usize,
        /// Also embed nodes in tests/ and test_* files (fastembed backend only)
        #[arg(long, default_value_t = false)]
        include_tests: bool,
    },
    /// Detect the current repo, build its database, and print MCP client config
    Init {
        /// Repository path (defaults to current working directory)
        #[arg(default_value = ".")]
        repo: PathBuf,
        /// Optional SQLite database output path
        #[arg(long)]
        db: Option<PathBuf>,
        /// Write config directly: "cursor" or "vscode"
        #[arg(long)]
        write: Option<String>,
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

fn write_mcp_config(
    path: &Path,
    collection_key: &str,
    server_entry: serde_json::Value,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut config = if path.exists() {
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(path)?)?
    } else {
        serde_json::json!({})
    };
    let root = config
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("MCP config at {} must be a JSON object", path.display()))?;
    let servers = root
        .entry(collection_key.to_string())
        .or_insert_with(|| serde_json::json!({}));
    let servers = servers.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "MCP config field '{collection_key}' at {} must be a JSON object",
            path.display()
        )
    })?;
    servers.insert("verigraph".to_string(), server_entry);
    fs::write(path, serde_json::to_string_pretty(&config)?)?;
    Ok(())
}

fn handle_init(repo: PathBuf, db: Option<PathBuf>, write: Option<String>) -> Result<()> {
    let repo_abs = fs::canonicalize(&repo)?;
    let repo_name = repo_abs
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");

    let db_path = match db {
        Some(path) if path.is_absolute() => path,
        Some(path) => std::env::current_dir()?.join(path),
        None => {
            let dir = repo_abs.join(".verigraph");
            fs::create_dir_all(&dir)?;
            dir.join(format!("{repo_name}.db"))
        }
    };
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    println!(
        "Indexing {} -> {} ...",
        repo_abs.display(),
        db_path.display()
    );
    let conn = Connection::open(&db_path)?;
    indexer::init_schema(&conn)?;
    indexer::migrate_db(&conn)?;
    let stats = indexer::index_repository(&conn, &repo_abs)?;
    resolver::resolve_edges_with_repo(&conn, Some(&repo_abs))?;
    slicer::schema::refresh_call_counts(&conn)?;
    println!(
        "Done! Indexed: {} | Skipped: {} | Removed: {}",
        stats.indexed, stats.skipped, stats.removed
    );

    let exe_path = std::env::current_exe()?;
    let server_entry = serde_json::json!({
        "command": exe_path,
        "args": [
            "serve",
            "--db", db_path,
            "--repo", repo_abs
        ]
    });
    let config_json = serde_json::json!({
        "mcpServers": {
            "verigraph": server_entry.clone()
        }
    });
    let pretty = serde_json::to_string_pretty(&config_json)?;

    match write.as_deref() {
        Some("cursor") => {
            let target = repo_abs.join(".cursor/mcp.json");
            write_mcp_config(&target, "mcpServers", server_entry)?;
            println!("Wrote Cursor MCP config to {}", target.display());
        }
        Some("vscode") => {
            let target = repo_abs.join(".vscode/mcp.json");
            write_mcp_config(&target, "servers", server_entry)?;
            println!("Wrote VS Code MCP config to {}", target.display());
        }
        Some(other) => {
            eprintln!("Unknown --write target '{other}'. Supported: cursor, vscode");
            println!("\nAdd this to your MCP client config:\n{pretty}");
        }
        None => {
            println!("\nDone! Add this to your MCP client config:\n");
            println!("{pretty}");
            println!("\nTip: For Claude Code, run:");
            println!(
                "  claude mcp add verigraph -- {} serve --db {} --repo {}",
                exe_path.display(),
                db_path.display(),
                repo_abs.display()
            );
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init { repo, db, write } => handle_init(repo, db, write)?,
        Commands::Index { repo, db, scip } => {
            if let Some(parent) = db.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }

            let conn = Connection::open(&db)?;
            indexer::init_schema(&conn)?;
            indexer::migrate_db(&conn)?;

            // Pass 1: Extract files, nodes, imports, and unresolved_refs
            let index_started = std::time::Instant::now();
            let stats = indexer::index_repository(&conn, &repo)?;
            eprintln!(
                "[verigraph-index] indexed {} files in {:.2}s",
                stats.indexed,
                index_started.elapsed().as_secs_f32()
            );
            println!(
                "Done! Indexed: {} | Skipped: {} | Removed: {} -> {}",
                stats.indexed,
                stats.skipped,
                stats.removed,
                db.display()
            );

            // Pass 1b: Scope-strict edge resolution (no global name guessing).
            // Skipped entirely when nothing changed — resolving an unchanged
            // graph is pure wasted work (measured ~4s on django-scale DBs).
            if !stats.needs_resolution {
                println!("No changed files; skipped edge resolution");
            } else {
                let resolve_started = std::time::Instant::now();
                let r_stats = resolver::resolve_edges_with_repo(&conn, Some(&repo))?;
                eprintln!(
                    "[verigraph-index] resolved edges in {:.2}s",
                    resolve_started.elapsed().as_secs_f32()
                );
                println!(
                    "Resolved calls: {} | Resolved imports: {} | Resolved inherits: {} | Dropped: {} | External/builtin skipped: {} (builtins: {}, ambiguous: {}, unknown receiver: {})",
                    r_stats.resolved_calls,
                    r_stats.resolved_imports,
                    r_stats.resolved_inherits,
                    r_stats.dropped_external_or_ambiguous,
                    r_stats.external_skipped,
                    r_stats.dropped_builtin,
                    r_stats.dropped_ambiguous,
                    r_stats.dropped_unknown_receiver,
                );
            }

            // Pass 2 (optional): Hybrid SCIP fallback for remaining unresolved_refs
            if let Some(scip_path) = scip {
                let s_stats = resolver::resolve_with_scip(&conn, &scip_path)?;
                println!(
                    "SCIP fallback: defs={} | calls={} | imports={} | inherits={}",
                    s_stats.scip_definitions,
                    s_stats.scip_resolved_calls,
                    s_stats.scip_resolved_imports,
                    s_stats.scip_resolved_inherits
                );
            }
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

            if let Some(parent) = out.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }

            let json = serde_json::to_string_pretty(&edges)?;
            fs::write(&out, json)?;
            println!("Exported {} edges -> {}", edges.len(), out.display());
        }
        Commands::Stats { db } => {
            let conn = Connection::open(&db)?;
            indexer::migrate_db(&conn)?;
            let files: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
            let nodes: i64 = conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?;
            let edges: i64 = conn.query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))?;
            let imports: i64 = conn.query_row("SELECT COUNT(*) FROM imports", [], |r| r.get(0))?;
            let unresolved: i64 =
                conn.query_row("SELECT COUNT(*) FROM unresolved_refs", [], |r| r.get(0))?;
            let asset_refs: i64 =
                conn.query_row("SELECT COUNT(*) FROM asset_refs", [], |r| r.get(0))?;

            println!("Database: {}", db.display());
            println!("  files      : {files}");
            println!("  nodes      : {nodes}");
            println!("  edges      : {edges}");
            println!("  imports    : {imports}");
            println!("  unresolved : {unresolved}");
            println!("  asset_refs : {asset_refs}");

            let mut stmt =
                conn.prepare("SELECT kind, COUNT(*) FROM edges GROUP BY kind ORDER BY kind")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            println!("  edges by kind:");
            for row in rows {
                let (kind, count) = row?;
                println!("    {kind:<16}: {count}");
            }

            let mut stmt2 =
                conn.prepare("SELECT kind, COUNT(*) FROM nodes GROUP BY kind ORDER BY kind")?;
            let rows2 =
                stmt2.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            println!("  nodes by kind:");
            for row in rows2 {
                let (kind, count) = row?;
                println!("    {kind:<16}: {count}");
            }
        }
        Commands::Serve {
            db,
            repo,
            scip,
            watch,
        } => {
            // Older databases may predate edges.is_semantic / asset_refs; the
            // slice and trace tools query those columns, so migrate first.
            {
                let conn = Connection::open(&db)?;
                indexer::migrate_db(&conn)?;
                if let Some(scip_path) = scip {
                    let s_stats = resolver::resolve_with_scip(&conn, &scip_path)?;
                    eprintln!(
                        "[verigraph] SCIP fallback: calls={} | imports={} | inherits={}",
                        s_stats.scip_resolved_calls,
                        s_stats.scip_resolved_imports,
                        s_stats.scip_resolved_inherits
                    );
                }
            }
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(mcp::run_stdio(db, repo, watch))?;
        }
        Commands::Verify { file, repo, db } => {
            let conn = Connection::open(&db)?;
            let report = verifier::verify_python_file(&conn, &repo, &file)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Slice {
            node_id,
            repo,
            db,
            budget,
            hops,
            json,
            include_configs,
        } => {
            let conn = Connection::open(&db)?;
            indexer::migrate_db(&conn)?;
            let slice =
                slicer::slice_context(&conn, &repo, &node_id, budget, hops, include_configs)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&slice)?);
            } else {
                print!("{}", slice.to_markdown());
            }
        }
        #[cfg(any(feature = "embeddings", feature = "fastembed"))]
        #[allow(unused_variables)]
        Commands::Embeddings {
            db,
            backend,
            #[cfg(feature = "embeddings")]
            endpoint,
            #[cfg(feature = "embeddings")]
            model,
            batch,
            include_tests,
        } => {
            let conn = Connection::open(&db)?;
            let default_backend = if cfg!(feature = "fastembed") {
                "fastembed"
            } else {
                "ollama"
            };
            match backend.as_deref().unwrap_or(default_backend) {
                "fastembed" => {
                    #[cfg(feature = "fastembed")]
                    {
                        let count =
                            mcp::hybrid::build_embeddings_fastembed(&conn, batch, !include_tests)
                                .map_err(|error| anyhow::anyhow!(error))?;
                        println!("Embedded {count} nodes into {}", db.display());
                    }
                    #[cfg(not(feature = "fastembed"))]
                    {
                        anyhow::bail!(
                            "fastembed backend requires rebuilding with --features fastembed"
                        );
                    }
                }
                "ollama" => {
                    #[cfg(feature = "embeddings")]
                    {
                        let count =
                            mcp::hybrid::build_embeddings(&conn, Some(&endpoint), &model, batch)
                                .map_err(|error| anyhow::anyhow!(error))?;
                        println!("Embedded {count} nodes into {}", db.display());
                    }
                    #[cfg(not(feature = "embeddings"))]
                    {
                        anyhow::bail!(
                            "ollama backend requires rebuilding with --features embeddings"
                        );
                    }
                }
                other => anyhow::bail!("unknown backend '{other}' (expected ollama or fastembed)"),
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod mcp_config_tests {
    use super::write_mcp_config;
    use clap::Parser;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn database_command_defaults_are_consistent() {
        let commands: &[&[&str]] = &[
            &["verigraph", "index", "."],
            &["verigraph", "export-bench"],
            &["verigraph", "stats"],
            &["verigraph", "serve", "--repo", "."],
            &["verigraph", "verify", "src/main.py", "--repo", "."],
            &["verigraph", "slice", "src/main.py::main", "--repo", "."],
        ];

        for args in commands {
            let cli = super::Cli::try_parse_from(*args).unwrap();
            let db = match cli.command {
                super::Commands::Index { db, .. }
                | super::Commands::ExportBench { db, .. }
                | super::Commands::Stats { db }
                | super::Commands::Serve { db, .. }
                | super::Commands::Verify { db, .. }
                | super::Commands::Slice { db, .. } => db,
                super::Commands::Init { .. } => {
                    unreachable!("not included in database defaults")
                }
                #[cfg(any(feature = "embeddings", feature = "fastembed"))]
                super::Commands::Embeddings { db, .. } => db,
            };
            assert_eq!(db, PathBuf::from(super::DEFAULT_DB_PATH), "args: {args:?}");
        }
    }

    #[test]
    fn init_config_preserves_other_servers_and_settings() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir()
            .join(format!("verigraph-mcp-config-{unique}"))
            .join("mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"mcpServers":{"other":{"command":"other"}}, "setting":true}"#,
        )
        .unwrap();

        write_mcp_config(
            &path,
            "mcpServers",
            serde_json::json!({"command":"verigraph"}),
        )
        .unwrap();

        let config: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config["setting"], true);
        assert_eq!(config["mcpServers"]["other"]["command"], "other");
        assert_eq!(config["mcpServers"]["verigraph"]["command"], "verigraph");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
