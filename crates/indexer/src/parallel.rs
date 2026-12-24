//! Parallel parse-then-flush indexing.
//!
//! rayon parses chunks of files into `ParsedFile` row buffers on all cores
//! (no database access in workers at all). The main thread then writes all
//! changed files together through `graphdb::flush_batch`, which:
//!   - clears previous rows for all changed files in three bulk DELETEs
//!     (edges first, then FTS, then files — cascades nodes/imports/refs/assets)
//!   - on the clean-db bulk-load path: drops secondary indexes and FTS5
//!     before inserting, rebuilds them after
//!   - derives FTS rows from nodes in one INSERT…SELECT after all inserts
//!
//! This preserves the sub-second parse phase, eliminates per-file SQL churn,
//! and keeps cross-file edge integrity: edges are cleared once for the whole
//! changed-file set before any new rows land.

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use crate::parallel_parse::{self, ParsedFileBox};
use crate::{IndexStats, check_foreign_keys};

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

    let clean_database = graphdb::database_is_clean(conn)?;
    if clean_database {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }

    // ── Parse phase: all cores ────────────────────────────────────────────
    let parse_started = Instant::now();
    let chunk_results: Vec<Vec<ParsedFileBox>> = candidates
        .par_chunks(lang::tuning::PARSE_CHUNK_SIZE)
        .map(|chunk| parallel_parse::parse_chunk(repo_root, chunk, &existing_hashes))
        .collect::<Result<Vec<_>>>()?;

    let parsed_files: Vec<ParsedFileBox> = chunk_results.into_iter().flatten().collect();
    let indexed = parsed_files.iter().filter(|f| f.parsed.is_some()).count();
    let skipped  = parsed_files.iter().filter(|f| f.parsed.is_none()).count();
    let parse_elapsed = parse_started.elapsed();

    // ── Flush phase: single writer ────────────────────────────────────────
    let result = (|| -> Result<IndexStats> {
        let flush_started = Instant::now();

        // Drop secondary indexes before inserting on the bulk-load path.
        if clean_database {
            graphdb::drop_secondary_indexes(conn)?;
        }

        // Collect only the changed files; skip unchanged (parsed == None).
        let changed: Vec<&graphdb::rows::ParsedFile> = parsed_files
            .iter()
            .filter_map(|f| f.parsed.as_ref())
            .collect();
        let hashes: Vec<&str> = parsed_files
            .iter()
            .filter(|f| f.parsed.is_some())
            .map(|f| f.hash.as_str())
            .collect();

        let tx = conn.unchecked_transaction()?;
        graphdb::flush_batch(&tx, &changed, &hashes, now, clean_database)?;
        tx.commit()?;

        // Rebuild secondary indexes after the bulk-load.
        if clean_database {
            graphdb::create_secondary_indexes(conn)?;
        }

        eprintln!(
            "[verigraph-index] parse {:.2}s | flush {:.2}s | total {:.2}s ({indexed} changed files)",
            parse_elapsed.as_secs_f32(),
            flush_started.elapsed().as_secs_f32(),
            started.elapsed().as_secs_f32(),
        );

        Ok(IndexStats { indexed, skipped, skipped_binary: 0, skipped_too_large: 0, skipped_unsupported: 0, has_parse_errors: 0 })
    })();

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
