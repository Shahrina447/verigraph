use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;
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
    crate::execute_cached(
        conn,
        "INSERT INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, 'file', ?2, ?3, ?4, 1, ?5, 0, ?6, ?7, '')
        ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            qualified_name = excluded.qualified_name,
            file_path = excluded.file_path,
            end_line = excluded.end_line,
            end_byte = excluded.end_byte,
            inbound_count = 0,
            outbound_count = 0,
            kb_l0_sig = excluded.kb_l0_sig",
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

    // scope_stack  — node IDs:        "file::path", "path::Class", "path::Class.method"
    // qname_stack  — dotted names:    "src.mod", "src.mod.Class", "src.mod.Class.method"
    // class_stack  — bare class name or None (tracks the innermost enclosing class for self.*)
    let mut scope_stack: Vec<String> = vec![file_node_id.clone()];
    let mut qname_stack: Vec<String> =
        vec![file_path.trim_end_matches(".py").replace('/', ".")];
    let mut class_stack: Vec<Option<String>> = vec![]; // None = inside function/module, Some(name) = inside class
    let mut bindings_stack: Vec<HashMap<String, String>> = vec![HashMap::new()];

    walk_node(
        conn,
        root,
        source,
        file_path,
        &mut scope_stack,
        &mut qname_stack,
        &mut class_stack,
        &mut bindings_stack,
    )?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn walk_node(
    conn: &Connection,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
    bindings_stack: &mut Vec<HashMap<String, String>>,
) -> Result<()> {
    let kind = node.kind();

    match kind {
        // ------------------------------------------------------------------
        // class_definition
        // ------------------------------------------------------------------
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source, "class");
                let doc = extract_docstring(node, source);

                insert_node(
                    conn, &id, "class", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;

                // Change 2 — INHERITS: extract base-class names from argument_list
                // Tree-sitter-python puts base classes under field "superclasses" →
                // which is an argument_list node.
                if let Some(bases_node) = node.child_by_field_name("superclasses") {
                    extract_base_classes(conn, file_path, &id, bases_node, source)?;
                }

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name)); // entering a class scope
                bindings_stack.push(HashMap::new());

                for i in 0..node.child_count() {
                    if let Some(child) = node.child(i) {
                        walk_node(conn, child, source, file_path,
                                  scope_stack, qname_stack, class_stack, bindings_stack)?;
                    }
                }

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // function_definition (also covers async_function_definition via
        // the generic child loop — tree-sitter uses "function_definition"
        // for both sync and async in some grammar versions; we match both)
        // ------------------------------------------------------------------
        "function_definition" | "decorated_definition" => {
            // For decorated_definition we walk children to find the real def
            if kind == "decorated_definition" {
                for i in 0..node.child_count() {
                    if let Some(child) = node.child(i) {
                        walk_node(conn, child, source, file_path,
                                  scope_stack, qname_stack, class_stack, bindings_stack)?;
                    }
                }
                return Ok(());
            }

            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let parent_qname = qname_stack.last().cloned().unwrap_or_default();
                let qname = format!("{parent_qname}.{name}");
                let parent_scope = scope_stack.last().cloned().unwrap_or_default();

                // Change 1 — Enclosing-class qualification:
                // If the parent scope is a class node its ID is "file::ClassName".
                // Method ID must be "file::ClassName.method" to be found by the resolver.
                let id = if parent_scope.starts_with("file::") {
                    // Top-level function: no class prefix
                    format!("{file_path}::{name}")
                } else {
                    // Method: parent_scope is "file::ClassName" (or deeper nesting)
                    format!("{parent_scope}.{name}")
                };

                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source, "def");
                let doc = extract_docstring(node, source);

                insert_node(
                    conn, &id, "func", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None); // entering a function — not a class scope
                bindings_stack.push(HashMap::new());

                for i in 0..node.child_count() {
                    if let Some(child) = node.child(i) {
                        walk_node(conn, child, source, file_path,
                                  scope_stack, qname_stack, class_stack, bindings_stack)?;
                    }
                }

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // import_statement: `import a.b`, `import a as x`
        // ------------------------------------------------------------------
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
                crate::execute_cached(
                    conn,
                    "INSERT INTO imports
                     (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                     VALUES (?1, ?2, NULL, ?3, 0, 0, ?4)",
                    params![file_path, module_path, alias, line],
                )?;
            }
        }

        // ------------------------------------------------------------------
        // import_from_statement: `from X import Y, Z as W, *`
        // ------------------------------------------------------------------
        "import_from_statement" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let is_reexport = if file_path.ends_with("__init__.py") { 1 } else { 0 };
            if let Some((from_part, import_part)) = raw.split_once(" import ") {
                let module_path = from_part.trim_start_matches("from").trim();
                let import_part =
                    import_part.trim().trim_matches(|c| c == '(' || c == ')');
                for item in import_part.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    if item == "*" {
                        crate::execute_cached(
                            conn,
                            "INSERT INTO imports
                             (file_path, module_path, symbol_name, alias,
                              is_wildcard, is_reexport, line)
                             VALUES (?1, ?2, NULL, NULL, 1, ?3, ?4)",
                            params![file_path, module_path, is_reexport, line],
                        )?;
                    } else {
                        let (sym, alias) = if let Some((s, a)) = item.split_once(" as ") {
                            (s.trim(), Some(a.trim()))
                        } else {
                            (item, None)
                        };
                        crate::execute_cached(
                            conn,
                            "INSERT INTO imports
                             (file_path, module_path, symbol_name, alias,
                              is_wildcard, is_reexport, line)
                             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                            params![file_path, module_path, sym, alias, is_reexport, line],
                        )?;
                    }
                }
            }
        }

        // ------------------------------------------------------------------
        // assignment — lightweight local receiver-type inference:
        // `adapter = HTTPAdapter()` records `adapter -> HTTPAdapter`
        // ------------------------------------------------------------------
        "assignment" => {
            if let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) {
                if left.kind() == "identifier" && right.kind() == "call" {
                    if let Some(ctor_node) = right.child_by_field_name("function") {
                        let ctor = node_text(ctor_node, source);
                        let tail = ctor.rsplit('.').next().unwrap_or(&ctor);
                        if tail.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                            let var_name = node_text(left, source);
                            if let Some(scope) = bindings_stack.last_mut() {
                                scope.insert(var_name, ctor);
                            }
                        }
                    }
                }
            }
        }

        // ------------------------------------------------------------------
        // call expression — record an unresolved_ref
        // ------------------------------------------------------------------
        "call" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let mut raw_symbol = node_text(func_node, source);
                // Rewrite `var.method` -> `InferredType.method` if `var` is bound in scope
                if let Some((head, tail)) = raw_symbol.split_once('.') {
                    if let Some(ty) = lookup_binding(bindings_stack, head) {
                        raw_symbol = format!("{ty}.{tail}");
                    }
                }
                let line = node.start_position().row as i64 + 1;
                if let Some(src_id) = scope_stack.last() {
                    // Change 4 prep — record the innermost enclosing class so the
                    // resolver can resolve self.*/cls.*/super().*
                    let enclosing_class: Option<&str> = class_stack
                        .iter()
                        .rev()
                        .find_map(|c| c.as_deref());

                    crate::execute_cached(
                        conn,
                        "INSERT INTO unresolved_refs
                         (src_id, raw_symbol, kind, file_path, line, enclosing_class)
                         VALUES (?1, ?2, 'calls', ?3, ?4, ?5)",
                        params![src_id, raw_symbol, file_path, line, enclosing_class],
                    )?;
                }
            }
        }

        _ => {}
    }

    // Generic child walk (for nodes not handled above)
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            walk_node(conn, child, source, file_path,
                      scope_stack, qname_stack, class_stack, bindings_stack)?;
        }
    }

    Ok(())
}

fn lookup_binding<'a>(bindings_stack: &'a [HashMap<String, String>], name: &str) -> Option<&'a str> {
    bindings_stack
        .iter()
        .rev()
        .find_map(|scope| scope.get(name).map(|s| s.as_str()))
}

// ---------------------------------------------------------------------------
// Change 2 — INHERITS: extract base classes from the class argument_list
// and insert unresolved_refs of kind 'inherits' for the resolver to handle.
// ---------------------------------------------------------------------------
fn extract_base_classes(
    conn: &Connection,
    file_path: &str,
    class_id: &str,
    bases_node: Node,
    source: &[u8],
) -> Result<()> {
    let line = bases_node.start_position().row as i64 + 1;
    // The argument_list / superclasses node contains comma-separated base expressions.
    // We walk named children; plain identifiers and attribute accesses are both valid.
    for i in 0..bases_node.named_child_count() {
        if let Some(base) = bases_node.named_child(i as u32) {
            let base_kind = base.kind();
            // Skip keyword arguments (e.g. metaclass=ABCMeta)
            if base_kind == "keyword_argument" {
                continue;
            }
            let base_text = node_text(base, source);
            if base_text.is_empty() || base_text == "object" {
                continue;
            }
            crate::execute_cached(
                conn,
                "INSERT INTO unresolved_refs
                 (src_id, raw_symbol, kind, file_path, line, enclosing_class)
                 VALUES (?1, ?2, 'inherits', ?3, ?4, NULL)",
                params![class_id, base_text, file_path, line],
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Node insertion helpers
// ---------------------------------------------------------------------------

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
    crate::execute_cached(
        conn,
        "INSERT INTO nodes (
            id, kind, name, qualified_name, file_path,
            start_line, end_line, start_byte, end_byte,
            kb_l0_sig, kb_l1_contract
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(id) DO UPDATE SET
            kind = excluded.kind,
            name = excluded.name,
            qualified_name = excluded.qualified_name,
            file_path = excluded.file_path,
            start_line = excluded.start_line,
            end_line = excluded.end_line,
            start_byte = excluded.start_byte,
            end_byte = excluded.end_byte,
            inbound_count = 0,
            outbound_count = 0,
            kb_l0_sig = excluded.kb_l0_sig,
            kb_l1_contract = excluded.kb_l1_contract",
        params![
            id, kind, name, qname, file_path,
            start_line, end_line,
            node.start_byte() as i64,
            node.end_byte() as i64,
            sig, doc,
        ],
    )?;
    // NOTE: kb_fts rows are derived from `nodes` by the index paths after
    // parsing (see parallel::flush_bundle / index_file_inner), so duplicate
    // definitions cannot produce duplicate FTS rows and parsing does no
    // tokenizer work at all.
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
