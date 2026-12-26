//! Canonical SQL statements. Every writer in the codebase uses these
//! constants instead of embedding its own copy of an INSERT/UPSERT/DELETE.

pub const FILES_UPSERT: &str = "INSERT OR REPLACE INTO files
     (file_path, content_hash, language, size_bytes, last_indexed_at)
     VALUES (?1, ?2, ?3, ?4, ?5)";

pub const NODES_UPSERT: &str = "INSERT INTO nodes (
    id, kind, name, qualified_name, file_path,
    start_line, end_line, start_byte, end_byte,
    kb_l0_sig, kb_l1_contract
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
ON CONFLICT(id) DO UPDATE SET
    kind = excluded.kind,
    name = excluded.name,
    qualified_name = excluded.qualified_name,
    file_path = excluded.file_path,
    start_line = excluded.start_line,
    end_line = excluded.end_line,
    start_byte = excluded.start_byte,
    end_byte = excluded.end_byte,
    inbound_count = 0,
    outbound_count = 0,
    kb_l0_sig = excluded.kb_l0_sig,
    kb_l1_contract = excluded.kb_l1_contract";

pub const IMPORTS_INSERT: &str = "INSERT INTO imports
    (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";

pub const REFS_INSERT: &str = "INSERT INTO unresolved_refs
    (src_id, raw_symbol, kind, file_path, line, enclosing_class)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

pub const ASSET_INSERT: &str = "INSERT OR IGNORE INTO asset_refs
    (src_file, dst_file, ref_kind, ref_key, detail, line)
     VALUES (?1, NULL, ?2, ?3, ?4, NULL)";

/// Edge insert used by the AST resolver and the SCIP fallback tier. `kind`,
/// `confidence`, `source_tier` and `is_semantic` are bound parameters sourced
/// from `lang::kinds` so no caller can invent its own literals.
pub const EDGE_INSERT: &str = "INSERT OR IGNORE INTO edges
    (src_id, dst_id, kind, call_line, call_expr, confidence, source_tier, is_semantic)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

pub const EDGE_INSERT_NO_META: &str = "INSERT OR IGNORE INTO edges
    (src_id, dst_id, kind, confidence, source_tier, is_semantic)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

pub const CALL_SITE_INSERT: &str = "INSERT OR IGNORE INTO edge_call_sites
    (src_id, dst_id, kind, call_line, call_expr)
     VALUES (?1, ?2, ?3, ?4, COALESCE(?5, ''))";

pub const IMPORT_RESOLVE_UPDATE: &str =
    "UPDATE imports SET resolved_node_id = ?1 WHERE id = ?2";

/// FTS rows are derived from `nodes` after parsing: exactly one row per
/// non-file node, immune to duplicate definitions.
pub const FTS_DERIVE_BY_FILE: &str = "INSERT INTO kb_fts
    (node_id, name, qualified_name, kb_l0_sig, kb_l1_contract)
     SELECT id, name, qualified_name, kb_l0_sig, kb_l1_contract
     FROM nodes WHERE file_path = ?1 AND kind != 'file'";

pub const DELETE_FILE_OUT_EDGES: &str =
    "DELETE FROM edges WHERE src_id IN (SELECT id FROM nodes WHERE file_path = ?1)";
pub const DELETE_FILE_FTS: &str =
    "DELETE FROM kb_fts WHERE node_id IN (SELECT id FROM nodes WHERE file_path = ?1)";
pub const DELETE_FILE_ROW: &str = "DELETE FROM files WHERE file_path = ?1";
pub const DELETE_FILE_ASSET_REFS: &str = "DELETE FROM asset_refs WHERE src_file = ?1";
pub const FILE_HASH_LOOKUP: &str = "SELECT content_hash FROM files WHERE file_path = ?1";

/// Shared exclusion fragment for test/bench paths, referenced by `n.file_path`
/// inside the queries of the dead-code tool and the embedding builder.
pub const TEST_PATH_EXCLUSION: &str = "n.file_path NOT LIKE '%tests/%'
          AND n.file_path NOT LIKE '%test\\_%' ESCAPE '\\'
          AND n.file_path NOT LIKE '%__tests__/%'
          AND n.file_path NOT LIKE '%.test.%'
          AND n.file_path NOT LIKE '%.spec.%'
          AND n.file_path NOT LIKE '%/bench/%'
          AND n.file_path NOT LIKE '%/benchmark/%'";
