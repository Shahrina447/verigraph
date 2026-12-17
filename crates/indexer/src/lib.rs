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

pub fn index_repository(conn: &Connection, repo_root: &Path) -> Result<IndexStats> {
    let mut stats = IndexStats {
        indexed: 0,
        skipped: 0,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "py" {
            continue;
        }

        let rel_path = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let bytes = fs::read(path)?;
        let hash = format!("{:016x}", xxh3_64(&bytes));

        let existing_hash: Option<String> = conn
            .query_row(
                "SELECT content_hash FROM files WHERE file_path = ?1",
                params![rel_path],
                |row| row.get(0),
            )
            .optional()?;

        if existing_hash.as_deref() == Some(hash.as_str()) {
            stats.skipped += 1;
            continue;
        }

        // Remove stale file entry (ON DELETE CASCADE wipes old nodes/imports/edges/refs)
        conn.execute("DELETE FROM files WHERE file_path = ?1", params![rel_path])?;

        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES (?1, ?2, 'python', ?3, ?4)",
            params![rel_path, hash, bytes.len() as i64, now],
        )?;

        python::parse_python_file(conn, &rel_path, &bytes)?;
        stats.indexed += 1;
    }

    Ok(stats)
}