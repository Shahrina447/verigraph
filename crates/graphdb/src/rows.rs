//! Row types emitted by parsers, plus the single database writer for a parsed
//! file. Parsers never touch SQL: they populate a `ParsedFile` value and the
//! index paths hand it to `write_parsed_file`, which owns every statement
//! (from `graphdb::sql`) and every delete-before-insert ordering rule.

use crate::sql;
use anyhow::Result;
use lang::kinds;
use rusqlite::{Connection, params};
use std::collections::HashSet;

pub struct ImportRow {
    pub module_path: String,
    pub symbol_name: Option<String>,
    pub alias: Option<String>,
    pub is_wildcard: bool,
    pub is_reexport: bool,
    pub line: i64,
}

pub struct RefRow {
    pub src_id: String,
    pub raw_symbol: String,
    pub kind: &'static str,
    pub line: i64,
    pub enclosing_class: Option<String>,
}

pub struct AssetRow {
    pub ref_kind: &'static str,
    pub ref_key: String,
    pub detail: Option<String>,
}

pub struct NodeRow {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub qualified_name: String,
    pub start_line: i64,
    pub end_line: i64,
    pub start_byte: i64,
    pub end_byte: i64,
    pub kb_l0_sig: String,
    pub kb_l1_contract: String,
}

/// Everything one parsed source or manifest file contributes to the graph.
/// Nodes are keyed by id with last-definition-wins semantics, matching the
/// previous SQL upsert behavior for duplicate definitions.
pub struct ParsedFile {
    pub file_path: String,
    pub language: &'static str,
    pub size_bytes: i64,
    pub total_lines: i64,
    /// True when tree-sitter produced ERROR/MISSING nodes during parsing.
    /// Partial results are still indexed; callers can mark the DB row.
    pub has_parse_error: bool,
    nodes: Vec<NodeRow>,
    imports: Vec<ImportRow>,
    refs: Vec<RefRow>,
    assets: Vec<AssetRow>,
}

impl ParsedFile {
    pub fn new(file_path: &str, language: &'static str, source: &[u8]) -> Self {
        let total_lines = source.iter().filter(|&&b| b == b'\n').count() as i64 + 1;
        Self {
            file_path: file_path.to_string(),
            language,
            size_bytes: source.len() as i64,
            total_lines,
            has_parse_error: false,
            nodes: Vec::new(),
            imports: Vec::new(),
            refs: Vec::new(),
            assets: Vec::new(),
        }
    }

    /// Insert-or-replace a symbol node keyed by id (duplicate definitions keep
    /// the last span/signature, exactly like the previous SQL upsert).
    pub fn push_node(&mut self, row: NodeRow) {
        if let Some(existing) = self.nodes.iter_mut().find(|n| n.id == row.id) {
            *existing = row;
        } else {
            self.nodes.push(row);
        }
    }

    pub fn push_import(&mut self, row: ImportRow) {
        self.imports.push(row);
    }

    pub fn push_ref(&mut self, row: RefRow) {
        self.refs.push(row);
    }

    pub fn push_asset(&mut self, row: AssetRow) {
        self.assets.push(row);
    }

    pub fn nodes(&self) -> &[NodeRow] {
        &self.nodes
    }

    pub fn imports(&self) -> &[ImportRow] {
        &self.imports
    }

    pub fn refs(&self) -> &[RefRow] {
        &self.refs
    }

    pub fn assets(&self) -> &[AssetRow] {
        &self.assets
    }
}

/// Record a file that was considered but not indexed, for 100% accountability.
pub fn write_skipped_file(
    conn: &Connection,
    file_path: &str,
    reason: lang::SkipReason,
    size_bytes: Option<i64>,
    now: i64,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO skipped_files (file_path, reason, size_bytes, last_seen_at)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![file_path, reason.as_str(), size_bytes, now])?;
    Ok(())
}

/// Mark a file as having had parse errors (tree-sitter ERROR nodes).
/// Does not block indexing — partial results are still written.
pub fn mark_parse_error(conn: &Connection, file_path: &str) -> Result<()> {
    conn.prepare_cached(
        "UPDATE files SET has_parse_error = 1 WHERE file_path = ?1",
    )?
    .execute(params![file_path])?;
    Ok(())
}

/// Write one parsed file into the database. Must run inside an open
/// transaction owned by the caller (serial index path or parallel flush).
///
/// Ordering: clear the previous rows for this file (out-edges, FTS, asset refs,
/// files row — cascading nodes/imports/refs), then insert files → file node →
/// symbol nodes → imports → refs → assets, then derive FTS rows from nodes.
pub fn write_parsed_file(
    conn: &Connection,
    parsed: &ParsedFile,
    content_hash: &str,
    now: i64,
) -> Result<()> {
    let path = parsed.file_path.as_str();

    conn.prepare_cached(sql::DELETE_FILE_OUT_EDGES)?
        .execute(params![path])?;
    conn.prepare_cached(sql::DELETE_FILE_FTS)?
        .execute(params![path])?;
    conn.prepare_cached(sql::DELETE_FILE_ASSET_REFS)?
        .execute(params![path])?;
    conn.prepare_cached(sql::DELETE_FILE_ROW)?
        .execute(params![path])?;

    conn.prepare_cached(sql::FILES_UPSERT)?
        .execute(params![path, content_hash, parsed.language, parsed.size_bytes, now])?;

    // File node: id "file::<path>", spans the whole file.
    let file_node_id = format!("file::{path}");
    let file_name = path.rsplit('/').next().unwrap_or(path);
    conn.prepare_cached(sql::NODES_UPSERT)?
        .execute(params![
            file_node_id,
            kinds::NODE_FILE,
            file_name,
            path,
            path,
            1,
            parsed.total_lines,
            0,
            parsed.size_bytes,
            format!("module {path}"),
            "",
        ])?;

    let mut stmt_nodes = conn.prepare_cached(sql::NODES_UPSERT)?;
    for node in parsed.nodes() {
        stmt_nodes.execute(params![
            node.id,
            node.kind,
            node.name,
            node.qualified_name,
            path,
            node.start_line,
            node.end_line,
            node.start_byte,
            node.end_byte,
            node.kb_l0_sig,
            node.kb_l1_contract,
        ])?;
    }

    let mut stmt_imports = conn.prepare_cached(sql::IMPORTS_INSERT)?;
    for import in parsed.imports() {
        stmt_imports.execute(params![
            path,
            import.module_path,
            import.symbol_name,
            import.alias,
            import.is_wildcard as i64,
            import.is_reexport as i64,
            import.line,
        ])?;
    }

    let mut stmt_refs = conn.prepare_cached(sql::REFS_INSERT)?;
    for reference in parsed.refs() {
        stmt_refs.execute(params![
            reference.src_id,
            reference.raw_symbol,
            reference.kind,
            path,
            reference.line,
            reference.enclosing_class,
        ])?;
    }

    let mut stmt_assets = conn.prepare_cached(sql::ASSET_INSERT)?;
    for asset in parsed.assets() {
        stmt_assets.execute(params![
            path,
            asset.ref_kind,
            asset.ref_key,
            asset.detail,
        ])?;
    }

    conn.prepare_cached(sql::FTS_DERIVE_BY_FILE)?
        .execute(params![path])?;

    Ok(())
}

/// Batch-optimised flush: drops FTS5 and secondary indexes before writing,
/// clears all changed-file rows in bounded SQL statements, inserts all rows, then
/// rebuilds indexes and derives FTS in one pass. Called only from the parallel
/// bulk path; the serial single-file path calls `write_parsed_file` directly.
pub fn flush_batch(
    conn: &Connection,
    parsed_files: &[&ParsedFile],
    hashes: &[&str],
    now: i64,
    bulk_load: bool,
) -> anyhow::Result<()> {
    if parsed_files.is_empty() {
        return Ok(());
    }

    // ── 1. Build the changed-file set once ───────────────────────────────
    let file_paths: Vec<&str> = parsed_files.iter().map(|f| f.file_path.as_str()).collect();

    // ── 2. Clear all previous rows for changed files in bounded batches ──
    // Three separate passes to respect FK ordering:
    // edges first (they reference nodes), then fts (no FK), then files
    // (cascade clears nodes/imports/refs/assets).
    const FILE_PATHS_PER_DELETE: usize = 1000;
    for batch in file_paths.chunks(FILE_PATHS_PER_DELETE) {
        let placeholders = batch
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        conn.prepare(&format!(
            "DELETE FROM edges WHERE src_id IN (
                 SELECT id FROM nodes WHERE file_path IN ({placeholders}))"
        ))?
        .execute(rusqlite::params_from_iter(batch.iter()))?;

        conn.prepare(&format!(
            "DELETE FROM kb_fts WHERE node_id IN (
                 SELECT id FROM nodes WHERE file_path IN ({placeholders}))"
        ))?
        .execute(rusqlite::params_from_iter(batch.iter()))?;

        conn.prepare(&format!(
            "DELETE FROM files WHERE file_path IN ({placeholders})"
        ))?
        .execute(rusqlite::params_from_iter(batch.iter()))?;
    }

    // ── 3. Insert all rows ───────────────────────────────────────────────
    if bulk_load {
        // FTS5 triggers cause quadratic churn at 100k+ inserts; drop the
        // virtual table and rebuild it after all inserts are done.
        conn.execute_batch("DROP TABLE IF EXISTS kb_fts;")?;
    }

    let mut stmt_files  = conn.prepare_cached(sql::FILES_UPSERT)?;
    let mut stmt_nodes  = conn.prepare_cached(sql::NODES_UPSERT)?;
    let mut stmt_imp    = conn.prepare_cached(sql::IMPORTS_INSERT)?;
    let mut stmt_refs   = conn.prepare_cached(sql::REFS_INSERT)?;
    let mut stmt_assets = conn.prepare_cached(sql::ASSET_INSERT)?;

    for (parsed, &hash) in parsed_files.iter().zip(hashes.iter()) {
        let path = parsed.file_path.as_str();
        let file_node_id = format!("file::{path}");
        let local_node_ids: HashSet<&str> =
            parsed.nodes().iter().map(|node| node.id.as_str()).collect();

        stmt_files.execute(params![path, hash, parsed.language, parsed.size_bytes, now])?;

        // File node
        let file_name = path.rsplit('/').next().unwrap_or(path);
        stmt_nodes.execute(params![
            file_node_id,
            kinds::NODE_FILE,
            file_name,
            path,
            path,
            1i64,
            parsed.total_lines,
            0i64,
            parsed.size_bytes,
            format!("module {path}"),
            "",
        ])?;

        for node in parsed.nodes() {
            stmt_nodes.execute(params![
                node.id, node.kind, node.name, node.qualified_name, path,
                node.start_line, node.end_line, node.start_byte, node.end_byte,
                node.kb_l0_sig, node.kb_l1_contract,
            ])?;
        }
        for import in parsed.imports() {
            stmt_imp.execute(params![
                path, import.module_path, import.symbol_name, import.alias,
                import.is_wildcard as i64, import.is_reexport as i64, import.line,
            ])?;
        }
        for reference in parsed.refs() {
            let src_id = if local_node_ids.contains(reference.src_id.as_str()) {
                reference.src_id.as_str()
            } else {
                // Rust impls for macro-generated or generic types may have
                // call sites without a corresponding indexed type node.
                file_node_id.as_str()
            };
            stmt_refs.execute(params![
                src_id, reference.raw_symbol, reference.kind,
                path, reference.line, reference.enclosing_class,
            ])?;
        }
        for asset in parsed.assets() {
            stmt_assets.execute(params![
                path,
                asset.ref_kind,
                asset.ref_key,
                asset.detail,
            ])?;
        }
    }

    // ── 4. Rebuild FTS5 and derive rows in one INSERT … SELECT ───────────
    if bulk_load {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
                 node_id UNINDEXED, name, qualified_name, kb_l0_sig, kb_l1_contract
             );",
        )?;
    }
    conn.execute_batch(
        "INSERT INTO kb_fts (node_id, name, qualified_name, kb_l0_sig, kb_l1_contract)
         SELECT id, name, qualified_name, kb_l0_sig, kb_l1_contract
         FROM nodes n
         WHERE kind != 'file'
           AND id NOT IN (SELECT node_id FROM kb_fts);",
    )?;

    Ok(())
}
/// `lang::kinds`, including the `is_semantic` flag those kinds imply.
pub struct EdgeInput<'a> {
    pub src_id: &'a str,
    pub dst_id: &'a str,
    pub kind: &'a str,
    pub call_line: Option<i64>,
    pub call_expr: Option<&'a str>,
    pub confidence: f64,
    pub source_tier: &'a str,
}

pub fn insert_edge(conn: &Connection, edge: EdgeInput<'_>) -> Result<()> {
    let EdgeInput {
        src_id,
        dst_id,
        kind,
        call_line,
        call_expr,
        confidence,
        source_tier,
    } = edge;
    // Self-loops carry no traversal information and inflate inbound degree
    // (dead-code detection), so they are never stored.
    if src_id == dst_id {
        return Ok(());
    }
    conn.prepare_cached(sql::EDGE_INSERT)?
        .execute(params![
            src_id,
            dst_id,
            kind,
            call_line,
            call_expr,
            confidence,
            source_tier,
            kinds::is_semantic(kind) as i64,
        ])?;
    if kind == kinds::EDGE_CALLS
        && let Some(line) = call_line {
            conn.prepare_cached(sql::CALL_SITE_INSERT)?.execute(params![
                src_id,
                dst_id,
                kind,
                line,
                call_expr,
            ])?;
        }
    Ok(())
}

/// Insert an edge kind that carries no call-site metadata (imports/inherits).
pub fn insert_edge_no_meta(
    conn: &Connection,
    src_id: &str,
    dst_id: &str,
    kind: &str,
    confidence: f64,
    source_tier: &str,
) -> Result<()> {
    // Self-loops carry no traversal information and inflate inbound degree
    // (dead-code detection), so they are never stored.
    if src_id == dst_id {
        return Ok(());
    }
    conn.prepare_cached(sql::EDGE_INSERT_NO_META)?
        .execute(params![
            src_id,
            dst_id,
            kind,
            confidence,
            source_tier,
            kinds::is_semantic(kind) as i64,
        ])?;
    Ok(())
}

/// Record the resolved target of an import row.
pub fn mark_import_resolved(conn: &Connection, import_id: i64, node_id: &str) -> Result<()> {
    conn.prepare_cached(sql::IMPORT_RESOLVE_UPDATE)?
        .execute(params![node_id, import_id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_graph() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('src/lib.rs', 'hash', 'rust', 0, 0)",
            [],
        )
        .unwrap();
        for id in ["src/lib.rs::caller", "src/lib.rs::callee"] {
            conn.execute(
                "INSERT INTO nodes
                 (id, kind, name, qualified_name, file_path, start_line, end_line,
                  start_byte, end_byte, kb_l0_sig, kb_l1_contract)
                 VALUES (?1, 'func', ?1, ?1, 'src/lib.rs', 1, 1, 0, 0, '', '')",
                [id],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn repeated_call_sites_share_one_graph_edge() {
        let conn = call_graph();
        for (line, expression) in [(3, "callee()"), (8, "callee()"), (8, "callee()")] {
            insert_edge(
                &conn,
                EdgeInput {
                    src_id: "src/lib.rs::caller",
                    dst_id: "src/lib.rs::callee",
                    kind: kinds::EDGE_CALLS,
                    call_line: Some(line),
                    call_expr: Some(expression),
                    confidence: kinds::CONF_AST_SCOPE,
                    source_tier: kinds::TIER_AST_SCOPE,
                },
            )
            .unwrap();
        }

        let graph_edges: i64 = conn
            .query_row("SELECT COUNT(*) FROM edges", [], |row| row.get(0))
            .unwrap();
        let call_sites: i64 = conn
            .query_row("SELECT COUNT(*) FROM edge_call_sites", [], |row| row.get(0))
            .unwrap();
        assert_eq!(graph_edges, 1);
        assert_eq!(call_sites, 2);
    }

    #[test]
    fn flush_batch_handles_more_paths_than_sqlite_bind_limit() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::init_db(&conn).unwrap();

        let files: Vec<ParsedFile> = (0..32_767)
            .map(|i| ParsedFile::new(&format!("src/{i}.c"), "c", b""))
            .collect();
        let parsed_files: Vec<&ParsedFile> = files.iter().collect();
        let hashes = vec!["hash"; files.len()];

        flush_batch(&conn, &parsed_files, &hashes, 0, true).unwrap();

        let file_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(file_count, 32_767);
    }

    #[test]
    fn flush_batch_anchors_refs_from_unindexed_scopes_to_the_file_node() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::init_db(&conn).unwrap();

        let mut parsed = ParsedFile::new("rust/syn/expr.rs", "rust", b"");
        parsed.push_ref(RefRow {
            src_id: "rust/syn/expr.rs::Expr".to_string(),
            raw_symbol: "Expr::Path".to_string(),
            kind: kinds::REF_CALLS,
            line: 738,
            enclosing_class: None,
        });

        flush_batch(&conn, &[&parsed], &["hash"], 0, true).unwrap();

        let ref_src: String = conn
            .query_row("SELECT src_id FROM unresolved_refs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ref_src, "file::rust/syn/expr.rs");
        let violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }
}
