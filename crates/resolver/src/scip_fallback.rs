use anyhow::{Context, Result};
use graphdb::rows as db_rows;
use lang::kinds;
use protobuf::Message;
use rusqlite::{Connection, params};
use scip::types::{Index, SymbolRole};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Default)]
pub struct ScipResolveStats {
    pub scip_definitions: usize,
    pub scip_resolved_calls: usize,
    pub scip_resolved_imports: usize,
    pub scip_resolved_inherits: usize,
}

#[derive(Clone, Debug)]
struct ScipRefOcc {
    col: i64,
    symbol: String,
    dst_node_id: String,
}

/// Pass 2 (optional): Enrich unresolved_refs and unresolved imports using a `.scip` index.
/// Inserts `calls`, `inherits`, and `symbol_import` edges tagged with `source_tier = 'scip'`
/// and `confidence = 1.0`.
pub fn resolve_with_scip(conn: &Connection, scip_path: &Path) -> Result<ScipResolveStats> {
    let bytes = fs::read(scip_path)
        .with_context(|| format!("failed to read SCIP index at {}", scip_path.display()))?;
    let index = Index::parse_from_bytes(&bytes)
        .with_context(|| format!("failed to parse SCIP protobuf at {}", scip_path.display()))?;

    let mut stats = ScipResolveStats::default();

    let mut exact_files = HashSet::new();
    let mut suffix_files = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT file_path FROM files ORDER BY length(file_path), file_path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let file_path = row?;
            exact_files.insert(file_path.clone());

            let mut suffix = file_path.as_str();
            while let Some(pos) = suffix.find('/') {
                suffix = &suffix[pos + 1..];
                suffix_files
                    .entry(suffix.to_string())
                    .or_insert_with(|| file_path.clone());
            }
        }
    }

    let mut nodes_by_file: HashMap<String, Vec<(String, i64, i64)>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT file_path, id, start_line, end_line
             FROM nodes
             WHERE kind != 'file'
             ORDER BY file_path, (end_line - start_line), start_line DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (file_path, id, start_line, end_line) = row?;
            nodes_by_file
                .entry(file_path)
                .or_default()
                .push((id, start_line, end_line));
        }
    }

    // 1. Build symbol -> verigraph node_id map from SCIP definition occurrences.
    let mut symbol_to_node: HashMap<String, String> = HashMap::new();
    let def_bit = SymbolRole::Definition as i32;

    for doc in &index.documents {
        let raw_rel_path = doc
            .relative_path
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        let Some(rel_path) = resolve_db_file_path(&exact_files, &suffix_files, &raw_rel_path)
        else {
            continue;
        };
        for occ in &doc.occurrences {
            if (occ.symbol_roles & def_bit) == 0 || occ.range.len() < 2 || occ.symbol.is_empty() {
                continue;
            }
            // Skip file-local SCIP symbols; they cannot resolve cross-file.
            if occ.symbol.starts_with("local ") {
                continue;
            }
            let def_line = occ.range[0] as i64 + 1;
            if let Some(node_id) = find_innermost_in_mem(&nodes_by_file, rel_path, def_line) {
                symbol_to_node.entry(occ.symbol.clone()).or_insert(node_id);
                stats.scip_definitions += 1;
            }
        }
    }

    if symbol_to_node.is_empty() {
        return Ok(stats);
    }

    // 2. Build a (file_path, start_line_1based) -> Vec<ScipRefOcc> index.
    let mut line_occs: HashMap<(String, i64), Vec<ScipRefOcc>> = HashMap::new();

    for doc in &index.documents {
        let raw_rel_path = doc
            .relative_path
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        let Some(rel_path) = resolve_db_file_path(&exact_files, &suffix_files, &raw_rel_path)
        else {
            continue;
        };
        for occ in &doc.occurrences {
            if (occ.symbol_roles & def_bit) != 0 || occ.range.len() < 2 {
                continue;
            }
            let Some(dst_node_id) = symbol_to_node.get(&occ.symbol) else {
                continue;
            };
            let line = occ.range[0] as i64 + 1;
            let col = occ.range[1] as i64;
            line_occs
                .entry((rel_path.to_string(), line))
                .or_default()
                .push(ScipRefOcc {
                    col,
                    symbol: occ.symbol.clone(),
                    dst_node_id: dst_node_id.clone(),
                });
        }
    }

    // 3. Collect edges already resolved in Pass 1 so we only fill genuine gaps.
    let existing_call_lines: HashSet<(String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT src_id, call_line FROM edges WHERE kind = 'calls' AND call_line IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect::<rusqlite::Result<HashSet<_>>>()?
    };

    // 4. Resolve remaining unresolved_refs via SCIP occurrences.
    let unresolved: Vec<(i64, String, String, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT rowid, src_id, raw_symbol, kind, file_path, line
             FROM unresolved_refs WHERE resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let tx = conn.unchecked_transaction()?;

    for (ref_id, src_id, raw_symbol, kind, file_path, line) in unresolved {
        if kind == kinds::REF_CALLS && existing_call_lines.contains(&(src_id.clone(), line)) {
            continue;
        }
        let Some(occs) = line_occs.get(&(file_path.clone(), line)) else {
            continue;
        };
        let Some(dst_id) = pick_matching_occ(occs, &src_id, &raw_symbol) else {
            continue;
        };

        db_rows::insert_edge(
            &tx,
            db_rows::EdgeInput {
                src_id: &src_id,
                dst_id: &dst_id,
                kind: kind.as_str(),
                call_line: Some(line),
                call_expr: Some(raw_symbol.as_str()),
                confidence: kinds::CONF_SCIP,
                source_tier: kinds::TIER_SCIP,
            },
        )?;
        tx.execute(
            "UPDATE unresolved_refs SET resolved_node_id = ?1 WHERE rowid = ?2",
            params![dst_id, ref_id],
        )?;
        if kind == kinds::REF_CALLS {
            stats.scip_resolved_calls += 1;
        } else if kind == kinds::REF_INHERITS {
            stats.scip_resolved_inherits += 1;
        }
    }

    // 5. Resolve remaining unresolved imports via SCIP occurrences.
    let unresolved_imports: Vec<(i64, String, Option<String>, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, file_path, symbol_name, line FROM imports WHERE resolved_node_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (import_id, file_path, symbol_name, line) in unresolved_imports {
        let Some(occs) = line_occs.get(&(file_path.clone(), line)) else {
            continue;
        };
        let needle = symbol_name.as_deref().unwrap_or("");
        let src_file_node = format!("file::{file_path}");
        let Some(dst_id) = pick_matching_occ(occs, &src_file_node, needle) else {
            continue;
        };

        db_rows::mark_import_resolved(&tx, import_id, &dst_id)?;
        db_rows::insert_edge(
            &tx,
            db_rows::EdgeInput {
                src_id: &src_file_node,
                dst_id: &dst_id,
                kind: kinds::EDGE_SYMBOL_IMPORT,
                call_line: Some(line),
                call_expr: symbol_name.as_deref(),
                confidence: kinds::CONF_SCIP,
                source_tier: kinds::TIER_SCIP,
            },
        )?;
        stats.scip_resolved_imports += 1;
    }

    slicer::schema::refresh_call_counts(&tx)?;
    tx.commit()?;

    Ok(stats)
}

fn resolve_db_file_path<'a>(
    exact_files: &'a HashSet<String>,
    suffix_files: &'a HashMap<String, String>,
    rel_path: &str,
) -> Option<&'a str> {
    exact_files
        .get(rel_path)
        .or_else(|| suffix_files.get(rel_path))
        .map(String::as_str)
}

fn find_innermost_in_mem(
    nodes_by_file: &HashMap<String, Vec<(String, i64, i64)>>,
    file_path: &str,
    line: i64,
) -> Option<String> {
    let nodes = nodes_by_file.get(file_path)?;
    nodes
        .iter()
        .filter(|(_, start, end)| *start <= line && *end >= line)
        .min_by_key(|(_, start, end)| (*end - *start, std::cmp::Reverse(*start)))
        .map(|(id, _, _)| id.clone())
}

fn pick_matching_occ(occs: &[ScipRefOcc], src_id: &str, raw_symbol: &str) -> Option<String> {
    let tail = raw_symbol
        .rsplit('.')
        .next()
        .unwrap_or(raw_symbol)
        .trim_end_matches("()");

    // Prefer an occurrence whose SCIP symbol contains the tail identifier and isn't a self-loop
    if !tail.is_empty()
        && let Some(m) = occs
            .iter()
            .filter(|o| o.dst_node_id != src_id && symbol_has_identifier(&o.symbol, tail))
            .min_by_key(|o| o.col)
    {
        return Some(m.dst_node_id.clone());
    }

    None
}

fn symbol_has_identifier(symbol: &str, identifier: &str) -> bool {
    if identifier.is_empty() {
        return false;
    }

    let descriptor = symbol.trim_end_matches(['.', '#']);
    let descriptor = descriptor.strip_suffix("()").unwrap_or(descriptor);
    descriptor.rsplit(['.', '#', '/', ':']).next() == Some(identifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scip::types::{Document, Index, Occurrence, SymbolRole};

    #[test]
    fn scip_fallback_resolves_dynamic_call() {
        let conn = Connection::open_in_memory().unwrap();
        slicer::schema::init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('django/a.py', 'h1', 'python', 50, 0),
                    ('django/b.py', 'h2', 'python', 50, 0)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line, end_line, start_byte, end_byte, kb_l0_sig, kb_l1_contract)
             VALUES
             ('django/a.py::caller', 'func', 'caller', 'a.caller', 'django/a.py', 1, 5, 0, 50, 'def caller():', ''),
             ('django/b.py::target_fn', 'func', 'target_fn', 'b.target_fn', 'django/b.py', 1, 3, 0, 50, 'def target_fn():', '')",
            [],
        )
        .unwrap();

        // Dynamic call that Pass 1 (ast_scope) cannot resolve
        conn.execute(
            "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             VALUES ('django/a.py::caller', 'dyn_obj.target_fn', 'calls', 'django/a.py', 3, NULL)",
            [],
        )
        .unwrap();

        let pass1 = crate::resolve_edges(&conn).unwrap();
        assert_eq!(pass1.resolved_calls, 0);

        // Build a minimal SCIP index resolving dyn_obj.target_fn -> b.py::target_fn
        let mut def_occ = Occurrence::new();
        def_occ.range = vec![0, 4, 13];
        def_occ.symbol = "scip-python python pkg 1.0 b/target_fn().".to_string();
        const SCIP_ROLE_WRITE_ACCESS: i32 = 4;
        def_occ.symbol_roles = SymbolRole::Definition as i32 | SCIP_ROLE_WRITE_ACCESS;

        let mut doc_b = Document::new();
        doc_b.relative_path = "./b.py".to_string();
        doc_b.occurrences = vec![def_occ];

        let mut ref_occ = Occurrence::new();
        ref_occ.range = vec![2, 12, 21]; // 0-based line 2 => 1-based line 3
        ref_occ.symbol = "scip-python python pkg 1.0 b/target_fn().".to_string();
        ref_occ.symbol_roles = 0;

        let mut doc_a = Document::new();
        doc_a.relative_path = "./a.py".to_string();
        doc_a.occurrences = vec![ref_occ];

        let mut index = Index::new();
        index.documents = vec![doc_b, doc_a];

        let tmp = std::env::temp_dir().join("verigraph_test_index.scip");
        fs::write(&tmp, index.write_to_bytes().unwrap()).unwrap();

        let pass2 = resolve_with_scip(&conn, &tmp).unwrap();
        fs::remove_file(&tmp).ok();

        assert_eq!(pass2.scip_resolved_calls, 1);

        let (tier, conf): (String, f64) = conn
            .query_row(
                "SELECT source_tier, confidence FROM edges
                 WHERE src_id = 'django/a.py::caller'
                   AND dst_id = 'django/b.py::target_fn' AND kind = 'calls'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tier, "scip");
        assert_eq!(conf, 1.0);
        let unresolved_calls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs
                 WHERE kind = 'calls' AND resolved_node_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unresolved_calls, 0);
    }

    #[test]
    fn pick_matching_occ_requires_exact_identifier_match() {
        let occurrence = ScipRefOcc {
            col: 4,
            symbol: "scip-python python pkg 1.0 django/AppConfig().".to_string(),
            dst_node_id: "django/apps/config.py::AppConfig".to_string(),
        };

        assert!(
            pick_matching_occ(std::slice::from_ref(&occurrence), "caller", "issubclass").is_none()
        );
        assert!(pick_matching_occ(std::slice::from_ref(&occurrence), "caller", "Config").is_none());

        let exact_occurrence = ScipRefOcc {
            symbol: "scip-python python pkg 1.0 django/apps/registry.py::AppRegistry.check_models_ready()."
                .to_string(),
            dst_node_id: "django/apps/registry.py::AppRegistry.check_models_ready".to_string(),
            ..occurrence
        };
        assert_eq!(
            pick_matching_occ(
                &[exact_occurrence],
                "caller",
                "self.apps.check_models_ready"
            ),
            Some("django/apps/registry.py::AppRegistry.check_models_ready".to_string())
        );

        assert!(!symbol_has_identifier(
            "scip-python python pkg 1.0 django/apps/get_model.py::Cache.get_model_from_cache().",
            "get_model"
        ));
        assert!(symbol_has_identifier(
            "scip-python python pkg 1.0 django/apps/config.py::AppConfig#",
            "AppConfig"
        ));
    }
}
