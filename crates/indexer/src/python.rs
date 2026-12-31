//! Python parser → `ParsedFile` rows. No SQL lives here: the index paths hand
//! the returned buffer to `graphdb::rows::write_parsed_file`.

use anyhow::Result;
use graphdb::rows::{NodeRow, ParsedFile, RefRow};
use lang::{LANGUAGE_PYTHON, kinds};
use std::collections::HashMap;
use tree_sitter::{Node, Parser};

use crate::binding::{self, BindingStack, Bindings};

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
    let mut qname_stack: Vec<String> = vec![file_path.trim_end_matches(".py").replace('/', ".")];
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
                    &id,
                    kinds::NODE_CLASS,
                    &name,
                    &qname,
                    node,
                    source,
                ));

                // INHERITS: base classes come from the `superclasses` field.
                if let Some(bases_node) = node.child_by_field_name("superclasses") {
                    extract_base_classes(parsed, file_path, &id, bases_node, source);
                }

                scope_stack.push(id);
                qname_stack.push(name.clone());
                class_stack.push(Some(name));

                // Pre-scan the class body for `self.field: Type` and class-level
                // `field: Type` annotations so every method in this class can
                // resolve `self.field.method()` calls, regardless of which method
                // defines the annotation. These go into the class-scope frame so
                // they are visible to all nested method bindings via stack lookup.
                let mut class_bindings: Bindings = HashMap::new();
                if let Some(body) = node.child_by_field_name("body") {
                    collect_class_field_annotations(body, source, &mut class_bindings);
                }
                bindings_stack.push(class_bindings);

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
            if !decorator_text.is_empty()
                && let Some(src_id) = scope_stack.last()
            {
                parsed.push_ref(RefRow {
                    src_id: src_id.clone(),
                    raw_symbol: decorator_text,
                    kind: kinds::REF_CALLS,
                    line: node.start_position().row as i64 + 1,
                    enclosing_class: class_stack
                        .iter()
                        .rev()
                        .find_map(|c| c.as_deref())
                        .map(str::to_string),
                });
            }
            return Ok(());
        }

        "decorated_definition" | "function_definition" | "async_function_definition" => {
            if kind == "decorated_definition" {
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

                // Build bindings from typed parameters so that calls like
                // `adapter.send()` where `adapter: HTTPAdapter` resolve
                // correctly without needing an assignment in the function body.
                // Also records `self`/`cls` annotated params for methods.
                let mut fn_bindings: Bindings = HashMap::new();
                if let Some(params_node) = node.child_by_field_name("parameters") {
                    extract_param_type_bindings(params_node, source, &mut fn_bindings);
                }
                bindings_stack.push(fn_bindings);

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

        // Constructor binding: `adapter = HTTPAdapter()`
        // Annotated assignment: `adapter: HTTPAdapter` or `self.field: Type = val`
        //
        // Both share the `assignment` node in tree-sitter-python.
        // - Constructor: left=identifier, right=call, no type field
        // - Annotation:  left=identifier|attribute, type=Type, right optional
        "assignment" => {
            let left = node.child_by_field_name("left");
            let right = node.child_by_field_name("right");
            let type_field = node.child_by_field_name("type");

            if let Some(type_node) = type_field {
                // Annotated: record name→Type binding
                let type_text = node_text(type_node, source);
                let bare_type = extract_bare_type(&type_text);
                if !bare_type.is_empty()
                    && bare_type
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                    && let Some(left_node) = left
                {
                    let var_name = match left_node.kind() {
                        "identifier" => node_text(left_node, source),
                        "attribute" => left_node
                            .child_by_field_name("attribute")
                            .map(|n| node_text(n, source))
                            .unwrap_or_default(),
                        _ => String::new(),
                    };
                    if !var_name.is_empty()
                        && let Some(scope) = bindings_stack.last_mut()
                    {
                        scope.insert(var_name, bare_type);
                    }
                }
            } else if let (Some(left_node), Some(right_node)) = (left, right) {
                // Constructor: `name = SomeClass(...)`
                if left_node.kind() == "identifier"
                    && right_node.kind() == "call"
                    && let Some(ctor_node) = right_node.child_by_field_name("function")
                {
                    let ctor = node_text(ctor_node, source);
                    if let Some(scope) = bindings_stack.last_mut() {
                        binding::record_constructor(scope, &node_text(left_node, source), &ctor);
                    }
                }
            }
        }

        // Call sites → unresolved refs for the resolver.
        "call" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                let raw_symbol =
                    binding::rewrite_receiver(node_text(func_node, source), bindings_stack);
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

/// Pre-scan a class body to collect `self.field: Type` and `field: Type`
/// annotated assignments — both at class level and inside any method body.
/// Results go into the class-scope binding frame so all sibling methods
/// can resolve `self.field.method()` calls.
fn collect_class_field_annotations(body: Node, source: &[u8], bindings: &mut Bindings) {
    for i in 0..body.named_child_count() {
        let Some(stmt) = body.named_child(i as u32) else {
            continue;
        };
        match stmt.kind() {
            // Class-level: `field: Type` or `field: Type = default`
            // In tree-sitter-python, annotated assignments use the `assignment`
            // node with an optional `type` field. The assignment is wrapped in
            // an `expression_statement` as a direct child of the class block.
            "expression_statement" => {
                if let Some(inner) = stmt.named_child(0)
                    && inner.kind() == "assignment"
                {
                    record_annotated_assignment(inner, source, bindings);
                }
            }
            "assignment" => {
                record_annotated_assignment(stmt, source, bindings);
            }
            // Method body: scan for `self.field: Type = ...`
            "function_definition" | "async_function_definition" => {
                if let Some(fn_body) = stmt.child_by_field_name("body") {
                    scan_method_body_for_annotations(fn_body, source, bindings);
                }
            }
            "decorated_definition" => {
                // Find the inner def
                for j in 0..stmt.named_child_count() {
                    let Some(inner) = stmt.named_child(j as u32) else {
                        continue;
                    };
                    if (inner.kind() == "function_definition"
                        || inner.kind() == "async_function_definition")
                        && let Some(fn_body) = inner.child_by_field_name("body")
                    {
                        scan_method_body_for_annotations(fn_body, source, bindings);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Scan a method body (one level deep) for `self.field: Type` assignments.
fn scan_method_body_for_annotations(body: Node, source: &[u8], bindings: &mut Bindings) {
    for i in 0..body.named_child_count() {
        let Some(stmt) = body.named_child(i as u32) else {
            continue;
        };
        // Annotated assignments land as `assignment` inside `expression_statement`.
        let target = if stmt.kind() == "expression_statement" {
            stmt.named_child(0)
        } else if stmt.kind() == "assignment" {
            Some(stmt)
        } else {
            None
        };
        if let Some(node) = target
            && node.kind() == "assignment"
        {
            record_annotated_assignment(node, source, bindings);
            record_constructor_assignment(node, source, bindings);
        }
    }
}

fn record_constructor_assignment(node: Node, source: &[u8], bindings: &mut Bindings) {
    if node.child_by_field_name("type").is_some() {
        return;
    }
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    let Some(right) = node.child_by_field_name("right") else {
        return;
    };
    if right.kind() != "call" {
        return;
    }
    let Some(function) = right.child_by_field_name("function") else {
        return;
    };
    let constructor = node_text(function, source);
    let name = match left.kind() {
        "identifier" => node_text(left, source),
        "attribute" => left
            .child_by_field_name("attribute")
            .map(|node| node_text(node, source))
            .unwrap_or_default(),
        _ => String::new(),
    };
    if !name.is_empty() {
        binding::record_constructor(bindings, &name, &constructor);
    }
}

/// Record a binding from one `assignment` node that has a `type` field
/// (tree-sitter-python's annotated assignment form: `x: Type` or `x: Type = val`).
fn record_annotated_assignment(node: Node, source: &[u8], bindings: &mut Bindings) {
    let Some(type_node) = node.child_by_field_name("type") else {
        return;
    };
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    let type_text = node_text(type_node, source);
    let bare_type = extract_bare_type(&type_text);
    if bare_type.is_empty()
        || !bare_type
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    {
        return;
    }
    let var_name = match left.kind() {
        "identifier" => node_text(left, source),
        "attribute" => left
            .child_by_field_name("attribute")
            .map(|n| node_text(n, source))
            .unwrap_or_default(),
        _ => return,
    };
    if !var_name.is_empty() {
        bindings.insert(var_name, bare_type);
    }
}

/// Extract type bindings from a function's parameter list.
///
/// Handles:
/// - `def foo(adapter: HTTPAdapter)` → `adapter → HTTPAdapter`
/// - `def foo(items: List[Request])` → `items → Request` (inner type)
/// - `def __init__(self, session: Session)` → `session → Session`
/// - `def foo(x: Optional[Adapter] = None)` → `x → Adapter`
///
/// Only records names whose type annotation resolves to a capitalized
/// (likely-class) identifier, using `extract_bare_type` to unwrap generics.
fn extract_param_type_bindings(params_node: Node, source: &[u8], bindings: &mut Bindings) {
    for i in 0..params_node.named_child_count() {
        let Some(param) = params_node.named_child(i as u32) else {
            continue;
        };
        // typed_parameter: (identifier) type: (type)
        // typed_default_parameter: (identifier) type: (type) value: ...
        if param.kind() != "typed_parameter" && param.kind() != "typed_default_parameter" {
            continue;
        }
        let Some(type_node) = param.child_by_field_name("type") else {
            continue;
        };
        // The identifier is the first named child that is itself an identifier.
        let Some(name_node) = (0..param.named_child_count())
            .filter_map(|j| param.named_child(j as u32))
            .find(|n| n.kind() == "identifier")
        else {
            continue;
        };
        let param_name = node_text(name_node, source);
        // Skip `self` and `cls` — they don't need a binding; the resolver
        // handles them via enclosing_class already.
        if param_name == "self" || param_name == "cls" {
            continue;
        }
        let type_text = node_text(type_node, source);
        let bare = extract_bare_type(&type_text);
        if !bare.is_empty() && bare.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            bindings.insert(param_name, bare);
        }
    }
}

/// Strip generic wrappers to get the core class name.
///
/// `Optional[HTTPAdapter]`  → `HTTPAdapter`
/// `List[Request]`          → `Request`
/// `Dict[str, Session]`     → `Session`  (last type arg, heuristic)
/// `Union[A, B]`            → `` (ambiguous — skip)
/// `HTTPAdapter`            → `HTTPAdapter`
fn extract_bare_type(type_text: &str) -> String {
    let t = type_text.trim();
    // No brackets → return as-is if it looks like a class name.
    if !t.contains('[') {
        return t.split('.').next_back().unwrap_or(t).to_string();
    }
    // Extract the content inside the outermost brackets.
    let Some(open) = t.find('[') else {
        return String::new();
    };
    let inner = t[open + 1..].trim_end_matches(']').trim();

    // Split by comma to get individual type args.
    let args: Vec<&str> = inner.split(',').map(str::trim).collect();

    // `Optional[X]` has one arg — unwrap recursively.
    if args.len() == 1 {
        return extract_bare_type(args[0]);
    }

    // `Union[A, B]` or `Dict[K, V]` — only use if exactly one arg is uppercase.
    let candidates: Vec<String> = args
        .iter()
        .map(|a| extract_bare_type(a))
        .filter(|a| !a.is_empty() && a.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
        .collect();
    if candidates.len() == 1 {
        return candidates.into_iter().next().unwrap();
    }
    // Ambiguous — don't guess.
    String::new()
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
    if first_stmt.kind() == "expression_statement"
        && let Some(expr) = first_stmt.named_child(0)
        && expr.kind() == "string"
    {
        return node_text(expr, source)
            .trim_start_matches(['r', 'b', 'f', 'u'])
            .trim_matches(|c| c == '"' || c == '\'')
            .trim()
            .to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &[u8]) -> ParsedFile {
        parse_python_file("src/test.py", src).unwrap()
    }

    fn refs(src: &[u8]) -> Vec<String> {
        parse(src)
            .refs()
            .iter()
            .map(|r| r.raw_symbol.clone())
            .collect()
    }

    // --- type-annotation receiver inference (P1 fix) ---

    #[test]
    fn typed_parameter_resolves_method_call() {
        // `adapter: HTTPAdapter` as a function param → `adapter.send()` rewrites
        let src = b"\
class HTTPAdapter:
    def send(self): pass

def run(adapter: HTTPAdapter):
    adapter.send()
";
        let r = refs(src);
        assert!(
            r.iter().any(|s| s == "HTTPAdapter.send"),
            "expected HTTPAdapter.send, got {r:?}"
        );
    }

    #[test]
    fn optional_typed_parameter_resolves_method_call() {
        let src = b"\
class Session:
    def get(self): pass

def fetch(session: Optional[Session] = None):
    session.get()
";
        let r = refs(src);
        assert!(
            r.iter().any(|s| s == "Session.get"),
            "expected Session.get from Optional[Session], got {r:?}"
        );
    }

    #[test]
    fn annotated_assignment_resolves_self_field_call() {
        // `self.coordinator: CoordinatorType` → `self.coordinator.refresh()` resolves
        let src = b"\
class CoordinatorType:
    def refresh(self): pass

class HA:
    coordinator: CoordinatorType

    def update(self):
        self.coordinator.refresh()
";
        let r = refs(src);
        assert!(
            r.iter().any(|s| s == "CoordinatorType.refresh"),
            "expected CoordinatorType.refresh, got {r:?}"
        );
    }

    #[test]
    fn annotated_assignment_in_init_resolves_field_call() {
        let src = b"\
class Engine:
    def run(self): pass

class Car:
    def __init__(self):
        self.engine: Engine = Engine()

    def drive(self):
        self.engine.run()
";
        let parsed = parse(src);
        let r: Vec<String> = parsed.refs().iter().map(|r| r.raw_symbol.clone()).collect();
        // Also dump all assignment nodes to understand what tree-sitter gives us
        assert!(
            r.iter().any(|s| s == "Engine.run"),
            "expected Engine.run from annotated self.engine in __init__. All refs: {r:?}"
        );
    }

    #[test]
    fn constructor_assignment_in_init_resolves_field_call() {
        let src = b"\
class Redis:
    def get(self, key): pass

class Session:
    def __init__(self):
        self.client = Redis()

    def get(self, key): pass

    def run(self):
        self.client.get(\"k\")";
        let parsed = parse_python_file("a.py", src).unwrap();
        let refs: Vec<String> = parsed.refs().iter().map(|r| r.raw_symbol.clone()).collect();
        assert!(
            refs.iter().any(|symbol| symbol == "Redis.get"),
            "constructor-bound field call should resolve to Redis.get, refs: {refs:?}"
        );
        assert!(
            !refs.iter().any(|symbol| symbol == "self.client.get"),
            "constructor-bound field call should not remain raw"
        );
    }

    #[test]
    fn extract_bare_type_unwraps_generics() {
        assert_eq!(extract_bare_type("HTTPAdapter"), "HTTPAdapter");
        assert_eq!(extract_bare_type("Optional[HTTPAdapter]"), "HTTPAdapter");
        assert_eq!(extract_bare_type("List[Request]"), "Request");
        assert_eq!(extract_bare_type("Optional[List[Session]]"), "Session");
        // Union with two class types — ambiguous, should return empty
        assert_eq!(extract_bare_type("Union[A, B]"), "");
        // Dict[str, Session] — only Session is uppercase
        assert_eq!(extract_bare_type("Dict[str, Session]"), "Session");
        // Lowercase type only — should not bind
        assert_eq!(extract_bare_type("int"), "int");
    }

    #[test]
    fn untyped_params_do_not_produce_spurious_bindings() {
        // Plain `def foo(x):` should not create a binding for x
        let src = b"\
class Widget:
    def paint(self): pass

def process(x):
    x.paint()
";
        let r = refs(src);
        // x.paint() should NOT be rewritten — no type annotation
        assert!(
            !r.iter().any(|s| s == "Widget.paint"),
            "should not resolve untyped param, got {r:?}"
        );
    }
}
