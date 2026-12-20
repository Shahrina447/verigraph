/// Tree-sitter Rust parser — implements the LanguageParser trait.
///
/// Node kind mapping (matches the existing schema):
///   file   → the file node (inserted by lib.rs, not here)
///   class  → struct_item, enum_item, trait_item, impl_item
///   func   → function_item, associated function inside impl
///
/// Semantic edges emitted (is_semantic = 1):
///   calls   → call_expression (bare calls, method calls)
///   imports → use_declaration
///
/// Skipped (not in schema yet): macro invocations, closures, type aliases.
/// Those can be added incrementally without touching Python/TS behaviour.
use anyhow::Result;
use rusqlite::{params, Connection};
use tree_sitter::{Node, Parser};

pub fn parse_rust_file(conn: &Connection, file_path: &str, source: &[u8]) -> Result<()> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;

    let Some(tree) = parser.parse(source, None) else {
        return Ok(());
    };

    let file_node_id = format!("file::{file_path}");
    let total_lines = source.iter().filter(|&&b| b == b'\n').count() as i64 + 1;

    // Insert file node
    conn.prepare_cached(
        "INSERT OR REPLACE INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, 'file', ?2, ?3, ?4, 1, ?5, 0, ?6, ?7, '')",
    )?.execute(params![
        file_node_id,
        file_path.rsplit('/').next().unwrap_or(file_path),
        file_path,
        file_path,
        total_lines,
        source.len() as i64,
        format!("// {file_path}"),
    ])?;

    // Module qualified name from file path: src/foo/bar.rs → foo::bar
    let mod_qname = file_path
        .trim_end_matches(".rs")
        .trim_start_matches("src/")
        .replace('/', "::");

    let mut scope_stack: Vec<String> = vec![file_node_id];
    let mut qname_stack: Vec<String> = vec![mod_qname];
    let mut class_stack: Vec<Option<String>> = vec![];

    walk_node(conn, tree.root_node(), source, file_path,
              &mut scope_stack, &mut qname_stack, &mut class_stack)?;
    Ok(())
}

fn walk_node(
    conn: &Connection,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
) -> Result<()> {
    match node.kind() {
        // ------------------------------------------------------------------
        // Struct / Enum / Trait → kind = 'class'
        // ------------------------------------------------------------------
        "struct_item" | "enum_item" | "trait_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}::{name}", qname_stack.join("::"));
                let id = format!("{file_path}::{name}");
                let sig = first_line(node, source);
                insert_node(conn, &id, "class", &name, &qname, file_path, node, &sig, "")?;

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));
                recurse(conn, node, source, file_path, scope_stack, qname_stack, class_stack)?;
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // impl block — not a named node itself, but scope for methods
        // ------------------------------------------------------------------
        "impl_item" => {
            // Get the type being implemented: `impl Foo` or `impl Trait for Foo`
            let type_name = node.child_by_field_name("type")
                .map(|n| node_text(n, source))
                .unwrap_or_else(|| "impl".to_string());
            scope_stack.push(format!("{file_path}::{type_name}"));
            qname_stack.push(type_name.clone());
            class_stack.push(Some(type_name));
            recurse(conn, node, source, file_path, scope_stack, qname_stack, class_stack)?;
            class_stack.pop();
            qname_stack.pop();
            scope_stack.pop();
            return Ok(());
        }

        // ------------------------------------------------------------------
        // fn items → kind = 'func'
        // ------------------------------------------------------------------
        "function_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let parent_scope = scope_stack.last().cloned().unwrap_or_default();
                let qname = format!("{}::{name}", qname_stack.join("::"));

                let id = if parent_scope.starts_with("file::") {
                    format!("{file_path}::{name}")
                } else {
                    format!("{parent_scope}::{name}")
                };

                let sig = first_line(node, source);
                let doc = extract_doc_comment(node, source);
                insert_node(conn, &id, "func", &name, &qname, file_path, node, &sig, &doc)?;

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None);
                recurse(conn, node, source, file_path, scope_stack, qname_stack, class_stack)?;
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // use declarations → imports table
        // ------------------------------------------------------------------
        "use_declaration" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            // `use foo::bar::Baz;` or `use foo::bar::{A, B};`
            let path_str = raw
                .trim_start_matches("use")
                .trim_end_matches(';')
                .trim();
            // Split module path from symbol
            if let Some((module, sym)) = path_str.rsplit_once("::") {
                let sym = sym.trim_matches(|c| c == '{' || c == '}').trim();
                for s in sym.split(',') {
                    let s = s.trim();
                    if s.is_empty() || s == "*" { continue; }
                    let (sym_name, alias) = if let Some((a, b)) = s.split_once(" as ") {
                        (a.trim(), Some(b.trim()))
                    } else {
                        (s, None)
                    };
                    conn.prepare_cached(
                        "INSERT INTO imports
                         (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                         VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
                    )?.execute(params![file_path, module, sym_name, alias, line])?;
                }
            } else {
                // `use foo;` — module-only import
                conn.prepare_cached(
                    "INSERT INTO imports
                     (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                     VALUES (?1, ?2, NULL, NULL, 0, 0, ?3)",
                )?.execute(params![file_path, path_str, line])?;
            }
        }

        // ------------------------------------------------------------------
        // Call expressions — record unresolved_refs
        // ------------------------------------------------------------------
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw = node_text(func_node, source);
                let line = node.start_position().row as i64 + 1;
                if let Some(src_id) = scope_stack.last() {
                    // Skip macro-like calls (contain !)
                    if !raw.contains('!') {
                        let enclosing = class_stack.iter().rev()
                            .find_map(|c| c.as_deref());
                        conn.prepare_cached(
                            "INSERT INTO unresolved_refs
                             (src_id, raw_symbol, kind, file_path, line, enclosing_class)
                             VALUES (?1, ?2, 'calls', ?3, ?4, ?5)",
                        )?.execute(params![src_id, raw, file_path, line, enclosing])?;
                    }
                }
            }
        }

        _ => {}
    }

    // Generic child walk
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(conn, child, source, file_path, scope_stack, qname_stack, class_stack)?;
    }
    Ok(())
}

fn recurse(
    conn: &Connection,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
) -> Result<()> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(conn, child, source, file_path, scope_stack, qname_stack, class_stack)?;
    }
    Ok(())
}

fn insert_node(
    conn: &Connection,
    id: &str,
    kind: &str,
    name: &str,
    qname: &str,
    file_path: &str,
    node: Node,
    sig: &str,
    doc: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?.execute(params![
        id, kind, name, qname, file_path,
        node.start_position().row as i64 + 1,
        node.end_position().row as i64 + 1,
        node.start_byte() as i64,
        node.end_byte() as i64,
        sig, doc,
    ])?;
    Ok(())
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn first_line(node: Node, source: &[u8]) -> String {
    node_text(node, source).lines().next().unwrap_or("").trim().to_string()
}

fn extract_doc_comment(node: Node, source: &[u8]) -> String {
    // Look at the previous sibling for `///` doc comments
    // tree-sitter-rust attaches them as `line_comment` nodes
    let mut result = Vec::new();
    let parent = match node.parent() { Some(p) => p, None => return String::new() };
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.id() == node.id() { break; }
        if child.kind() == "line_comment" {
            let text = node_text(child, source);
            if text.starts_with("///") {
                result.push(text[3..].trim().to_string());
            } else {
                result.clear(); // reset if non-doc comment interrupts
            }
        } else if !matches!(child.kind(), "attribute_item" | "visibility_modifier") {
            result.clear();
        }
    }
    result.join(" ")
}
