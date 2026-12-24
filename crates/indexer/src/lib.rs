//! Indexing crate: language routing, per-file hashing/skip, and the parallel
//! parse-then-flush pipeline. Parsers emit `graphdb::rows::ParsedFile` values;
//! this module plus `graphdb::rows::write_parsed_file` are the only places
//! that touch the database during indexing.

pub mod binding;
pub mod c_lang;
pub mod manifest;
pub mod parallel;
pub mod parallel_parse;
pub mod python;
pub mod rust_lang;
pub mod typescript;

pub use graphdb::schema::{init_db as init_schema, migrate_db};

use anyhow::{anyhow, Result};
use graphdb::rows::ParsedFile;
use ignore::WalkBuilder;
use lang;
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_64;

pub struct IndexStats {
    pub indexed: usize,
    pub skipped: usize,
}

/// Language parser trait — one implementation per indexed language surface.
/// Implementations emit rows only; they never see SQL.
pub trait LanguageParser: Send + Sync {
    /// File extension this parser handles (without the dot).
    fn extension(&self) -> &'static str;
    /// Parse `source` bytes from `rel_path` into rows.
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile>;
}

pub struct PythonParser;
impl LanguageParser for PythonParser {
    fn extension(&self) -> &'static str { "py" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        python::parse_python_file(rel_path, source)
    }
}

pub struct TypeScriptParser;
impl LanguageParser for TypeScriptParser {
    fn extension(&self) -> &'static str { "ts" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        typescript::parse_module_file(rel_path, source, "ts")
    }
}

pub struct TsxParser;
impl LanguageParser for TsxParser {
    fn extension(&self) -> &'static str { "tsx" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        typescript::parse_module_file(rel_path, source, "tsx")
    }
}

pub struct JavaScriptParser;
impl LanguageParser for JavaScriptParser {
    fn extension(&self) -> &'static str { "js" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        typescript::parse_module_file(rel_path, source, "js")
    }
}

pub struct JsxParser;
impl LanguageParser for JsxParser {
    fn extension(&self) -> &'static str { "jsx" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        typescript::parse_module_file(rel_path, source, "jsx")
    }
}

pub struct CParser;
impl LanguageParser for CParser {
    fn extension(&self) -> &'static str { "c" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        c_lang::parse_c_file(rel_path, source)
    }
}

pub struct HeaderParser;
impl LanguageParser for HeaderParser {
    fn extension(&self) -> &'static str { "h" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        c_lang::parse_c_file(rel_path, source)
    }
}

pub struct RustParser;
impl LanguageParser for RustParser {
    fn extension(&self) -> &'static str { "rs" }
    fn parse_file(&self, rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
        rust_lang::parse_rust_file(rel_path, source)
    }
}

/// Route a file extension (without leading dot) to its parser. The extension
/// space itself is owned by the `lang` registry; this table only maps each
/// routed extension to the parser implementation.
pub fn parser_for_extension(ext: &str) -> Option<Box<dyn LanguageParser>> {
    match ext {
        "py"  => Some(Box::new(PythonParser)),
        "ts"  => Some(Box::new(TypeScriptParser)),
        "tsx" => Some(Box::new(TsxParser)),
        "js" | "mjs" | "cjs" => Some(Box::new(JavaScriptParser)),
        "jsx" => Some(Box::new(JsxParser)),
        "rs"  => Some(Box::new(RustParser)),
        "c"   => Some(Box::new(CParser)),
        "h"   => Some(Box::new(HeaderParser)),
        _ => None,
    }
}

/// Parse one file (code or manifest) into rows, choosing the parser from the
/// shared language/manifest routing rules.
pub fn parse_file(rel_path: &str, source: &[u8]) -> Result<ParsedFile> {
    if manifest::is_manifest(rel_path) {
        return manifest::parse_manifest(rel_path, source);
    }
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let parser = parser_for_extension(ext)
        .ok_or_else(|| anyhow!("no parser registered for {rel_path}"))?;
    parser.parse_file(rel_path, source)
}

/// XXH3-64 content hash (the `files.content_hash` column).
pub fn content_hash(bytes: &[u8]) -> String {
    format!("{:016x}", xxh3_64(bytes))
}

/// Index or re-index a single file. Returns true when the file was (re-)
/// indexed, false when the content hash matched and it was skipped.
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
    // Unroutable files (unknown extension, unhandled manifest) are skips.
    let routable = manifest::is_manifest(rel_path)
        || Path::new(rel_path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(lang::is_indexed_extension);
    if !routable {
        return Ok(false);
    }

    let bytes = fs::read(repo_root.join(rel_path))?;
    let hash = content_hash(&bytes);

    let existing: Option<String> = conn
        .prepare_cached(graphdb::sql::FILE_HASH_LOOKUP)?
        .query_row(params![rel_path], |row| row.get(0))
        .optional()?;
    if existing.as_deref() == Some(hash.as_str()) {
        return Ok(false);
    }

    let parsed = parse_file(rel_path, &bytes)?;
    graphdb::rows::write_parsed_file(conn, &parsed, &hash, now)?;
    Ok(true)
}

/// Collect repo-relative, forward-slash paths of all parseable files: every
/// registry-indexed extension plus handled manifests.
fn collect_candidate_files(repo_root: &Path) -> Result<Vec<String>> {
    let mut candidates = Vec::new();
    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        // Skip build artifacts and C/C++ build directories that gitignore may
        // not cover in vendored checkouts.
        let skip_artifact = rel.split('/').any(|segment| {
            segment == "build"
                || segment.starts_with("cmake-build-")
                || segment == "CMakeFiles"
                || segment == ".deps"
                || segment == "autom4te.cache"
        });
        if !skip_artifact && (lang::is_indexed_extension(ext) || manifest::is_manifest(&rel)) {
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
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Parse + write a fixture exactly as the index paths do (writer creates
    /// the files row and the file node).
    fn write_fixture(conn: &Connection, rel_path: &str, source: &[u8]) {
        let parsed = parse_file(rel_path, source).unwrap();
        graphdb::rows::write_parsed_file(conn, &parsed, "h1", 0).unwrap();
    }

    #[test]
    fn python_receiver_type_inference() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let src = b"\
class HTTPAdapter:
    def send(self):
        return 1

def run():
    adapter = HTTPAdapter()
    adapter.send()
";
        write_fixture(&conn, "a.py", src);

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
    fn python_async_functions_are_indexed_as_nodes() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let src = b"async def fetch_all():\n    await helper()\n\nasync def helper():\n    return 1\n";
        write_fixture(&conn, "a.py", src);

        let async_nodes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'func' AND name IN ('fetch_all', 'helper')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let async_calls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE src_id = 'a.py::fetch_all'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(async_nodes, 2);
        assert_eq!(async_calls, 1);
    }

    #[test]
    fn duplicate_node_updates_do_not_cascade_unresolved_calls() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        write_fixture(
            &conn,
            "a.py",
            b"def duplicate():\n    first()\ndef duplicate():\n    second()\n",
        );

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

        write_fixture(
            &conn,
            "a.ts",
            b"function duplicate() { first(); }\nfunction duplicate() { second(); }\n",
        );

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
        assert_eq!(index_count as usize, graphdb::SECONDARY_INDEX_COUNT);
        assert_eq!(violation_count, 0);
    }

    #[test]
    fn typescript_receiver_type_inference() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let src = b"\
class UserService {
  getUser(id: string) { return id; }
}
export function run() {
  const svc = new UserService();
  svc.getUser('1');
}
";
        write_fixture(&conn, "a.ts", src);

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
        write_fixture(&conn, "a.js", src);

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

        let src = b"\
import { render } from './dom.js';

export function Card({ title }) {
  return <section>{title}</section>;
}

render(<Card title=\"x\" />);
";
        write_fixture(&conn, "a.jsx", src);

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
        assert_eq!(index_count as usize, graphdb::SECONDARY_INDEX_COUNT);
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

    #[test]
    fn c_source_maps_structs_functions_includes_and_calls() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let src = b"#include <stdio.h>\n#include \"util.h\"\n#include \"../lib/extra.h\"\n\ntypedef struct Point { int x; int y; } PointT;\n\nstatic int helper(int v) { return v + 1; }\n\nint run(int n) {\n    PointT p = {0};\n    int r = helper(n);\n    return r;\n}\n";
        write_fixture(&conn, "src/main.c", src);

        let funcs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'func' AND name IN ('helper', 'run')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let classes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'class' AND name = 'PointT'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let includes: Vec<String> = conn
            .prepare("SELECT module_path FROM imports WHERE file_path = 'src/main.c' ORDER BY module_path")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        let call_refs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE file_path = 'src/main.c' AND kind = 'calls'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(funcs, 2);
        assert_eq!(classes, 1);
        // System header excluded; both local includes kept extension-ful.
        assert_eq!(includes, vec!["../lib/extra.h".to_string(), "util.h".to_string()]);
        assert!(call_refs >= 1, "expected call ref from helper()");
    }

    #[test]
    fn python_decorator_emits_call_ref() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let src = b"import dataclasses\nfrom flask import app\n\n@dataclasses.dataclass\n@app.route('/ping')\nclass Ping:\n    x: int = 0\n";
        write_fixture(&conn, "a.py", src);
        let refs: Vec<String> = conn
            .prepare("SELECT raw_symbol FROM unresolved_refs WHERE kind = 'calls' AND file_path = 'a.py'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(refs.iter().any(|r| r.contains("dataclasses.dataclass")), "expected @dataclasses.dataclass ref, got {refs:?}");
        assert!(refs.iter().any(|r| r.contains("app.route")), "expected @app.route ref, got {refs:?}");
    }

    #[test]
    fn jsx_component_emits_call_ref() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let src = b"import React from 'react';\nimport { Button } from './Button';\nexport function Page() {\n  return <Button onClick={handleSave} />;\n}\n";
        write_fixture(&conn, "a.tsx", src);
        let refs: Vec<String> = conn
            .prepare("SELECT raw_symbol FROM unresolved_refs WHERE kind = 'calls' AND file_path = 'a.tsx'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(refs.iter().any(|r| r == "Button"), "expected JSX Button ref, got {refs:?}");
    }

    #[test]
    fn c_struct_field_function_pointer_emits_call_ref() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let src = b"typedef void (*cb_t)(void);\nstruct Ops { cb_t on_data; };\nvoid handle_data(void) {}\nvoid setup(void) {\n    struct Ops o = { .on_data = handle_data };\n}\n";
        write_fixture(&conn, "a.c", src);
        let refs: Vec<String> = conn
            .prepare("SELECT raw_symbol FROM unresolved_refs WHERE kind = 'calls' AND file_path = 'a.c'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(refs.iter().any(|r| r == "handle_data"), "expected struct-field callback ref to handle_data, got {refs:?}");
    }

    #[test]
    fn manifest_and_rust_fixtures_flow_through_the_shared_writer() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        write_fixture(&conn, "Cargo.toml", b"[dependencies]\nanyhow = \"1.0\"\n");
        write_fixture(&conn, "requirements.txt", b"flask>=2.0\n");
        write_fixture(&conn, "m.rs", b"pub struct Widget;\nimpl Widget {\n    pub fn build(&self) -> u32 { 1 }\n}\npub fn main() { let w = Widget; let _ = w; }\nuse std::collections::HashMap;\n");

        let assets: i64 = conn
            .query_row("SELECT COUNT(*) FROM asset_refs", [], |row| row.get(0))
            .unwrap();
        let rust_class: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind = 'class' AND name = 'Widget'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let rust_use: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM imports WHERE file_path = 'm.rs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(assets, 2);
        assert_eq!(rust_class, 1);
        assert_eq!(rust_use, 1);
        let _ = lang::LANGUAGE_CONFIG;
    }
}
