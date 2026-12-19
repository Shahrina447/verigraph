pub mod python;

pub use slicer::schema::init_db as init_schema;

use anyhow::Result;
use ignore::WalkBuilder;
use rusqlite::{params, Connection, OptionalExtension};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_64;

pub struct IndexStats {
    pub indexed: usize,
    pub skipped: usize,
}

/// Language parser trait — implement this to add a new language.
pub trait LanguageParser: Send + Sync {
    /// File extension this parser handles (without the dot, e.g. "py").
    fn extension(&self) -> &'static str;
    /// Parse `source` bytes from `rel_path` and insert nodes/imports/refs into `conn`.
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()>;
}

/// Built-in Python parser wrapper.
pub struct PythonParser;
impl LanguageParser for PythonParser {
    fn extension(&self) -> &'static str { "py" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        python::parse_python_file(conn, rel_path, source)
    }
}

/// Index or re-index a single file. Returns true if the file was (re-)indexed,
/// false if the hash matched and it was skipped.
pub fn index_file(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
    now: i64,
) -> Result<bool> {
    let full_path = repo_root.join(rel_path);
    let bytes = fs::read(&full_path)?;
    let hash = format!("{:016x}", xxh3_64(&bytes));

    let existing: Option<String> = conn.query_row(
        "SELECT content_hash FROM files WHERE file_path = ?1",
        params![rel_path],
        |row| row.get(0),
    ).optional()?;

    if existing.as_deref() == Some(&hash) {
        return Ok(false);
    }

    // Delete outgoing edges before cascade so stale cross-file edges don't accumulate
    conn.execute(
        "DELETE FROM edges WHERE src_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
        params![rel_path],
    )?;
    // kb_fts rows have no FK to nodes, so they must be cleared explicitly or
    // re-indexed files leave duplicate/stale FTS entries behind.
    conn.execute(
        "DELETE FROM kb_fts WHERE node_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
        params![rel_path],
    )?;
    conn.execute("DELETE FROM files WHERE file_path = ?1", params![rel_path])?;
    conn.execute(
        "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
         VALUES (?1, ?2, 'python', ?3, ?4)",
        params![rel_path, hash, bytes.len() as i64, now],
    )?;

    python::parse_python_file(conn, rel_path, &bytes)?;
    Ok(true)
}

pub fn index_repository(conn: &Connection, repo_root: &Path) -> Result<IndexStats> {
    let mut stats = IndexStats { indexed: 0, skipped: 0 };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() { continue; }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "py" { continue; }

        let rel_path = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        match index_file(conn, repo_root, &rel_path, now)? {
            true  => stats.indexed += 1,
            false => stats.skipped += 1,
        }
    }

    Ok(stats)
}