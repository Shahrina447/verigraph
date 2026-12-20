use rusqlite::{Connection, Result};

pub fn init_db(conn: &Connection) -> Result<()> {
    conn.set_prepared_statement_cache_capacity(64);
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -64000;

        -- 1. File tracking table for incremental indexing (SHA-256 hash check)
        CREATE TABLE IF NOT EXISTS files (
            file_path       TEXT PRIMARY KEY,
            content_hash    TEXT NOT NULL,      -- SHA-256 hex digest of raw file bytes
            language        TEXT NOT NULL,      -- 'python', 'typescript', 'go', 'java', 'rust', 'config'
            size_bytes      INTEGER NOT NULL,
            last_indexed_at INTEGER NOT NULL    -- Unix timestamp (seconds)
        );

        -- 2. Graph Nodes + Byte Spans (no raw body duplication needed if reading from disk)
        CREATE TABLE IF NOT EXISTS nodes (
            id              TEXT PRIMARY KEY,
            kind            TEXT NOT NULL,      -- 'file', 'class', 'func', 'const', 'env', 'test', 'external'
            name            TEXT NOT NULL,
            qualified_name  TEXT NOT NULL,
            file_path       TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            start_line      INTEGER NOT NULL,
            end_line        INTEGER NOT NULL,
            start_byte      INTEGER NOT NULL,   -- exact disk slice start for Level 2 fetch
            end_byte        INTEGER NOT NULL,   -- exact disk slice end for Level 2 fetch
            -- Fast O(1) degree counters for Adaptive Leaf-Bypass
            inbound_count   INTEGER NOT NULL DEFAULT 0,
            outbound_count  INTEGER NOT NULL DEFAULT 0,
            -- Compact KB summaries (needed for BM25 + sending context to the LLM)
            kb_l0_sig       TEXT NOT NULL,      -- ~15 tokens: signature + return/error types
            kb_l1_contract  TEXT NOT NULL       -- ~60 tokens: docstring + skeleton + linked keys/tests
        );

        CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file_path);
        CREATE INDEX IF NOT EXISTS idx_nodes_qname ON nodes(qualified_name);

        -- 4. Imports, Aliases & Barrel Re-Exports (Tier 1 Scope-Strict Resolver)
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

        CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_path);
        CREATE INDEX IF NOT EXISTS idx_imports_symbol ON imports(file_path, alias, symbol_name);

        -- 5. Directed Relationship Graph (Inbound / Outbound)
        CREATE TABLE IF NOT EXISTS edges (
            src_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            dst_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            kind            TEXT NOT NULL,
            call_line       INTEGER,
            call_expr       TEXT,
            confidence      REAL NOT NULL,
            source_tier     TEXT NOT NULL,
            is_semantic     INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (src_id, dst_id, kind)
        );

        CREATE INDEX IF NOT EXISTS idx_edges_outbound ON edges(src_id, kind);
        CREATE INDEX IF NOT EXISTS idx_edges_inbound ON edges(dst_id, kind);

        -- 6. Unresolved Call/Import References (cleared/updated per file)
        CREATE TABLE IF NOT EXISTS unresolved_refs (
            src_id          TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            raw_symbol      TEXT NOT NULL,
            kind            TEXT NOT NULL,
            file_path       TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            line            INTEGER NOT NULL,
            -- enclosing class name, used by resolver to resolve self.x and super().x calls
            enclosing_class TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_unresolved_file ON unresolved_refs(file_path);

        -- Non-code asset metadata: configs, manifests, Dockerfiles.
        -- Completely isolated from the semantic call graph (never has is_semantic edges).
        CREATE TABLE IF NOT EXISTS asset_refs (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            src_file TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            dst_file TEXT,
            ref_kind TEXT NOT NULL,
            ref_key  TEXT,
            line     INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_asset_refs_src ON asset_refs(src_file);

        -- 7. Inbound / Outbound Convenience Views
        CREATE VIEW IF NOT EXISTS v_outbound_calls AS
        SELECT
            e.src_id,
            s.qualified_name AS caller_qname,
            e.dst_id,
            d.qualified_name AS callee_qname,
            e.call_line,
            e.call_expr,
            e.confidence,
            e.source_tier
        FROM edges e
        JOIN nodes s ON s.id = e.src_id
        JOIN nodes d ON d.id = e.dst_id
        WHERE e.kind = 'calls';

        CREATE VIEW IF NOT EXISTS v_inbound_calls AS
        SELECT
            e.dst_id,
            d.qualified_name AS callee_qname,
            e.src_id,
            s.qualified_name AS caller_qname,
            e.call_line,
            e.call_expr,
            e.confidence,
            e.source_tier
        FROM edges e
        JOIN nodes s ON s.id = e.src_id
        JOIN nodes d ON d.id = e.dst_id
        WHERE e.kind = 'calls';

        -- 8. Sparse BM25 Full-Text Index
        CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
            node_id UNINDEXED,
            name,
            qualified_name,
            kb_l0_sig,
            kb_l1_contract
        );
        ",
    )?;
    Ok(())
}

/// Apply any pending schema migrations on an existing database.
/// Safe to call on a fresh DB (all ALTER TABLE are no-ops if column already exists).
pub fn migrate_db(conn: &Connection) -> Result<()> {
    // Add is_semantic column if missing (schema v2)
    let has_is_semantic: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('edges') WHERE name = 'is_semantic'")?
        .exists([])?;
    if !has_is_semantic {
        conn.execute_batch(
            "ALTER TABLE edges ADD COLUMN is_semantic INTEGER NOT NULL DEFAULT 1;
             CREATE INDEX IF NOT EXISTS idx_edges_semantic ON edges(is_semantic, kind);",
        )?;
    }
    // Add asset_refs table if missing (already in init_db for new DBs)
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS asset_refs (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            src_file TEXT NOT NULL REFERENCES files(file_path) ON DELETE CASCADE,
            dst_file TEXT,
            ref_kind TEXT NOT NULL,
            ref_key  TEXT,
            line     INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_asset_refs_src ON asset_refs(src_file);",
    )?;
    Ok(())
}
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

/// Semantic edge kinds — the only kinds that count toward B1 accuracy scoring.
/// Non-code edges ('references', 'configures') must NOT use these kinds.
pub const SEMANTIC_KINDS: &[&str] = &["calls", "imports", "inherits", "symbol_import"];

/// Returns true if the given edge kind is semantic (participates in B1 scoring).
pub fn is_semantic_kind(kind: &str) -> bool {
    SEMANTIC_KINDS.contains(&kind)
}
