pub mod python;
pub mod typescript;
pub mod manifest;
pub mod rust_lang;
mod parallel;

pub use slicer::schema::init_db as init_schema;
pub use slicer::schema::migrate_db;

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

/// Built-in JavaScript (`.js`, `.mjs`, `.cjs`) parser — dedicated JS grammar.
pub struct JavaScriptParser;
impl LanguageParser for JavaScriptParser {
    fn extension(&self) -> &'static str { "js" }
    fn language(&self) -> &'static str { "javascript" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        typescript::parse_javascript_file(conn, rel_path, source)
    }
}

/// Built-in JSX (`.jsx`) parser — the JavaScript grammar covers JSX natively.
pub struct JsxParser;
impl LanguageParser for JsxParser {
    fn extension(&self) -> &'static str { "jsx" }
    fn language(&self) -> &'static str { "jsx" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        typescript::parse_javascript_file(conn, rel_path, source)
    }
}

/// Built-in Rust (`.rs`) parser wrapper.
pub struct RustParser;
impl LanguageParser for RustParser {
    fn extension(&self) -> &'static str { "rs" }
    fn language(&self) -> &'static str { "rust" }
    fn parse_file(&self, conn: &Connection, rel_path: &str, source: &[u8]) -> Result<()> {
        rust_lang::parse_rust_file(conn, rel_path, source)
    }
}

/// Route a file extension (without leading dot) to its registered `LanguageParser`.
pub fn parser_for_extension(ext: &str) -> Option<Box<dyn LanguageParser>> {
    match ext {
        "py"  => Some(Box::new(PythonParser)),
        "ts"  => Some(Box::new(TypeScriptParser)),
        "tsx" => Some(Box::new(TsxParser)),
        "js" | "mjs" | "cjs" => Some(Box::new(JavaScriptParser)),
        "jsx" => Some(Box::new(JsxParser)),
        "rs"  => Some(Box::new(RustParser)),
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

    // Manifest files (Cargo.toml, pyproject.toml, package.json, Dockerfile)
    // go into asset_refs only — never the semantic call graph.
    if manifest::is_manifest(rel_path) {
        let full_path = repo_root.join(rel_path);
        if !full_path.exists() { return Ok(false); }
        let bytes = fs::read(&full_path)?;
        let hash = format!("{:016x}", xxh3_64(&bytes));
        // Check if unchanged
        let existing: Option<String> = conn
            .prepare_cached("SELECT content_hash FROM files WHERE file_path = ?1")?
            .query_row(params![rel_path], |row| row.get(0))
            .optional()?;
        if existing.as_deref() == Some(&hash) { return Ok(false); }
        // Clear stale asset_refs for this file
        conn.prepare_cached("DELETE FROM asset_refs WHERE src_file = ?1")?
            .execute(params![rel_path])?;
        conn.prepare_cached("DELETE FROM files WHERE file_path = ?1")?
            .execute(params![rel_path])?;
        conn.prepare_cached(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES (?1, ?2, 'config', ?3, ?4)",
        )?.execute(params![rel_path, hash, bytes.len() as i64, now])?;
        manifest::parse_manifest(conn, rel_path, &bytes)?;
        return Ok(true);
    }

    // Drop unknown extensions (non-manifest, non-code)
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

    // kb_fts is derived from `nodes` (parsers no longer write FTS rows), so
    // duplicate definitions cannot produce duplicate FTS rows.
    conn.prepare_cached(
        "DELETE FROM kb_fts WHERE node_id IN (SELECT id FROM nodes WHERE file_path = ?1)",
    )?
    .execute(params![rel_path])?;
    conn.prepare_cached(
        "INSERT INTO kb_fts (node_id, name, qualified_name, kb_l0_sig, kb_l1_contract)
         SELECT id, name, qualified_name, kb_l0_sig, kb_l1_contract
         FROM nodes WHERE file_path = ?1 AND kind != 'file'",
    )?
    .execute(params![rel_path])?;
    Ok(true)
}

/// Collect repo-relative, forward-slash paths of all parseable source files.
fn collect_candidate_files(repo_root: &Path) -> Result<Vec<String>> {
    let mut candidates = Vec::new();
    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() { continue; }
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if parser_for_extension(ext).is_some() || manifest::is_manifest(&rel) {
            candidates.push(rel);
        }
    }
    Ok(candidates)
}

pub fn index_repository(conn: &Connection, repo_root: &Path) -> Result<IndexStats> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let candidates = collect_candidate_files(repo_root)?;

    // Single-file (and empty) repositories keep the cheap serial path; the
    // watcher's per-file reindex calls index_file directly.
    if candidates.len() <= 1 {
        let mut stats = IndexStats { indexed: 0, skipped: 0 };
        let tx = conn.unchecked_transaction()?;
        for rel_path in &candidates {
            match index_file_inner(&tx, repo_root, rel_path, now)? {
                true => stats.indexed += 1,
                false => stats.skipped += 1,
            }
        }
        tx.commit()?;
        return Ok(stats);
    }

    // Multi-file repositories: parse chunks in parallel on rayon workers into
    // private in-memory databases, then bulk-flush into one transaction.
    parallel::index_parallel(conn, repo_root, candidates, now)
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
    fn single_file_index_restores_schema_state() {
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
        // Seven core indexes plus idx_asset_refs_src from the config layer.
        assert_eq!(index_count, 8);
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

    #[test]
    fn javascript_receiver_type_inference_and_calls() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.js', 'h1', 'javascript', 100, 0)",
            [],
        )
        .unwrap();

        let src = b"\
class UserService {
  getUser(id) { return id; }
}
export function run() {
  const svc = new UserService();
  svc.getUser('1');
  helper();
}
function helper() { return 2; }
";
        typescript::parse_javascript_file(&conn, "a.js", src).unwrap();

        let classes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'class' AND name = 'UserService'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let funcs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'func' AND name IN ('run', 'helper', 'getUser')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let raw: String = conn
            .query_row(
                "SELECT raw_symbol FROM unresolved_refs WHERE src_id = 'a.js::run' AND line = 6",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(classes, 1);
        assert_eq!(funcs, 3);
        assert_eq!(raw, "UserService.getUser");
    }

    #[test]
    fn jsx_file_parses_with_javascript_grammar() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.jsx', 'h1', 'jsx', 100, 0)",
            [],
        )
        .unwrap();

        let src = b"\
import { render } from './dom.js';

export function Card({ title }) {
  return <section>{title}</section>;
}

render(<Card title=\"x\" />);
";
        typescript::parse_javascript_file(&conn, "a.jsx", src).unwrap();

        let file_node: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE id = 'file::a.jsx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let funcs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE file_path = 'a.jsx' AND kind = 'func'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let import_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM imports WHERE file_path = 'a.jsx' AND symbol_name = 'render'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let call_refs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE file_path = 'a.jsx' AND kind = 'calls'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(file_node, 1);
        assert_eq!(funcs, 1);
        assert_eq!(import_rows, 1);
        assert!(call_refs >= 1, "expected call refs from JSX render call");
    }

    #[test]
    fn parallel_index_preserves_rows_fts_invariants_and_skips_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "verigraph_parallel_index_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("pkg/sub")).unwrap();
        fs::write(root.join("pkg/a.py"), b"def alpha():\n    return beta()\ndef beta():\n    return 1\n").unwrap();
        fs::write(root.join("pkg/sub/b.py"), b"from ..a import beta\n\ndef gamma():\n    return beta()\n").unwrap();
        fs::write(root.join("pkg/c.ts"), b"class Svc { run() { return 1; } }\n").unwrap();
        fs::write(root.join("pkg/d.tsx"), b"export const handler = () => { return 2; };\n").unwrap();
        fs::write(root.join("pkg/e.js"), b"import { h } from './d.tsx';\nexport function go() { return h(); }\n").unwrap();

        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let stats = index_repository(&conn, &root).unwrap();

        assert_eq!(stats.indexed, 5);
        assert_eq!(stats.skipped, 0);

        let files: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .unwrap();
        let symbol_nodes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind != 'file'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let fts_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM kb_fts", [], |row| row.get(0))
            .unwrap();
        let refs: i64 = conn
            .query_row("SELECT COUNT(*) FROM unresolved_refs", [], |row| row.get(0))
            .unwrap();
        let imports: i64 = conn
            .query_row("SELECT COUNT(*) FROM imports", [], |row| row.get(0))
            .unwrap();

        assert_eq!(files, 5);
        assert!(symbol_nodes >= 5, "expected symbol nodes, got {symbol_nodes}");
        assert!(refs >= 2, "expected unresolved refs, got {refs}");
        assert!(imports >= 1, "expected import rows, got {imports}");
        assert_eq!(fts_rows, symbol_nodes, "kb_fts must hold exactly one row per non-file node");

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name LIKE 'idx_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let violations: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_foreign_key_check",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(foreign_keys, 1);
        // Seven core indexes plus idx_asset_refs_src; the bulk path drops and
        // recreates only the seven, leaving the asset index untouched.
        assert_eq!(index_count, 8);
        assert_eq!(violations, 0);

        let rerun = index_repository(&conn, &root).unwrap();
        assert_eq!(rerun.indexed, 0);
        assert_eq!(rerun.skipped, 5);
        let fts_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM kb_fts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fts_after, symbol_nodes);

        fs::remove_dir_all(&root).unwrap();
    }
}
