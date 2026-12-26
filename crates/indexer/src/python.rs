//! Python parser → `ParsedFile` rows. No SQL lives here: the index paths hand
//! the returned buffer to `graphdb::rows::write_parsed_file`.

use anyhow::Result;
use graphdb::rows::{NodeRow, ParsedFile, RefRow};
use lang::{LANGUAGE_PYTHON, kinds};
use std::collections::HashMap;
use tree_sitter::{Node, Parser};

use crate::binding::{self, BindingStack};

pub fn parse_python_file(file_path: &str, source: &[u8]) -> Result<ParsedFile> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_python::LANGUAGE.into())?;

    let mut parsed = ParsedFile::new(file_path, LANGUAGE_PYTHON, source);
    let Some(tree) = parser.parse(source, None) else {
        parsed.has_parse_error = true;
        return Ok(parsed);
    };
    parsed.has_parse_error = tree.root_node().has_error();

    // scope_stack — node IDs: "file::path", "path::Class", "path::Class.method"
    // qname_stack  — dotted names: "src.mod", "src.mod.Class", "… .method"
    // class_stack   — innermost enclosing class name for self.*/cls.* calls
    let mut scope_stack: Vec<String> = vec![format!("file::{file_path}")];
    let mut qname_stack: Vec<String> =
        vec![file_path.trim_end_matches(".py").replace('/', ".")];
    let mut class_stack: Vec<Option<String>> = vec![];
    let mut bindings_stack: BindingStack = vec![HashMap::new()];

    walk_node(
        &mut parsed,
        tree.root_node(),
        source,
        file_path,
        &mut scope_stack,
        &mut qname_stack,
        &mut class_stack,
        &mut bindings_stack,
    )?;

    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
fn walk_node(
    parsed: &mut ParsedFile,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
    bindings_stack: &mut BindingStack,
) -> Result<()> {
    let kind = node.kind();

    match kind {
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                parsed.push_node(node_row(
                    &id, kinds::NODE_CLASS, &name, &qname, node, source,
                ));

                // INHERITS: base classes come from the `superclasses` field.
                if let Some(bases_node) = node.child_by_field_name("superclasses") {
                    extract_base_classes(parsed, file_path, &id, bases_node, source);
                }

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));
                bindings_stack.push(HashMap::new());

                walk_children(parsed, node, source, file_path, scope_stack, qname_stack, class_stack, bindings_stack)?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // decorated_definition wraps sync/async defs; async_function_definition
        // is matched explicitly below so async functions get real nodes.
        "decorator" => {
            // @app.route(...), @dataclass, @property — emit a CALL_REFERENCE
            // so the target decorator shows up as a caller of the decorated symbol.
            let decorator_text = node_text(node, source)
                .trim_start_matches('@')
                .split('(')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !decorator_text.is_empty() {
                if let Some(src_id) = scope_stack.last() {
                    parsed.push_ref(RefRow {
                        src_id: src_id.clone(),
                        raw_symbol: decorator_text,
                        kind: kinds::REF_CALLS,
                        line: node.start_position().row as i64 + 1,
                        enclosing_class: class_stack.iter().rev().find_map(|c| c.as_deref()).map(str::to_string),
                    });
                }
            }
            return Ok(());
        }

        "decorated_definition" | "function_definition" | "async_function_definition" => {
            if kind == "decorated_definition" {
                walk_children(parsed, node, source, file_path, scope_stack, qname_stack, class_stack, bindings_stack)?;
                return Ok(());
            }
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let parent_qname = qname_stack.last().cloned().unwrap_or_default();
                let qname = format!("{parent_qname}.{name}");
                let parent_scope = scope_stack.last().cloned().unwrap_or_default();

                // Top-level functions get "file::name"; methods get
                // "file::Class.method" so the resolver can find them.
                let id = if parent_scope.starts_with("file::") {
                    format!("{file_path}::{name}")
                } else {
                    format!("{parent_scope}.{name}")
                };

                parsed.push_node(node_row(&id, kinds::NODE_FUNC, &name, &qname, node, source));

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None);
                bindings_stack.push(HashMap::new());

                walk_children(parsed, node, source, file_path, scope_stack, qname_stack, class_stack, bindings_stack)?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // import a.b, import a as x
        "import_statement" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let stripped = raw.trim_start_matches("import").trim();
            for part in stripped.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let (module_path, alias) = match part.split_once(" as ") {
                    Some((m, a)) => (m.trim(), Some(a.trim().to_string())),
                    None => (part, None),
                };
                parsed.push_import(graphdb::rows::ImportRow {
                    module_path: module_path.to_string(),
                    symbol_name: None,
                    alias,
                    is_wildcard: false,
                    is_reexport: false,
                    line,
                });
            }
        }

        // from X import Y, Z as W, *
        "import_from_statement" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let is_reexport = file_path.ends_with("__init__.py");
            if let Some((from_part, import_part)) = raw.split_once(" import ") {
                let module_path = from_part.trim_start_matches("from").trim().to_string();
                let import_part = import_part.trim().trim_matches(|c| c == '(' || c == ')');
                for item in import_part.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    if item == "*" {
                        parsed.push_import(graphdb::rows::ImportRow {
                            module_path: module_path.clone(),
                            symbol_name: None,
                            alias: None,
                            is_wildcard: true,
                            is_reexport,
                            line,
                        });
                    } else {
                        let (sym, alias) = match item.split_once(" as ") {
                            Some((s, a)) => (s.trim(), Some(a.trim().to_string())),
                            None => (item, None),
                        };
                        parsed.push_import(graphdb::rows::ImportRow {
                            module_path: module_path.clone(),
                            symbol_name: Some(sym.to_string()),
                            alias,
                            is_wildcard: false,
                            is_reexport,
                            line,
                        });
                    }
                }
            }
        }

        // Lightweight receiver-type inference: `adapter = HTTPAdapter()`
        "assignment" => {
            if let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) {
                if left.kind() == "identifier" && right.kind() == "call" {
                    if let Some(ctor_node) = right.child_by_field_name("function") {
                        let ctor = node_text(ctor_node, source);
                        if let Some(scope) = bindings_stack.last_mut() {
                            binding::record_constructor(scope, &node_text(left, source), &ctor);
                        }
                    }
                }
            }
        }

        // Call sites → unresolved refs for the resolver.
        "call" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw_symbol = binding::rewrite_receiver(node_text(func_node, source), bindings_stack);
                let line = node.start_position().row as i64 + 1;
                if let Some(src_id) = scope_stack.last() {
                    let enclosing_class = class_stack
                        .iter()
                        .rev()
                        .find_map(|c| c.as_deref())
                        .map(str::to_string);
                    parsed.push_ref(RefRow {
                        src_id: src_id.clone(),
                        raw_symbol,
                        kind: kinds::REF_CALLS,
                        line,
                        enclosing_class,
                    });
                }
            }
        }

        _ => {}
    }

    walk_children(parsed, node, source, file_path, scope_stack, qname_stack, class_stack, bindings_stack)
}

#[allow(clippy::too_many_arguments)]
fn walk_children(
    parsed: &mut ParsedFile,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
    bindings_stack: &mut BindingStack,
) -> Result<()> {
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            walk_node(parsed, child, source, file_path, scope_stack, qname_stack, class_stack, bindings_stack)?;
        }
    }
    Ok(())
}

fn extract_base_classes(
    parsed: &mut ParsedFile,
    file_path: &str,
    class_id: &str,
    bases_node: Node,
    source: &[u8],
) {
    let line = bases_node.start_position().row as i64 + 1;
    for i in 0..bases_node.named_child_count() {
        if let Some(base) = bases_node.named_child(i as u32) {
            if base.kind() == "keyword_argument" {
                continue; // metaclass=… and friends are not base classes
            }
            let base_text = node_text(base, source);
            if base_text.is_empty() || base_text == "object" {
                continue;
            }
            parsed.push_ref(RefRow {
                src_id: class_id.to_string(),
                raw_symbol: base_text,
                kind: kinds::REF_INHERITS,
                line,
                enclosing_class: None,
            });
        }
    }
    let _ = file_path;
}

fn node_row(
    id: &str,
    kind: &'static str,
    name: &str,
    qname: &str,
    node: Node,
    source: &[u8],
) -> NodeRow {
    NodeRow {
        id: id.to_string(),
        kind,
        name: name.to_string(),
        qualified_name: qname.to_string(),
        start_line: node.start_position().row as i64 + 1,
        end_line: node.end_position().row as i64 + 1,
        start_byte: node.start_byte() as i64,
        end_byte: node.end_byte() as i64,
        kb_l0_sig: extract_signature(node, source),
        kb_l1_contract: extract_docstring(node, source),
    }
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn extract_signature(node: Node, source: &[u8]) -> String {
    node_text(node, source)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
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
                    .trim_start_matches(|c| matches!(c, 'r' | 'b' | 'f' | 'u'))
                    .trim_matches(|c| c == '"' || c == '\'')
                    .trim()
                    .to_string();
            }
        }
    }
    String::new()
}
