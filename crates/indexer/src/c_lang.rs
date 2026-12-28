//! C parser → `ParsedFile` rows (tree-sitter-c). Node-kind mapping matches the
//! shared registry: `function_definition` → func; `struct_specifier`,
//! `union_specifier`, `enum_specifier`, and typedef'd types → class;
//! `preproc_include` local string headers → import rows (system `<...>`
//! includes are skipped); `call_expression` sites → unresolved refs.
//!
//! Deliberately excluded: `preproc_def` / `preproc_function_def` macros (not
//! call-graph symbols) and bare header prototypes (declarations without
//! bodies), so a symbol has exactly one node — its definition — and header/
//! source pairing is handled by the resolver's sibling-`.c` candidate.

use anyhow::Result;
use graphdb::rows::{ImportRow, NodeRow, ParsedFile, RefRow};
use lang::{LANGUAGE_C, kinds};
use tree_sitter::{Node, Parser};

pub fn parse_c_file(file_path: &str, source: &[u8]) -> Result<ParsedFile> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_c::LANGUAGE.into())?;

    let mut parsed = ParsedFile::new(file_path, LANGUAGE_C, source);
    let Some(tree) = parser.parse(source, None) else {
        parsed.has_parse_error = true;
        return Ok(parsed);
    };
    parsed.has_parse_error = tree.root_node().has_error();

    let mut scope_stack: Vec<String> = vec![format!("file::{file_path}")];
    walk_node(
        &mut parsed,
        tree.root_node(),
        source,
        file_path,
        &mut scope_stack,
    )?;
    Ok(parsed)
}

fn walk_node(
    parsed: &mut ParsedFile,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
) -> Result<()> {
    match node.kind() {
        // ── Definitions → func ────────────────────────────────────────────
        // function_definition: [type] declarator: (function_declarator
        //   declarator: (pointer_declarator? identifier)) body
        "function_definition" => {
            let Some(name) = function_definition_name(node, source) else {
                return walk_children(parsed, node, source, file_path, scope_stack);
            };
            let id = format!("{file_path}::{name}");
            let qname = format!("{file_path}.{name}");
            parsed.push_node(NodeRow {
                id: id.clone(),
                kind: kinds::NODE_FUNC,
                name: name.clone(),
                qualified_name: qname,
                start_line: node.start_position().row as i64 + 1,
                end_line: node.end_position().row as i64 + 1,
                start_byte: node.start_byte() as i64,
                end_byte: node.end_byte() as i64,
                kb_l0_sig: first_line(node, source),
                kb_l1_contract: preceding_comment(node, source),
            });
            scope_stack.push(id);
            walk_children(parsed, node, source, file_path, scope_stack)?;
            scope_stack.pop();
            return Ok(());
        }

        // ── Struct / union / enum specifiers → class ───────────────────────
        "struct_specifier" | "union_specifier" | "enum_specifier" => {
            // Only named, defining specifiers (with a body) become nodes;
            // anonymous or forward-declared tags stay out of the graph.
            let Some(name_node) = node.child_by_field_name("name") else {
                return walk_children(parsed, node, source, file_path, scope_stack);
            };
            if node.child_by_field_name("body").is_none() {
                return walk_children(parsed, node, source, file_path, scope_stack);
            }
            let name = node_text(name_node, source);
            push_class_node(parsed, file_path, &name, node, source);
            return walk_children(parsed, node, source, file_path, scope_stack);
        }

        // typedef struct Foo {...} Foo_t; → node named after the declarator.
        "type_definition" => {
            if let Some(name) = typedef_name(node, source) {
                push_class_node(parsed, file_path, &name, node, source);
            }
            return walk_children(parsed, node, source, file_path, scope_stack);
        }

        // ── #include "foo.h" (local) → import row ───────────────────────────
        // #include <stdio.h> (system) is skipped: it never resolves inside the
        // repository and would only pollute internal edges.
        "preproc_include" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                if path_node.kind() == "system_lib_string" {
                    return Ok(());
                }
                let include = node_text(path_node, source)
                    .trim()
                    .trim_matches(|c| c == '"' || c == '<' || c == '>')
                    .to_string();
                if !include.is_empty() {
                    let line = node.start_position().row as i64 + 1;
                    parsed.push_import(ImportRow {
                        module_path: include,
                        symbol_name: None,
                        alias: None,
                        is_wildcard: false,
                        is_reexport: false,
                        line,
                    });
                }
            }
            return Ok(());
        }

        // ── Call sites → unresolved refs ───────────────────────────────────
        // function field text covers direct identifier calls and
        // function-pointer/member calls (obj->cb) alike; the resolver's
        // bare-name path handles both against file-local then imported defs.

        // Struct-field initialiser with function pointer: `.cb = handler` or
        // `.cb = (void *)handler` — emit a CALL_REFERENCE so the handler shows
        // up as referenced even though it isn't directly invoked here.
        "initializer_list" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "initializer_pair"
                    && let Some(val) = child.child_by_field_name("value")
                {
                    let sym = node_text(val, source);
                    let bare = sym
                        .trim_start_matches("(void *)")
                        .trim_start_matches("(void*)")
                        .trim();
                    if !bare.is_empty()
                        && bare
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                        && let Some(src_id) = scope_stack.last()
                    {
                        parsed.push_ref(RefRow {
                            src_id: src_id.clone(),
                            raw_symbol: bare.to_string(),
                            kind: kinds::REF_CALLS,
                            line: child.start_position().row as i64 + 1,
                            enclosing_class: None,
                        });
                    }
                }
            }
            return walk_children(parsed, node, source, file_path, scope_stack);
        }

        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw_symbol = node_text(func_node, source);
                if !raw_symbol.is_empty() {
                    let line = node.start_position().row as i64 + 1;
                    if let Some(src_id) = scope_stack.last() {
                        parsed.push_ref(RefRow {
                            src_id: src_id.clone(),
                            raw_symbol,
                            kind: kinds::REF_CALLS,
                            line,
                            enclosing_class: None,
                        });
                    }
                }
            }
            return walk_children(parsed, node, source, file_path, scope_stack);
        }

        _ => {}
    }
    walk_children(parsed, node, source, file_path, scope_stack)
}

fn walk_children(
    parsed: &mut ParsedFile,
    node: Node,
    source: &[u8],
    file_path: &str,
    scope_stack: &mut Vec<String>,
) -> Result<()> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(parsed, child, source, file_path, scope_stack)?;
    }
    Ok(())
}

/// Descent through pointer/function declarators to the inner identifier:
/// `int foo(...)` → foo; `static char *bar(...)` → bar.
fn function_definition_name(node: Node, source: &[u8]) -> Option<String> {
    let mut declarator = node.child_by_field_name("declarator")?;
    loop {
        match declarator.kind() {
            "function_declarator" | "pointer_declarator" | "parenthesized_declarator" => {
                declarator = declarator.child_by_field_name("declarator")?;
            }
            "identifier" | "field_identifier" => {
                let name = node_text(declarator, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
}

/// typedef declarator name for `typedef struct {...} name_t;`
fn typedef_name(node: Node, source: &[u8]) -> Option<String> {
    let mut declarator = node.child_by_field_name("declarator")?;
    while declarator.kind() == "pointer_declarator" {
        declarator = declarator.child_by_field_name("declarator")?;
    }
    if declarator.kind() == "type_identifier" {
        let name = node_text(declarator, source);
        return (!name.is_empty()).then_some(name);
    }
    None
}

fn push_class_node(
    parsed: &mut ParsedFile,
    file_path: &str,
    name: &str,
    node: Node,
    source: &[u8],
) {
    parsed.push_node(NodeRow {
        id: format!("{file_path}::{name}"),
        kind: kinds::NODE_CLASS,
        name: name.to_string(),
        qualified_name: format!("{file_path}.{name}"),
        start_line: node.start_position().row as i64 + 1,
        end_line: node.end_position().row as i64 + 1,
        start_byte: node.start_byte() as i64,
        end_byte: node.end_byte() as i64,
        kb_l0_sig: first_line(node, source),
        kb_l1_contract: preceding_comment(node, source),
    });
}

fn node_text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn first_line(node: Node, source: &[u8]) -> String {
    node_text(node, source)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Compact stand-in for C doc comments: the nearest preceding `//` or `/* */`
/// block attached immediately above the definition.
fn preceding_comment(node: Node, source: &[u8]) -> String {
    let Some(prev) = node.prev_named_sibling() else {
        return String::new();
    };
    if prev.kind() != "comment" {
        return String::new();
    }
    node_text(prev, source)
        .trim_start_matches("/*")
        .trim_end_matches("*/")
        .trim_start_matches("//")
        .trim()
        .to_string()
}
