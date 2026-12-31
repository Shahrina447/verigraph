//! Single owner of the SQLite graph schema: tables, secondary indexes,
//! migrations, and degree-counter maintenance. Every other crate reaches the
//! database through this module (or `graphdb::sql` / `graphdb::rows`), never by
//! embedding DDL fragments of its own.

use lang::kinds;
use rusqlite::{Connection, Result};

/// Core graph tables in dependency-safe order. Anything that must enumerate
/// "all tables" (clean-database detection, migrations) iterates this list.
pub const TABLES: &[&str] = &[
    "files",
    "nodes",
    "imports",
    "edges",
    "edge_call_sites",
    "unresolved_refs",
    "kb_fts",
    "asset_refs",
    "skipped_files",
];

/// Secondary indexes as a registry so creation, bulk-load drop/recreate,
/// scratch teardown, and tests all share one definition of the set.
pub struct IndexSpec {
    pub name: &'static str,
    pub table: &'static str,
    pub create_sql: &'static str,
}

pub const SECONDARY_INDEXES: &[IndexSpec] = &[
    IndexSpec {
        name: "idx_nodes_file",
        table: "nodes",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file_path)",
    },
    IndexSpec {
        name: "idx_nodes_qname",
        table: "nodes",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_nodes_qname ON nodes(qualified_name)",
    },
    IndexSpec {
        name: "idx_imports_file",
        table: "imports",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_path)",
    },
    IndexSpec {
        name: "idx_imports_symbol",
        table: "imports",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_imports_symbol ON imports(file_path, alias, symbol_name)",
    },
    IndexSpec {
        name: "idx_edges_outbound",
        table: "edges",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_edges_outbound ON edges(src_id, kind)",
    },
    IndexSpec {
        name: "idx_edges_inbound",
        table: "edges",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_edges_inbound ON edges(dst_id, kind)",
    },
    // Covering indexes: trace_callers / trace_callees / BFS hops become
    // index-only scans — no bounce back to the edges heap for kind/dst.
    IndexSpec {
        name: "idx_edges_src_cover",
        table: "edges",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_edges_src_cover ON edges(src_id, kind, dst_id, is_semantic)",
    },
    IndexSpec {
        name: "idx_edges_dst_cover",
        table: "edges",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_edges_dst_cover ON edges(dst_id, kind, src_id, is_semantic)",
    },
    IndexSpec {
        name: "idx_call_sites_src",
        table: "edge_call_sites",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_call_sites_src ON edge_call_sites(src_id, call_line)",
    },
    IndexSpec {
        name: "idx_unresolved_file",
        table: "unresolved_refs",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_unresolved_file ON unresolved_refs(file_path)",
    },
    IndexSpec {
        name: "idx_asset_refs_src",
        table: "asset_refs",
        create_sql: "CREATE INDEX IF NOT EXISTS idx_asset_refs_src ON asset_refs(src_file)",
    },
];

/// Number of secondary indexes — tests assert against this instead of a magic count.
pub const SECONDARY_INDEX_COUNT: usize = SECONDARY_INDEXES.len();

pub fn create_secondary_indexes(conn: &Connection) -> Result<()> {
    for index in SECONDARY_INDEXES {
        conn.execute_batch(index.create_sql)?;
    }
    // Refresh planner statistics so covering indexes are actually chosen.
    let _ = conn.execute_batch("ANALYZE;");
    Ok(())
}

pub fn drop_secondary_indexes(conn: &Connection) -> Result<()> {
    for index in SECONDARY_INDEXES {
        conn.execute_batch(&format!("DROP INDEX IF EXISTS {};", index.name))?;
    }
    Ok(())
}

pub fn init_db(conn: &Connection) -> Result<()> {
    conn.set_prepared_statement_cache_capacity(64);
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -64000;

        CREATE TABLE IF NOT EXISTS files (
            file_path       TEXT PRIMARY KEY,
            content_hash    TEXT NOT NULL,      -- XXH3-64 hex digest of raw file bytes
            language        TEXT NOT NULL,      -- labels from the `lang` registry
            size_bytes       INTEGER NOT NULL,
            last_indexed_at INTEGER NOT NULL,   -- Unix timestamp (seconds)
            has_parse_error INTEGER NOT NULL DEFAULT 0  -- 1 when tree-sitter saw ERROR nodes
        );

        -- Every file that was considered but not fully indexed. Guarantees 100%
        -- file accountability: indexed + skipped covers the whole repo walk.
        CREATE TABLE IF NOT EXISTS skipped_files (
            file_path   TEXT PRIMARY KEY,
            reason      TEXT NOT NULL,  -- 'binary' | 'too_large' | 'parse_error' |
                                        --  'unsupported_ext' | 'ignored' | 'encoding'
            size_bytes  INTEGER,
            last_seen_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS nodes (
            id              TEXT PRIMARY KEY,
            kind            TEXT NOT NULL,      -- lang::kinds::NODE_* values
            name            TEXT NOT NULL,
            qualified_name  TEXT NOT NULL,
            file_path       TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            start_line      INTEGER NOT NULL,
            end_line        INTEGER NOT NULL,
            start_byte      INTEGER NOT NULL,   -- exact disk slice start for Level 2 fetch
            end_byte        INTEGER NOT NULL,   -- exact disk slice end for Level 2 fetch
            inbound_count   INTEGER NOT NULL DEFAULT 0,
            outbound_count  INTEGER NOT NULL DEFAULT 0,
            kb_l0_sig       TEXT NOT NULL,      -- ~15 tokens: signature line
            kb_l1_contract  TEXT NOT NULL       -- ~60 tokens: docstring / contract
        );

        CREATE TABLE IF NOT EXISTS imports (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            file_path        TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            module_path      TEXT NOT NULL,
            symbol_name      TEXT,
            alias            TEXT,
            is_wildcard      INTEGER NOT NULL DEFAULT 0,
            is_reexport      INTEGER NOT NULL DEFAULT 0,
            resolved_node_id TEXT REFERENCES nodes(id) ON DELETE SET NULL,
            line             INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS edges (
            src_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            dst_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            kind            TEXT NOT NULL,      -- lang::kinds::EDGE_* values
            call_line       INTEGER,
            call_expr       TEXT,
            confidence      REAL NOT NULL,      -- lang::kinds::CONF_*
            source_tier     TEXT NOT NULL,      -- lang::kinds::TIER_*
            is_semantic     INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (src_id, dst_id, kind)
        );

        -- Keep the graph-level edge unique while retaining each resolved call
        -- site as separate evidence for tools that need source locations.
        CREATE TABLE IF NOT EXISTS edge_call_sites (
            src_id    TEXT NOT NULL,
            dst_id    TEXT NOT NULL,
            kind      TEXT NOT NULL,
            call_line INTEGER NOT NULL,
            call_expr TEXT NOT NULL,
            PRIMARY KEY (src_id, dst_id, kind, call_line, call_expr),
            FOREIGN KEY (src_id, dst_id, kind)
                REFERENCES edges(src_id, dst_id, kind) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS unresolved_refs (
            src_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            raw_symbol      TEXT NOT NULL,
            kind            TEXT NOT NULL,      -- lang::kinds::REF_*
            file_path       TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            line            INTEGER NOT NULL,
            enclosing_class TEXT,
            resolved_node_id TEXT REFERENCES nodes(id) ON DELETE SET NULL
        );

        -- Non-code asset metadata: configs, manifests, Dockerfiles, dependency
        -- constraints. Completely isolated from the semantic call graph.
        -- `detail` carries the version constraint / command payload; `dst_file`
        -- is reserved for genuinely file-shaped targets and stays NULL today.
        CREATE TABLE IF NOT EXISTS asset_refs (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            src_file TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            dst_file TEXT,
            ref_kind TEXT NOT NULL,             -- lang::kinds::ASSET_*
            ref_key  TEXT NOT NULL,
            detail   TEXT,
            line     INTEGER
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_nodes (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            qualified_name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            start_line INTEGER NOT NULL,
            kb_l0_sig TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_files (
            file_path TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_imports (
            file_path TEXT NOT NULL,
            module_path TEXT NOT NULL,
            symbol_name TEXT,
            alias TEXT,
            is_wildcard INTEGER NOT NULL,
            is_reexport INTEGER NOT NULL,
            line INTEGER NOT NULL,
            resolved_node_id TEXT
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_call_sites (
            src_id TEXT NOT NULL,
            dst_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            call_line INTEGER,
            call_expr TEXT,
            src_file TEXT NOT NULL,
            PRIMARY KEY (src_id, dst_id, kind, call_line, call_expr)
        );
        ",
    )?;
    create_secondary_indexes(conn)?;
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
            node_id UNINDEXED,
            name,
            qualified_name,
            kb_l0_sig,
            kb_l1_contract
        );",
    )?;
    Ok(())
}

/// Apply pending schema migrations on an existing database. Safe on a fresh DB.
pub fn migrate_db(conn: &Connection) -> Result<()> {
    // Migrate: add has_parse_error column to files
    let has_parse_error: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('files') WHERE name = 'has_parse_error'")?
        .exists([])?;
    if !has_parse_error {
        conn.execute_batch(
            "ALTER TABLE files ADD COLUMN has_parse_error INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    let has_resolved_node_id: bool = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('unresolved_refs') WHERE name = 'resolved_node_id'",
        )?
        .exists([])?;
    if !has_resolved_node_id {
        conn.execute_batch(
            "ALTER TABLE unresolved_refs ADD COLUMN resolved_node_id TEXT REFERENCES nodes(id) ON DELETE SET NULL;",
        )?;
    }
    let has_baseline_import_target: bool = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('verification_baseline_imports')
             WHERE name = 'resolved_node_id'",
        )?
        .exists([])?;
    if !has_baseline_import_target {
        conn.execute_batch(
            "ALTER TABLE verification_baseline_imports
             ADD COLUMN resolved_node_id TEXT;",
        )?;
    }
    // Migrate: add skipped_files table
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS skipped_files (
            file_path    TEXT PRIMARY KEY,
            reason       TEXT NOT NULL,
            size_bytes   INTEGER,
            last_seen_at INTEGER NOT NULL
        );",
    )?;
    let has_is_semantic: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('edges') WHERE name = 'is_semantic'")?
        .exists([])?;
    if !has_is_semantic {
        conn.execute_batch(
            "ALTER TABLE edges ADD COLUMN is_semantic INTEGER NOT NULL DEFAULT 1;
             CREATE INDEX IF NOT EXISTS idx_edges_semantic ON edges(is_semantic, kind);",
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS edge_call_sites (
            src_id    TEXT NOT NULL,
            dst_id    TEXT NOT NULL,
            kind      TEXT NOT NULL,
            call_line INTEGER NOT NULL,
            call_expr TEXT NOT NULL,
            PRIMARY KEY (src_id, dst_id, kind, call_line, call_expr),
            FOREIGN KEY (src_id, dst_id, kind)
                REFERENCES edges(src_id, dst_id, kind) ON DELETE CASCADE
        );
        INSERT OR IGNORE INTO edge_call_sites
            (src_id, dst_id, kind, call_line, call_expr)
        SELECT src_id, dst_id, kind, call_line, COALESCE(call_expr, '')
        FROM edges
        WHERE kind = 'calls' AND call_line IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_call_sites_src
            ON edge_call_sites(src_id, call_line);",
    )?;
    let has_asset_detail: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('asset_refs') WHERE name = 'detail'")?
        .exists([])?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS asset_refs (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            src_file TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            dst_file TEXT,
            ref_kind TEXT NOT NULL,
            ref_key  TEXT,
            detail   TEXT,
            line     INTEGER
        );",
    )?;
    if !has_asset_detail {
        conn.execute_batch("ALTER TABLE asset_refs ADD COLUMN detail TEXT;")?;
    }
    let has_baseline_files: bool = conn
        .prepare(
            "SELECT 1 FROM sqlite_master
             WHERE type='table' AND name='verification_baseline_files'",
        )?
        .exists([])?;
    if !has_baseline_files {
        conn.execute_batch(
            "CREATE TABLE verification_baseline_files (
                file_path TEXT PRIMARY KEY
             );",
        )?;
    }
    conn.execute_batch(
        "INSERT OR IGNORE INTO verification_baseline_files(file_path)
         SELECT DISTINCT file_path FROM verification_baseline_nodes;",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS verification_baseline_nodes (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            qualified_name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            start_line INTEGER NOT NULL,
            kb_l0_sig TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_files (
            file_path TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_imports (
            file_path TEXT NOT NULL,
            module_path TEXT NOT NULL,
            symbol_name TEXT,
            alias TEXT,
            is_wildcard INTEGER NOT NULL,
            is_reexport INTEGER NOT NULL,
            line INTEGER NOT NULL,
            resolved_node_id TEXT
        );
        CREATE TABLE IF NOT EXISTS verification_baseline_call_sites (
            src_id TEXT NOT NULL,
            dst_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            call_line INTEGER,
            call_expr TEXT,
            src_file TEXT NOT NULL,
            PRIMARY KEY (src_id, dst_id, kind, call_line, call_expr)
        );",
    )?;
    Ok(())
}

/// True when the database holds no previously indexed rows, i.e. the bulk-load
/// fast path (FKs off, secondary indexes dropped) is safe.
pub fn database_is_clean(conn: &Connection) -> Result<bool> {
    let predicate = TABLES
        .iter()
        .map(|table| format!("NOT EXISTS (SELECT 1 FROM {table})"))
        .collect::<Vec<_>>()
        .join(" AND ");
    conn.query_row(&format!("SELECT {predicate}"), [], |row| row.get(0))
}

/// Read-path tuning for hot query connections (MCP server, future UI).
/// Applies mmap, a large page cache, and memory-resident temp storage so
/// warm queries stay off disk. Safe on writer connections too; `query_only`
/// is deliberately NOT set here because the MCP connection also writes
/// (reindex_file, embeddings).
pub fn tune_read_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA mmap_size = 268435456;
         PRAGMA cache_size = -65536;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Refresh inbound/outbound call degree counters after edge resolution.
pub fn refresh_call_counts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        UPDATE nodes SET inbound_count = 0, outbound_count = 0;

        UPDATE nodes
        SET outbound_count = (
            SELECT COUNT(*) FROM edges
            WHERE edges.src_id = nodes.id AND edges.kind = 'calls'
        );

        UPDATE nodes
        SET inbound_count = (
            SELECT COUNT(*) FROM edges
            WHERE edges.dst_id = nodes.id AND edges.kind = 'calls'
        );
        ",
    )?;
    Ok(())
}

/// Preserve the graph state for post-edit verification. The baseline is
/// created once and is not overwritten by incremental reindex or watcher
/// updates. Callers that intentionally start a fresh verification baseline
/// can use `reset_verification_baseline`.
pub fn snapshot_verification_baseline(conn: &Connection) -> rusqlite::Result<()> {
    let existing_files: i64 = conn.query_row(
        "SELECT COUNT(*) FROM verification_baseline_files",
        [],
        |row| row.get(0),
    )?;
    if existing_files != 0 {
        return Ok(());
    }

    conn.execute_batch(
        "INSERT OR IGNORE INTO verification_baseline_files(file_path)
         SELECT file_path FROM files;",
    )?;
    conn.execute_batch(
        "INSERT OR IGNORE INTO verification_baseline_nodes
         (id, kind, name, qualified_name, file_path, start_line, kb_l0_sig)
         SELECT id, kind, name, qualified_name, file_path, start_line, kb_l0_sig
         FROM nodes;

         INSERT OR IGNORE INTO verification_baseline_imports
         (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line,
          resolved_node_id)
         SELECT file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line,
                resolved_node_id
         FROM imports;

         INSERT OR REPLACE INTO verification_baseline_call_sites
         (src_id, dst_id, kind, call_line, call_expr, src_file)
         SELECT cs.src_id, cs.dst_id, cs.kind, cs.call_line, cs.call_expr, n.file_path
         FROM edge_call_sites cs
         JOIN nodes n ON n.id = cs.src_id;",
    )
}

pub fn snapshot_verification_baseline_for_file(
    conn: &Connection,
    file_path: &str,
) -> rusqlite::Result<()> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM verification_baseline_files WHERE file_path = ?1",
        [file_path],
        |row| row.get(0),
    )?;
    if exists != 0 {
        return Ok(());
    }

    conn.execute(
        "INSERT OR IGNORE INTO verification_baseline_files(file_path) VALUES (?1)",
        [file_path],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO verification_baseline_nodes
         (id, kind, name, qualified_name, file_path, start_line, kb_l0_sig)
         SELECT id, kind, name, qualified_name, file_path, start_line, kb_l0_sig
         FROM nodes WHERE file_path = ?1",
        [file_path],
    )?;
    conn.execute(
        "DELETE FROM verification_baseline_imports WHERE file_path = ?1",
        [file_path],
    )?;
    conn.execute(
        "DELETE FROM verification_baseline_call_sites WHERE src_file = ?1",
        [file_path],
    )?;
    Ok(())
}

pub fn reset_verification_baseline(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DELETE FROM verification_baseline_call_sites;
         DELETE FROM verification_baseline_imports;
         DELETE FROM verification_baseline_nodes;
         DELETE FROM verification_baseline_files;",
    )?;
    snapshot_verification_baseline(conn)
}

/// Semantic-kind helper retained at the schema boundary for callers that think
/// in schema terms; the constants live in `lang::kinds`.
pub fn is_semantic_kind(kind: &str) -> bool {
    kinds::is_semantic(kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::{EdgeInput, insert_edge};

    #[test]
    fn verification_baseline_is_not_overwritten_by_snapshot() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py','h','python',1,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes
             (id, kind, name, qualified_name, file_path, start_line, end_line,
              start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES ('a.py::old','func','old','a.old','a.py',1,1,0,1,'def old():','')",
            [],
        )
        .unwrap();
        snapshot_verification_baseline(&conn).unwrap();
        conn.execute(
            "UPDATE nodes SET name='new', qualified_name='a.new', kb_l0_sig='def new():'
             WHERE id='a.py::old'",
            [],
        )
        .unwrap();
        snapshot_verification_baseline_for_file(&conn, "b.py").unwrap();
        let name: String = conn
            .query_row(
                "SELECT name FROM verification_baseline_nodes WHERE id='a.py::old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "old");
    }

    #[test]
    fn verification_baseline_snapshot_does_not_replace_existing_state() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py','h','python',1,0);
             INSERT INTO nodes
             (id, kind, name, qualified_name, file_path, start_line, end_line,
              start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES ('a.py::target','func','target','a.target','a.py',1,1,0,1,'def target(value):','');
             INSERT INTO verification_baseline_files(file_path)
             VALUES ('a.py');
             INSERT INTO verification_baseline_nodes
             (id, kind, name, qualified_name, file_path, start_line, kb_l0_sig)
             VALUES ('a.py::target','func','target','a.target','a.py',1,'def target(value):');",
        )
        .unwrap();

        conn.execute(
            "UPDATE nodes SET kb_l0_sig='def target(value, required):' WHERE id='a.py::target'",
            [],
        )
        .unwrap();
        snapshot_verification_baseline(&conn).unwrap();

        let sig: String = conn
            .query_row(
                "SELECT kb_l0_sig FROM verification_baseline_nodes WHERE id='a.py::target'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sig, "def target(value):");
    }

    #[test]
    fn verification_baseline_adds_new_nodes_without_overwriting_existing_ones() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py','h','python',1,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes
             (id, kind, name, qualified_name, file_path, start_line, end_line,
              start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES ('a.py::old','func','old','a.old','a.py',1,1,0,1,'def old():','')",
            [],
        )
        .unwrap();
        snapshot_verification_baseline(&conn).unwrap();

        conn.execute(
            "UPDATE nodes SET kb_l0_sig='def old(value):' WHERE id='a.py::old'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('b.py','h','python',1,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes
             (id, kind, name, qualified_name, file_path, start_line, end_line,
              start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES ('b.py::new','func','new','b.new','b.py',1,1,0,1,'def new():','')",
            [],
        )
        .unwrap();
        snapshot_verification_baseline_for_file(&conn, "b.py").unwrap();

        let old_sig: String = conn
            .query_row(
                "SELECT kb_l0_sig FROM verification_baseline_nodes WHERE id='a.py::old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let new_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM verification_baseline_nodes WHERE id='b.py::new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_sig, "def old():");
        assert_eq!(new_count, 1);
    }

    #[test]
    fn migration_backfills_call_site_evidence_from_existing_edges() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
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
        insert_edge(
            &conn,
            EdgeInput {
                src_id: "src/lib.rs::caller",
                dst_id: "src/lib.rs::callee",
                kind: kinds::EDGE_CALLS,
                call_line: Some(7),
                call_expr: Some("callee()"),
                confidence: kinds::CONF_AST_SCOPE,
                source_tier: kinds::TIER_AST_SCOPE,
            },
        )
        .unwrap();

        conn.execute_batch("DROP TABLE edge_call_sites;").unwrap();
        migrate_db(&conn).unwrap();

        let (line, expression): (i64, String) = conn
            .query_row(
                "SELECT call_line, call_expr FROM edge_call_sites",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((line, expression.as_str()), (7, "callee()"));
    }
}
