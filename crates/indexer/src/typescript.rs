//! TypeScript / TSX / JavaScript / JSX parser → `ParsedFile` rows, using the
//! dedicated tree-sitter grammars (TS + TSX + JavaScript, the latter covering
//! JSX natively). No SQL lives here.

use anyhow::Result;
use graphdb::rows::{ImportRow, NodeRow, ParsedFile, RefRow};
use lang::{LANGUAGE_JAVASCRIPT, LANGUAGE_JSX, LANGUAGE_TSX, LANGUAGE_TYPESCRIPT, kinds};
use std::collections::HashMap;
use tree_sitter::{Language, Node, Parser};

use crate::binding::{self, BindingStack};

/// Parse a module-style source file. `ext` selects both the grammar and the
/// language label from the registry-owned extension space (`ts`, `tsx`, `js`,
/// `mjs`, `cjs`, `jsx`).
pub fn parse_module_file(file_path: &str, source: &[u8], ext: &str) -> Result<ParsedFile> {
    let (language, grammar): (&'static str, Language) = match ext {
        "tsx" | "jsx" => {
            let label = if ext == "tsx" {
                LANGUAGE_TSX
            } else {
                LANGUAGE_JSX
            };
            (label, tree_sitter_typescript::LANGUAGE_TSX.into())
        }
        "js" | "mjs" | "cjs" => (LANGUAGE_JAVASCRIPT, tree_sitter_javascript::LANGUAGE.into()),
        _ => (
            LANGUAGE_TYPESCRIPT,
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ),
    };

    let mut parser = Parser::new();
    parser.set_language(&grammar)?;

    let mut parsed = ParsedFile::new(file_path, language, source);
    let Some(tree) = parser.parse(source, None) else {
        parsed.has_parse_error = true;
        return Ok(parsed);
    };
    parsed.has_parse_error = tree.root_node().has_error();

    let module_qname = file_path
        .trim_end_matches(".tsx")
        .trim_end_matches(".ts")
        .trim_end_matches(".jsx")
        .trim_end_matches(".js")
        .trim_end_matches(".mjs")
        .trim_end_matches(".cjs")
        .replace('/', ".");

    let mut scope_stack: Vec<String> = vec![format!("file::{file_path}")];
    let mut qname_stack: Vec<String> = vec![module_qname];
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
    match node.kind() {
        "class_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                parsed.push_node(node_row(
                    &id,
                    kinds::NODE_CLASS,
                    &name,
                    &qname,
                    node,
                    source,
                ));
                extract_class_heritage(parsed, file_path, &id, node, source);

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));
                bindings_stack.push(HashMap::new());

                walk_children(
                    parsed,
                    node,
                    source,
                    file_path,
                    scope_stack,
                    qname_stack,
                    class_stack,
                    bindings_stack,
                )?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // Static class property that is an arrow function:
        // `private static foo = () => { … }`  →  emit as method node
        "public_field_definition" => {
            let name_node = node.child_by_field_name("name");
            let value_node = node.child_by_field_name("value");
            if let (Some(nn), Some(vn)) = (name_node, value_node)
                && matches!(vn.kind(), "arrow_function" | "function_expression")
            {
                let method_name = node_text(nn, source);
                let parent_scope = scope_stack.last().cloned().unwrap_or_default();
                if !parent_scope.starts_with("file::") {
                    // We are inside a class body
                    let method_id = format!("{parent_scope}.{method_name}");
                    let parent_qname = qname_stack.last().cloned().unwrap_or_default();
                    let method_qname = format!("{parent_qname}.{method_name}");
                    parsed.push_node(node_row(
                        &method_id,
                        kinds::NODE_FUNC,
                        &method_name,
                        &method_qname,
                        node,
                        source,
                    ));

                    scope_stack.push(method_id);
                    qname_stack.push(method_name);
                    class_stack.push(None);
                    bindings_stack.push(HashMap::new());
                    walk_children(
                        parsed,
                        vn,
                        source,
                        file_path,
                        scope_stack,
                        qname_stack,
                        class_stack,
                        bindings_stack,
                    )?;
                    bindings_stack.pop();
                    class_stack.pop();
                    qname_stack.pop();
                    scope_stack.pop();
                    return Ok(());
                }
            }
        }

        "interface_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                parsed.push_node(node_row(
                    &id,
                    kinds::NODE_INTERFACE,
                    &name,
                    &qname,
                    node,
                    source,
                ));
                return Ok(());
            }
        }

        "type_alias_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let qname = format!("{}.{}", qname_stack.join("."), name);
                let id = format!("{file_path}::{name}");
                parsed.push_node(node_row(&id, kinds::NODE_TYPE, &name, &qname, node, source));
                return Ok(());
            }
        }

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
                parsed.push_node(node_row(&id, kinds::NODE_FUNC, &name, &qname, node, source));

                scope_stack.push(id);
                qname_stack.push(name);
                class_stack.push(None);
                bindings_stack.push(HashMap::new());

                walk_children(
                    parsed,
                    node,
                    source,
                    file_path,
                    scope_stack,
                    qname_stack,
                    class_stack,
                    bindings_stack,
                )?;

                bindings_stack.pop();
                class_stack.pop();
                qname_stack.pop();
                scope_stack.pop();
                return Ok(());
            }
        }

        // const foo = () => … / function expressions
        "lexical_declaration" => {
            for i in 0..node.named_child_count() {
                let Some(child) = node.named_child(i as u32) else {
                    continue;
                };
                if child.kind() != "variable_declarator" {
                    walk_node(
                        parsed,
                        child,
                        source,
                        file_path,
                        scope_stack,
                        qname_stack,
                        class_stack,
                        bindings_stack,
                    )?;
                    continue;
                }

                let name_node = child.child_by_field_name("name");
                let value_node = child.child_by_field_name("value");

                if let (Some(name_node), Some(value_node)) = (name_node, value_node) {
                    // Receiver inference: const svc = new UserService()
                    if name_node.kind() == "identifier"
                        && value_node.kind() == "new_expression"
                        && let Some(ctor_node) = value_node.child_by_field_name("constructor")
                    {
                        let ctor = node_text(ctor_node, source);
                        let base_ctor = ctor.split('<').next().unwrap_or(&ctor).trim().to_string();
                        if !base_ctor.is_empty()
                            && let Some(scope) = bindings_stack.last_mut()
                        {
                            binding::record_constructor(
                                scope,
                                &node_text(name_node, source),
                                &base_ctor,
                            );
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
                        parsed.push_node(node_row(
                            &id,
                            kinds::NODE_FUNC,
                            &name,
                            &qname,
                            node,
                            source,
                        ));

                        scope_stack.push(id);
                        qname_stack.push(name);
                        class_stack.push(None);
                        bindings_stack.push(HashMap::new());

                        walk_children(
                            parsed,
                            value_node,
                            source,
                            file_path,
                            scope_stack,
                            qname_stack,
                            class_stack,
                            bindings_stack,
                        )?;

                        bindings_stack.pop();
                        class_stack.pop();
                        qname_stack.pop();
                        scope_stack.pop();
                        continue;
                    }

                    // Object-literal with methods: `export const Debug = { setupInterval() {…}, … }`
                    // Each method/arrow pair becomes Debug.setupInterval (kind=func).
                    if value_node.kind() == "object" && name_node.kind() == "identifier" {
                        let obj_name = node_text(name_node, source);
                        let obj_id = format!("{file_path}::{obj_name}");
                        let obj_qname = format!("{}.{obj_name}", qname_stack.join("."));
                        // Emit the object itself as a class-like node so it appears in search
                        parsed.push_node(node_row(
                            &obj_id,
                            kinds::NODE_CLASS,
                            &obj_name,
                            &obj_qname,
                            node,
                            source,
                        ));

                        scope_stack.push(obj_id.clone());
                        qname_stack.push(obj_name.clone());
                        class_stack.push(Some(obj_name.clone()));
                        bindings_stack.push(HashMap::new());

                        // Walk object children to find method definitions and shorthand properties
                        let mut cursor = value_node.walk();
                        for obj_child in value_node.children(&mut cursor) {
                            match obj_child.kind() {
                                "method_definition" => {
                                    if let Some(key_node) = obj_child.child_by_field_name("name") {
                                        let method_name = node_text(key_node, source);
                                        let method_qname = format!("{obj_qname}.{method_name}");
                                        let method_id = format!("{obj_id}.{method_name}");
                                        parsed.push_node(node_row(
                                            &method_id,
                                            kinds::NODE_FUNC,
                                            &method_name,
                                            &method_qname,
                                            obj_child,
                                            source,
                                        ));

                                        scope_stack.push(method_id);
                                        qname_stack.push(method_name);
                                        class_stack.push(None);
                                        bindings_stack.push(HashMap::new());
                                        walk_children(
                                            parsed,
                                            obj_child,
                                            source,
                                            file_path,
                                            scope_stack,
                                            qname_stack,
                                            class_stack,
                                            bindings_stack,
                                        )?;
                                        bindings_stack.pop();
                                        class_stack.pop();
                                        qname_stack.pop();
                                        scope_stack.pop();
                                    }
                                }
                                "pair" => {
                                    // `key: () => {}` or `key: function() {}`
                                    let key_node = obj_child.child_by_field_name("key");
                                    let val_node = obj_child.child_by_field_name("value");
                                    if let (Some(kn), Some(vn)) = (key_node, val_node)
                                        && matches!(
                                            vn.kind(),
                                            "arrow_function" | "function_expression"
                                        )
                                    {
                                        let method_name = node_text(kn, source);
                                        let method_qname = format!("{obj_qname}.{method_name}");
                                        let method_id = format!("{obj_id}.{method_name}");
                                        parsed.push_node(node_row(
                                            &method_id,
                                            kinds::NODE_FUNC,
                                            &method_name,
                                            &method_qname,
                                            obj_child,
                                            source,
                                        ));

                                        scope_stack.push(method_id);
                                        qname_stack.push(method_name);
                                        class_stack.push(None);
                                        bindings_stack.push(HashMap::new());
                                        walk_children(
                                            parsed,
                                            vn,
                                            source,
                                            file_path,
                                            scope_stack,
                                            qname_stack,
                                            class_stack,
                                            bindings_stack,
                                        )?;
                                        bindings_stack.pop();
                                        class_stack.pop();
                                        qname_stack.pop();
                                        scope_stack.pop();
                                    }
                                }
                                _ => {
                                    walk_node(
                                        parsed,
                                        obj_child,
                                        source,
                                        file_path,
                                        scope_stack,
                                        qname_stack,
                                        class_stack,
                                        bindings_stack,
                                    )?;
                                }
                            }
                        }

                        bindings_stack.pop();
                        class_stack.pop();
                        qname_stack.pop();
                        scope_stack.pop();
                        continue;
                    }
                }

                // Exported const/let that is NOT a function or object:
                // `export const PRECISION = 1e-10` → emit as field: node
                // so IMPORTS edges to `file::foo.ts::field:PRECISION` resolve.
                if name_node.map(|n| n.kind() == "identifier").unwrap_or(false)
                    && let Some(nn) = name_node
                {
                    // Only emit if at module scope (not inside a function)
                    let at_module_scope = scope_stack
                        .last()
                        .map(|s| s.starts_with("file::"))
                        .unwrap_or(false);
                    if at_module_scope {
                        let name = node_text(nn, source);
                        let qname = format!("{}.{}", qname_stack.join("."), name);
                        let id = format!("{file_path}::{name}");
                        parsed.push_node(node_row(
                            &id,
                            kinds::NODE_FIELD,
                            &name,
                            &qname,
                            child,
                            source,
                        ));
                    }
                }

                walk_node(
                    parsed,
                    child,
                    source,
                    file_path,
                    scope_stack,
                    qname_stack,
                    class_stack,
                    bindings_stack,
                )?;
            }
            return Ok(());
        }

        "import_statement" => {
            extract_import_statement(parsed, file_path, node, source);
            return Ok(());
        }

        "export_statement" => {
            if node.child_by_field_name("source").is_some() {
                extract_reexport_statement(parsed, file_path, node, source);
                return Ok(());
            }
        }

        // JSX element usage: <Component /> or <Component> → CALL_REFERENCE on
        // the component name. The opening tag and self-closing tag both fire;
        // closing tags are not emitted to avoid duplicates.
        "jsx_opening_element" | "jsx_self_closing_element" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                // Skip intrinsic HTML elements (lowercase first char).
                if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    let line = node.start_position().row as i64 + 1;
                    if let Some(src_id) = scope_stack.last() {
                        parsed.push_ref(RefRow {
                            src_id: src_id.clone(),
                            raw_symbol: format!("{}{name}", lang::JSX_COMPONENT_REF_PREFIX),
                            kind: kinds::REF_CALLS,
                            line,
                            enclosing_class: class_stack
                                .iter()
                                .rev()
                                .find_map(|c| c.as_deref())
                                .map(str::to_string),
                        });
                    }
                }
            }
        }

        // Callback / higher-order function reference: items.map(normalize),
        // onClick={handleSave} — the identifier is passed as a value, not
        // called with (), so call_expression misses it.
        "identifier" => {
            // Only within expression contexts likely to be callbacks/HOF args.
            // Guard: parent must be an argument_list, jsx_expression, or
            // array literal so bare identifiers in declarations aren't recorded.
            let parent_kind = node.parent().map(|p| p.kind()).unwrap_or("");
            if matches!(parent_kind, "arguments" | "jsx_expression") {
                let name = node_text(node, source);
                // Skip keywords and very short names (loop vars, `_`, etc.)
                // and receiver-inference names (already in bindings).
                if name.len() > 2
                    && !matches!(
                        name.as_str(),
                        "null" | "true" | "false" | "this" | "undefined"
                    )
                    && let Some(src_id) = scope_stack.last()
                {
                    parsed.push_ref(RefRow {
                        src_id: src_id.clone(),
                        raw_symbol: name,
                        kind: kinds::REF_CALLS,
                        line: node.start_position().row as i64 + 1,
                        enclosing_class: class_stack
                            .iter()
                            .rev()
                            .find_map(|c| c.as_deref())
                            .map(str::to_string),
                    });
                }
            }
        }

        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                record_call_ref(
                    parsed,
                    file_path,
                    node,
                    func_node,
                    source,
                    scope_stack,
                    class_stack,
                    bindings_stack,
                );
            }
        }
        "new_expression" => {
            if let Some(ctor_node) = node.child_by_field_name("constructor") {
                record_call_ref(
                    parsed,
                    file_path,
                    node,
                    ctor_node,
                    source,
                    scope_stack,
                    class_stack,
                    bindings_stack,
                );
            }
        }

        _ => {}
    }

    walk_children(
        parsed,
        node,
        source,
        file_path,
        scope_stack,
        qname_stack,
        class_stack,
        bindings_stack,
    )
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
            walk_node(
                parsed,
                child,
                source,
                file_path,
                scope_stack,
                qname_stack,
                class_stack,
                bindings_stack,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_call_ref(
    parsed: &mut ParsedFile,
    _file_path: &str,
    call_node: Node,
    target_node: Node,
    source: &[u8],
    scope_stack: &[String],
    class_stack: &[Option<String>],
    bindings_stack: &BindingStack,
) {
    let raw_symbol = binding::rewrite_receiver(node_text(target_node, source), bindings_stack);
    if raw_symbol.is_empty() {
        return;
    }
    let line = call_node.start_position().row as i64 + 1;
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

fn extract_import_statement(parsed: &mut ParsedFile, file_path: &str, node: Node, source: &[u8]) {
    let Some(source_node) = node.child_by_field_name("source") else {
        return;
    };
    let module_path = node_text(source_node, source)
        .trim_matches(|c| c == '\'' || c == '"')
        .to_string();
    if module_path.is_empty() {
        return;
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
                // Default import: import Foo from './foo'
                "identifier" => {
                    let name = node_text(clause_item, source);
                    parsed.push_import(ImportRow {
                        module_path: module_path.clone(),
                        symbol_name: Some(name.clone()),
                        alias: Some(name),
                        is_wildcard: false,
                        is_reexport: false,
                        line,
                    });
                    inserted_any = true;
                }
                // Namespace import: import * as ns from './foo'
                "namespace_import" => {
                    let alias = clause_item
                        .named_child(0)
                        .map(|n| node_text(n, source))
                        .filter(|s| !s.is_empty());
                    parsed.push_import(ImportRow {
                        module_path: module_path.clone(),
                        symbol_name: None,
                        alias,
                        is_wildcard: true,
                        is_reexport: false,
                        line,
                    });
                    inserted_any = true;
                }
                // Named imports: import { a, b as c } from './foo'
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
                        parsed.push_import(ImportRow {
                            module_path: module_path.clone(),
                            symbol_name: Some(sym),
                            alias,
                            is_wildcard: false,
                            is_reexport: false,
                            line,
                        });
                        inserted_any = true;
                    }
                }
                _ => {}
            }
        }
    }

    // Side-effect import: import './polyfill'
    if !inserted_any {
        parsed.push_import(ImportRow {
            module_path,
            symbol_name: None,
            alias: None,
            is_wildcard: false,
            is_reexport: false,
            line,
        });
    }
    let _ = file_path;
}

fn extract_reexport_statement(
    parsed: &mut ParsedFile,
    _file_path: &str,
    node: Node,
    source: &[u8],
) {
    let Some(source_node) = node.child_by_field_name("source") else {
        return;
    };
    let module_path = node_text(source_node, source)
        .trim_matches(|c| c == '\'' || c == '"')
        .to_string();
    if module_path.is_empty() {
        return;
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
                    parsed.push_import(ImportRow {
                        module_path: module_path.clone(),
                        symbol_name: Some(sym),
                        alias,
                        is_wildcard: false,
                        is_reexport: true,
                        line,
                    });
                    inserted_any = true;
                }
            }
            "namespace_export" => {
                let alias = child
                    .named_child(0)
                    .map(|n| node_text(n, source))
                    .filter(|s| !s.is_empty());
                parsed.push_import(ImportRow {
                    module_path: module_path.clone(),
                    symbol_name: None,
                    alias,
                    is_wildcard: true,
                    is_reexport: true,
                    line,
                });
                inserted_any = true;
            }
            _ => {}
        }
    }

    // export * from './foo'
    if !inserted_any {
        parsed.push_import(ImportRow {
            module_path,
            symbol_name: None,
            alias: None,
            is_wildcard: true,
            is_reexport: true,
            line,
        });
    }
}

fn extract_class_heritage(
    parsed: &mut ParsedFile,
    _file_path: &str,
    class_id: &str,
    class_node: Node,
    source: &[u8],
) {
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
                    // Strip generic type args: Base<T> -> Base
                    let raw = node_text(target, source);
                    let base_name = raw.split('<').next().unwrap_or("").trim();
                    if !base_name.is_empty() {
                        parsed.push_ref(RefRow {
                            src_id: class_id.to_string(),
                            raw_symbol: base_name.to_string(),
                            kind: kinds::REF_INHERITS,
                            line,
                            enclosing_class: None,
                        });
                    }
                }
            }
        }
    }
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
        kb_l1_contract: extract_jsdoc(node, source),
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

fn extract_jsdoc(node: Node, source: &[u8]) -> String {
    // Check the previous sibling (or the parent's, for `export …`) for /** */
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
