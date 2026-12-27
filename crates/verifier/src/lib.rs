use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::fs;
use std::path::Path;
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, Serialize)]
pub struct SyntaxIssue {
    pub line: usize,
    pub column: usize,
    pub kind: String, // "ERROR" or "MISSING"
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrokenCaller {
    pub caller_id: String,
    pub caller_file: String,
    pub call_line: i64,
    pub missing_symbol: String,
}

/// A symbol whose signature changed (parameter list differs from what's indexed).
#[derive(Debug, Clone, Serialize)]
pub struct SignatureChange {
    pub symbol: String,
    pub old_sig: String,
    pub new_sig: String,
    pub callers_at_risk: Vec<BrokenCaller>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationReport {
    pub file_path: String,
    pub passed: bool,
    pub syntax_errors: Vec<SyntaxIssue>,
    pub removed_symbols: Vec<String>,
    pub broken_callers: Vec<BrokenCaller>,
    pub signature_changes: Vec<SignatureChange>,
}

/// Fast local post-edit verification gate for a Python file.
/// 1. Parses with tree-sitter-python and collects syntax errors.
/// 2. Detects removed symbols and finds their broken callers.
/// 3. Detects signature changes (renamed/added/removed params) and flags callers at risk.
pub fn verify_python_file(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
) -> Result<VerificationReport> {
    let full_path = repo_root.join(rel_path);
    let source = fs::read_to_string(&full_path)?;

    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_python::LANGUAGE.into())?;
    let tree = parser
        .parse(&source, None)
        .ok_or_else(|| anyhow::anyhow!("tree-sitter failed to parse {}", rel_path))?;

    // 1. Collect syntax errors
    let mut syntax_errors = Vec::new();
    collect_syntax_errors(tree.root_node(), source.as_bytes(), &mut syntax_errors);

    // 2. Collect current definitions: name → signature string
    let mut current_defs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    collect_definitions(tree.root_node(), source.as_bytes(), None, &mut current_defs);

    // 3. Load indexed nodes for this file
    let mut stmt = conn.prepare(
        "SELECT id, qualified_name, kb_l0_sig FROM nodes
         WHERE file_path = ?1 AND kind IN ('func', 'class')",
    )?;
    let indexed: Vec<(String, String, String)> = stmt
        .query_map(params![rel_path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut removed_symbols = Vec::new();
    let mut broken_callers = Vec::new();
    let mut signature_changes = Vec::new();

    for (node_id, qname, old_sig) in indexed {
        let short_name = qname.rsplit('.').next().unwrap_or(&qname).to_string();
        let class_and_method: String = {
            let parts: Vec<&str> = qname.rsplitn(3, '.').take(2).collect();
            parts.into_iter().rev().collect::<Vec<_>>().join(".")
        };

        // Find if the symbol still exists under any of its name variants
        let new_sig = current_defs.get(&qname)
            .or_else(|| current_defs.get(&class_and_method))
            .or_else(|| current_defs.get(&short_name))
            .cloned();

        match new_sig {
            None => {
                // Symbol was removed — find broken callers
                removed_symbols.push(qname.clone());
                let mut caller_stmt = conn.prepare(
                    "SELECT e.src_id, n.file_path, e.call_line
                     FROM edges e JOIN nodes n ON n.id = e.src_id
                     WHERE e.dst_id = ?1 AND e.kind = 'calls'
                       AND e.confidence >= 0.80",
                )?;
                let callers = caller_stmt.query_map(params![node_id], |r| {
                    Ok(BrokenCaller {
                        caller_id: r.get(0)?,
                        caller_file: r.get(1)?,
                        call_line: r.get(2)?,
                        missing_symbol: qname.clone(),
                    })
                })?;
                for c in callers {
                    broken_callers.push(c?);
                }
            }
            Some(sig) if sig != old_sig && !old_sig.is_empty() => {
                // Symbol still exists but signature changed — flag callers at risk
                let mut caller_stmt = conn.prepare(
                    "SELECT e.src_id, n.file_path, e.call_line
                     FROM edges e JOIN nodes n ON n.id = e.src_id
                     WHERE e.dst_id = ?1 AND e.kind = 'calls'
                       AND e.confidence >= 0.80",
                )?;
                let callers_at_risk: Vec<BrokenCaller> = caller_stmt
                    .query_map(params![node_id], |r| {
                        Ok(BrokenCaller {
                            caller_id: r.get(0)?,
                            caller_file: r.get(1)?,
                            call_line: r.get(2)?,
                            missing_symbol: qname.clone(),
                        })
                    })?
                    .filter_map(|r| r.ok())
                    .collect();

                if !callers_at_risk.is_empty() {
                    signature_changes.push(SignatureChange {
                        symbol: qname.clone(),
                        old_sig,
                        new_sig: sig,
                        callers_at_risk,
                    });
                }
            }
            _ => {}
        }
    }

    let passed = verification_passed(
        &syntax_errors,
        &removed_symbols,
        &broken_callers,
        &signature_changes,
    );

    Ok(VerificationReport {
        file_path: rel_path.to_string(),
        passed,
        syntax_errors,
        removed_symbols,
        broken_callers,
        signature_changes,
    })
}

fn collect_syntax_errors(node: Node<'_>, src: &[u8], out: &mut Vec<SyntaxIssue>) {
    if node.is_error() || node.is_missing() {
        let pos = node.start_position();
        let snippet = node.utf8_text(src).unwrap_or("").lines().next()
            .unwrap_or("").trim().to_string();
        out.push(SyntaxIssue {
            line: pos.row + 1,
            column: pos.column + 1,
            kind: if node.is_missing() { "MISSING" } else { "ERROR" }.to_string(),
            snippet,
        });
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_syntax_errors(child, src, out);
    }
}

/// Collect definitions: map from name variant → first-line signature.
fn collect_definitions(
    node: Node<'_>,
    src: &[u8],
    enclosing_class: Option<&str>,
    out: &mut std::collections::HashMap<String, String>,
) {
    match node.kind() {
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name")
                && let Ok(class_name) = name_node.utf8_text(src) {
                    let sig = first_line(node, src);
                    out.insert(class_name.to_string(), sig);
                    if let Some(body) = node.child_by_field_name("body") {
                        let mut cursor = body.walk();
                        for child in body.children(&mut cursor) {
                            collect_definitions(child, src, Some(class_name), out);
                        }
                    }
                    return;
                }
        }
        "function_definition" | "async_function_definition" => {
            if let Some(name_node) = node.child_by_field_name("name")
                && let Ok(fn_name) = name_node.utf8_text(src) {
                    let sig = first_line(node, src);
                    if let Some(cls) = enclosing_class {
                        out.insert(format!("{}.{}", cls, fn_name), sig);
                    } else {
                        out.insert(fn_name.to_string(), sig);
                    }
                }
        }
        "decorated_definition" => {
            if let Some(def) = node.child_by_field_name("definition") {
                collect_definitions(def, src, enclosing_class, out);
                return;
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_definitions(child, src, enclosing_class, out);
    }
}

fn first_line(node: Node<'_>, src: &[u8]) -> String {
    node.utf8_text(src).unwrap_or("").lines().next()
        .unwrap_or("").trim().to_string()
}

fn verification_passed(
    syntax_errors: &[SyntaxIssue],
    removed_symbols: &[String],
    broken_callers: &[BrokenCaller],
    signature_changes: &[SignatureChange],
) -> bool {
    syntax_errors.is_empty()
        && removed_symbols.is_empty()
        && broken_callers.is_empty()
        && signature_changes.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_symbol_without_known_caller_fails_verification() {
        assert!(!verification_passed(&[], &["module.old_fn".to_string()], &[], &[]));
    }
}
