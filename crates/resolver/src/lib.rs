use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

pub struct ResolveStats {
    pub resolved_calls: usize,
    pub resolved_imports: usize,
    pub resolved_inherits: usize,
    pub dropped_external_or_ambiguous: usize,
}

pub fn resolve_edges(conn: &Connection) -> Result<ResolveStats> {
    let mut stats = ResolveStats {
        resolved_calls: 0,
        resolved_imports: 0,
        resolved_inherits: 0,
        dropped_external_or_ambiguous: 0,
    };

    // -----------------------------------------------------------------------
    // Pass 1a — Resolve imports → IMPORTS_FROM (file-level) + IMPORTS (symbol-level)
    // Change 3: when symbol_name is non-null and resolves to a specific node,
    // emit *both* a file→file IMPORTS_FROM edge *and* a file→symbol IMPORTS edge.
    // -----------------------------------------------------------------------
    let imports: Vec<(i64, String, String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, file_path, module_path, symbol_name
             FROM imports WHERE resolved_node_id IS NULL",
        )?;
        let rows =
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (import_id, file_path, module_path, symbol_name) in imports {
        // Always try to resolve the target file node first (for IMPORTS_FROM)
        let file_target =
            resolve_module_symbol(conn, &file_path, &module_path, None, 0)?;

        // Then resolve the specific symbol if present
        let sym_target = if symbol_name.is_some() {
            resolve_module_symbol(
                conn,
                &file_path,
                &module_path,
                symbol_name.as_deref(),
                0,
            )?
        } else {
            None
        };

        // Update resolved_node_id to whichever we found (symbol preferred)
        let resolved = sym_target.as_ref().or(file_target.as_ref());
        if let Some(target_id) = resolved {
            conn.execute(
                "UPDATE imports SET resolved_node_id = ?1 WHERE id = ?2",
                params![target_id, import_id],
            )?;
        }

        let src_file_node = format!("file::{file_path}");

        // IMPORTS_FROM: file → target file (always, when we found the file)
        if let Some(ref fid) = file_target {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'imports', 0.9, 'ast_scope')",
                params![src_file_node, fid],
            )?;
            stats.resolved_imports += inserted;
        }

        // Change 3 — IMPORTS: file → symbol node (when a specific symbol resolved)
        if let Some(ref sid) = sym_target {
            conn.execute(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'symbol_import', 0.9, 'ast_scope')",
                params![src_file_node, sid],
            )?;
            // Note: edge kind is 'symbol_import' internally; to_b1_jsonl maps it to IMPORTS
        }
    }

    // -----------------------------------------------------------------------
    // Pass 1b — Resolve INHERITS unresolved_refs (Change 2)
    // -----------------------------------------------------------------------
    let inherits_refs: Vec<(String, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT src_id, raw_symbol, file_path, line
             FROM unresolved_refs WHERE kind = 'inherits'",
        )?;
        let rows =
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (src_id, raw_symbol, file_path, _line) in inherits_refs {
        // raw_symbol is either "BaseClass" (local) or "module.BaseClass" (imported)
        let target = if raw_symbol.contains('.') {
            // Attribute access — treat head as module/alias, tail as symbol
            let (head, attr) = raw_symbol.split_once('.').unwrap();
            find_imported_target(conn, &file_path, head, Some(attr))?
        } else {
            // Bare name — check same file first, then imports
            let local_id = format!("{file_path}::{raw_symbol}");
            find_node_exists(conn, &local_id)?
                .or_else(|| {
                    find_imported_target(conn, &file_path, &raw_symbol, None)
                        .ok()
                        .flatten()
                })
        };

        if let Some(dst_id) = target {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'inherits', 0.9, 'ast_scope')",
                params![src_id, dst_id],
            )?;
            stats.resolved_inherits += inserted;
        } else {
            stats.dropped_external_or_ambiguous += 1;
        }
    }

    // -----------------------------------------------------------------------
    // Pass 2 — Resolve CALLS unresolved_refs
    // Changes 1 & 4: enclosing_class column enables self.*/cls.*/super().*
    // -----------------------------------------------------------------------
    let refs: Vec<(String, String, String, i64, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT src_id, raw_symbol, file_path, line, enclosing_class
             FROM unresolved_refs WHERE kind = 'calls'",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (src_id, raw_symbol, file_path, line, enclosing_class) in refs {
        let target =
            resolve_call(conn, &src_id, &raw_symbol, &file_path, enclosing_class.as_deref())?;

        if let Some(dst_id) = target {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, call_line, call_expr, confidence, source_tier)
                 VALUES (?1, ?2, 'calls', ?3, ?4, 0.9, 'ast_scope')",
                params![src_id, dst_id, line, raw_symbol],
            )?;
            stats.resolved_calls += inserted;
        } else {
            stats.dropped_external_or_ambiguous += 1;
        }
    }

    // Pass 3 — Refresh degree counters
    slicer::schema::refresh_call_counts(conn)?;

    Ok(stats)
}

// ---------------------------------------------------------------------------
// resolve_call — single call-site resolution with self.*/super().* support
// ---------------------------------------------------------------------------
fn resolve_call(
    conn: &Connection,
    _src_id: &str,
    raw_symbol: &str,
    file_path: &str,
    enclosing_class: Option<&str>,
) -> Result<Option<String>> {
    // Split on the first dot only
    let (head, attr) = match raw_symbol.split_once('.') {
        Some((h, a)) => (h.trim(), Some(a.trim())),
        None => (raw_symbol.trim(), None),
    };

    // Change 4a — self.method() / cls.method()
    if head == "self" || head == "cls" {
        if let (Some(method), Some(class_name)) = (attr, enclosing_class) {
            // Strip any further chained attribute (e.g. self.foo.bar → try foo first)
            let bare_method = method.split('.').next().unwrap_or(method);

            // 1. Direct lookup: file::ClassName.method
            let direct = format!("{file_path}::{class_name}.{bare_method}");
            if let Some(id) = find_node_exists(conn, &direct)? {
                return Ok(Some(id));
            }

            // 2. Walk inherits edges one level up (super()-equivalent)
            if let Some(id) =
                find_in_parents(conn, file_path, class_name, bare_method)?
            {
                return Ok(Some(id));
            }
        }
        // No enclosing class context or unresolvable — drop
        return Ok(None);
    }

    // Change 4b — super().method() or super().__init__()
    // tree-sitter gives raw_symbol = "super().method"
    if head.starts_with("super(") {
        if let (Some(method), Some(class_name)) = (attr, enclosing_class) {
            let bare_method = method.split('.').next().unwrap_or(method);
            if let Some(id) =
                find_in_parents(conn, file_path, class_name, bare_method)?
            {
                return Ok(Some(id));
            }
        }
        return Ok(None);
    }

    // Change 1 — same-file method call when inside a class: try Class.method first
    // E.g. a bare call to `helper()` inside `MyClass.foo` should check
    // `MyClass.helper` before falling back to module-level `helper`.
    if attr.is_none() {
        if let Some(class_name) = enclosing_class {
            let scoped_id = format!("{file_path}::{class_name}.{head}");
            if let Some(id) = find_node_exists(conn, &scoped_id)? {
                return Ok(Some(id));
            }
        }

        // Module-level function in same file
        let local_id = format!("{file_path}::{head}");
        if let Some(id) = find_node_exists(conn, &local_id)? {
            return Ok(Some(id));
        }

        // Imported symbol / alias
        return find_imported_target(conn, file_path, head, None);
    }

    // Module-qualified call: module.symbol()
    find_imported_target(conn, file_path, head, attr)
}

// ---------------------------------------------------------------------------
// find_in_parents — search a class's direct parent(s) for a method
// ---------------------------------------------------------------------------
fn find_in_parents(
    conn: &Connection,
    file_path: &str,
    class_name: &str,
    method: &str,
) -> Result<Option<String>> {
    let class_id = format!("{file_path}::{class_name}");

    // Load all parent class node IDs from inherits edges
    let parents: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT dst_id FROM edges WHERE src_id = ?1 AND kind = 'inherits'",
        )?;
        let rows = stmt.query_map(params![class_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for parent_id in parents {
        // parent_id is like "other/file.py::ParentClass"
        let (parent_file, _, parent_class) = {
            let mut parts = parent_id.splitn(2, "::");
            let pf = parts.next().unwrap_or("").to_string();
            let pc = parts.next().unwrap_or("").to_string();
            (pf, "::", pc)
        };
        let method_id = format!("{parent_file}::{parent_class}.{method}");
        if let Some(id) = find_node_exists(conn, &method_id)? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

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
    // Collect every import row this head can denote: a bound alias
    // (`from m import C as Alias`), an imported symbol (`from m import C`),
    // or a plain module import (`import m`). Rows are tried in turn instead
    // of trusting a single LIMIT 1 match.
    let rows: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT module_path, symbol_name FROM imports
             WHERE file_path = ?1
               AND (alias = ?2 OR symbol_name = ?2 OR module_path = ?2)",
        )?;
        let mapped = stmt.query_map(params![file_path, head], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (module_path, imported_sym) in rows {
        match attr {
            // Qualified reference head.attr():
            // - an imported class called as a method owner (Cls.method)
            // - an alias-bound class (Alias.method -> Cls.method)
            // - a module-qualified symbol (module.symbol)
            Some(attr) => {
                let mut candidates: Vec<String> = vec![attr.to_string()];
                if let Some(sym) = imported_sym.as_deref() {
                    let qualified = format!("{sym}.{attr}");
                    if !candidates.contains(&qualified) {
                        candidates.insert(0, qualified);
                    }
                }
                for candidate in &candidates {
                    if let Some(id) = resolve_module_symbol(
                        conn,
                        file_path,
                        &module_path,
                        Some(candidate),
                        0,
                    )? {
                        return Ok(Some(id));
                    }
                }
            }
            // Bare reference head(): resolve to the imported symbol's node,
            // or to the module file node for a plain `import module` row.
            None => {
                if let Some(sym) = imported_sym.as_deref() {
                    if let Some(id) =
                        resolve_module_symbol(conn, file_path, &module_path, Some(sym), 0)?
                    {
                        return Ok(Some(id));
                    }
                } else if module_path == head {
                    if let Some(id) =
                        resolve_module_symbol(conn, file_path, &module_path, None, 0)?
                    {
                        return Ok(Some(id));
                    }
                }
            }
        }
    }

    Ok(None)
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

    let rel_base = if module_path.starts_with('.') {
        // Relative import: every leading dot beyond the first pops one parent
        // directory (from .x -> dir/x, from ..x -> parent_of_dir/x, ...).
        let leading_dots = module_path.chars().take_while(|c| *c == '.').count();
        let stripped = module_path.trim_start_matches('.');
        let mut dir = current_file
            .rsplit_once('/')
            .map(|(dir, _)| dir.to_string())
            .unwrap_or_default();
        for _ in 1..leading_dots {
            dir = dir
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
        }
        if stripped.is_empty() {
            dir
        } else if dir.is_empty() {
            stripped.replace('.', "/")
        } else {
            format!("{dir}/{}", stripped.replace('.', "/"))
        }
    } else {
        module_path.replace('.', "/")
    };

    let file_candidates = [
        format!("{rel_base}.py"),
        format!("{rel_base}/__init__.py"),
        format!("src/{rel_base}.py"),
        format!("src/{rel_base}/__init__.py"),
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
                         WHERE file_path = ?1
                           AND (alias = ?2 OR symbol_name = ?2)
                         LIMIT 1",
                        params![cand, sym],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                            ))
                        },
                    )
                    .optional()?
                {
                    return resolve_module_symbol(
                        conn,
                        cand,
                        &next_mod,
                        next_sym.as_deref(),
                        depth + 1,
                    );
                }
            }
        } else {
            return Ok(Some(file_node));
        }
    }

    Ok(None)
}
