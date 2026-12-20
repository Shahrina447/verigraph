//! Parallel parse-then-bulk-flush indexing.
//!
//! Each rayon worker parses its chunk of files into a private scratch SQLite
//! database on disk (schema-compatible, secondary indexes and journaling
//! disabled — the target database owns integrity). The parsers keep their
//! `&Connection` interface unchanged. After parsing, the main connection
//! ATTACHes every scratch database and bulk-copies rows with `INSERT … SELECT`
//! inside one transaction, so row movement runs inside SQLite's C engine
//! instead of per-row Rust→SQLite calls. `kb_fts` rows are derived from
//! `nodes` at that point (parsers write no FTS rows at all), which guarantees
//! exactly one FTS row per non-file node even for duplicate definitions.

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_64;

use crate::{IndexStats, check_foreign_keys, parser_for_extension};

/// Files per worker task. Large enough to amortize scratch-schema setup,
/// small enough to balance across cores on small repos.
const CHUNK_SIZE: usize = 64;

struct ScratchDb {
    alias: String,
    path: PathBuf,
    files_indexed: usize,
}

/// True when the target database holds no previously indexed rows, i.e. the
/// bulk-load fast path (FKs off, secondary indexes dropped) is safe.
pub(crate) fn database_is_clean(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM files)
            AND NOT EXISTS (SELECT 1 FROM nodes)
            AND NOT EXISTS (SELECT 1 FROM imports)
            AND NOT EXISTS (SELECT 1 FROM edges)
            AND NOT EXISTS (SELECT 1 FROM unresolved_refs)
            AND NOT EXISTS (SELECT 1 FROM kb_fts)",
        [],
        |row| row.get(0),
    )?)
}

/// Parallel index entry point. `candidates` are repo-relative, forward-slash
/// paths of parseable source files, in walk order.
pub(crate) fn index_parallel(
    conn: &Connection,
    repo_root: &Path,
    candidates: Vec<String>,
    now: i64,
) -> Result<IndexStats> {
    let started = Instant::now();

    let existing_hashes: HashMap<String, String> = {
        let mut stmt = conn.prepare("SELECT file_path, content_hash FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()?
    };

    let clean_database = database_is_clean(conn)?;
    if clean_database {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }

    let parse_started = Instant::now();
    let outcomes: Vec<(ScratchDb, usize)> = candidates
        .par_chunks(CHUNK_SIZE)
        .enumerate()
        .map(|(chunk_index, chunk)| parse_chunk(repo_root, chunk_index, chunk, &existing_hashes, now))
        .collect::<Result<Vec<_>>>()?;
    let scratches: Vec<ScratchDb> = outcomes.iter().map(|(scratch, _)| ScratchDb {
        alias: scratch.alias.clone(),
        path: scratch.path.clone(),
        files_indexed: scratch.files_indexed,
    }).collect();
    let skipped: usize = outcomes.iter().map(|(_, skipped)| *skipped).sum();
    let parse_elapsed = parse_started.elapsed();

    let result = (|| -> Result<IndexStats> {
        let flush_started = Instant::now();

        // SQLite caps ATTACHed databases (bundled build: 10), so scratches are
        // flushed in groups. `changed_files` is fully populated before any
        // transaction so deletes cover every re-indexed file once, and the FTS
        // derivation runs only after the final group's nodes have landed.
        const ATTACH_GROUP: usize = 8;
        let groups: Vec<Vec<&ScratchDb>> = scratches
            .iter()
            .collect::<Vec<_>>()
            .chunks(ATTACH_GROUP)
            .map(|g| g.to_vec())
            .collect();

        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS changed_files (file_path TEXT PRIMARY KEY);
             DELETE FROM changed_files;",
        )?;
        for group in &groups {
            attach_scratches(conn, group)?;
            populate_changed_files(conn, group)?;
            detach_scratches(conn, group);
        }

        // First transaction: clear previous rows for every changed file, and
        // drop secondary indexes for the clean-database bulk path.
        {
            let tx = conn.unchecked_transaction()?;
            if clean_database {
                drop_secondary_indexes(&tx)?;
            }
            clear_changed_file_rows(&tx)?;
            tx.commit()?;
        }

        // Copy transactions: one per ATTACH group.
        for group in &groups {
            attach_scratches(conn, group)?;
            let tx = conn.unchecked_transaction()?;
            let copy_result = copy_scratch_group(&tx, group, now);
            let commit_result = tx.commit();
            detach_scratches(conn, group);
            copy_result?;
            commit_result?;
        }

        // Final transaction: derive kb_fts rows and rebuild dropped indexes.
        {
            let tx = conn.unchecked_transaction()?;
            derive_fts_rows(&tx)?;
            if clean_database {
                recreate_secondary_indexes(&tx)?;
            }
            tx.commit()?;
        }

        let flush_elapsed = flush_started.elapsed();
        eprintln!(
            "[verigraph-index] parse {:.2}s | flush {:.2}s | total {:.2}s ({} scratch dbs, {} groups)",
            parse_elapsed.as_secs_f32(),
            flush_elapsed.as_secs_f32(),
            started.elapsed().as_secs_f32(),
            scratches.len(),
            groups.len()
        );

        Ok(IndexStats {
            indexed: scratches.iter().map(|s| s.files_indexed).sum(),
            skipped,
        })
    })();

    // Scratch files must never outlive the run, success or failure.
    for scratch in &scratches {
        let _ = std::fs::remove_file(&scratch.path);
        let _ = std::fs::remove_file(scratch.path.with_extension("db-wal"));
        let _ = std::fs::remove_file(scratch.path.with_extension("db-shm"));
    }

    if clean_database {
        if let Err(restore_error) = conn.execute_batch("PRAGMA foreign_keys = ON;") {
            return match result {
                Err(index_error) => Err(index_error.context(format!(
                    "also failed to re-enable foreign keys after indexing: {restore_error}"
                ))),
                Ok(_) => Err(restore_error.into()),
            };
        }
        let stats = result?;
        check_foreign_keys(conn)?;
        return Ok(stats);
    }

    result
}

/// Parse one chunk of files into a private scratch database. Unchanged files
/// (XXH3 match) are counted as skipped and produce no rows.
fn parse_chunk(
    repo_root: &Path,
    chunk_index: usize,
    chunk: &[String],
    existing_hashes: &HashMap<String, String>,
    now: i64,
) -> Result<(ScratchDb, usize)> {
    let path = std::env::temp_dir().join(format!(
        "verigraph_scratch_{}_{}_{}.db",
        std::process::id(),
        chunk_index,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));

    let scratch = Connection::open(&path)?;
    crate::init_schema(&scratch)?;
    // Scratch databases are single-writer, short-lived, and throwaway:
    // disable durability and every secondary index; the target owns integrity.
    scratch.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;
         DROP INDEX IF EXISTS idx_nodes_file;
         DROP INDEX IF EXISTS idx_nodes_qname;
         DROP INDEX IF EXISTS idx_imports_file;
         DROP INDEX IF EXISTS idx_imports_symbol;
         DROP INDEX IF EXISTS idx_edges_outbound;
         DROP INDEX IF EXISTS idx_edges_inbound;
         DROP INDEX IF EXISTS idx_unresolved_file;",
    )?;

    let mut files_indexed = 0usize;
    let mut skipped = 0usize;
    for rel_path in chunk {
        let ext = Path::new(rel_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        // Handle manifest files (Cargo.toml, pyproject.toml, etc.) separately
        if crate::manifest::is_manifest(rel_path) {
            let bytes = std::fs::read(repo_root.join(rel_path))?;
            let hash = format!("{:016x}", xxh3_64(&bytes));
            if existing_hashes.get(rel_path).map(String::as_str) == Some(hash.as_str()) {
                skipped += 1;
                continue;
            }
            scratch.prepare_cached(
                "INSERT OR REPLACE INTO files
                 (file_path, content_hash, language, size_bytes, last_indexed_at)
                 VALUES (?1, ?2, 'config', ?3, ?4)",
            )?.execute(params![rel_path, hash, bytes.len() as i64, now])?;
            crate::manifest::parse_manifest(&scratch, rel_path, &bytes)?;
            files_indexed += 1;
            continue;
        }

        let Some(parser) = parser_for_extension(ext) else {
            continue;
        };

        let bytes = std::fs::read(repo_root.join(rel_path))?;
        let hash = format!("{:016x}", xxh3_64(&bytes));
        if existing_hashes.get(rel_path).map(String::as_str) == Some(hash.as_str()) {
            skipped += 1;
            continue;
        }

        scratch
            .prepare_cached(
                "INSERT OR REPLACE INTO files
                 (file_path, content_hash, language, size_bytes, last_indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![rel_path, hash, parser.language(), bytes.len() as i64, now])?;

        parser.parse_file(&scratch, rel_path, &bytes)?;
        files_indexed += 1;
    }

    Ok((
        ScratchDb {
            alias: format!("scratch_{chunk_index}"),
            path,
            files_indexed,
        },
        skipped,
    ))
}

/// Bulk-copy every scratch database into the target database, in ATTACH groups.
/// Must be called inside an open transaction with the group's scratch
/// databases already ATTACHed under their aliases.
fn attach_scratches(conn: &Connection, group: &[&ScratchDb]) -> Result<()> {
    for scratch in group {
        conn.execute(
            &format!("ATTACH DATABASE ?1 AS {}", scratch.alias),
            params![scratch.path.to_string_lossy()],
        )?;
    }
    Ok(())
}

fn detach_scratches(conn: &Connection, group: &[&ScratchDb]) {
    for scratch in group {
        let _ = conn.execute(&format!("DETACH DATABASE {}", scratch.alias), []);
    }
}

fn populate_changed_files(conn: &Connection, group: &[&ScratchDb]) -> Result<()> {
    for scratch in group {
        conn.execute(
            &format!(
                "INSERT OR IGNORE INTO changed_files
                 SELECT file_path FROM {}.files",
                scratch.alias
            ),
            [],
        )?;
    }
    Ok(())
}

/// Clear previous rows for every re-indexed file so node/import/ref cascades
/// remove stale state before the new rows land, and — on a clean database —
/// drop the secondary indexes for the bulk load.
fn clear_changed_file_rows(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DELETE FROM edges WHERE src_id IN (
             SELECT n.id FROM nodes n
             JOIN changed_files c ON c.file_path = n.file_path);
         DELETE FROM kb_fts WHERE node_id IN (
             SELECT n.id FROM nodes n
             JOIN changed_files c ON c.file_path = n.file_path);
         DELETE FROM files WHERE file_path IN (SELECT file_path FROM changed_files);",
    )?;
    Ok(())

}

fn copy_scratch_group(conn: &Connection, group: &[&ScratchDb], now: i64) -> Result<()> {
    for scratch in group {
        conn.execute_batch(&format!(
            "INSERT OR REPLACE INTO files
                 (file_path, content_hash, language, size_bytes, last_indexed_at)
             SELECT file_path, content_hash, language, size_bytes, {now}
             FROM {alias}.files;

             INSERT INTO nodes (
                 id, kind, name, qualified_name, file_path,
                 start_line, end_line, start_byte, end_byte,
                 kb_l0_sig, kb_l1_contract
             )
             SELECT id, kind, name, qualified_name, file_path,
                    start_line, end_line, start_byte, end_byte,
                    kb_l0_sig, kb_l1_contract
             FROM {alias}.nodes WHERE true
             ON CONFLICT(id) DO UPDATE SET
                 kind = excluded.kind,
                 name = excluded.name,
                 qualified_name = excluded.qualified_name,
                 file_path = excluded.file_path,
                 start_line = excluded.start_line,
                 end_line = excluded.end_line,
                 start_byte = excluded.start_byte,
                 end_byte = excluded.end_byte,
                 inbound_count = 0,
                 outbound_count = 0,
                 kb_l0_sig = excluded.kb_l0_sig,
                 kb_l1_contract = excluded.kb_l1_contract;

             INSERT INTO imports
                 (file_path, module_path, symbol_name, alias,
                  is_wildcard, is_reexport, line)
             SELECT file_path, module_path, symbol_name, alias,
                    is_wildcard, is_reexport, line
             FROM {alias}.imports;

             INSERT INTO unresolved_refs
                 (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             SELECT src_id, raw_symbol, kind, file_path, line, enclosing_class
             FROM {alias}.unresolved_refs;

             INSERT INTO asset_refs
                 (src_file, dst_file, ref_kind, ref_key, line)
             SELECT src_file, dst_file, ref_kind, ref_key, line
             FROM {alias}.asset_refs;",
            alias = scratch.alias,
            now = now,
        ))?;
    }
    Ok(())
}

/// Exactly one FTS row per non-file node among the changed files.
fn derive_fts_rows(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "INSERT INTO kb_fts
             (node_id, name, qualified_name, kb_l0_sig, kb_l1_contract)
         SELECT n.id, n.name, n.qualified_name, n.kb_l0_sig, n.kb_l1_contract
         FROM nodes n
         JOIN changed_files c ON c.file_path = n.file_path
         WHERE n.kind != 'file';",
    )?;
    Ok(())

}

fn recreate_secondary_indexes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file_path);
         CREATE INDEX IF NOT EXISTS idx_nodes_qname ON nodes(qualified_name);
         CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_path);
         CREATE INDEX IF NOT EXISTS idx_imports_symbol ON imports(file_path, alias, symbol_name);
         CREATE INDEX IF NOT EXISTS idx_edges_outbound ON edges(src_id, kind);
         CREATE INDEX IF NOT EXISTS idx_edges_inbound ON edges(dst_id, kind);
         CREATE INDEX IF NOT EXISTS idx_unresolved_file ON unresolved_refs(file_path);",
    )?;
    Ok(())

}

fn drop_secondary_indexes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_nodes_file;
         DROP INDEX IF EXISTS idx_nodes_qname;
         DROP INDEX IF EXISTS idx_imports_file;
         DROP INDEX IF EXISTS idx_imports_symbol;
         DROP INDEX IF EXISTS idx_edges_outbound;
         DROP INDEX IF EXISTS idx_edges_inbound;
         DROP INDEX IF EXISTS idx_unresolved_file;",
    )?;
    Ok(())

}
