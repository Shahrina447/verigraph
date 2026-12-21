//! Shared receiver-type inference helpers for every parser that tracks local
//! `variable -> constructor` bindings. Previously each language reimplemented
//! this lookup and raw-symbol rewrite inline.

use std::collections::HashMap;

pub type Bindings = HashMap<String, String>;
pub type BindingStack = Vec<Bindings>;

/// Find the innermost binding for `name` across the scope stack.
pub fn lookup<'a>(stack: &'a BindingStack, name: &str) -> Option<&'a str> {
    stack
        .iter()
        .rev()
        .find_map(|scope| scope.get(name).map(String::as_str))
}

/// Rewrite `var.method` (any attribute chain rooted at a bound variable) into
/// `InferredType.method` so the resolver can target the class-method node.
pub fn rewrite_receiver(raw_symbol: String, stack: &BindingStack) -> String {
    if let Some((head, tail)) = raw_symbol.split_once('.') {
        if let Some(ty) = lookup(stack, head) {
            return format!("{ty}.{tail}");
        }
    }
    raw_symbol
}

/// Record `name = Constructor(...)`-style bindings (Python assignment heads and
/// TS/JS `new` expressions funnel through the same policy).
pub fn record_constructor(scope: &mut Bindings, name: &str, constructor: &str) {
    let tail = constructor.rsplit('.').next().unwrap_or(constructor);
    let starts_upper = tail
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase());
    // Store the full constructor expression (may be module-qualified) so the
    // resolver can still route imported classes; the uppercase check only
    // guards the final identifier.
    if starts_upper && !tail.is_empty() && !constructor.is_empty() {
        scope.insert(name.to_string(), constructor.to_string());
    }
}
