//! Scope-strict edge resolver. Imports, inheritance, and call references are
//! resolved against the indexed node set and the `modules::ModuleIndex`
//! snapshot; every edge insert goes through `graphdb::rows` with kind,
//! confidence, tier and `is_semantic` sourced from `lang::kinds`.

pub mod modules;
pub mod scip_fallback;

pub use modules::MAX_DEPTH;
pub use scip_fallback::{ScipResolveStats, resolve_with_scip};

use anyhow::Result;
use graphdb::rows as db_rows;
use lang::kinds;
use lang::tuning;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::Path;

use modules::{ModuleIndex, find_node, is_barrel};

pub struct ResolveStats {
    pub resolved_calls: usize,
    pub resolved_imports: usize,
    pub resolved_inherits: usize,
    pub dropped_external_or_ambiguous: usize,
    /// External stdlib/package/builtin references skipped before lookup.
    pub external_skipped: usize,
    /// Broken down drop reasons for diagnostics
    pub dropped_builtin: usize,
    pub dropped_ambiguous: usize,
    pub dropped_unknown_receiver: usize,
}

struct CallNodeIndex {
    by_file_name: HashMap<(String, String), String>,
    by_class_name: HashMap<(String, String), String>,
    by_pkg_name: HashMap<(String, String), Option<String>>,
    by_pkg_qname: HashMap<(String, String), Option<String>>,
    global_by_name: HashMap<String, Option<String>>,
}

enum CallResolution {
    Resolved(String, f64), // (node_id, confidence)
    Dropped {
        ambiguous: bool,
        unknown_receiver: bool,
    },
}

fn insert_unique<K: Eq + Hash>(map: &mut HashMap<K, Option<String>>, key: K, id: &str) {
    map.entry(key)
        .and_modify(|slot| *slot = None)
        .or_insert_with(|| Some(id.to_string()));
}

impl CallNodeIndex {
    fn load(conn: &Connection) -> Result<Self> {
        let mut by_file_name = HashMap::new();
        let mut by_class_name = HashMap::new();
        let mut by_pkg_name = HashMap::new();
        let mut by_pkg_qname = HashMap::new();
        let mut global_by_name = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path
             FROM nodes WHERE kind IN ('func', 'class')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;

        for row in rows {
            let (id, kind, name, qualified_name, file_path) = row?;
            let method = kind == "func"
                && id
                    .split_once("::")
                    .map(|(_, scoped_name)| scoped_name.contains('.'))
                    .unwrap_or(false);
            if !method {
                by_file_name.insert((file_path.clone(), name.clone()), id.clone());
            }
            if method
                && let Some((_, scoped_name)) = id.split_once("::")
                && let Some((class_name, _)) = scoped_name.rsplit_once('.')
            {
                by_class_name.insert(
                    (format!("{file_path}::{class_name}"), name.clone()),
                    id.clone(),
                );
            }

            if !method {
                insert_unique(&mut global_by_name, name.clone(), &id);
            }
            if let Some((pkg_dir, _)) = file_path.rsplit_once('/')
                && !pkg_dir.is_empty()
            {
                if !method {
                    insert_unique(&mut by_pkg_name, (pkg_dir.to_string(), name), &id);
                }
                let segments: Vec<&str> = qualified_name.split('.').collect();
                for start in 1..segments.len().saturating_sub(1) {
                    insert_unique(
                        &mut by_pkg_qname,
                        (pkg_dir.to_string(), segments[start..].join(".")),
                        &id,
                    );
                }
            }
        }

        Ok(Self {
            by_file_name,
            by_class_name,
            by_pkg_name,
            by_pkg_qname,
            global_by_name,
        })
    }

    fn find(&self, file_path: &str, qualified_name: &str) -> Option<String> {
        if let Some((class_name, name)) = qualified_name.rsplit_once('.') {
            self.by_class_name
                .get(&(format!("{file_path}::{class_name}"), name.to_string()))
                .cloned()
        } else {
            self.find_by_file_name(file_path, qualified_name)
        }
    }

    fn find_by_file_name(&self, file_path: &str, name: &str) -> Option<String> {
        self.by_file_name
            .get(&(file_path.to_string(), name.to_string()))
            .cloned()
    }

    fn find_in_class(&self, class_id: &str, name: &str) -> Option<String> {
        self.by_class_name
            .get(&(class_id.to_string(), name.to_string()))
            .cloned()
    }
}

pub fn resolve_edges(conn: &Connection) -> Result<ResolveStats> {
    resolve_edges_with_repo(conn, None)
}

pub fn resolve_edges_with_repo(
    conn: &Connection,
    repo_root: Option<&Path>,
) -> Result<ResolveStats> {
    let index = ModuleIndex::load(conn, repo_root)?;
    let call_nodes = CallNodeIndex::load(conn)?;
    let tx = conn.unchecked_transaction()?;
    let conn = &tx;
    // Re-resolution must rebuild semantic edges without treating resolved
    // references as consumed evidence. Keeping resolved_node_id on
    // unresolved_refs/imports lets incremental reindexes re-resolve callers
    // after their target files change.
    conn.execute(
        "DELETE FROM edges
         WHERE kind IN ('calls', 'symbol_import', 'imports', 'inherits')",
        [],
    )?;
    conn.execute("UPDATE imports SET resolved_node_id = NULL", [])?;
    conn.execute("UPDATE unresolved_refs SET resolved_node_id = NULL", [])?;
    let mut stats = ResolveStats {
        resolved_calls: 0,
        resolved_imports: 0,
        resolved_inherits: 0,
        dropped_external_or_ambiguous: 0,
        external_skipped: 0,
        dropped_builtin: 0,
        dropped_ambiguous: 0,
        dropped_unknown_receiver: 0,
    };

    // Pass 1a — imports → file-level `imports` edges + symbol-level
    // `symbol_import` edges, preferring the symbol node when one resolves.
    let imports: Vec<(i64, String, String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, file_path, module_path, symbol_name
             FROM imports WHERE resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (import_id, file_path, module_path, symbol_name) in imports {
        // C includes are path-like (contain '/' or end in .h/.c) and never
        // match external package roots, so skip the external check for them.
        let is_c_import = lang::is_c_path(&file_path);
        if !is_c_import && lang::external::is_external_module(&module_path) {
            stats.external_skipped += 1;
            continue;
        }
        let file_target = resolve_module_symbol(conn, &index, &file_path, &module_path, None, 0)?;
        let sym_target = match symbol_name.as_deref() {
            Some(_) => resolve_module_symbol(
                conn,
                &index,
                &file_path,
                &module_path,
                symbol_name.as_deref(),
                0,
            )?,
            None => None,
        };

        if let Some(target_id) = sym_target.as_ref().or(file_target.as_ref()) {
            db_rows::mark_import_resolved(conn, import_id, target_id)?;
        }

        let src_file_node = format!("file::{file_path}");
        if let Some(file_id) = &file_target {
            // A self-referential import edge (file importing its own module
            // node) is graph noise — skip it, but keep the import row marked
            // resolved so subsequent passes do not retry it.
            if file_id != &src_file_node {
                let inserted = conn
                    .prepare_cached(
                        "INSERT OR IGNORE INTO edges
                         (src_id, dst_id, kind, confidence, source_tier, is_semantic)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(params![
                        src_file_node,
                        file_id,
                        kinds::EDGE_IMPORTS,
                        kinds::CONF_AST_SCOPE,
                        kinds::TIER_AST_SCOPE,
                        kinds::is_semantic(kinds::EDGE_IMPORTS) as i64,
                    ])?;
                stats.resolved_imports += inserted;
            }
        }
        if let Some(sym_id) = &sym_target {
            db_rows::insert_edge_no_meta(
                conn,
                &src_file_node,
                sym_id,
                kinds::EDGE_SYMBOL_IMPORT,
                kinds::CONF_AST_SCOPE,
                kinds::TIER_AST_SCOPE,
            )?;
        }
    }

    // Pass 1b — inheritance refs.
    let inherits: Vec<(i64, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT rowid, src_id, raw_symbol, file_path
             FROM unresolved_refs WHERE kind = ?1 AND resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map(params![kinds::REF_INHERITS], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (ref_id, src_id, raw_symbol, file_path) in inherits {
        let inherits_head = raw_symbol.split(['.', ':', '/']).next().unwrap_or("");
        if lang::external::is_external_module(inherits_head) {
            stats.external_skipped += 1;
            continue;
        }
        let target = match raw_symbol.split_once('.') {
            Some((head, attr)) => find_imported_target(conn, &index, &file_path, head, Some(attr))?,
            None => find_node(conn, &format!("{file_path}::{raw_symbol}"))?.or_else(|| {
                find_imported_target(conn, &index, &file_path, &raw_symbol, None)
                    .ok()
                    .flatten()
            }),
        };
        if let Some(dst_id) = target {
            // Route through the guarded writer: a class inheriting itself is
            // graph noise and would inflate dead-code inbound degree.
            if src_id != dst_id {
                db_rows::insert_edge_no_meta(
                    conn,
                    &src_id,
                    &dst_id,
                    kinds::EDGE_INHERITS,
                    kinds::CONF_AST_SCOPE,
                    kinds::TIER_AST_SCOPE,
                )?;
                stats.resolved_inherits += 1;
                conn.execute(
                    "UPDATE unresolved_refs SET resolved_node_id = ?1 WHERE rowid = ?2",
                    params![dst_id, ref_id],
                )?;
            }
        } else {
            stats.dropped_external_or_ambiguous += 1;
        }
    }

    // Pass 2 — call refs.
    let calls: Vec<(i64, String, String, String, i64, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT rowid, src_id, raw_symbol, file_path, line, enclosing_class
             FROM unresolved_refs WHERE kind = ?1 AND resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map(params![kinds::REF_CALLS], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let total_calls = calls.len();
    for (i, (ref_id, src_id, raw_symbol, file_path, line, enclosing_class)) in
        calls.into_iter().enumerate()
    {
        let i = i + 1;
        if i % 50_000 == 0 {
            eprintln!("[resolver] processed {i}/{total_calls} calls");
        }

        let is_jsx_component_ref = raw_symbol.starts_with(lang::JSX_COMPONENT_REF_PREFIX);
        let raw_symbol = raw_symbol
            .strip_prefix(lang::JSX_COMPONENT_REF_PREFIX)
            .unwrap_or(&raw_symbol);
        let normalized_symbol = raw_symbol.replace("->", ".");
        let call_head: String = normalized_symbol
            .split(['.', ':', '/', ' '])
            .next()
            .unwrap_or("")
            .trim_end_matches("()")
            .to_string();

        if file_path.ends_with(".py") && lang::external::is_python_test_assertion(&raw_symbol) {
            stats.external_skipped += 1;
            continue;
        }

        let resolution = resolve_call(
            conn,
            &index,
            &call_nodes,
            &raw_symbol,
            &file_path,
            enclosing_class.as_deref(),
            is_jsx_component_ref,
        )?;
        match resolution {
            CallResolution::Resolved(dst_id, confidence) => {
                db_rows::insert_edge(
                    conn,
                    db_rows::EdgeInput {
                        src_id: &src_id,
                        dst_id: &dst_id,
                        kind: kinds::EDGE_CALLS,
                        call_line: Some(line),
                        call_expr: Some(&raw_symbol),
                        confidence,
                        source_tier: kinds::TIER_AST_SCOPE,
                    },
                )?;
                stats.resolved_calls += 1;
                conn.execute(
                    "UPDATE unresolved_refs SET resolved_node_id = ?1 WHERE rowid = ?2",
                    params![dst_id, ref_id],
                )?;
            }
            CallResolution::Dropped {
                ambiguous,
                unknown_receiver,
            } => {
                // A built-in name is external only when it has no local
                // resolution. This permits local definitions such as
                // `def open(...)` to take precedence over Python built-ins.
                if file_path.ends_with(".py") && lang::external::is_python_builtin(&call_head) {
                    stats.external_skipped += 1;
                    stats.dropped_builtin += 1;
                    continue;
                }
                if lang::external::is_external_module(&call_head) {
                    stats.external_skipped += 1;
                    continue;
                }
                stats.dropped_external_or_ambiguous += 1;
                if ambiguous {
                    stats.dropped_ambiguous += 1;
                }
                if unknown_receiver {
                    stats.dropped_unknown_receiver += 1;
                }
            }
        }
    }

    graphdb::refresh_call_counts(conn)?;
    tx.commit()?;
    Ok(stats)
}

// ---------------------------------------------------------------------------
// Call-site resolution
// ---------------------------------------------------------------------------

fn resolve_call(
    conn: &Connection,
    index: &ModuleIndex,
    call_nodes: &CallNodeIndex,
    raw_symbol: &str,
    file_path: &str,
    enclosing_class: Option<&str>,
    is_jsx_component_ref: bool,
) -> Result<CallResolution> {
    let normalized = raw_symbol.replace("->", ".");
    let (head, attr) = match normalized.split_once('.') {
        Some((h, a)) => (h.trim(), Some(a.trim())),
        None => (normalized.trim(), None),
    };
    let mut ambiguous = false;

    // ── Tier 1: self/cls/this — exact class method or inherited method ────────
    // Confidence 0.95: receiver type is known from enclosing class definition.
    if matches!(head, "self" | "cls" | "this") {
        if let (Some(method), Some(class_name)) = (attr, enclosing_class) {
            let bare = method.split('.').next().unwrap_or(method);

            if let Some(id) = call_nodes.find(file_path, &format!("{class_name}.{bare}")) {
                return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
            }
            if let Some(id) = find_in_parents(conn, call_nodes, file_path, class_name, bare)? {
                return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
            }
            // Chained: self.field.method() — resolve via field type annotation.
            if method.contains('.') {
                let segs: Vec<&str> = method.split('.').collect();
                if segs.len() >= 2 {
                    let field_name = segs[0];
                    let chained_method = segs[segs.len() - 1];
                    if let Some(id) = resolve_self_field_method(
                        conn,
                        call_nodes,
                        file_path,
                        class_name,
                        field_name,
                        chained_method,
                    )? {
                        // Confidence 0.95: field type inferred from annotation,
                        // not directly declared as the receiver.
                        return Ok(CallResolution::Resolved(id, kinds::CONF_TYPED));
                    }
                }
            }
        }
        return Ok(CallResolution::Dropped {
            ambiguous: false,
            unknown_receiver: true,
        });
    }

    // ── Tier 1: super().method() — walk inheritance chain ────────────────────
    if head.starts_with("super(") {
        if let (Some(method), Some(class_name)) = (attr, enclosing_class) {
            let bare = method.split('.').next().unwrap_or(method);
            if let Some(id) = find_in_parents(conn, call_nodes, file_path, class_name, bare)? {
                return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
            }
        }
        return Ok(CallResolution::Dropped {
            ambiguous: false,
            unknown_receiver: true,
        });
    }

    if let Some(method) = attr {
        let bare = method.split('.').next().unwrap_or(method);

        // Tier 1: same-file class-qualified call — exact match.
        if let Some(id) = call_nodes.find(file_path, &format!("{head}.{bare}")) {
            return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
        }
        // Tier 1: same-file inherited method.
        if let Some(id) = find_in_parents(conn, call_nodes, file_path, head, bare)? {
            return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
        }
        // Tier 1: module-qualified / imported class-method call.
        if let Some(id) = find_imported_target(conn, index, file_path, head, Some(method))? {
            return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
        }
        // Tier 2: same-package qualified match.
        let method_sym = format!("{head}.{bare}");
        match find_same_package_match(call_nodes, file_path, &method_sym, true) {
            Some(Some(id)) => return Ok(CallResolution::Resolved(id, kinds::CONF_PKG)),
            Some(None) => ambiguous = true,
            None => {}
        }
        return Ok(CallResolution::Dropped {
            ambiguous,
            unknown_receiver: true,
        });
    }

    // ── Bare call resolution — in priority / confidence order ─────────────────
    // Bare calls never bind to arbitrary class methods. A bare `next(...)`
    // can be a builtin/module function or package name, but it is not an
    // implicit method call on the enclosing class.
    // Tier 1: same-file module-level symbol.
    if let Some(id) = call_nodes.find(file_path, head) {
        return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
    }
    // Tier 1: explicit import — the import resolved the type unambiguously.
    if let Some(id) = find_imported_target(conn, index, file_path, head, None)? {
        return Ok(CallResolution::Resolved(id, kinds::CONF_EXACT));
    }

    // Keep TypeScript fallbacks for ordinary calls, but avoid guessing JSX
    // component targets that have no same-file or import-bound definition.
    if !is_jsx_component_ref || !is_typescript_path(file_path) {
        // Tier 2: same-package unique match (0.80).
        match find_same_package_match(call_nodes, file_path, head, false) {
            Some(Some(id)) => return Ok(CallResolution::Resolved(id, kinds::CONF_PKG)),
            Some(None) => ambiguous = true,
            None => {}
        }
        // Tier 3: global unique bare-name fallback (0.50).
        match find_global_match(call_nodes, head) {
            Some(Some(id)) => return Ok(CallResolution::Resolved(id, kinds::CONF_GLOBAL)),
            Some(None) => ambiguous = true,
            None => {}
        }
    }

    Ok(CallResolution::Dropped {
        ambiguous,
        unknown_receiver: false,
    })
}

fn is_typescript_path(file_path: &str) -> bool {
    matches!(
        Path::new(file_path)
            .extension()
            .and_then(|ext| ext.to_str()),
        Some("ts" | "tsx")
    )
}

// ---------------------------------------------------------------------------
// Chained self.field.method() resolution via __init__ type annotations
// ---------------------------------------------------------------------------

/// For `self.coordinator.async_request_refresh()`, find the type of
/// `self.coordinator` by scanning `__init__` parameter annotations or
/// `import` rows for a matching class name, then look up the method on it.
fn resolve_self_field_method(
    conn: &Connection,
    call_nodes: &CallNodeIndex,
    file_path: &str,
    class_name: &str,
    _field_name: &str,
    method: &str,
) -> Result<Option<String>> {
    // Strategy: scan ALL classes in this file and its imports for the method.
    // This handles HA-style `self.coordinator.async_request_refresh()` where
    // the coordinator type is defined in the same package.

    // 1. Same-file: any class that has this method
    if let Some(id) = call_nodes.find_by_file_name(file_path, method) {
        return Ok(Some(id));
    }

    // 2. Direct parent of enclosing class (most common HA pattern: entity base classes)
    if let Some(id) = find_in_parents(conn, call_nodes, file_path, class_name, method)? {
        return Ok(Some(id));
    }

    // 3. Imported classes in this file — unique method match only
    let imported_method: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT n.id FROM imports i
             JOIN nodes n ON (
                 n.file_path = (
                     SELECT f.file_path FROM nodes f
                     WHERE f.id = i.resolved_node_id
                 )
                 AND n.name = ?2
                 AND n.kind = 'func'
             )
             WHERE i.file_path = ?1
               AND i.resolved_node_id IS NOT NULL
             LIMIT 2",
        )?;
        let rows = stmt.query_map(params![file_path, method], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if imported_method.len() == 1 {
        return Ok(Some(imported_method.into_iter().next().unwrap()));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Inheritance BFS (self/super lookups across multi-level chains)
// ---------------------------------------------------------------------------

fn find_in_parents(
    conn: &Connection,
    call_nodes: &CallNodeIndex,
    file_path: &str,
    class_name: &str,
    method: &str,
) -> Result<Option<String>> {
    let start = format!("{file_path}::{class_name}");
    let mut visited: HashSet<String> = HashSet::from([start.clone()]);
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(start, 0)]);

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= tuning::INHERIT_MAX_DEPTH {
            continue;
        }
        let parents: Vec<String> = {
            let mut stmt =
                conn.prepare("SELECT dst_id FROM edges WHERE src_id = ?1 AND kind = ?2")?;
            let rows = stmt.query_map(params![current, kinds::EDGE_INHERITS], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for parent_id in parents {
            if !visited.insert(parent_id.clone()) {
                continue;
            }
            let Some((parent_file, parent_class)) = parent_id.split_once("::") else {
                continue;
            };
            let parent_class_id = format!("{parent_file}::{parent_class}");
            if let Some(id) = call_nodes.find_in_class(&parent_class_id, method) {
                return Ok(Some(id));
            }
            queue.push_back((parent_id, depth + 1));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Step 4: Same-package / same-directory unique match
// ---------------------------------------------------------------------------

/// Find a unique symbol match inside the same directory (package) as the
/// calling file. Handles HA-style monorepos where `async_setup_entry` exists
/// in 1,000+ integrations but only one is in the caller's folder.
fn find_same_package_match(
    call_nodes: &CallNodeIndex,
    caller_file: &str,
    symbol_name: &str,
    exact_qualified: bool,
) -> Option<Option<String>> {
    let (pkg_dir, _) = caller_file.rsplit_once('/')?;
    let index = if exact_qualified {
        &call_nodes.by_pkg_qname
    } else {
        &call_nodes.by_pkg_name
    };
    index
        .get(&(pkg_dir.to_string(), symbol_name.to_string()))
        .cloned()
}

// ---------------------------------------------------------------------------
// Step 5: Global unique-or-drop fallback
// ---------------------------------------------------------------------------

/// Last resort: if exactly one node with this name exists in the whole repo,
/// resolve it. If 0 or 2+, return None (ambiguous or external).
fn find_global_match(call_nodes: &CallNodeIndex, symbol_name: &str) -> Option<Option<String>> {
    call_nodes.global_by_name.get(symbol_name).cloned()
}

// ---------------------------------------------------------------------------
// Imported-target resolution
// ---------------------------------------------------------------------------

fn find_imported_target(
    conn: &Connection,
    index: &ModuleIndex,
    file_path: &str,
    head: &str,
    attr: Option<&str>,
) -> Result<Option<String>> {
    // C includes import every symbol the header (and its sibling source)
    // defines: there is no per-symbol import row to match `head` against.
    // Instead, walk the file's included modules and resolve the symbol inside
    // each candidate — header-first, falling back to the sibling `.c` node.
    if lang::is_c_path(file_path) {
        let target_sym = attr
            .map(str::to_string)
            .unwrap_or_else(|| head.trim_end_matches("()").to_string());
        if !target_sym.is_empty() {
            let modules: Vec<String> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT DISTINCT module_path FROM imports WHERE file_path = ?1",
                )?;
                let rows = stmt.query_map(params![file_path], |r| r.get::<_, String>(0))?;
                rows.filter_map(|r| r.ok()).collect()
            };
            for module_path in modules {
                if let Some(id) = resolve_module_symbol(
                    conn,
                    index,
                    file_path,
                    &module_path,
                    Some(&target_sym),
                    0,
                )? {
                    return Ok(Some(id));
                }
            }
        }
        return Ok(None);
    }

    // Every import row this head can denote: alias, symbol, or module path.
    let rows: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT module_path, symbol_name FROM imports
             WHERE file_path = ?1
               AND (alias = ?2 OR symbol_name = ?2 OR module_path = ?2)",
        )?;
        let rows = stmt.query_map(params![file_path, head], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (module_path, imported_sym) in rows {
        match attr {
            Some(attr) => {
                // head.attr(): imported class method first (Cls.method or
                // Alias.method → Cls.method), then module-qualified symbol.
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
                        index,
                        file_path,
                        &module_path,
                        Some(candidate),
                        0,
                    )? {
                        return Ok(Some(id));
                    }
                }
            }
            None => {
                if let Some(sym) = imported_sym.as_deref() {
                    if let Some(id) =
                        resolve_module_symbol(conn, index, file_path, &module_path, Some(sym), 0)?
                    {
                        return Ok(Some(id));
                    }
                } else if module_path == head
                    && let Some(id) =
                        resolve_module_symbol(conn, index, file_path, &module_path, None, 0)?
                {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}

/// Resolve a module specifier (optionally a symbol inside it) to a node id.
fn resolve_module_symbol(
    conn: &Connection,
    index: &ModuleIndex,
    current_file: &str,
    module_path: &str,
    symbol_name: Option<&str>,
    depth: usize,
) -> Result<Option<String>> {
    if depth > MAX_DEPTH {
        return Ok(None);
    }

    // Scoped tie-breaking for plain symbol lookups: instead of returning the
    // first candidate file that defines `sym`, gather every match and prefer
    // (1) the importing file itself, (2) the candidate sharing the longest
    // directory prefix with it (same package), then (3) declaration order.
    // Dotted class/method symbols and barrel re-exports keep their strong
    // early-return paths below.
    let mut sym_matches: Vec<(String, String)> = Vec::new();

    for base in index.candidate_bases(current_file, module_path) {
        for cand in index.candidates_for_base(current_file, &base) {
            if !index.contains(&cand) {
                continue;
            }
            match symbol_name {
                Some(sym) => {
                    // Direct lookup: file::ClassName.method
                    if let Some(id) = find_node(conn, &format!("{cand}::{sym}"))? {
                        sym_matches.push((id, cand.clone()));
                        continue;
                    }
                    // Dotted symbol (e.g. "BinaryHeap.push"): resolve the class
                    // node first to find which file defines it, then look up the
                    // method in that file. This handles cross-package calls where
                    // the barrel exports the class but not its methods.
                    if let Some((class_part, _method_part)) = sym.split_once('.') {
                        // Try resolving the class in this candidate file
                        let class_node = find_node(conn, &format!("{cand}::{class_part}"))
                            .ok()
                            .flatten()
                            .or({
                                // Also check via barrel wildcard below
                                None
                            });
                        if let Some(class_id) = class_node {
                            // class_id is "some/file.ts::ClassName"
                            if let Some((class_file, _)) = class_id.split_once("::") {
                                let method_id = format!("{class_file}::{sym}");
                                if let Some(id) = find_node(conn, &method_id)? {
                                    return Ok(Some(id));
                                }
                            }
                        }
                    }
                    if is_barrel(&cand) || index.has_reexports(&cand) {
                        // For dotted symbols like "BinaryHeap.push", look up
                        // the class part in the barrel's named re-exports first.
                        let barrel_sym = if let Some((class_part, _)) = sym.split_once('.') {
                            class_part
                        } else {
                            sym
                        };

                        // Named re-export inside the barrel module.
                        if let Some((next_mod, next_sym)) = conn
                            .prepare_cached(
                                "SELECT module_path, symbol_name FROM imports
                                 WHERE file_path = ?1
                                   AND (alias = ?2 OR symbol_name = ?2)
                                 LIMIT 1",
                            )?
                            .query_row(params![cand, barrel_sym], |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                            })
                            .optional()?
                        {
                            // Resolve with original sym (not barrel_sym) to get Class.method
                            return resolve_module_symbol(
                                conn,
                                index,
                                cand.as_str(),
                                &next_mod,
                                next_sym.as_deref().or(Some(sym)),
                                depth + 1,
                            );
                        }
                        // Wildcard barrels (`export * from './sub'`).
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
                                index,
                                cand.as_str(),
                                &next_mod,
                                Some(sym),
                                depth + 1,
                            )? {
                                return Ok(Some(id));
                            }
                        }
                    }
                }
                None => return Ok(Some(format!("file::{cand}"))),
            }
        }
    }

    if !sym_matches.is_empty() {
        let best = sym_matches
            .iter()
            .enumerate()
            .min_by_key(|(order, (_id, cand_file))| {
                let same_file = *cand_file == current_file;
                let shared_prefix = common_dir_prefix_len(current_file, cand_file);
                (!same_file, std::cmp::Reverse(shared_prefix), *order)
            })
            .map(|(_, (id, _))| id.clone())
            .expect("sym_matches is non-empty");
        return Ok(Some(best));
    }
    Ok(None)
}

/// Length of the longest shared directory prefix between two repo paths.
fn common_dir_prefix_len(a: &str, b: &str) -> usize {
    let a_dirs: Vec<&str> = a.split('/').collect();
    let b_dirs: Vec<&str> = b.split('/').collect();
    let mut shared = 0usize;
    for (x, y) in a_dirs.iter().zip(b_dirs.iter()) {
        if x == y {
            shared += 1;
        } else {
            break;
        }
    }
    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_include_resolves_across_header_and_source_sibling() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();

        conn.execute_batch(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at) VALUES
             ('src/util.h', 'h1', 'c', 10, 0),
             ('src/util.c', 'h2', 'c', 10, 0),
             ('src/main.c', 'h3', 'c', 10, 0);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract) VALUES
             ('file::src/util.h', 'file', 'util.h', 'src/util.h', 'src/util.h', 1, 1, 0, 10, 'module src/util.h', ''),
             ('file::src/util.c', 'file', 'util.c', 'src/util.c', 'src/util.c', 1, 1, 0, 10, 'module src/util.c', ''),
             ('file::src/main.c', 'file', 'main.c', 'src/main.c', 'src/main.c', 1, 1, 0, 10, 'module src/main.c', ''),
             ('src/util.c::helper', 'func', 'helper', 'src.util.helper', 'src/util.c', 1, 3, 0, 10, 'static int helper(int v)', ''),
             ('src/main.c::run',     'func', 'run',     'src.main.run',     'src/main.c', 1, 5, 0, 10, 'int run(int n)', '');",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO imports (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
             VALUES ('src/main.c', 'util.h', NULL, NULL, 0, 0, 2);
             INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             VALUES ('src/main.c::run', 'helper', 'calls', 'src/main.c', 4, NULL);",
        )
        .unwrap();

        let stats = resolve_edges(&conn).unwrap();
        assert_eq!(
            stats.resolved_imports, 1,
            "file-level include edge to src/util.h"
        );
        assert_eq!(
            stats.resolved_calls, 1,
            "call resolves to sibling src/util.c::helper"
        );

        let call_dst: String = conn
            .query_row(
                "SELECT dst_id FROM edges WHERE src_id = 'src/main.c::run' AND kind = 'calls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(call_dst, "src/util.c::helper");
        let unresolved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs
                 WHERE src_id = 'src/main.c::run' AND kind = 'calls'
                   AND resolved_node_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            unresolved, 0,
            "resolved calls should leave no unresolved row"
        );
        let import_dst: String = conn
            .query_row(
                "SELECT dst_id FROM edges WHERE kind = 'imports' AND src_id = 'file::src/main.c'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(import_dst, "file::src/util.h");
    }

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
        let unresolved_inherits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs
                 WHERE kind = 'inherits' AND resolved_node_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unresolved_inherits, 0);
    }

    #[test]
    fn parent_lookup_terminates_on_inheritance_cycle() {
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
             ('m.py::A', 'class', 'A', 'm.A', 'm.py', 1, 2, 0, 10, 'class A:', ''),
             ('m.py::B', 'class', 'B', 'm.B', 'm.py', 3, 4, 0, 10, 'class B:', '')",
            [],
        )
        .unwrap();
        db_rows::insert_edge_no_meta(
            &conn,
            "m.py::A",
            "m.py::B",
            kinds::EDGE_INHERITS,
            kinds::CONF_AST_SCOPE,
            kinds::TIER_AST_SCOPE,
        )
        .unwrap();
        db_rows::insert_edge_no_meta(
            &conn,
            "m.py::B",
            "m.py::A",
            kinds::EDGE_INHERITS,
            kinds::CONF_AST_SCOPE,
            kinds::TIER_AST_SCOPE,
        )
        .unwrap();

        let call_nodes = CallNodeIndex::load(&conn).unwrap();
        assert!(
            find_in_parents(&conn, &call_nodes, "m.py", "A", "missing")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn local_open_shadows_python_builtin() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('a.py','h','python',100,0), ('b.py','h','python',100,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line,
             start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES
             ('a.py::open','func','open','a.open','a.py',1,2,0,20,'def open(path):',''),
             ('b.py::main','func','main','b.main','b.py',1,2,0,20,'def main():','')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             VALUES ('b.py::main','open','calls','b.py',2,NULL)",
            [],
        )
        .unwrap();

        let stats = resolve_edges(&conn).unwrap();
        let dst: String = conn
            .query_row(
                "SELECT dst_id FROM edges WHERE src_id='b.py::main' AND kind='calls'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dst, "a.py::open");
        assert_eq!(stats.dropped_builtin, 0);
    }

    #[test]
    fn bare_python_builtin_name_does_not_match_method() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('models.py','h','python',100,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line,
             start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES ('models.py::Response.next','func','next','Response.next','models.py',1,2,0,20,'def next(self):','')",
            [],
        )
        .unwrap();
        let index = ModuleIndex::load(&conn, None).unwrap();
        let call_nodes = CallNodeIndex::load(&conn).unwrap();
        let result = resolve_call(
            &conn,
            &index,
            &call_nodes,
            "next",
            "models.py",
            Some("Response"),
            false,
        )
        .unwrap();
        assert!(!matches!(result, CallResolution::Resolved(_, _)));
    }

    #[test]
    fn call_node_index_tracks_unique_package_and_qualified_matches() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at) VALUES
             ('pkg/caller.py', 'h1', 'python', 100, 0),
             ('pkg/one.py', 'h2', 'python', 100, 0),
             ('pkg/two.py', 'h3', 'python', 100, 0);
             INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract) VALUES
             ('pkg/caller.py::caller', 'func', 'caller', 'pkg.caller', 'pkg/caller.py', 1, 2, 0, 10, 'def caller():', ''),
             ('pkg/one.py::setup', 'func', 'setup', 'pkg.one.setup', 'pkg/one.py', 1, 2, 0, 10, 'def setup():', ''),
             ('pkg/one.py::Widget', 'class', 'Widget', 'pkg.one.Widget', 'pkg/one.py', 3, 4, 0, 10, 'class Widget:', ''),
             ('pkg/one.py::Widget.run', 'func', 'run', 'pkg.one.Widget.run', 'pkg/one.py', 5, 6, 0, 10, 'def run(self):', ''),
             ('pkg/one.py::duplicate', 'func', 'duplicate', 'pkg.one.duplicate', 'pkg/one.py', 7, 8, 0, 10, 'def duplicate():', ''),
             ('pkg/two.py::duplicate', 'func', 'duplicate', 'pkg.two.duplicate', 'pkg/two.py', 1, 2, 0, 10, 'def duplicate():', '');",
        )
        .unwrap();

        let call_nodes = CallNodeIndex::load(&conn).unwrap();
        assert_eq!(
            find_same_package_match(&call_nodes, "pkg/caller.py", "setup", false),
            Some(Some("pkg/one.py::setup".to_string()))
        );
        assert_eq!(
            find_same_package_match(&call_nodes, "pkg/caller.py", "Widget.run", true),
            Some(Some("pkg/one.py::Widget.run".to_string()))
        );
        assert_eq!(
            find_global_match(&call_nodes, "setup"),
            Some(Some("pkg/one.py::setup".to_string()))
        );
        assert_eq!(find_global_match(&call_nodes, "duplicate"), Some(None));
        assert_eq!(
            find_same_package_match(&call_nodes, "pkg/caller.py", "duplicate", false),
            Some(None)
        );
    }

    #[test]
    fn typed_tiers_allow_ts_calls_but_skip_unbound_jsx_components() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at) VALUES
             ('pkg/caller.py', 'h1', 'python', 100, 0),
             ('pkg/one.py', 'h2', 'python', 100, 0),
             ('pkg/two.py', 'h3', 'python', 100, 0),
             ('src/caller.ts', 'h4', 'typescript', 100, 0),
             ('other/helper.ts', 'h5', 'typescript', 100, 0),
             ('srcx/caller.tsx', 'h6', 'tsx', 100, 0),
             ('src/local.ts', 'h7', 'typescript', 100, 0),
             ('other/Widget.tsx', 'h8', 'tsx', 100, 0);
             INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract) VALUES
             ('pkg/caller.py::caller', 'func', 'caller', 'pkg.caller', 'pkg/caller.py', 1, 2, 0, 10, 'def caller():', ''),
             ('pkg/one.py::duplicate', 'func', 'duplicate', 'pkg.one.duplicate', 'pkg/one.py', 1, 2, 0, 10, 'def duplicate():', ''),
             ('pkg/two.py::duplicate', 'func', 'duplicate', 'pkg.two.duplicate', 'pkg/two.py', 1, 2, 0, 10, 'def duplicate():', ''),
             ('pkg/one.py::foo', 'func', 'foo', 'pkg.one.foo', 'pkg/one.py', 3, 4, 0, 10, 'def foo():', ''),
             ('src/caller.ts::run', 'func', 'run', 'src.caller.run', 'src/caller.ts', 1, 2, 0, 10, 'function run():', ''),
             ('other/helper.ts::helper', 'func', 'helper', 'other.helper', 'other/helper.ts', 1, 2, 0, 10, 'function helper():', ''),
             ('srcx/caller.tsx::run', 'func', 'run', 'srcx.caller.run', 'srcx/caller.tsx', 1, 2, 0, 10, 'function run():', ''),
             ('src/local.ts::localOnly', 'func', 'localOnly', 'src.local.localOnly', 'src/local.ts', 1, 2, 0, 10, 'function localOnly():', ''),
             ('other/Widget.tsx::Widget', 'class', 'Widget', 'other.Widget', 'other/Widget.tsx', 1, 2, 0, 10, 'class Widget {}', '');
             INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line, enclosing_class) VALUES
             ('pkg/caller.py::caller', 'duplicate', 'calls', 'pkg/caller.py', 1, NULL),
             ('pkg/caller.py::caller', 'obj.foo', 'calls', 'pkg/caller.py', 2, NULL),
             ('pkg/caller.py::caller', 'self.assertEqual', 'calls', 'pkg/caller.py', 3, NULL),
             ('pkg/caller.py::caller', 'self.assertCustom', 'calls', 'pkg/caller.py', 4, NULL),
             ('src/caller.ts::run', 'helper', 'calls', 'src/caller.ts', 1, NULL),
             ('srcx/caller.tsx::run', 'helper', 'calls', 'srcx/caller.tsx', 1, NULL),
             ('src/caller.ts::run', 'localOnly', 'calls', 'src/caller.ts', 2, NULL),
             ('srcx/caller.tsx::run', '__verigraph_jsx_component__::Widget', 'calls', 'srcx/caller.tsx', 3, NULL);",
        )
        .unwrap();

        let stats = resolve_edges(&conn).unwrap();
        assert_eq!(stats.resolved_calls, 3);
        assert_eq!(stats.dropped_external_or_ambiguous, 4);
        assert_eq!(stats.dropped_ambiguous, 1);
        assert_eq!(stats.dropped_unknown_receiver, 2);
        assert_eq!(stats.external_skipped, 1);
        let global_confidence: f64 = conn
            .query_row(
                "SELECT confidence FROM edges WHERE src_id = 'src/caller.ts::run' AND dst_id = 'other/helper.ts::helper'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(global_confidence, kinds::CONF_GLOBAL);
        let jsx_ref_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE raw_symbol = '__verigraph_jsx_component__::Widget'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            jsx_ref_count, 1,
            "a JSX component must not use global fallback"
        );
    }

    #[test]
    fn resolves_named_typescript_reexport_from_non_barrel_file() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at) VALUES
             ('src/components/CommandPalette/CommandPalette.tsx', 'h1', 'typescript', 100, 0),
             ('src/components/Actions.tsx', 'h2', 'typescript', 100, 0),
             ('src/components/shapeActionPredicates.ts', 'h3', 'typescript', 100, 0);
             INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract) VALUES
             ('src/components/CommandPalette/CommandPalette.tsx::CommandPaletteInner', 'func', 'CommandPaletteInner', 'CommandPaletteInner', 'src/components/CommandPalette/CommandPalette.tsx', 1, 2, 0, 10, 'function CommandPaletteInner() {}', ''),
             ('src/components/shapeActionPredicates.ts::canChangeStrokeColor', 'func', 'canChangeStrokeColor', 'canChangeStrokeColor', 'src/components/shapeActionPredicates.ts', 1, 2, 0, 10, 'function canChangeStrokeColor() {}', '');
             INSERT INTO imports (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line) VALUES
             ('src/components/CommandPalette/CommandPalette.tsx', '../Actions', 'canChangeStrokeColor', NULL, 0, 0, 1),
             ('src/components/Actions.tsx', './shapeActionPredicates', 'canChangeStrokeColor', NULL, 0, 1, 1);",
        )
        .unwrap();

        let index = ModuleIndex::load(&conn, None).unwrap();
        let call_nodes = CallNodeIndex::load(&conn).unwrap();
        let result = resolve_call(
            &conn,
            &index,
            &call_nodes,
            "canChangeStrokeColor",
            "src/components/CommandPalette/CommandPalette.tsx",
            None,
            false,
        )
        .unwrap();

        assert!(matches!(
            result,
            CallResolution::Resolved(id, confidence)
                if id == "src/components/shapeActionPredicates.ts::canChangeStrokeColor"
                    && confidence == kinds::CONF_EXACT
        ));
    }
}
