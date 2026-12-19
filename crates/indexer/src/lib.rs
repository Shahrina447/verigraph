pub mod python;
pub mod typescript;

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
    /// Language label stored in the `files.language` column.
    fn language(&self) -> &'static str;
    /// Parse `source` bytes from `rel_path` and insert nodes/imports/refs into `conn`.
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()>;
}

/// Built-in Python parser wrapper.
pub struct PythonParser;
impl LanguageParser for PythonParser {
    fn extension(&self) -> &'static str { "py" }
    fn language(&self) -> &'static str { "python" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        python::parse_python_file(conn, rel_path, source)
    }
}

/// Built-in TypeScript (`.ts`) parser wrapper.
pub struct TypeScriptParser;
impl LanguageParser for TypeScriptParser {
    fn extension(&self) -> &'static str { "ts" }
    fn language(&self) -> &'static str { "typescript" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        typescript::parse_typescript_file(conn, rel_path, source, false)
    }
}

/// Built-in TSX (`.tsx`) parser wrapper.
pub struct TsxParser;
impl LanguageParser for TsxParser {
    fn extension(&self) -> &'static str { "tsx" }
    fn language(&self) -> &'static str { "tsx" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        typescript::parse_typescript_file(conn, rel_path, source, true)
    }
}

/// Route a file extension (without leading dot) to its registered `LanguageParser`.
pub fn parser_for_extension(ext: &str) -> Option<Box<dyn LanguageParser>> {
    match ext {
        "py" => Some(Box::new(PythonParser)),
        "ts" => Some(Box::new(TypeScriptParser)),
        "tsx" => Some(Box::new(TsxParser)),
        _ => None,
    }
}

/// Index or re-index a single file. Returns true if the file was (re-)indexed,
/// false if the hash matched and it was skipped (or extension is unsupported).
pub fn index_file(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
    now: i64,
) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let indexed = index_file_inner(&tx, repo_root, rel_path, now)?;
    tx.commit()?;
    Ok(indexed)
}

fn index_file_inner(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
    now: i64,
) -> Result<bool> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let Some(parser) = parser_for_extension(ext) else {
        return Ok(false);
    };

    let full_path = repo_root.join(rel_path);
    let bytes = fs::read(&full_path)?;
    let hash = format!("{:016x}", xxh3_64(&bytes));

    let existing: Option<String> = conn
        .prepare_cached("SELECT content_hash FROM files WHERE file_path = ?1")?
        .query_row(params![rel_path], |row| row.get(0))
        .optional()?;

    if existing.as_deref() == Some(&hash) {
        return Ok(false);
    }

    // Delete outgoing edges before cascade so stale cross-file edges don't accumulate
    conn.prepare_cached(
        "DELETE FROM edges WHERE src_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
    )?
    .execute(params![rel_path])?;
    // kb_fts rows have no FK to nodes, so they must be cleared explicitly or
    // re-indexed files leave duplicate/stale FTS entries behind.
    conn.prepare_cached(
        "DELETE FROM kb_fts WHERE node_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
    )?
    .execute(params![rel_path])?;
    conn.prepare_cached("DELETE FROM files WHERE file_path = ?1")?
        .execute(params![rel_path])?;
    conn.prepare_cached(
        "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![rel_path, hash, parser.language(), bytes.len() as i64, now])?;

    parser.parse_file(conn, rel_path, &bytes)?;
    Ok(true)
}

pub fn index_repository(conn: &Connection, repo_root: &Path) -> Result<IndexStats> {
    let mut stats = IndexStats { indexed: 0, skipped: 0 };
    let tx = conn.unchecked_transaction()?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() { continue; }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if parser_for_extension(ext).is_none() { continue; }

        let rel_path = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        match index_file_inner(&tx, repo_root, &rel_path, now)? {
            true  => stats.indexed += 1,
            false => stats.skipped += 1,
        }
    }

    tx.commit()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_receiver_type_inference() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py', 'h1', 'python', 100, 0)",
            [],
        )
        .unwrap();

        let src = b"\
class HTTPAdapter:
    def send(self):
        return 1

def run():
    adapter = HTTPAdapter()
    adapter.send()
";
        python::parse_python_file(&conn, "a.py", src).unwrap();

        let raw: String = conn
            .query_row(
                "SELECT raw_symbol FROM unresolved_refs WHERE src_id = 'a.py::run' AND line = 7",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, "HTTPAdapter.send");
    }

    #[test]
    fn typescript_receiver_type_inference() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.ts', 'h1', 'typescript', 100, 0)",
            [],
        )
        .unwrap();

        let src = b"\
class UserService {
  getUser(id: string) { return id; }
}
export function run() {
  const svc = new UserService();
  svc.getUser('1');
}
";
        typescript::parse_typescript_file(&conn, "a.ts", src, false).unwrap();

        let raw: String = conn
            .query_row(
                "SELECT raw_symbol FROM unresolved_refs WHERE src_id = 'a.ts::run' AND line = 6",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, "UserService.getUser");
    }
}