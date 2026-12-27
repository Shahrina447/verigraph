//! Parallel parse-then-flush indexing.
//!
//! rayon parses files into `ParsedFile` row buffers on its worker pool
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
use crate::{IndexStats, check_foreign_keys, remove_indexed_file_rows, remove_stale_files};

pub(crate) fn index_parallel(
    conn: &Connection,
    repo_root: &Path,
    candidates: Vec<String>,
    now: i64,
) -> Result<IndexStats> {
    let started = Instant::now();

    let existing_hashes: HashMap<String, String> = {
        let mut stmt = conn.prepare("SELECT file_path, content_hash FROM files")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()?
    };

    let clean_database = graphdb::database_is_clean(conn)?;
    if clean_database {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }

    // ── Parse phase: all cores ────────────────────────────────────────────
    let parse_started = Instant::now();
    let parse_workers = rayon::current_num_threads();
    let parsed_files = candidates
        .par_iter()
        .map(|rel_path| parallel_parse::parse_one(repo_root, rel_path, &existing_hashes))
        .collect::<Result<Vec<ParsedFileBox>>>();
    let parsed_files = match parsed_files {
        Ok(results) => results,
        Err(parse_error) => {
            if clean_database {
                conn.execute_batch("PRAGMA foreign_keys = ON;").map_err(|restore_error| {
                    anyhow::anyhow!(
                        "{parse_error}; also failed to re-enable foreign keys after parsing: {restore_error}"
                    )
                })?;
            }
            return Err(parse_error);
        }
    };

    let indexed = parsed_files.iter().filter(|f| f.parsed.is_some()).count();
    let skipped = parsed_files.len() - indexed;
    let skipped_binary = parsed_files
        .iter()
        .filter(|f| f.skip_reason == Some(lang::SkipReason::Binary))
        .count();
    let skipped_too_large = parsed_files
        .iter()
        .filter(|f| f.skip_reason == Some(lang::SkipReason::TooLarge))
        .count();
    let skipped_unsupported = parsed_files
        .iter()
        .filter(|f| f.skip_reason == Some(lang::SkipReason::UnsupportedExt))
        .count();
    let newly_skipped_indexed_files = candidates
        .iter()
        .zip(&parsed_files)
        .any(|(path, file)| file.skip_reason.is_some() && existing_hashes.contains_key(path));
    let parse_elapsed = parse_started.elapsed();

    // ── Flush phase: single writer ────────────────────────────────────────
    let result = (|| -> Result<IndexStats> {
        let flush_started = Instant::now();

        // Drop secondary indexes before inserting on the bulk-load path.
        if clean_database {
            graphdb::drop_secondary_indexes(conn)?;
        }

        // Collect only the changed files; unchanged and skipped files have no parsed rows.
        let changed: Vec<&graphdb::rows::ParsedFile> = parsed_files
            .iter()
            .filter_map(|f| f.parsed.as_ref())
            .collect();
        let hashes: Vec<&str> = parsed_files
            .iter()
            .filter_map(|f| f.parsed.as_ref().map(|_| f.hash.as_deref().unwrap()))
            .collect();

        let tx = conn.unchecked_transaction()?;
        let removed = remove_stale_files(&tx, &candidates)?;
        for (rel_path, file) in candidates.iter().zip(&parsed_files) {
            if let Some(reason) = file.skip_reason {
                remove_indexed_file_rows(&tx, rel_path)?;
                graphdb::rows::write_skipped_file(
                    &tx,
                    rel_path,
                    reason,
                    Some(file.size_bytes as i64),
                    now,
                )?;
            } else if file.parsed.is_some() {
                tx.execute("DELETE FROM skipped_files WHERE file_path = ?1", [rel_path])?;
            }
        }
        graphdb::flush_batch(&tx, &changed, &hashes, now, clean_database)?;
        for file in parsed_files.iter().filter_map(|file| file.parsed.as_ref()) {
            if file.has_parse_error {
                graphdb::rows::mark_parse_error(&tx, &file.file_path)?;
            }
        }
        tx.commit()?;

        // Rebuild secondary indexes after the bulk-load.
        if clean_database {
            graphdb::create_secondary_indexes(conn)?;
        }

        eprintln!(
            "[verigraph-index] parse {:.2}s (Rayon pool: {} threads, {} candidates) | flush {:.2}s | total {:.2}s ({indexed} changed files)",
            parse_elapsed.as_secs_f32(),
            parse_workers,
            candidates.len(),
            flush_started.elapsed().as_secs_f32(),
            started.elapsed().as_secs_f32(),
        );

        let has_parse_errors = conn.query_row(
            "SELECT COUNT(*) FROM files WHERE has_parse_error = 1",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;
        Ok(IndexStats {
            indexed,
            skipped,
            removed,
            needs_resolution: indexed > 0 || removed > 0 || newly_skipped_indexed_files,
            skipped_binary,
            skipped_too_large,
            skipped_unsupported,
            has_parse_errors,
        })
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
