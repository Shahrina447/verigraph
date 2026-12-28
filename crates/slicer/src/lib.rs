pub mod budget;
pub mod schema;

use anyhow::Result;
use budget::{ContextSlice, SlicedNode, ZoomLevel, estimate_tokens};
use lang::kinds;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::Path;

struct RawNode {
    id: String,
    kind: String,
    qualified_name: String,
    file_path: String,
    start_line: i64,
    end_line: i64,
    start_byte: usize,
    end_byte: usize,
    sig: String,
    contract: String,
    inbound_count: i64,
}

/// Build a token-budgeted subgraph slice centered on `target_id`.
/// - Target node gets L2 (full source body from disk via byte offsets) if it fits.
/// - 1-hop neighbors get L1 (sig + docstring) if budget allows, else L0 (sig).
/// - 2+-hop neighbors get L0 (sig) until the token budget is filled.
pub fn slice_context(
    conn: &Connection,
    repo_root: &Path,
    target_id: &str,
    budget_tokens: usize,
    max_hops: usize,
    include_configs: bool,
) -> Result<ContextSlice> {
    let target_ids = [target_id.to_string()];
    slice_multi(
        conn,
        repo_root,
        &target_ids,
        budget_tokens,
        max_hops,
        include_configs,
    )
}

pub type SliceBundle = ContextSlice;

/// Build one deduplicated, shared-budget context bundle from multiple target nodes.
/// Set `include_configs = true` to pull config/doc nodes into the slice.
pub fn slice_multi(
    conn: &Connection,
    repo_root: &Path,
    target_ids: &[String],
    budget_tokens: usize,
    max_hops: usize,
    include_configs: bool,
) -> Result<SliceBundle> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize, String)> = VecDeque::new();
    let mut candidates: Vec<(RawNode, usize, String)> = Vec::new();

    for target_id in target_ids {
        if visited.insert(target_id.clone()) {
            queue.push_back((target_id.clone(), 0, "target".to_string()));
        }
    }

    // Hoist the two BFS edge statements out of the per-node loop: they are
    // chosen once per call and re-bound per node, never re-planned.
    let semantic_kinds = format!("'{}', '{}'", kinds::EDGE_CALLS, kinds::EDGE_INHERITS);
    let out_sql = if include_configs {
        "SELECT dst_id, kind FROM edges WHERE src_id = ?1".to_string()
    } else {
        "SELECT dst_id, kind FROM edges WHERE src_id = ?1 AND is_semantic = 1".to_string()
    };
    let in_sql = if include_configs {
        format!("SELECT src_id, kind FROM edges WHERE dst_id = ?1 AND kind IN ({semantic_kinds})")
    } else {
        format!(
            "SELECT src_id, kind FROM edges WHERE dst_id = ?1 AND kind IN ({semantic_kinds}) AND is_semantic = 1"
        )
    };
    let mut out_stmt = conn.prepare_cached(&out_sql)?;
    let mut in_stmt = conn.prepare_cached(&in_sql)?;

    // BFS over verified graph edges (both outgoing and incoming)
    while let Some((node_id, hop, direction)) = queue.pop_front() {
        let Some(raw) = fetch_node(conn, &node_id)? else {
            continue;
        };
        candidates.push((raw, hop, direction));

        if hop >= max_hops {
            continue;
        }

        // Outgoing: callees / parents / imports — semantic edges only by default
        let out_edges: Vec<(String, String)> = out_stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (dst, kind) in out_edges {
            if visited.insert(dst.clone()) {
                let dir = match kind.as_str() {
                    k if k == kinds::EDGE_CALLS => "callee",
                    k if k == kinds::EDGE_INHERITS => "parent",
                    _ => "import",
                };
                queue.push_back((dst, hop + 1, dir.to_string()));
            }
        }

        // Incoming: callers / subclasses — semantic edges only by default
        let in_edges: Vec<(String, String)> = in_stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (src, kind) in in_edges {
            if visited.insert(src.clone()) {
                let dir = if kind == kinds::EDGE_INHERITS {
                    "subclass"
                } else {
                    "caller"
                };
                queue.push_back((src, hop + 1, dir.to_string()));
            }
        }
    }

    // Rank: target first, then smallest hop, then calls/inherits before imports,
    // then highest inbound_count (core hubs last tiebreak)
    candidates.sort_by(|a, b| {
        let edge_priority = |dir: &str| match dir {
            "target" => 0,
            "caller" | "callee" => 1,
            "parent" | "subclass" => 2,
            _ => 3, // imports last
        };
        a.1.cmp(&b.1)
            .then_with(|| edge_priority(&a.2).cmp(&edge_priority(&b.2)))
            .then_with(|| b.0.inbound_count.cmp(&a.0.inbound_count))
            .then_with(|| a.0.qualified_name.cmp(&b.0.qualified_name))
    });

    let mut used_tokens = 0usize;
    let mut dropped_neighbors = 0usize;
    let mut nodes: Vec<SlicedNode> = Vec::new();

    // When configs are requested, reserve their sub-budget upfront so the
    // semantic neighbor packing never consumes tokens the config block needs.
    // This guarantees total used_tokens <= budget_tokens regardless of what
    // the config section appends.
    let config_budget = if include_configs {
        lang::tuning::CONFIG_SUB_BUDGET_TOKENS.min(budget_tokens)
    } else {
        0
    };
    let semantic_budget = budget_tokens.saturating_sub(config_budget);

    for (raw, hop, direction) in candidates {
        let packing_budget = if hop == 0 {
            budget_tokens
        } else {
            semantic_budget
        };
        let remaining = packing_budget.saturating_sub(used_tokens);

        // Choose zoom level based on hop distance & remaining budget
        let (zoom, content) = if hop == 0 {
            if let Some(src) =
                read_byte_slice(repo_root, &raw.file_path, raw.start_byte, raw.end_byte)
            {
                if estimate_tokens(&src) <= remaining {
                    (ZoomLevel::L2, src)
                } else {
                    let l1 = format_l1(&raw);
                    if estimate_tokens(&l1) <= remaining {
                        (ZoomLevel::L1, l1)
                    } else {
                        (ZoomLevel::L0, raw.sig.clone())
                    }
                }
            } else {
                let l1 = format_l1(&raw);
                if estimate_tokens(&l1) <= remaining {
                    (ZoomLevel::L1, l1)
                } else {
                    (ZoomLevel::L0, raw.sig.clone())
                }
            }
        } else if hop == 1 {
            let l1 = format_l1(&raw);
            if estimate_tokens(&l1) <= remaining {
                (ZoomLevel::L1, l1)
            } else {
                (ZoomLevel::L0, raw.sig.clone())
            }
        } else {
            (ZoomLevel::L0, raw.sig.clone())
        };

        let tokens = estimate_tokens(&content);
        if used_tokens + tokens > packing_budget {
            if hop > 0 {
                dropped_neighbors += 1;
            }
            continue;
        }

        used_tokens += tokens;
        nodes.push(SlicedNode {
            id: raw.id,
            kind: raw.kind,
            qualified_name: raw.qualified_name,
            file_path: raw.file_path,
            start_line: raw.start_line,
            end_line: raw.end_line,
            hop,
            direction,
            zoom,
            tokens,
            content,
        });
    }

    let primary_target = target_ids.first().cloned().unwrap_or_default();

    // include_configs sub-budget: append up to 5 asset_refs (max 200 tokens)
    // belonging to the target nodes' own files, so config context never
    // crowds out the core call graph and never leaks unrelated repo config.
    if include_configs {
        const CONFIG_MAX_REFS: usize = 5;

        // Source files of all target nodes (deduplicated).
        let target_files: Vec<String> = {
            let mut stmt =
                conn.prepare_cached("SELECT DISTINCT file_path FROM nodes WHERE id = ?1")?;
            let mut files: Vec<String> = Vec::new();
            for tid in target_ids {
                if let Ok(file_path) = stmt.query_row(params![tid], |r| r.get::<_, String>(0))
                    && !files.contains(&file_path)
                {
                    files.push(file_path);
                }
            }
            files
        };

        if !target_files.is_empty() {
            let placeholders = vec!["?"; target_files.len()].join(", ");
            let sql = format!(
                "SELECT src_file, ref_kind, ref_key, coalesce(detail, dst_file) AS payload FROM asset_refs
                 WHERE src_file IN ({placeholders})
                 ORDER BY ref_kind, ref_key
                 LIMIT 50"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let refs: Vec<(String, String, String, Option<String>)> = stmt
                .query_map(params_from_iter(target_files.iter().cloned()), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .filter_map(|r| r.ok())
                .collect();

            let mut config_tokens = 0usize;
            let mut config_count = 0usize;
            for (src_file, ref_kind, ref_key, dst_file) in refs {
                if config_count >= CONFIG_MAX_REFS {
                    break;
                }
                let content = match dst_file.as_deref() {
                    Some(dst) => format!("[{ref_kind}] {ref_key} → {dst}  ({src_file})"),
                    None => format!("[{ref_kind}] {ref_key}  ({src_file})"),
                };
                let t = estimate_tokens(&content);
                let remaining_budget = budget_tokens.saturating_sub(used_tokens);
                let remaining_config_budget = config_budget.saturating_sub(config_tokens);
                let remaining = remaining_budget.min(remaining_config_budget);
                if t > remaining {
                    continue;
                }
                config_tokens += t;
                config_count += 1;
                nodes.push(SlicedNode {
                    id: format!("asset_ref::{src_file}::{ref_kind}::{ref_key}"),
                    kind: kinds::NODE_CONFIG.to_string(),
                    qualified_name: ref_key.clone(),
                    file_path: src_file,
                    start_line: 0,
                    end_line: 0,
                    hop: max_hops + 1,
                    direction: "config".to_string(),
                    zoom: ZoomLevel::L0,
                    tokens: t,
                    content,
                });
            }
            used_tokens += config_tokens;
        }
    }

    Ok(ContextSlice {
        target_id: primary_target,
        target_ids: target_ids.to_vec(),
        budget_tokens,
        used_tokens,
        dropped_neighbors,
        nodes,
    })
}

fn fetch_node(conn: &Connection, node_id: &str) -> Result<Option<RawNode>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, kind, qualified_name, file_path, start_line, end_line,
                    start_byte, end_byte, kb_l0_sig, kb_l1_contract,
                    COALESCE(inbound_count, 0)
             FROM nodes WHERE id = ?1",
        )?
        .query_row(params![node_id], |r| {
            Ok(RawNode {
                id: r.get(0)?,
                kind: r.get(1)?,
                qualified_name: r.get(2)?,
                file_path: r.get(3)?,
                start_line: r.get(4)?,
                end_line: r.get(5)?,
                start_byte: r.get::<_, i64>(6)?.max(0) as usize,
                end_byte: r.get::<_, i64>(7)?.max(0) as usize,
                sig: r.get(8)?,
                contract: r.get(9)?,
                inbound_count: r.get(10)?,
            })
        })
        .optional()?)
}

fn read_byte_slice(repo_root: &Path, rel_path: &str, start: usize, end: usize) -> Option<String> {
    use std::path::{Component, Path};

    let rel = Path::new(rel_path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let canonical_root = repo_root.canonicalize().ok()?;
    let full_path = canonical_root.join(rel);
    let canonical_full_path = full_path.canonicalize().ok()?;
    canonical_full_path.strip_prefix(&canonical_root).ok()?;
    let bytes = fs::read(canonical_full_path).ok()?;
    let end = end.min(bytes.len());
    if start >= end {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[start..end]).to_string())
}

fn format_l1(n: &RawNode) -> String {
    if n.contract.is_empty() {
        n.sig.clone()
    } else {
        format!("{}\n    \"\"\"{}\"\"\"", n.sig, n.contract)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn multi_target_slice_deduplicates_shared_neighbor() {
        let conn = Connection::open_in_memory().unwrap();
        schema::init_db(&conn).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('mod.py', 'hash', 'python', 0, ?1)",
            params![now],
        )
        .unwrap();

        for (id, name) in [
            ("mod.py::first", "first"),
            ("mod.py::second", "second"),
            ("mod.py::shared", "shared"),
        ] {
            conn.execute(
                "INSERT INTO nodes (
                    id, kind, name, qualified_name, file_path,
                    start_line, end_line, start_byte, end_byte,
                    kb_l0_sig, kb_l1_contract
                 ) VALUES (?1, 'func', ?2, ?2, 'mod.py', 1, 2, 0, 0, 'def', '')",
                params![id, name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO edges (
                src_id, dst_id, kind, call_line, call_expr, confidence, source_tier
             ) VALUES ('mod.py::first', 'mod.py::shared', 'calls', 1, 'shared()', 1.0, 'ast_scope')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edges (
                src_id, dst_id, kind, call_line, call_expr, confidence, source_tier
             ) VALUES ('mod.py::second', 'mod.py::shared', 'calls', 1, 'shared()', 1.0, 'ast_scope')",
            [],
        )
        .unwrap();

        let bundle = slice_multi(
            &conn,
            Path::new("."),
            &["mod.py::first".to_string(), "mod.py::second".to_string()],
            1000,
            2,
            false,
        )
        .unwrap();

        assert_eq!(bundle.target_ids.len(), 2);
        assert_eq!(
            bundle
                .nodes
                .iter()
                .filter(|node| node.id == "mod.py::shared")
                .count(),
            1
        );
        assert!(bundle.nodes.iter().any(|node| node.id == "mod.py::first"));
        assert!(bundle.nodes.iter().any(|node| node.id == "mod.py::second"));
    }

    #[test]
    fn target_and_neighbors_never_exceed_small_budget() {
        let conn = Connection::open_in_memory().unwrap();
        schema::init_db(&conn).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('mod.py', 'hash', 'python', 0, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (
                id, kind, name, qualified_name, file_path,
                start_line, end_line, start_byte, end_byte,
                kb_l0_sig, kb_l1_contract
             ) VALUES ('mod.py::target', 'func', 'target', 'target', 'mod.py',
                       1, 2, 0, 0, 'def target_with_a_long_signature():', '')",
            [],
        )
        .unwrap();

        let bundle = slice_context(&conn, Path::new("."), "mod.py::target", 5, 1, false).unwrap();

        assert!(bundle.used_tokens <= bundle.budget_tokens);
        assert!(
            bundle
                .nodes
                .iter()
                .all(|node| node.tokens <= bundle.budget_tokens)
        );
    }

    #[test]
    fn config_refs_are_capped_for_budgets_below_reserve_and_do_not_leak_roots() {
        let conn = Connection::open_in_memory().unwrap();
        schema::init_db(&conn).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('src/mod.py', 'hash', 'python', 0, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files (file_path, content_hash, language, size_bytes, last_indexed_at)
             VALUES ('package.json', 'hash', 'json', 0, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (
                id, kind, name, qualified_name, file_path,
                start_line, end_line, start_byte, end_byte,
                kb_l0_sig, kb_l1_contract
             ) VALUES ('src/mod.py::target', 'func', 'target', 'target', 'src/mod.py',
                       1, 2, 0, 0, 'def target():', '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO asset_refs (src_file, ref_kind, ref_key, dst_file)
             VALUES ('src/mod.py', 'import', 'requests', 'requests')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO asset_refs (src_file, ref_kind, ref_key, dst_file)
             VALUES ('package.json', 'manifest', 'name', 'verigraph')",
            [],
        )
        .unwrap();

        let bundle =
            slice_context(&conn, Path::new("."), "src/mod.py::target", 100, 1, true).unwrap();

        assert!(bundle.used_tokens <= 100);
        assert!(
            bundle
                .nodes
                .iter()
                .all(|node| node.file_path != "package.json")
        );
        assert!(bundle.nodes.iter().all(|node| node.tokens <= 100));
    }
}
