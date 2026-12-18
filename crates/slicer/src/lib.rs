pub mod budget;
pub mod schema;

use anyhow::Result;
use budget::{estimate_tokens, ContextSlice, SlicedNode, ZoomLevel};
use rusqlite::{params, Connection, OptionalExtension};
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
) -> Result<ContextSlice> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize, String)> = VecDeque::new();
    let mut candidates: Vec<(RawNode, usize, String)> = Vec::new();

    visited.insert(target_id.to_string());
    queue.push_back((target_id.to_string(), 0, "target".to_string()));

    // BFS over verified graph edges (both outgoing and incoming)
    while let Some((node_id, hop, direction)) = queue.pop_front() {
        let Some(raw) = fetch_node(conn, &node_id)? else {
            continue;
        };
        candidates.push((raw, hop, direction));

        if hop >= max_hops {
            continue;
        }

        // Outgoing: callees / parents / imports
        let mut out_stmt = conn.prepare(
            "SELECT dst_id, kind FROM edges WHERE src_id = ?1",
        )?;
        let out_edges: Vec<(String, String)> = out_stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (dst, kind) in out_edges {
            if visited.insert(dst.clone()) {
                let dir = match kind.as_str() {
                    "calls" => "callee",
                    "inherits" => "parent",
                    _ => "import",
                };
                queue.push_back((dst, hop + 1, dir.to_string()));
            }
        }

        // Incoming: callers / subclasses
        let mut in_stmt = conn.prepare(
            "SELECT src_id, kind FROM edges WHERE dst_id = ?1 AND kind IN ('calls', 'inherits')",
        )?;
        let in_edges: Vec<(String, String)> = in_stmt
            .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (src, kind) in in_edges {
            if visited.insert(src.clone()) {
                let dir = if kind == "inherits" { "subclass" } else { "caller" };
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

    for (raw, hop, direction) in candidates {
        let remaining = budget_tokens.saturating_sub(used_tokens);

        // Choose zoom level based on hop distance & remaining budget
        let (zoom, content) = if hop == 0 {
            if let Some(src) = read_byte_slice(repo_root, &raw.file_path, raw.start_byte, raw.end_byte) {
                if estimate_tokens(&src) <= remaining {
                    (ZoomLevel::L2, src)
                } else {
                    (ZoomLevel::L1, format_l1(&raw))
                }
            } else {
                (ZoomLevel::L1, format_l1(&raw))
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
        if hop > 0 && used_tokens + tokens > budget_tokens {
            dropped_neighbors += 1;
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

    Ok(ContextSlice {
        target_id: target_id.to_string(),
        budget_tokens,
        used_tokens,
        dropped_neighbors,
        nodes,
    })
}

fn fetch_node(conn: &Connection, node_id: &str) -> Result<Option<RawNode>> {
    Ok(conn
        .query_row(
            "SELECT id, kind, qualified_name, file_path, start_line, end_line,
                    start_byte, end_byte, kb_l0_sig, kb_l1_contract,
                    COALESCE(inbound_count, 0)
             FROM nodes WHERE id = ?1",
            params![node_id],
            |r| {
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
            },
        )
        .optional()?)
}

fn read_byte_slice(repo_root: &Path, rel_path: &str, start: usize, end: usize) -> Option<String> {
    let bytes = fs::read(repo_root.join(rel_path)).ok()?;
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