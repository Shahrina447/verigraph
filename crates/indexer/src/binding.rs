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

/// Rewrite a call receiver into a resolvable qualified name.
///
/// Cases handled (in order):
///
/// 1. `var.method` where `var` is in the binding stack as `Type`:
///    → `Type.method`
///
/// 2. `self.field.method` (or `cls.field.method`) where `field` is in the
///    binding stack as `FieldType`:
///    → `FieldType.method`
///    This covers Django/HA patterns like `self.coordinator.async_refresh()`.
///
/// 3. Everything else: returned unchanged for the resolver to handle via
///    `enclosing_class` and import-based lookup.
pub fn rewrite_receiver(raw_symbol: String, stack: &BindingStack) -> String {
    // Case 1: `head.tail` where `head` is a bound variable.
    if let Some((head, tail)) = raw_symbol.split_once('.')
        && let Some(ty) = lookup(stack, head) {
            return format!("{ty}.{tail}");
        }

    // Case 2: `self.field.rest` or `cls.field.rest` — head is self/cls,
    // so look up the next segment (`field`) in the binding stack.
    if let Some(without_self) = raw_symbol
        .strip_prefix("self.")
        .or_else(|| raw_symbol.strip_prefix("cls."))
    {
        if let Some((field, rest)) = without_self.split_once('.')
            && let Some(ty) = lookup(stack, field) {
                return format!("{ty}.{rest}");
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
