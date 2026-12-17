use anyhow::Result;
use rusqlite::{params, Connection};
use tree_sitter::{Node, Parser};

pub fn parse_python_file(
    conn: &Connection,
    file_path: &str,
    source: &[u8],
) -> Result<()> {
    let mut parser = Parser::new();
    let language = tree_sitter_python::LANGUAGE;
    parser.set_language(&language.into())?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(());
    };

    let root = tree.root_node();
    let file_node_id = format!("file::{file_path}");
    let total_lines = source.iter().filter(|&&b| b == b'\n').count() as i64 + 1;

    // Insert root file node
    conn.execute(
        "INSERT OR REPLACE INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, 'file', ?2, ?3, ?4, 1, ?5, 0, ?6, ?7, '')",
        params![
            file_node_id,
            file_path.rsplit('/').next().unwrap_or(file_path),
            file_path,
            file_path,
            total_lines,
            source.len() as i64,
            format!("module {file_path}"),
        ],
    )?;

    let mut scope_stack: Vec<String> = vec![file_node_id.clone()];
    let mut qname_stack: Vec<String> = vec![file_path.trim_end_matches(".py").replace('/', ".")];

    walk_node(
        conn,
        root,
        source,
        file_path,
        &mut scope_stack,
        &mut qname_stack,
    )?;

    Ok(())
}

fn walk_node(
    conn: &Connection,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
) -> Result<()> {
    let kind = node.kind();

    match kind {
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source, "class");
                let doc = extract_docstring(node, source);

                insert_node(conn, &id, "class", &name, &qname, file_path, start_line, end_line, node, &sig, &doc)?;

                scope_stack.push(id);
                qname_stack.push(name);
                for i in 0..node.child_count() {
                    if let Some(child) = node.child(i) {
                        walk_node(conn, child, source, file_path, scope_stack, qname_stack)?;
                    }
                }
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }
        "function_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let parent_qname = qname_stack.last().cloned().unwrap_or_default();
                let qname = format!("{parent_qname}.{name}");
                let parent_scope = scope_stack.last().cloned().unwrap_or_default();
                let id = if parent_scope.starts_with("file::") {
                    format!("{file_path}::{name}")
                } else {
                    format!("{parent_scope}.{name}")
                };
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source, "def");
                let doc = extract_docstring(node, source);

                insert_node(conn, &id, "func", &name, &qname, file_path, start_line, end_line, node, &sig, &doc)?;

                scope_stack.push(id);
                qname_stack.push(name);
                for i in 0..node.child_count() {
                    if let Some(child) = node.child(i) {
                        walk_node(conn, child, source, file_path, scope_stack, qname_stack)?;
                    }
                }
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }
        "import_statement" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let stripped = raw.trim_start_matches("import").trim();
            for part in stripped.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let (module_path, alias) = if let Some((m, a)) = part.split_once(" as ") {
                    (m.trim(), Some(a.trim()))
                } else {
                    (part, None)
                };
                conn.execute(
                    "INSERT INTO imports (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                     VALUES (?1, ?2, NULL, ?3, 0, 0, ?4)",
                    params![file_path, module_path, alias, line],
                )?;
            }
        }
        "import_from_statement" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let is_reexport = if file_path.ends_with("__init__.py") { 1 } else { 0 };
            if let Some((from_part, import_part)) = raw.split_once(" import ") {
                let module_path = from_part.trim_start_matches("from").trim();
                let import_part = import_part.trim().trim_matches(|c| c == '(' || c == ')');
                for item in import_part.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    if item == "*" {
                        conn.execute(
                            "INSERT INTO imports (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                             VALUES (?1, ?2, NULL, NULL, 1, ?3, ?4)",
                            params![file_path, module_path, is_reexport, line],
                        )?;
                    } else {
                        let (sym, alias) = if let Some((s, a)) = item.split_once(" as ") {
                            (s.trim(), Some(a.trim()))
                        } else {
                            (item, None)
                        };
                        conn.execute(
                            "INSERT INTO imports (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                            params![file_path, module_path, sym, alias, is_reexport, line],
                        )?;
                    }
                }
            }
        }
        "call" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw_symbol = node_text(func_node, source);
                let line = node.start_position().row as i64 + 1;
                if let Some(src_id) = scope_stack.last() {
                    conn.execute(
                        "INSERT INTO unresolved_refs (src_id, raw_symbol, kind, file_path, line)
                         VALUES (?1, ?2, 'calls', ?3, ?4)",
                        params![src_id, raw_symbol, file_path, line],
                    )?;
                }
            }
        }
        _ => {}
    }

    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            walk_node(conn, child, source, file_path, scope_stack, qname_stack)?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_node(
    conn: &Connection,
    id: &str,
    kind: &str,
    name: &str,
    qname: &str,
    file_path: &str,
    start_line: i64,
    end_line: i64,
    node: Node,
    sig: &str,
    doc: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            kind,
            name,
            qname,
            file_path,
            start_line,
            end_line,
            node.start_byte() as i64,
            node.end_byte() as i64,
            sig,
            doc,
        ],
    )?;
    conn.execute(
        "INSERT INTO kb_fts (node_id, name, qualified_name, kb_l0_sig, kb_l1_contract)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, name, qname, sig, doc],
    )?;
    Ok(())
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn extract_signature(node: Node, source: &[u8], _prefix: &str) -> String {
    let text = node_text(node, source);
    text.lines().next().unwrap_or("").trim().to_string()
}

fn extract_docstring(node: Node, source: &[u8]) -> String {
    let Some(body) = node.child_by_field_name("body") else {
        return String::new();
    };
    let Some(first_stmt) = body.named_child(0) else {
        return String::new();
    };
    if first_stmt.kind() == "expression_statement" {
        if let Some(expr) = first_stmt.named_child(0) {
            if expr.kind() == "string" {
                return node_text(expr, source)
                    .trim_matches(|c| c == '"' || c == '\'')
                    .trim()
                    .to_string();
            }
        }
    }
    String::new()
}