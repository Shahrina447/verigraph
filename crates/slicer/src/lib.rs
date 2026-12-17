use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

pub mod schema;

pub struct ResolveStats {
    pub resolved_calls: usize,
    pub resolved_imports: usize,
    pub dropped_external_or_ambiguous: usize,
}

pub fn resolve_edges(conn: &Connection) -> Result<ResolveStats> {
    let mut stats = ResolveStats {
        resolved_calls: 0,
        resolved_imports: 0,
        dropped_external_or_ambiguous: 0,
    };

    // 1. Resolve file-level imports into `imports.resolved_node_id` and `edges (kind = 'imports')`
    let imports: Vec<(i64, String, String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, file_path, module_path, symbol_name FROM imports WHERE resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (import_id, file_path, module_path, symbol_name) in imports {
        if let Some(target_id) = resolve_module_symbol(conn, &file_path, &module_path, symbol_name.as_deref(), 0)? {
            conn.execute(
                "UPDATE imports SET resolved_node_id = ?1 WHERE id = ?2",
                params![target_id, import_id],
            )?;

            let src_file_node = format!("file::{file_path}");
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO edges (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'imports', 0.9, 'ast_scope')",
                params![src_file_node, target_id],
            )?;
            stats.resolved_imports += inserted;
        }
    }

    // 2. Resolve call sites in `unresolved_refs` using strict local/import scope only
    let refs: Vec<(String, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT src_id, raw_symbol, file_path, line FROM unresolved_refs WHERE kind = 'calls'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (src_id, raw_symbol, file_path, line) in refs {
        // Strip trailing attribute access only for simple alias calls (e.g. `utils.helper` -> head = `utils`, attr = `helper`)
        let (head, attr) = match raw_symbol.split_once('.') {
            Some((h, a)) => (h.trim(), Some(a.trim())),
            None => (raw_symbol.trim(), None),
        };

        // Ignore obvious self/cls calls for now until Tier 2 (SCIP) / class-scope pass
        if head == "self" || head == "cls" {
            stats.dropped_external_or_ambiguous += 1;
            continue;
        }

        // Case A: Same-file direct call (`foo()`)
        let target = if attr.is_none() {
            let local_id = format!("{file_path}::{head}");
            find_node_exists(conn, &local_id)?
                // Case B: Imported symbol or alias (`hp()` from `from utils.crypto import hash_password as hp`)
                .or_else(|| find_imported_target(conn, &file_path, head, None).ok().flatten())
        } else {
            // Case C: Module-qualified imported call (`crypto.hash_password()`)
            find_imported_target(conn, &file_path, head, attr).ok().flatten()
        };

        if let Some(dst_id) = target {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO edges (src_id, dst_id, kind, call_line, call_expr, confidence, source_tier)
                 VALUES (?1, ?2, 'calls', ?3, ?4, 0.9, 'ast_scope')",
                params![src_id, dst_id, line, raw_symbol],
            )?;
            stats.resolved_calls += inserted;
        } else {
            // Strict unique-or-drop: never guess across the whole repo!
            stats.dropped_external_or_ambiguous += 1;
        }
    }

    // 3. Refresh inbound/outbound call counts for Adaptive Leaf-Bypass
    schema::refresh_call_counts(conn)?;

    Ok(stats)
}

fn find_node_exists(conn: &Connection, node_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT id FROM nodes WHERE id = ?1",
            params![node_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn find_imported_target(
    conn: &Connection,
    file_path: &str,
    head: &str,
    attr: Option<&str>,
) -> Result<Option<String>> {
    // Match by alias or symbol_name in the same file
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT module_path, symbol_name FROM imports
             WHERE file_path = ?1 AND (alias = ?2 OR symbol_name = ?2 OR module_path = ?2)
             LIMIT 1",
            params![file_path, head],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let Some((module_path, imported_sym)) = row else {
        return Ok(None);
    };

    let target_sym = attr.or(imported_sym.as_deref());
    resolve_module_symbol(conn, file_path, &module_path, target_sym, 0)
}

fn resolve_module_symbol(
    conn: &Connection,
    current_file: &str,
    module_path: &str,
    symbol_name: Option<&str>,
    depth: usize,
) -> Result<Option<String>> {
    if depth > 5 {
        return Ok(None);
    }

    // Convert Python dotted module path to relative file candidates
    let rel_base = if module_path.starts_with('.') {
        let dir = current_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let stripped = module_path.trim_start_matches('.');
        if stripped.is_empty() {
            dir.to_string()
        } else {
            format!("{dir}/{}", stripped.replace('.', "/"))
        }
    } else {
        module_path.replace('.', "/")
    };

    let file_candidates = [
        format!("{rel_base}.py"),
        format!("{rel_base}/__init__.py"),
    ];

    for cand in &file_candidates {
        let file_node = format!("file::{cand}");
        if find_node_exists(conn, &file_node)?.is_none() {
            continue;
        }

        if let Some(sym) = symbol_name {
            let sym_node = format!("{cand}::{sym}");
            if let Some(id) = find_node_exists(conn, &sym_node)? {
                return Ok(Some(id));
            }
            // Follow barrel re-export inside __init__.py
            if cand.ends_with("__init__.py") {
                if let Some((next_mod, next_sym)) = conn
                    .query_row(
                        "SELECT module_path, symbol_name FROM imports
                         WHERE file_path = ?1 AND (alias = ?2 OR symbol_name = ?2)
                         LIMIT 1",
                        params![cand, sym],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                    )
                    .optional()?
                {
                    return resolve_module_symbol(conn, cand, &next_mod, next_sym.as_deref(), depth + 1);
                }
            }
        } else {
            return Ok(Some(file_node));
        }
    }

    Ok(None)
}