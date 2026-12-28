//! Rust parser → `ParsedFile` rows (tree-sitter-rust). Node kinds mirror the
//! shared registry: struct/enum/trait → `class`, functions and methods →
//! `func`; `use` declarations → import rows; call expressions → unresolved refs
//! (macro invocations containing `!` skipped). No SQL lives here.

use anyhow::Result;
use graphdb::rows::{ImportRow, NodeRow, ParsedFile, RefRow};
use lang::{LANGUAGE_RUST, kinds};
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

pub fn parse_rust_file(file_path: &str, source: &[u8]) -> Result<ParsedFile> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;

    let mut parsed = ParsedFile::new(file_path, LANGUAGE_RUST, source);
    let Some(tree) = parser.parse(source, None) else {
        parsed.has_parse_error = true;
        return Ok(parsed);
    };
    parsed.has_parse_error = tree.root_node().has_error();

    // Module qualified name from the file path: src/foo/bar.rs → foo::bar
    let mod_qname = file_path
        .trim_end_matches(".rs")
        .trim_start_matches("src/")
        .replace('/', "::");

    let mut scope_stack: Vec<String> = vec![format!("file::{file_path}")];
    let mut qname_stack: Vec<String> = vec![mod_qname];
    let mut class_stack: Vec<Option<String>> = vec![];
    let known_types = declared_type_ids(tree.root_node(), source, file_path);

    walk_node(
        &mut parsed,
        tree.root_node(),
        source,
        file_path,
        &mut scope_stack,
        &mut qname_stack,
        &mut class_stack,
        &known_types,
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
    known_types: &HashSet<String>,
) -> Result<()> {
    match node.kind() {
        // struct / enum / trait → class
        "struct_item" | "enum_item" | "trait_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}::{name}", qname_stack.join("::"));
                let id = format!("{file_path}::{name}");
                parsed.push_node(node_row(
                    &id,
                    kinds::NODE_CLASS,
                    &name,
                    &qname,
                    node,
                    source,
                ));

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));

                recurse(
                    parsed,
                    node,
                    source,
                    file_path,
                    scope_stack,
                    qname_stack,
                    class_stack,
                    known_types,
                )?;

                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // impl blocks are scopes for methods, not named nodes themselves.
        "impl_item" => {
            let impl_type = node
                .child_by_field_name("type")
                .map(|n| node_text(n, source))
                .unwrap_or_else(|| "impl".to_string());
            let type_name = rust_type_name(&impl_type);
            if let Some(trait_node) = node.child_by_field_name("trait") {
                let trait_name = rust_type_name(&node_text(trait_node, source));
                let target_id = format!("{file_path}::{type_name}");
                if !trait_name.is_empty() && known_types.contains(&target_id) {
                    parsed.push_ref(RefRow {
                        src_id: target_id,
                        raw_symbol: trait_name,
                        kind: kinds::REF_INHERITS,
                        line: node.start_position().row as i64 + 1,
                        enclosing_class: None,
                    });
                }
            }
            scope_stack.push(format!("{file_path}::{type_name}"));
            qname_stack.push(type_name.clone());
            class_stack.push(Some(type_name));

            recurse(
                parsed,
                node,
                source,
                file_path,
                scope_stack,
                qname_stack,
                class_stack,
                known_types,
            )?;

            class_stack.pop();
            qname_stack.pop();
            scope_stack.pop();
            return Ok(());
        }

        // fn items → func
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
                parsed.push_node(node_row(&id, kinds::NODE_FUNC, &name, &qname, node, source));

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None);

                recurse(
                    parsed,
                    node,
                    source,
                    file_path,
                    scope_stack,
                    qname_stack,
                    class_stack,
                    known_types,
                )?;

                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // use declarations → imports rows
        "use_declaration" => {
            let line = node.start_position().row as i64 + 1;
            let raw = node_text(node, source);
            let path_str = raw.trim_start_matches("use").trim_end_matches(';').trim();
            if let Some((module, sym)) = path_str.rsplit_once("::") {
                let sym = sym.trim_matches(|c| c == '{' || c == '}').trim();
                for s in sym.split(',') {
                    let s = s.trim();
                    if s.is_empty() || s == "*" {
                        continue;
                    }
                    let (sym_name, alias) = match s.split_once(" as ") {
                        Some((a, b)) => (a.trim(), Some(b.trim().to_string())),
                        None => (s, None),
                    };
                    parsed.push_import(ImportRow {
                        module_path: module.to_string(),
                        symbol_name: Some(sym_name.to_string()),
                        alias,
                        is_wildcard: false,
                        is_reexport: false,
                        line,
                    });
                }
            } else {
                parsed.push_import(ImportRow {
                    module_path: path_str.to_string(),
                    symbol_name: None,
                    alias: None,
                    is_wildcard: false,
                    is_reexport: false,
                    line,
                });
            }
        }

        // Call expressions → unresolved refs (macros with `!` skipped)
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw = node_text(func_node, source);
                let line = node.start_position().row as i64 + 1;
                if let Some(src_id) = scope_stack.last()
                    && !raw.contains('!')
                {
                    let enclosing = class_stack
                        .iter()
                        .rev()
                        .find_map(|c| c.as_deref())
                        .map(str::to_string);
                    parsed.push_ref(RefRow {
                        src_id: src_id.clone(),
                        raw_symbol: raw,
                        kind: kinds::REF_CALLS,
                        line,
                        enclosing_class: enclosing,
                    });
                }
            }
        }

        _ => {}
    }

    recurse(
        parsed,
        node,
        source,
        file_path,
        scope_stack,
        qname_stack,
        class_stack,
        known_types,
    )
}

#[allow(clippy::too_many_arguments)]
fn recurse(
    parsed: &mut ParsedFile,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
    qname_stack: &mut Vec<String>,
    class_stack: &mut Vec<Option<String>>,
    known_types: &HashSet<String>,
) -> Result<()> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(
            parsed,
            child,
            source,
            file_path,
            scope_stack,
            qname_stack,
            class_stack,
            known_types,
        )?;
    }
    Ok(())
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
        kb_l0_sig: first_line(node, source),
        kb_l1_contract: extract_doc_comment(node, source),
    }
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn rust_type_name(type_text: &str) -> String {
    type_text
        .split('<')
        .next()
        .unwrap_or(type_text)
        .trim()
        .rsplit("::")
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn declared_type_ids(root: Node, source: &[u8], file_path: &str) -> HashSet<String> {
    fn visit(node: Node, source: &[u8], file_path: &str, ids: &mut HashSet<String>) {
        if matches!(node.kind(), "struct_item" | "enum_item" | "trait_item")
            && let Some(name_node) = node.child_by_field_name("name")
        {
            ids.insert(format!("{file_path}::{}", node_text(name_node, source)));
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            visit(child, source, file_path, ids);
        }
    }

    let mut ids = HashSet::new();
    visit(root, source, file_path, &mut ids);
    ids
}

fn first_line(node: Node, source: &[u8]) -> String {
    node_text(node, source)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn extract_doc_comment(node: Node, source: &[u8]) -> String {
    // `///` doc comments arrive as preceding line_comment siblings.
    let mut result = Vec::new();
    let Some(parent) = node.parent() else {
        return String::new();
    };
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.id() == node.id() {
            break;
        }
        if child.kind() == "line_comment" {
            let text = node_text(child, source);
            if let Some(comment) = text.strip_prefix("///") {
                result.push(comment.trim().to_string());
            } else {
                result.clear();
            }
        } else if !matches!(child.kind(), "attribute_item" | "visibility_modifier") {
            result.clear();
        }
    }
    result.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_trait_implementations_emit_inheritance_refs() {
        let source = b"
impl Displayable for Widget {}
trait Displayable {}
struct Widget;
";
        let parsed = parse_rust_file("src/widget.rs", source).unwrap();
        let implementation = parsed
            .refs()
            .iter()
            .find(|reference| reference.kind == kinds::REF_INHERITS)
            .expect("trait implementation should emit an inheritance ref");

        assert_eq!(implementation.src_id, "src/widget.rs::Widget");
        assert_eq!(implementation.raw_symbol, "Displayable");
        assert_eq!(implementation.line, 2);
    }

    #[test]
    fn rust_inherent_impl_does_not_emit_inheritance_ref() {
        let parsed = parse_rust_file(
            "src/widget.rs",
            b"struct Widget;\nimpl Widget { fn draw(&self) {} }\n",
        )
        .unwrap();
        assert!(
            parsed
                .refs()
                .iter()
                .all(|reference| reference.kind != kinds::REF_INHERITS)
        );
    }
}
