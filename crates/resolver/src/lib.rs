pub mod scip_fallback;
pub use scip_fallback::{ScipResolveStats, resolve_with_scip};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct ResolveStats {
    pub resolved_calls: usize,
    pub resolved_imports: usize,
    pub resolved_inherits: usize,
    pub dropped_external_or_ambiguous: usize,
}

#[derive(Clone, Default)]
struct TsConfigPaths {
    base_url: String,
    mappings: Vec<(String, Vec<String>)>,
}

fn load_tsconfig_paths(repo_root: Option<&Path>) -> TsConfigPaths {
    let Some(root) = repo_root else {
        return TsConfigPaths::default();
    };
    let tsconfig_path = root.join("tsconfig.json");
    let Ok(raw) = std::fs::read_to_string(&tsconfig_path) else {
        return TsConfigPaths::default();
    };
    // Strip simple `//` line comments common in tsconfig.json
    let cleaned: String = raw
        .lines()
        .map(|l| {
            let trimmed = l.trim_start();
            if trimmed.starts_with("//") { "" } else { l }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
        return TsConfigPaths::default();
    };
    let Some(opts) = val.get("compilerOptions") else {
        return TsConfigPaths::default();
    };
    let raw_base_url = opts
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches("./")
        .trim_end_matches('/');
    let base_url = if raw_base_url == "." {
        String::new()
    } else {
        raw_base_url.to_string()
    };

    let mut mappings = Vec::new();
    if let Some(paths) = opts.get("paths").and_then(|v| v.as_object()) {
        for (pat, targets) in paths {
            if let Some(arr) = targets.as_array() {
                let ts: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim_start_matches("./").to_string()))
                    .collect();
                if !ts.is_empty() {
                    mappings.push((pat.clone(), ts));
                }
            }
        }
    }
    TsConfigPaths { base_url, mappings }
}

pub fn resolve_edges(conn: &Connection) -> Result<ResolveStats> {
    resolve_edges_with_repo(conn, None)
}

pub fn resolve_edges_with_repo(conn: &Connection, repo_root: Option<&Path>) -> Result<ResolveStats> {
    let ts_paths = load_tsconfig_paths(repo_root);
    let tx = conn.unchecked_transaction()?;
    let conn = &tx;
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
            resolve_module_symbol(conn, &file_path, &module_path, None, 0, &ts_paths)?;

        // Then resolve the specific symbol if present
        let sym_target = if symbol_name.is_some() {
            resolve_module_symbol(
                conn,
                &file_path,
                &module_path,
                symbol_name.as_deref(),
                0,
                &ts_paths,
            )?
        } else {
            None
        };

        // Update resolved_node_id to whichever we found (symbol preferred)
        let resolved = sym_target.as_ref().or(file_target.as_ref());
        if let Some(target_id) = resolved {
            conn.prepare_cached(
                "UPDATE imports SET resolved_node_id = ?1 WHERE id = ?2",
            )?
            .execute(params![target_id, import_id])?;
        }

        let src_file_node = format!("file::{file_path}");

        // IMPORTS_FROM: file → target file (always, when we found the file)
        if let Some(ref fid) = file_target {
            let inserted = conn.prepare_cached(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'imports', 0.9, 'ast_scope')",
            )?
            .execute(params![src_file_node, fid])?;
            stats.resolved_imports += inserted;
        }

        // Change 3 — IMPORTS: file → symbol node (when a specific symbol resolved)
        if let Some(ref sid) = sym_target {
            conn.prepare_cached(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'symbol_import', 0.9, 'ast_scope')",
            )?
            .execute(params![src_file_node, sid])?;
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
            find_imported_target(conn, &file_path, head, Some(attr), &ts_paths)?
        } else {
            // Bare name — check same file first, then imports
            let local_id = format!("{file_path}::{raw_symbol}");
            find_node_exists(conn, &local_id)?
                .or_else(|| {
                    find_imported_target(conn, &file_path, &raw_symbol, None, &ts_paths)
                        .ok()
                        .flatten()
                })
        };

        if let Some(dst_id) = target {
            let inserted = conn.prepare_cached(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, confidence, source_tier)
                 VALUES (?1, ?2, 'inherits', 0.9, 'ast_scope')",
            )?
            .execute(params![src_id, dst_id])?;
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
        let target = resolve_call(
            conn,
            &src_id,
            &raw_symbol,
            &file_path,
            enclosing_class.as_deref(),
            &ts_paths,
        )?;

        if let Some(dst_id) = target {
            let inserted = conn.prepare_cached(
                "INSERT OR IGNORE INTO edges
                 (src_id, dst_id, kind, call_line, call_expr, confidence, source_tier)
                 VALUES (?1, ?2, 'calls', ?3, ?4, 0.9, 'ast_scope')",
            )?
            .execute(params![src_id, dst_id, line, raw_symbol])?;
            stats.resolved_calls += inserted;
        } else {
            stats.dropped_external_or_ambiguous += 1;
        }
    }

    // Pass 3 — Refresh degree counters
    slicer::schema::refresh_call_counts(conn)?;

    tx.commit()?;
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
    ts_paths: &TsConfigPaths,
) -> Result<Option<String>> {
    // Split on the first dot only
    let (head, attr) = match raw_symbol.split_once('.') {
        Some((h, a)) => (h.trim(), Some(a.trim())),
        None => (raw_symbol.trim(), None),
    };

    // Change 4a — self.method() / cls.method() / this.method()
    if head == "self" || head == "cls" || head == "this" {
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
        return find_imported_target(conn, file_path, head, None, ts_paths);
    }

    // Same-file class-qualified call (e.g. from local receiver-type inference `HTTPAdapter.send`)
    if let Some(method) = attr {
        let bare_method = method.split('.').next().unwrap_or(method);
        let direct = format!("{file_path}::{head}.{bare_method}");
        if let Some(id) = find_node_exists(conn, &direct)? {
            return Ok(Some(id));
        }
        if let Some(id) = find_in_parents(conn, file_path, head, bare_method)? {
            return Ok(Some(id));
        }
    }

    // Module-qualified call: module.symbol()
    find_imported_target(conn, file_path, head, attr, ts_paths)
}

// ---------------------------------------------------------------------------
// find_in_parents — BFS walk up HERITAGE (inherits) edges to find a method
// across multi-level inheritance chains and mixins (cycle-safe, max depth 8).
// ---------------------------------------------------------------------------
fn find_in_parents(
    conn: &Connection,
    file_path: &str,
    class_name: &str,
    method: &str,
) -> Result<Option<String>> {
    use std::collections::{HashSet, VecDeque};

    let start_id = format!("{file_path}::{class_name}");
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    visited.insert(start_id.clone());
    queue.push_back((start_id, 0));

    while let Some((current_id, depth)) = queue.pop_front() {
        if depth >= 8 {
            continue;
        }
        let parents: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT dst_id FROM edges WHERE src_id = ?1 AND kind = 'inherits'",
            )?;
            let rows = stmt.query_map(params![current_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        for parent_id in parents {
            if !visited.insert(parent_id.clone()) {
                continue;
            }
            let (parent_file, parent_class) = match parent_id.split_once("::") {
                Some((pf, pc)) => (pf, pc),
                None => continue,
            };
            let method_id = format!("{parent_file}::{parent_class}.{method}");
            if let Some(id) = find_node_exists(conn, &method_id)? {
                return Ok(Some(id));
            }
            queue.push_back((parent_id, depth + 1));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn find_node_exists(conn: &Connection, node_id: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached("SELECT id FROM nodes WHERE id = ?1")?;
    Ok(stmt.query_row(params![node_id], |r| r.get(0)).optional()?)
}

fn find_imported_target(
    conn: &Connection,
    file_path: &str,
    head: &str,
    attr: Option<&str>,
    ts_paths: &TsConfigPaths,
) -> Result<Option<String>> {
    // Collect every import row this head can denote: a bound alias
    // (`from m import C as Alias`), an imported symbol (`from m import C`),
    // or a plain module import (`import m`). Rows are tried in turn instead
    // of trusting a single LIMIT 1 match.
    let rows: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare_cached(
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
                        ts_paths,
                    )? {
                        return Ok(Some(id));
                    }
                }
            }
            // Bare reference head(): resolve to the imported symbol's node,
            // or to the module file node for a plain `import module` row.
            None => {
                if let Some(sym) = imported_sym.as_deref() {
                    if let Some(id) = resolve_module_symbol(
                        conn,
                        file_path,
                        &module_path,
                        Some(sym),
                        0,
                        ts_paths,
                    )? {
                        return Ok(Some(id));
                    }
                } else if module_path == head {
                    if let Some(id) = resolve_module_symbol(
                        conn,
                        file_path,
                        &module_path,
                        None,
                        0,
                        ts_paths,
                    )? {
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
    ts_paths: &TsConfigPaths,
) -> Result<Option<String>> {
    if depth > 5 {
        return Ok(None);
    }

    let is_module_style = current_file.ends_with(".ts")
        || current_file.ends_with(".tsx")
        || current_file.ends_with(".js")
        || current_file.ends_with(".jsx")
        || current_file.ends_with(".mjs")
        || current_file.ends_with(".cjs")
        || module_path.starts_with("./")
        || module_path.starts_with("../")
        || module_path.starts_with("@/")
        || module_path.contains('/');

    let file_candidates: Vec<String> = if is_module_style {
        let mut bases: Vec<String> = Vec::new();

        // 1. Check tsconfig.json compilerOptions.paths (e.g. "@/*" -> ["src/*"])
        for (pat, targets) in &ts_paths.mappings {
            if let Some(pat_prefix) = pat.strip_suffix('*') {
                if let Some(rest) = module_path.strip_prefix(pat_prefix) {
                    for t in targets {
                        let target_prefix = t.strip_suffix('*').unwrap_or(t);
                        let joined = if ts_paths.base_url.is_empty() {
                            format!("{target_prefix}{rest}")
                        } else {
                            format!("{}/{target_prefix}{rest}", ts_paths.base_url)
                        };
                        bases.push(joined);
                    }
                }
            } else if pat == module_path {
                for t in targets {
                    let joined = if ts_paths.base_url.is_empty() {
                        t.clone()
                    } else {
                        format!("{}/{t}", ts_paths.base_url)
                    };
                    bases.push(joined);
                }
            }
        }

        // 2. Relative or bare/alias path fallback (including zero-config `@/` -> `src/` or root)
        let effective_mod = module_path
            .strip_prefix("@/")
            .or_else(|| module_path.strip_prefix("~/"))
            .unwrap_or(module_path);

        let mut parts: Vec<&str> = if module_path.starts_with('.') {
            let dir = current_file
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or("");
            if dir.is_empty() {
                vec![]
            } else {
                dir.split('/').collect()
            }
        } else {
            vec![]
        };

        for seg in effective_mod.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        bases.push(parts.join("/"));

        let mut cands = Vec::new();
        for raw_base in bases {
            let rel_base = raw_base
                .strip_suffix(".ts")
                .or_else(|| raw_base.strip_suffix(".tsx"))
                .or_else(|| raw_base.strip_suffix(".js"))
                .or_else(|| raw_base.strip_suffix(".jsx"))
                .or_else(|| raw_base.strip_suffix(".mjs"))
                .or_else(|| raw_base.strip_suffix(".cjs"))
                .unwrap_or(&raw_base);
            cands.push(format!("{rel_base}.ts"));
            cands.push(format!("{rel_base}.tsx"));
            cands.push(format!("{rel_base}.js"));
            cands.push(format!("{rel_base}.jsx"));
            cands.push(format!("{rel_base}.mjs"));
            cands.push(format!("{rel_base}/index.ts"));
            cands.push(format!("{rel_base}/index.tsx"));
            cands.push(format!("{rel_base}/index.js"));
            cands.push(format!("{rel_base}/index.jsx"));
            if !rel_base.starts_with("src/") {
                cands.push(format!("src/{rel_base}.ts"));
                cands.push(format!("src/{rel_base}.tsx"));
                cands.push(format!("src/{rel_base}.js"));
                cands.push(format!("src/{rel_base}.jsx"));
                cands.push(format!("src/{rel_base}/index.ts"));
                cands.push(format!("src/{rel_base}/index.tsx"));
                cands.push(format!("src/{rel_base}/index.js"));
                cands.push(format!("src/{rel_base}/index.jsx"));
            }
        }
        cands
    } else {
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

        vec![
            format!("{rel_base}.py"),
            format!("{rel_base}/__init__.py"),
            format!("src/{rel_base}.py"),
            format!("src/{rel_base}/__init__.py"),
        ]
    };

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
            // Follow barrel re-export inside __init__.py / index.ts / index.tsx
            if cand.ends_with("__init__.py")
                || cand.ends_with("index.ts")
                || cand.ends_with("index.tsx")
                || cand.ends_with("index.js")
                || cand.ends_with("index.jsx")
            {
                if let Some((next_mod, next_sym)) = conn
                    .prepare_cached(
                        "SELECT module_path, symbol_name FROM imports
                         WHERE file_path = ?1
                           AND (alias = ?2 OR symbol_name = ?2)
                         LIMIT 1",
                    )
                    ?
                    .query_row(params![cand, sym], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .optional()?
                {
                    return resolve_module_symbol(
                        conn,
                        cand,
                        &next_mod,
                        next_sym.as_deref(),
                        depth + 1,
                        ts_paths,
                    );
                }

                // Follow wildcard barrel re-exports (`export * from './sub'`)
                let wildcard_mods: Vec<String> = {
                    let mut stmt = conn.prepare_cached(
                        "SELECT module_path FROM imports
                         WHERE file_path = ?1 AND is_wildcard = 1 AND is_reexport = 1",
                    )?;
                    let rows = stmt.query_map(params![cand], |r| r.get(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                for next_mod in wildcard_mods {
                    if let Some(id) = resolve_module_symbol(
                        conn,
                        cand,
                        &next_mod,
                        Some(sym),
                        depth + 1,
                        ts_paths,
                    )? {
                        return Ok(Some(id));
                    }
                }
            }
        } else {
            return Ok(Some(file_node));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_inheritance_resolves_grandparent_method() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('m.py', 'h1', 'python', 100, 0)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES
             ('m.py::Grand', 'class', 'Grand', 'm.Grand', 'm.py', 1, 4, 0, 10, 'class Grand:', ''),
             ('m.py::Grand.helper', 'func', 'helper', 'm.Grand.helper', 'm.py', 2, 4, 0, 10, 'def helper(self):', ''),
             ('m.py::Mid', 'class', 'Mid', 'm.Mid', 'm.py', 5, 7, 0, 10, 'class Mid(Grand):', ''),
             ('m.py::Child', 'class', 'Child', 'm.Child', 'm.py', 8, 12, 0, 10, 'class Child(Mid):', ''),
             ('m.py::Child.run', 'func', 'run', 'm.Child.run', 'm.py', 9, 12, 0, 10, 'def run(self):', '')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             VALUES
             ('m.py::Mid', 'Grand', 'inherits', 'm.py', 5, NULL),
             ('m.py::Child', 'Mid', 'inherits', 'm.py', 8, NULL),
             ('m.py::Child.run', 'self.helper', 'calls', 'm.py', 10, 'Child')",
            [],
        )
        .unwrap();

        let stats = resolve_edges(&conn).unwrap();
        assert_eq!(stats.resolved_inherits, 2);
        assert_eq!(stats.resolved_calls, 1);

        let dst: String = conn
            .query_row(
                "SELECT dst_id FROM edges WHERE src_id = 'm.py::Child.run' AND kind = 'calls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dst, "m.py::Grand.helper");
    }
}
