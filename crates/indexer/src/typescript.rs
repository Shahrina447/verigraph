use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use tree_sitter::{Language, Node, Parser};

pub fn parse_typescript_file(
    conn: &Connection,
    file_path: &str,
    source: &[u8],
    is_tsx: bool,
) -> Result<()> {
    let language: Language = if is_tsx {
        tree_sitter_typescript::LANGUAGE_TSX.into()
    } else {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
    };
    parse_module_file(conn, file_path, source, language)
}
/// Parse a plain JavaScript or JSX source file with the dedicated
/// tree-sitter-javascript grammar (it covers JSX syntax natively, so
/// `.js`/`.mjs`/`.cjs` and `.jsx` all route here).
pub fn parse_javascript_file(
    conn: &Connection,
    file_path: &str,
    source: &[u8],
) -> Result<()> {
    parse_module_file(conn, file_path, source, tree_sitter_javascript::LANGUAGE.into())
}
/// Shared TS/JS module walker: inserts the file node and walks declarations,
/// imports/re-exports, heritage, calls, and receiver-type bindings.
fn parse_module_file(
    conn: &Connection,
    file_path: &str,
    source: &[u8],
    language: Language,
) -> Result<()> {
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let Some(tree) = parser.parse(source, None) else {
        return Ok(());
    };
    let root = tree.root_node();
    let file_node_id = format!("file::{file_path}");
    let total_lines = source.iter().filter(|&&b| b == b'\n').count() as i64 + 1;
    conn.prepare_cached(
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
    )?
    .execute(params![
            file_node_id,
            file_path.rsplit('/').next().unwrap_or(file_path),
            file_path,
            file_path,
            total_lines,
            source.len() as i64,
            format!("module {file_path}"),
        ])?;

    let module_qname = file_path
        .trim_end_matches(".tsx")
        .trim_end_matches(".ts")
        .trim_end_matches(".jsx")
        .trim_end_matches(".js")
        .trim_end_matches(".mjs")
        .trim_end_matches(".cjs")
        .replace('/', ".");

    let mut scope_stack: Vec<String> = vec![file_node_id];
    let mut qname_stack: Vec<String> = vec![module_qname];
    let mut class_stack: Vec<Option<String>> = vec![];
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
    match node.kind() {
        // ------------------------------------------------------------------
        // class_declaration
        // ------------------------------------------------------------------
        "class_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source);
                let doc = extract_jsdoc(node, source);

                insert_node(
                    conn, &id, "class", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;

                extract_class_heritage(conn, file_path, &id, node, source)?;

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));
                bindings_stack.push(HashMap::new());

                walk_children(
                    conn, node, source, file_path,
                    scope_stack, qname_stack, class_stack, bindings_stack,
                )?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // interface_declaration
        // ------------------------------------------------------------------
        "interface_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source);
                let doc = extract_jsdoc(node, source);

                insert_node(
                    conn, &id, "interface", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // type_alias_declaration
        // ------------------------------------------------------------------
        "type_alias_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                let start_line = node.start_position().row as i64 + 1;
                let end_line = node.end_position().row as i64 + 1;
                let sig = extract_signature(node, source);
                let doc = extract_jsdoc(node, source);

                insert_node(
                    conn, &id, "type", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // function_declaration / method_definition
        // ------------------------------------------------------------------
        "function_declaration" | "method_definition" => {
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
                let sig = extract_signature(node, source);
                let doc = extract_jsdoc(node, source);

                insert_node(
                    conn, &id, "func", &name, &qname, file_path,
                    start_line, end_line, node, &sig, &doc,
                )?;

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None);
                bindings_stack.push(HashMap::new());

                walk_children(
                    conn, node, source, file_path,
                    scope_stack, qname_stack, class_stack, bindings_stack,
                )?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // lexical_declaration: `const foo = (...) => ...`
        // ------------------------------------------------------------------
        "lexical_declaration" => {
            for i in 0..node.named_child_count() {
                let Some(child) = node.named_child(i as u32) else {
                    continue;
                };
                if child.kind() != "variable_declarator" {
                    walk_node(
                        conn, child, source, file_path,
                        scope_stack, qname_stack, class_stack, bindings_stack,
                    )?;
                    continue;
                }

                let name_node = child.child_by_field_name("name");
                let value_node = child.child_by_field_name("value");

                // Local receiver-type inference: `const svc = new UserService()`
                if let (Some(name_node), Some(value_node)) = (name_node, value_node) {
                    if name_node.kind() == "identifier" && value_node.kind() == "new_expression" {
                        if let Some(ctor_node) = value_node.child_by_field_name("constructor") {
                            let ctor = node_text(ctor_node, source);
                            let base_ctor = ctor.split('<').next().unwrap_or(&ctor).trim().to_string();
                            if !base_ctor.is_empty() {
                                if let Some(scope) = bindings_stack.last_mut() {
                                    scope.insert(node_text(name_node, source), base_ctor);
                                }
                            }
                        }
                    }

                    if matches!(value_node.kind(), "arrow_function" | "function_expression")
                        && name_node.kind() == "identifier"
                    {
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
                        let sig = extract_signature(node, source);
                        let doc = extract_jsdoc(node, source);

                        insert_node(
                            conn, &id, "func", &name, &qname, file_path,
                            start_line, end_line, node, &sig, &doc,
                        )?;

                        scope_stack.push(id);
                        qname_stack.push(name);
                        class_stack.push(None);
                        bindings_stack.push(HashMap::new());

                        walk_children(
                            conn, value_node, source, file_path,
                            scope_stack, qname_stack, class_stack, bindings_stack,
                        )?;

                        bindings_stack.pop();
                        class_stack.pop();
                        qname_stack.pop();
                        scope_stack.pop();
                        continue;
                    }
                }

                walk_node(
                    conn, child, source, file_path,
                    scope_stack, qname_stack, class_stack, bindings_stack,
                )?;
            }
            return Ok(());
        }

        // ------------------------------------------------------------------
        // import_statement: default, named { a as b }, namespace * as ns
        // ------------------------------------------------------------------
        "import_statement" => {
            extract_import_statement(conn, file_path, node, source)?;
            return Ok(());
        }

        // ------------------------------------------------------------------
        // export_statement: barrel re-exports (`export * from`, `export { a } from`)
        // ------------------------------------------------------------------
        "export_statement" => {
            if node.child_by_field_name("source").is_some() {
                extract_reexport_statement(conn, file_path, node, source)?;
                return Ok(());
            }
        }

        // ------------------------------------------------------------------
        // call_expression / new_expression
        // ------------------------------------------------------------------
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                record_call_ref(conn, file_path, node, func_node, source, scope_stack, class_stack, bindings_stack)?;
            }
        }
        "new_expression" => {
            if let Some(ctor_node) = node.child_by_field_name("constructor") {
                record_call_ref(conn, file_path, node, ctor_node, source, scope_stack, class_stack, bindings_stack)?;
            }
        }

        _ => {}
    }

    walk_children(
        conn, node, source, file_path,
        scope_stack, qname_stack, class_stack, bindings_stack,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_children(
    conn: &Connection,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
    bindings_stack: &mut Vec<HashMap<String, String>>,
) -> Result<()> {
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            walk_node(
                conn, child, source, file_path,
                scope_stack, qname_stack, class_stack, bindings_stack,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_call_ref(
    conn: &Connection,
    file_path: &str,
    call_node: Node,
    target_node: Node,
    source: &[u8],
    scope_stack: &[String],
    class_stack: &[Option<String>],
    bindings_stack: &[HashMap<String, String>],
) -> Result<()> {
    let mut raw_symbol = node_text(target_node, source);
    if raw_symbol.is_empty() {
        return Ok(());
    }
    if let Some((head, tail)) = raw_symbol.split_once('.') {
        if let Some(ty) = bindings_stack
            .iter()
            .rev()
            .find_map(|scope| scope.get(head).map(|s| s.as_str()))
        {
            raw_symbol = format!("{ty}.{tail}");
        }
    }
    let line = call_node.start_position().row as i64 + 1;
    if let Some(src_id) = scope_stack.last() {
        let enclosing_class: Option<&str> = class_stack
            .iter()
            .rev()
            .find_map(|c| c.as_deref());
        conn.prepare_cached(
            "INSERT INTO unresolved_refs
             (src_id, raw_symbol, kind, file_path, line, enclosing_class)
             VALUES (?1, ?2, 'calls', ?3, ?4, ?5)",
        )?
        .execute(params![src_id, raw_symbol, file_path, line, enclosing_class])?;
    }
    Ok(())
}

fn extract_import_statement(
    conn: &Connection,
    file_path: &str,
    node: Node,
    source: &[u8],
) -> Result<()> {
    let Some(source_node) = node.child_by_field_name("source") else {
        return Ok(());
    };
    let module_path = node_text(source_node, source)
        .trim_matches(|c| c == '\'' || c == '"')
        .to_string();
    if module_path.is_empty() {
        return Ok(());
    }
    let line = node.start_position().row as i64 + 1;

    let mut inserted_any = false;
    for i in 0..node.named_child_count() {
        let Some(child) = node.named_child(i as u32) else {
            continue;
        };
        if child.kind() != "import_clause" {
            continue;
        }
        for j in 0..child.named_child_count() {
            let Some(clause_item) = child.named_child(j as u32) else {
                continue;
            };
            match clause_item.kind() {
                // Default import: `import Foo from './foo'`
                "identifier" => {
                    let name = node_text(clause_item, source);
                    conn.prepare_cached(
                        "INSERT INTO imports
                         (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                         VALUES (?1, ?2, ?3, ?3, 0, 0, ?4)",
                    )?
                    .execute(params![file_path, module_path, name, line])?;
                    inserted_any = true;
                }
                // Namespace import: `import * as ns from './foo'`
                "namespace_import" => {
                    let alias = clause_item
                        .named_child(0)
                        .map(|n| node_text(n, source))
                        .filter(|s| !s.is_empty());
                    conn.prepare_cached(
                        "INSERT INTO imports
                         (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                         VALUES (?1, ?2, NULL, ?3, 1, 0, ?4)",
                    )?
                    .execute(params![file_path, module_path, alias, line])?;
                    inserted_any = true;
                }
                // Named imports: `import { a, b as c } from './foo'`
                "named_imports" => {
                    for k in 0..clause_item.named_child_count() {
                        let Some(spec) = clause_item.named_child(k as u32) else {
                            continue;
                        };
                        if spec.kind() != "import_specifier" {
                            continue;
                        }
                        let Some(name_node) = spec.child_by_field_name("name") else {
                            continue;
                        };
                        let sym = node_text(name_node, source);
                        let alias = spec
                            .child_by_field_name("alias")
                            .map(|a| node_text(a, source));
                        conn.prepare_cached(
                            "INSERT INTO imports
                             (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                             VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
                        )?
                        .execute(params![file_path, module_path, sym, alias, line])?;
                        inserted_any = true;
                    }
                }
                _ => {}
            }
        }
    }

    // Side-effect import: `import './polyfill'`
    if !inserted_any {
        conn.prepare_cached(
            "INSERT INTO imports
             (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
             VALUES (?1, ?2, NULL, NULL, 0, 0, ?3)",
        )?
        .execute(params![file_path, module_path, line])?;
    }

    Ok(())
}

fn extract_reexport_statement(
    conn: &Connection,
    file_path: &str,
    node: Node,
    source: &[u8],
) -> Result<()> {
    let Some(source_node) = node.child_by_field_name("source") else {
        return Ok(());
    };
    let module_path = node_text(source_node, source)
        .trim_matches(|c| c == '\'' || c == '"')
        .to_string();
    if module_path.is_empty() {
        return Ok(());
    }
    let line = node.start_position().row as i64 + 1;
    let mut inserted_any = false;

    for i in 0..node.named_child_count() {
        let Some(child) = node.named_child(i as u32) else {
            continue;
        };
        match child.kind() {
            "export_clause" => {
                for j in 0..child.named_child_count() {
                    let Some(spec) = child.named_child(j as u32) else {
                        continue;
                    };
                    if spec.kind() != "export_specifier" {
                        continue;
                    }
                    let Some(name_node) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let sym = node_text(name_node, source);
                    let alias = spec
                        .child_by_field_name("alias")
                        .map(|a| node_text(a, source));
                    conn.prepare_cached(
                        "INSERT INTO imports
                         (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                         VALUES (?1, ?2, ?3, ?4, 0, 1, ?5)",
                    )?
                    .execute(params![file_path, module_path, sym, alias, line])?;
                    inserted_any = true;
                }
            }
            "namespace_export" => {
                let alias = child
                    .named_child(0)
                    .map(|n| node_text(n, source))
                    .filter(|s| !s.is_empty());
                conn.prepare_cached(
                    "INSERT INTO imports
                     (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
                     VALUES (?1, ?2, NULL, ?3, 1, 1, ?4)",
                )?
                .execute(params![file_path, module_path, alias, line])?;
                inserted_any = true;
            }
            _ => {}
        }
    }

    // `export * from './foo'` has no export_clause / namespace_export
    if !inserted_any {
        conn.prepare_cached(
            "INSERT INTO imports
             (file_path, module_path, symbol_name, alias, is_wildcard, is_reexport, line)
             VALUES (?1, ?2, NULL, NULL, 1, 1, ?3)",
        )?
        .execute(params![file_path, module_path, line])?;
    }

    Ok(())
}

fn extract_class_heritage(
    conn: &Connection,
    file_path: &str,
    class_id: &str,
    class_node: Node,
    source: &[u8],
) -> Result<()> {
    for i in 0..class_node.named_child_count() {
        let Some(child) = class_node.named_child(i as u32) else {
            continue;
        };
        if child.kind() != "class_heritage" {
            continue;
        }
        let line = child.start_position().row as i64 + 1;
        for j in 0..child.named_child_count() {
            let Some(clause) = child.named_child(j as u32) else {
                continue;
            };
            if matches!(clause.kind(), "extends_clause" | "implements_clause") {
                for k in 0..clause.named_child_count() {
                    let Some(target) = clause.named_child(k as u32) else {
                        continue;
                    };
                    // Strip generic type args if any, e.g. Base<T> -> Base
                    let raw = node_text(target, source);
                    let base_name = raw.split('<').next().unwrap_or("").trim();
                    if !base_name.is_empty() {
                        conn.prepare_cached(
                            "INSERT INTO unresolved_refs
                             (src_id, raw_symbol, kind, file_path, line, enclosing_class)
                             VALUES (?1, ?2, 'inherits', ?3, ?4, NULL)",
                        )?
                        .execute(params![class_id, base_name, file_path, line])?;
                    }
                }
            }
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
    conn.prepare_cached(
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
    )?
    .execute(params![
            id, kind, name, qname, file_path,
            start_line, end_line,
            node.start_byte() as i64,
            node.end_byte() as i64,
            sig, doc,
        ])?;
    // NOTE: kb_fts rows are derived from `nodes` by the index paths after
    // parsing (see parallel::flush_bundle / index_file_inner), so duplicate
    // definitions cannot produce duplicate FTS rows and parsing does no
    // tokenizer work at all.
    Ok(())
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn extract_signature(node: Node, source: &[u8]) -> String {
    let text = node_text(node, source);
    text.lines().next().unwrap_or("").trim().to_string()
}

fn extract_jsdoc(node: Node, source: &[u8]) -> String {
    // Check previous sibling (or parent's previous sibling for `export ...`) for a `/** ... */` comment
    let target = if node.parent().map(|p| p.kind()) == Some("export_statement") {
        node.parent().unwrap()
    } else {
        node
    };
    let Some(prev) = target.prev_named_sibling() else {
        return String::new();
    };
    if prev.kind() != "comment" {
        return String::new();
    }
    let text = node_text(prev, source);
    if !text.starts_with("/**") {
        return String::new();
    }
    text.trim_start_matches("/**")
        .trim_end_matches("*/")
        .lines()
        .map(|l| l.trim().trim_start_matches('*').trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
