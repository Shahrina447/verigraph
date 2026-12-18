use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;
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

#[derive(Debug, Clone, Serialize)]
pub struct VerificationReport {
    pub file_path: String,
    pub passed: bool,
    pub syntax_errors: Vec<SyntaxIssue>,
    pub removed_symbols: Vec<String>,
    pub broken_callers: Vec<BrokenCaller>,
}

/// Fast local post-edit verification gate for a Python file.
/// 1. Parses the edited file with tree-sitter-python and collects syntax errors.
/// 2. Compares top-level/class definitions against the indexed `nodes` table.
/// 3. Reports any callers in `edges` that still reference a removed symbol.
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

    // 1. Collect syntax errors / missing tokens
    let mut syntax_errors = Vec::new();
    collect_syntax_errors(tree.root_node(), source.as_bytes(), &mut syntax_errors);

    // 2. Collect currently defined qualified names (Class, Class.method, function)
    let mut current_defs = HashSet::new();
    collect_definitions(tree.root_node(), source.as_bytes(), None, &mut current_defs);

    // 3. Compare with indexed nodes in SQLite for this file
    let mut stmt = conn.prepare(
        "SELECT id, qualified_name FROM nodes WHERE file_path = ?1 AND kind IN ('function', 'method', 'class')",
    )?;
    let indexed: Vec<(String, String)> = stmt
        .query_map(params![rel_path], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut removed_symbols = Vec::new();
    let mut broken_callers = Vec::new();

    for (node_id, qname) in indexed {
        // Match against either full qualified name or trailing local symbol name
        let short_name = qname.rsplit('.').next().unwrap_or(&qname);
        let class_and_method = qname
            .rsplitn(3, '.')
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(".");

        if !current_defs.contains(&qname)
            && !current_defs.contains(&class_and_method)
            && !current_defs.contains(short_name)
        {
            removed_symbols.push(qname.clone());

            let mut caller_stmt = conn.prepare(
                "SELECT e.src_id, n.file_path, e.call_line
                 FROM edges e
                 JOIN nodes n ON n.id = e.src_id
                 WHERE e.dst_id = ?1 AND e.kind = 'calls'",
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
    }

    let passed = syntax_errors.is_empty() && broken_callers.is_empty();

    Ok(VerificationReport {
        file_path: rel_path.to_string(),
        passed,
        syntax_errors,
        removed_symbols,
        broken_callers,
    })
}

fn collect_syntax_errors(node: Node<'_>, src: &[u8], out: &mut Vec<SyntaxIssue>) {
    if node.is_error() || node.is_missing() {
        let pos = node.start_position();
        let snippet = node
            .utf8_text(src)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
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

fn collect_definitions(
    node: Node<'_>,
    src: &[u8],
    enclosing_class: Option<&str>,
    out: &mut HashSet<String>,
) {
    match node.kind() {
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Ok(class_name) = name_node.utf8_text(src) {
                    out.insert(class_name.to_string());
                    if let Some(body) = node.child_by_field_name("body") {
                        let mut cursor = body.walk();
                        for child in body.children(&mut cursor) {
                            collect_definitions(child, src, Some(class_name), out);
                        }
                    }
                    return;
                }
            }
        }
        "function_definition" | "async_function_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Ok(fn_name) = name_node.utf8_text(src) {
                    if let Some(cls) = enclosing_class {
                        out.insert(format!("{}.{}", cls, fn_name));
                    } else {
                        out.insert(fn_name.to_string());
                    }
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