pub mod python;
pub mod typescript;

pub use slicer::schema::init_db as init_schema;

use anyhow::{anyhow, Result};
use ignore::WalkBuilder;
use rusqlite::{params, Connection, OptionalExtension};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_64;

pub(crate) fn execute_cached<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<usize> {
    conn.prepare_cached(sql)?.execute(params)
}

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
    let clean_database: bool = conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM files)
            AND NOT EXISTS (SELECT 1 FROM nodes)
            AND NOT EXISTS (SELECT 1 FROM imports)
            AND NOT EXISTS (SELECT 1 FROM edges)
            AND NOT EXISTS (SELECT 1 FROM unresolved_refs)
            AND NOT EXISTS (SELECT 1 FROM kb_fts)",
        [],
        |row| row.get(0),
    )?;
    if clean_database {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }

    let result = index_repository_inner(conn, repo_root, clean_database);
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

fn index_repository_inner(
    conn: &Connection,
    repo_root: &Path,
    bulk_load: bool,
) -> Result<IndexStats> {
    let mut stats = IndexStats { indexed: 0, skipped: 0 };
    let tx = conn.unchecked_transaction()?;
    if bulk_load {
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_nodes_file;
             DROP INDEX IF EXISTS idx_nodes_qname;
             DROP INDEX IF EXISTS idx_imports_file;
             DROP INDEX IF EXISTS idx_imports_symbol;
             DROP INDEX IF EXISTS idx_edges_outbound;
             DROP INDEX IF EXISTS idx_edges_inbound;
             DROP INDEX IF EXISTS idx_unresolved_file;",
        )?;
    }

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

    if bulk_load {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file_path);
             CREATE INDEX IF NOT EXISTS idx_nodes_qname ON nodes(qualified_name);
             CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_path);
             CREATE INDEX IF NOT EXISTS idx_imports_symbol ON imports(file_path, alias, symbol_name);
             CREATE INDEX IF NOT EXISTS idx_edges_outbound ON edges(src_id, kind);
             CREATE INDEX IF NOT EXISTS idx_edges_inbound ON edges(dst_id, kind);
             CREATE INDEX IF NOT EXISTS idx_unresolved_file ON unresolved_refs(file_path);",
        )?;
    }

    tx.commit()?;
    Ok(stats)
}

fn check_foreign_keys(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        return Err(anyhow!(
            "bulk indexing found a foreign-key violation: table {}, row {:?}, parent {}, constraint {}",
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?
        ));
    }
    Ok(())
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
    fn duplicate_node_updates_do_not_cascade_unresolved_calls() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py', 'h1', 'python', 100, 0)",
            [],
        )
        .unwrap();

        python::parse_python_file(
            &conn,
            "a.py",
            b"def duplicate():\n    first()\ndef duplicate():\n    second()\n",
        )
        .unwrap();

        let call_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE src_id = 'a.py::duplicate'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(call_count, 2);
    }

    #[test]
    fn duplicate_typescript_node_updates_do_not_cascade_unresolved_calls() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.ts', 'h1', 'typescript', 100, 0)",
            [],
        )
        .unwrap();

        typescript::parse_typescript_file(
            &conn,
            "a.ts",
            b"function duplicate() { first(); }\nfunction duplicate() { second(); }\n",
            false,
        )
        .unwrap();

        let call_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE src_id = 'a.ts::duplicate'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(call_count, 2);
    }

    #[test]
    fn clean_repository_bulk_index_restores_foreign_keys_and_indexes() {
        let root = std::env::temp_dir().join(format!(
            "verigraph_bulk_index_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.py"), b"def caller():\n    target()\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let stats = index_repository(&conn, &root).unwrap();

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name LIKE 'idx_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let violation_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();

        fs::remove_dir_all(&root).unwrap();
        assert_eq!(stats.indexed, 1);
        assert_eq!(foreign_keys, 1);
        assert_eq!(index_count, 7);
        assert_eq!(violation_count, 0);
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