use anyhow::{Context, Result, bail};
use graphdb::rows::{ImportRow, NodeRow};
use indexer::parse_file;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path};
use std::time::Instant;
use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub kind: String,
    pub file: String,
    pub line: i64,
    pub symbol: String,
    pub expected: String,
    pub actual: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationReport {
    pub status: String,
    pub diagnostics: Vec<Diagnostic>,
    pub latency_ms: f64,
    pub coverage: VerificationCoverage,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationCoverage {
    pub indexed_nodes_checked: usize,
    pub call_sites_checked: usize,
    pub status: String,
    pub message: String,
}

/// Re-parse one edited file and compare it with the live graph snapshot.
/// The indexed database is read-only here: edits are checked without mutating
/// the repository-wide index.
pub fn verify_file(
    conn: &Connection,
    repo_root: &Path,
    rel_path: &str,
) -> Result<VerificationReport> {
    let started = Instant::now();
    let rel = Path::new(rel_path);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("file_path must be a normalized path relative to the repository");
    }

    let canonical_root = repo_root
        .canonicalize()
        .with_context(|| format!("canonicalizing repository {}", repo_root.display()))?;
    let full_path = canonical_root.join(rel);
    let canonical_full_path = full_path
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", full_path.display()))?;
    canonical_full_path
        .strip_prefix(&canonical_root)
        .map_err(|_| anyhow::anyhow!("file_path escapes the repository"))?;
    let source = fs::read(&canonical_full_path)
        .with_context(|| format!("reading {}", canonical_full_path.display()))?;
    let parsed =
        parse_file(rel_path, &source).with_context(|| format!("parsing edited file {rel_path}"))?;

    let indexed = load_indexed_nodes(conn, rel_path)?;
    let indexed_imports = load_indexed_imports(conn, rel_path)?;
    let mut diagnostics = Vec::new();

    if parsed.has_parse_error {
        let syntax_errors = syntax_error_locations(rel_path, &source)?;
        if syntax_errors.is_empty() {
            diagnostics.push(Diagnostic {
                kind: "syntax_error".into(),
                file: rel_path.into(),
                line: 1,
                symbol: String::new(),
                expected: "syntactically valid source".into(),
                actual: "parser reported an error".into(),
                message: "The edited file contains a syntax error.".into(),
            });
        } else {
            diagnostics.extend(
                syntax_errors
                    .into_iter()
                    .map(|(line, kind, snippet)| Diagnostic {
                        kind: "syntax_error".into(),
                        file: rel_path.into(),
                        line,
                        symbol: String::new(),
                        expected: "syntactically valid source".into(),
                        actual: format!("{kind}: {snippet}"),
                        message: "The edited file contains a syntax error.".into(),
                    }),
            );
        }
    }

    let current_by_id: HashMap<&str, &NodeRow> =
        parsed.nodes().iter().map(|n| (n.id.as_str(), n)).collect();
    let current_nodes = parsed.nodes();
    let indexed_ids: HashSet<&str> = indexed.iter().map(|node| node.id.as_str()).collect();
    let indexed_nodes_checked = indexed.len();
    let mut call_sites_checked = 0usize;

    for old in &indexed {
        if current_by_id.contains_key(old.id.as_str()) {
            continue;
        }

        let renamed = find_renamed_symbol(old, current_nodes, &indexed_ids);
        let kind = if renamed.is_some() {
            "renamed_export"
        } else {
            "removed_callee"
        };
        let replacement = renamed.map(|n| n.name.as_str());
        let dependents = load_dependents(conn, &old.id)?;
        if dependents.is_empty() {
            diagnostics.push(Diagnostic {
                kind: kind.into(),
                file: rel_path.into(),
                line: old.start_line,
                symbol: old.name.clone(),
                expected: old.name.clone(),
                actual: replacement.unwrap_or("removed").to_string(),
                message: format!(
                    "{} '{}' no longer exists under its indexed name.",
                    if renamed.is_some() {
                        "Export"
                    } else {
                        "Callee"
                    },
                    old.name
                ),
            });
        } else {
            for dependent in dependents {
                let lines = current_reference_lines(conn, repo_root, &dependent.file, &old.name)?;
                for line in lines {
                    call_sites_checked += 1;
                    let dependent_file = dependent.file.clone();
                    diagnostics.push(Diagnostic {
                    kind: kind.into(),
                    file: dependent_file,
                    line,
                    symbol: old.name.clone(),
                    expected: old.name.clone(),
                    actual: replacement.unwrap_or("removed").to_string(),
                    message: if let Some(new_name) = replacement {
                        format!(
                            "Call or import still references renamed symbol '{}'; current name is '{new_name}'.",
                            old.name
                        )
                    } else {
                        format!("Call or import still references removed symbol '{}'.", old.name)
                    },
                });
                }
            }
        }
        continue;
    }

    for old in &indexed {
        let Some(current) = current_by_id.get(old.id.as_str()) else {
            continue;
        };
        if has_variadic_kwargs(&current.kb_l0_sig) {
            continue;
        }
        if old.kb_l0_sig == current.kb_l0_sig {
            continue;
        }
        let Some((old_required, old_max)) = signature_arity(&old.kb_l0_sig) else {
            continue;
        };
        let Some((new_required, new_max)) = signature_arity(&current.kb_l0_sig) else {
            continue;
        };
        if (old_required, old_max) == (new_required, new_max) {
            continue;
        }

        let constructor_class_id = if old.name == "__init__" {
            old.qualified_name
                .rsplit_once('.')
                .map(|(class_name, _)| class_name)
        } else {
            None
        };
        let call_sites = if let Some(class_name) = constructor_class_id {
            let _ = class_name;
            load_constructor_call_sites(conn, old)?
        } else {
            load_call_sites(conn, &old.id)?
        };

        let call_symbol = if old.name == "__init__" {
            constructor_class_id
                .unwrap_or(&old.name)
                .rsplit(['.', ':'])
                .next()
                .unwrap_or(&old.name)
        } else {
            &old.name
        };
        for dependent in call_sites {
            let symbol_for_lookup = if old.name == "__init__" {
                constructor_class_id
                    .unwrap_or(&old.name)
                    .rsplit(['.', ':'])
                    .next()
                    .unwrap_or(&old.name)
            } else {
                &old.name
            };
            let alias_name = if old.name == "__init__" {
                None
            } else {
                // Prefer an alias found in the *current* state of the caller
                // file (the caller may have renamed `as t` to `as t2`).  Fall
                // back to the baseline alias so we still find calls that used
                // the old alias name when the caller hasn't been edited yet.
                let current_alias =
                    current_import_alias(repo_root, &dependent.file, &old.name)?;
                if current_alias.is_some() {
                    current_alias
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT alias FROM verification_baseline_imports
                         WHERE file_path = ?1 AND symbol_name = ?2 AND alias IS NOT NULL",
                    )?;
                    let aliases: Vec<String> = stmt
                        .query_map(params![dependent.file.as_str(), old.name], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    aliases.first().cloned()
                }
            };
            let call_symbol_for_call_sites = alias_name.as_deref().unwrap_or(call_symbol);
            let lines = if old.name == "__init__" {
                let names = constructor_reference_names(conn, old)?;
                let mut lines = Vec::new();
                for name in names {
                    lines.extend(current_reference_lines(
                        conn,
                        repo_root,
                        &dependent.file,
                        &name,
                    )?);
                }
                lines
            } else {
                current_reference_lines(conn, repo_root, &dependent.file, symbol_for_lookup)?
            };
            for line in lines {
                call_sites_checked += 1;
                let actual = if old.name == "__init__" {
                    let dependent_at_line = Dependent {
                        file: dependent.file.clone(),
                        line,
                    };
                    call_argument_count_at_site_any(repo_root, &dependent_at_line)?
                } else {
                    let dependent_at_line = Dependent {
                        file: dependent.file.clone(),
                        line,
                    };
                    call_argument_count_at_site(
                        repo_root,
                        &dependent_at_line,
                        call_symbol_for_call_sites,
                    )?
                };
                let Some(actual) = actual else { continue };
                let was_compatible =
                    actual >= old_required && old_max.is_none_or(|max| actual <= max);
                let is_compatible =
                    actual >= new_required && new_max.is_none_or(|max| actual <= max);
                if was_compatible && !is_compatible {
                    diagnostics.push(Diagnostic {
                    kind: "arity_mismatch".into(),
                    file: dependent.file.clone(),
                        line,
                    symbol: old.name.clone(),
                    expected: format_arity(new_required, new_max),
                    actual: actual.to_string(),
                    message: format!(
                        "Call to '{}' supplies {actual} argument(s), but the edited signature requires {}.",
                        old.name,
                        format_arity(new_required, new_max)
                    ),
                });
                }
            }
        }
    }

    // Parameter renames and removals can break keyword callers even when
    // positional arity is unchanged.
    for old in &indexed {
        let Some(current) = current_by_id.get(old.id.as_str()) else {
            continue;
        };
        if has_variadic_kwargs(&current.kb_l0_sig) {
            continue;
        }
        let Some(old_params) = signature_parameters(&old.kb_l0_sig) else {
            continue;
        };
        let Some(new_params) = signature_parameters(&current.kb_l0_sig) else {
            continue;
        };
        if old_params == new_params {
            continue;
        }

        let constructor_class_id = if old.name == "__init__" {
            old.qualified_name
                .rsplit_once('.')
                .map(|(class_name, _)| class_name)
        } else {
            None
        };
        let call_sites = if let Some(class_name) = constructor_class_id {
            let _ = class_name;
            load_constructor_call_sites(conn, old)?
        } else {
            load_call_sites(conn, &old.id)?
        };
        let call_symbol = if old.name == "__init__" {
            constructor_class_id
                .unwrap_or(&old.name)
                .rsplit(['.', ':'])
                .next()
                .unwrap_or(&old.name)
        } else {
            &old.name
        };
        let alias_name = if old.name == "__init__" {
            None
        } else {
            let first_file = call_sites
                .first()
                .map(|site| site.file.as_str())
                .unwrap_or("");
            // Prefer current alias over baseline alias.
            let current = if !first_file.is_empty() {
                current_import_alias(repo_root, first_file, &old.name)?
            } else {
                None
            };
            if current.is_some() {
                current
            } else {
                let mut stmt = conn.prepare(
                    "SELECT alias FROM verification_baseline_imports
                     WHERE file_path = ?1 AND symbol_name = ?2 AND alias IS NOT NULL",
                )?;
                let aliases: Vec<String> = stmt
                    .query_map(params![first_file, old.name], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                aliases.first().cloned()
            }
        };
        let keyword_call_symbol = alias_name.as_deref().unwrap_or(call_symbol);
        for dependent in call_sites {
            let symbol_for_lookup = if old.name == "__init__" {
                constructor_class_id
                    .unwrap_or(&old.name)
                    .rsplit(['.', ':'])
                    .next()
                    .unwrap_or(&old.name)
            } else {
                &old.name
            };
            let lines = if old.name == "__init__" {
                let names = constructor_reference_names(conn, old)?;
                let mut lines = Vec::new();
                for name in names {
                    lines.extend(current_reference_lines(
                        conn,
                        repo_root,
                        &dependent.file,
                        &name,
                    )?);
                }
                lines
            } else {
                current_reference_lines(conn, repo_root, &dependent.file, symbol_for_lookup)?
            };
            for line in lines {
                call_sites_checked += 1;
                let dependent_file = dependent.file.clone();
                let dependent_line = line;
                let dependent_at_line = Dependent {
                    file: dependent.file.clone(),
                    line,
                };
                let Some(keywords) =
                    call_keyword_names_at_site(repo_root, &dependent_at_line, keyword_call_symbol)?
                else {
                    continue;
                };
                for keyword in keywords {
                    if old_params.contains(&keyword) && !new_params.contains(&keyword) {
                        diagnostics.push(Diagnostic {
                        kind: "arity_mismatch".into(),
                        file: dependent_file.clone(),
                        line: dependent_line,
                        symbol: old.name.clone(),
                        expected: "updated keyword parameter name".into(),
                        actual: format!("keyword {keyword}"),
                        message: format!(
                            "Call uses keyword '{keyword}', which is no longer accepted by '{}'.",
                            old.name
                        ),
                    });
                    }
                }
            }
        }
    }

    let baseline_imports: HashSet<(String, Option<String>, Option<String>)> =
        indexed_imports.iter().map(import_key).collect();
    for import in parsed.imports() {
        if baseline_imports.contains(&import_key(import)) {
            continue;
        }
        if let Some(message) = validate_local_import(conn, rel_path, import)? {
            diagnostics.push(Diagnostic {
                kind: "broken_import".into(),
                file: rel_path.into(),
                line: import.line,
                symbol: import
                    .symbol_name
                    .clone()
                    .unwrap_or_else(|| import.module_path.clone()),
                expected: "existing local module and symbol".into(),
                actual: format!(
                    "{}{}",
                    import.module_path,
                    import
                        .symbol_name
                        .as_deref()
                        .map(|symbol| format!("::{symbol}"))
                        .unwrap_or_default()
                ),
                message,
            });
        }
    }

    deduplicate_diagnostics(&mut diagnostics);
    let coverage_status = if call_sites_checked == 0 {
        "limited"
    } else {
        "checked"
    };
    let coverage_message = if call_sites_checked == 0 {
        format!(
            "0 callers checked; {} indexed nodes checked",
            indexed_nodes_checked
        )
    } else {
        format!(
            "{} indexed nodes checked; {} call sites checked",
            indexed_nodes_checked, call_sites_checked
        )
    };
    Ok(VerificationReport {
        status: if diagnostics.is_empty() {
            "pass"
        } else {
            "fail"
        }
        .into(),
        diagnostics,
        latency_ms: started.elapsed().as_secs_f64() * 1_000.0,
        coverage: VerificationCoverage {
            indexed_nodes_checked,
            call_sites_checked,
            status: coverage_status.to_string(),
            message: coverage_message,
        },
    })
}

struct IndexedNode {
    id: String,
    kind: String,
    name: String,
    qualified_name: String,
    start_line: i64,
    kb_l0_sig: String,
}

fn load_indexed_nodes(conn: &Connection, file: &str) -> Result<Vec<IndexedNode>> {
    let baseline_file: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM verification_baseline_files WHERE file_path = ?1",
            [file],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if baseline_file > 0 {
        let mut stmt = conn.prepare(
            "SELECT id, kind, name, qualified_name, start_line, kb_l0_sig
             FROM verification_baseline_nodes WHERE file_path = ?1
               AND kind IN ('func', 'class', 'interface', 'type')",
        )?;
        return Ok(stmt
            .query_map(params![file], |row| {
                Ok(IndexedNode {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    name: row.get(2)?,
                    qualified_name: row.get(3)?,
                    start_line: row.get(4)?,
                    kb_l0_sig: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?);
    }
    let mut stmt = conn.prepare(
        "SELECT id, kind, name, qualified_name, start_line, kb_l0_sig
         FROM nodes WHERE file_path = ?1
           AND kind IN ('func', 'class', 'interface', 'type')",
    )?;
    Ok(stmt
        .query_map(params![file], |row| {
            Ok(IndexedNode {
                id: row.get(0)?,
                kind: row.get(1)?,
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                start_line: row.get(4)?,
                kb_l0_sig: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_indexed_imports(conn: &Connection, file: &str) -> Result<Vec<ImportRow>> {
    let baseline_file: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM verification_baseline_files WHERE file_path = ?1",
            [file],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let table = if baseline_file > 0 {
        "verification_baseline_imports"
    } else {
        "imports"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT module_path, symbol_name, alias, is_wildcard, is_reexport, line
         FROM {table} WHERE file_path = ?1"
    ))?;
    Ok(stmt
        .query_map(params![file], |row| {
            Ok(ImportRow {
                module_path: row.get(0)?,
                symbol_name: row.get(1)?,
                alias: row.get(2)?,
                is_wildcard: row.get::<_, i64>(3)? != 0,
                is_reexport: row.get::<_, i64>(4)? != 0,
                line: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

struct Dependent {
    file: String,
    line: i64,
}

/// Read the current alias a file uses for `symbol_name` from `from X import symbol as alias`.
/// Returns the first alias found, or `None` if the symbol is imported without an alias
/// or not imported at all in the current state of the file.
fn current_import_alias(
    repo_root: &Path,
    file: &str,
    symbol_name: &str,
) -> Result<Option<String>> {
    let path = repo_root.join(file);
    let Ok(source) = fs::read(path) else {
        return Ok(None);
    };
    let parsed = match parse_file(file, &source) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    Ok(parsed
        .imports()
        .iter()
        .find(|imp| imp.symbol_name.as_deref() == Some(symbol_name) && imp.alias.is_some())
        .and_then(|imp| imp.alias.clone()))
}

fn current_reference_lines(
    conn: &Connection,
    repo_root: &Path,
    file: &str,
    symbol: &str,
) -> Result<Vec<i64>> {
    if symbol == "__init__" {
        return Ok(Vec::new());
    }
    let path = repo_root.join(file);
    let Ok(source) = fs::read(path) else {
        return Ok(Vec::new());
    };
    let parsed = match parse_file(file, &source) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(Vec::new()),
    };

    // Collect all names that refer to `symbol` in this file:
    //   1. The symbol name itself (bare call: `symbol(...)`)
    //   2. Any alias the file currently imports it under: `from api import symbol as alias`
    //   3. Any alias recorded in the baseline (catches the case where the
    //      alias was used at the time the edge was created)
    //
    // IMPORTANT: we keep these separate from the *receiver* names below
    // because they represent unambiguous bindings to the target symbol.
    let baseline_aliases: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT alias FROM verification_baseline_imports
             WHERE file_path = ?1 AND symbol_name = ?2 AND alias IS NOT NULL",
        )?;
        stmt.query_map(params![file, symbol], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    // Also collect aliases from the *current* state of the caller file so that
    // a renamed alias (`as t` → `as t2`) is still detected.  We combine both
    // sets so we never miss a call regardless of which state we're comparing.
    let current_aliases: Vec<String> = parsed
        .imports()
        .iter()
        .filter(|imp| imp.symbol_name.as_deref() == Some(symbol))
        .filter_map(|imp| imp.alias.clone())
        .collect();

    // The complete set of bare names that unambiguously refer to `symbol`.
    let mut bare_names: Vec<String> = vec![symbol.to_string()];
    bare_names.extend(baseline_aliases);
    for alias in current_aliases {
        if !bare_names.contains(&alias) {
            bare_names.push(alias);
        }
    }

    // Build a set of module-import names: `import api` or `from . import api`
    // where `api` is the module that contains `symbol`.  A call `api.get(1)`
    // should be counted; `d.get("a")` must not.
    //
    // We approximate "the module that contains symbol" as any module whose
    // resolved_node_id maps to a node in the file that defines `symbol`.
    // Since we are called with the file_path of the defining file already
    // (via `load_dependents`), we can check what module names point into it.
    let defining_file: Option<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT n.file_path FROM nodes n
             WHERE n.name = ?1
               AND n.kind IN ('func', 'class', 'interface', 'type')
             LIMIT 1",
        )?;
        stmt.query_row(params![symbol], |r| r.get(0)).optional()?
    };
    // Module-object names: `import X` or `import X as Y` where X resolves to
    // the defining file.  We check both baseline and current imports.
    let module_receiver_names: Vec<String> = {
        let mut names = Vec::new();
        for imp in parsed.imports() {
            // Only `import X` or `import X as Y` (not `from X import Y`)
            if imp.symbol_name.is_some() {
                continue;
            }
            // Check whether the module path corresponds to the defining file.
            let module_matches = defining_file.as_deref().is_some_and(|def_file| {
                let stem = imp.module_path.trim_start_matches('.').replace('.', "/");
                def_file.starts_with(&stem)
                    || def_file == format!("{stem}.py")
                    || def_file == format!("{stem}/__init__.py")
            });
            if module_matches {
                let receiver = imp
                    .alias
                    .as_deref()
                    .unwrap_or(
                        imp.module_path
                            .rsplit('.')
                            .next()
                            .unwrap_or(&imp.module_path),
                    )
                    .to_string();
                if !names.contains(&receiver) {
                    names.push(receiver);
                }
            }
        }
        names
    };

    let mut current_lines: Vec<i64> = Vec::new();

    for reference in parsed.refs() {
        let raw = &reference.raw_symbol;

        // Case 1: bare call — `symbol(...)` or `alias(...)`
        if bare_names.iter().any(|name| *name == raw.as_str()) {
            current_lines.push(reference.line);
            continue;
        }

        // Case 2: module-qualified call — `api.symbol(...)` — only when `api`
        // (or its alias) is a genuine module-import binding to the defining file.
        if let Some((receiver, tail)) = raw.split_once('.') {
            let tail_base = tail.split('.').next().unwrap_or(tail);
            if tail_base == symbol && module_receiver_names.iter().any(|m| m == receiver) {
                current_lines.push(reference.line);
            }
        }
    }

    // Import lines — e.g. the import line itself is a reference when the import
    // is broken (re-imports of removed symbols).
    current_lines.extend(
        parsed
            .imports()
            .iter()
            .filter(|import| {
                import.symbol_name.as_deref() == Some(symbol)
                    || bare_names
                        .iter()
                        .any(|name| import.alias.as_deref() == Some(name.as_str()))
            })
            .map(|import| import.line),
    );

    Ok(current_lines)
}

fn load_constructor_call_sites(
    conn: &Connection,
    init_node: &IndexedNode,
) -> Result<Vec<Dependent>> {
    let Some((class_name, _)) = init_node.qualified_name.rsplit_once('.') else {
        return Ok(Vec::new());
    };
    let file_path = init_node
        .id
        .split_once("::")
        .map(|(file, _)| file)
        .unwrap_or("");
    let mut class_stmt = conn.prepare("SELECT id FROM nodes WHERE file_path=?1 AND name=?2")?;
    let mut class_ids: Vec<String> = class_stmt
        .query_map(params![file_path, class_name], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut index = 0;
    while index < class_ids.len() {
        let parent_id = class_ids[index].clone();
        let mut child_stmt =
            conn.prepare("SELECT src_id FROM edges WHERE dst_id=?1 AND kind='inherits'")?;
        let children: Vec<String> = child_stmt
            .query_map(params![parent_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for child in children {
            if !class_ids.contains(&child) {
                class_ids.push(child);
            }
        }
        index += 1;
    }

    let mut sites = Vec::new();
    for class_id in class_ids {
        sites.extend(load_call_sites(conn, &class_id)?);
    }
    Ok(sites)
}

fn constructor_reference_names(conn: &Connection, init_node: &IndexedNode) -> Result<Vec<String>> {
    let Some((class_name, _)) = init_node.qualified_name.rsplit_once('.') else {
        return Ok(Vec::new());
    };
    let file_path = init_node
        .id
        .split_once("::")
        .map(|(file, _)| file)
        .unwrap_or("");
    let mut stmt = conn.prepare("SELECT id, name FROM nodes WHERE file_path=?1")?;
    let all_nodes: Vec<(String, String)> = stmt
        .query_map(params![file_path], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut class_ids = all_nodes
        .iter()
        .filter(|(_, name)| name == class_name)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let mut index = 0;
    while index < class_ids.len() {
        let parent_id = class_ids[index].clone();
        let mut child_stmt =
            conn.prepare("SELECT src_id FROM edges WHERE dst_id=?1 AND kind='inherits'")?;
        let children: Vec<String> = child_stmt
            .query_map(params![parent_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for child in children {
            if !class_ids.contains(&child) {
                class_ids.push(child);
            }
        }
        index += 1;
    }
    let mut names = Vec::new();
    for id in class_ids {
        if let Some(name) = all_nodes
            .iter()
            .find(|(node_id, _)| node_id == &id)
            .map(|(_, name)| name.clone())
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn load_dependents(conn: &Connection, node_id: &str) -> Result<Vec<Dependent>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT n.file_path, cs.call_line
         FROM edge_call_sites cs
         JOIN edges e ON e.src_id = cs.src_id AND e.dst_id = cs.dst_id AND e.kind = cs.kind
         JOIN nodes n ON n.id = cs.src_id
         WHERE cs.dst_id = ?1 AND cs.kind = 'calls' AND e.confidence >= 0.80
         UNION
         SELECT i.file_path, i.line
         FROM imports i WHERE i.resolved_node_id = ?1
         UNION
         SELECT src_file, call_line
         FROM verification_baseline_call_sites
         WHERE dst_id = ?1 AND kind = 'calls'",
    )?;
    let mut all: Vec<Dependent> = stmt
        .query_map(params![node_id], |row| {
            Ok(Dependent {
                file: row.get(0)?,
                line: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    all.sort_by(|a, b| (&a.file, &a.line).cmp(&(&b.file, &b.line)));
    all.dedup_by(|a, b| a.file == b.file && a.line == b.line);
    Ok(all)
}

fn load_call_sites(conn: &Connection, node_id: &str) -> Result<Vec<Dependent>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT n.file_path, cs.call_line
         FROM edge_call_sites cs
         JOIN edges e ON e.src_id = cs.src_id AND e.dst_id = cs.dst_id AND e.kind = cs.kind
         JOIN nodes n ON n.id = cs.src_id
         WHERE cs.dst_id = ?1 AND cs.kind = 'calls' AND e.confidence >= 0.80
         UNION
         SELECT src_file, call_line
         FROM verification_baseline_call_sites
         WHERE dst_id = ?1 AND kind = 'calls'",
    )?;
    let mut all: Vec<Dependent> = stmt
        .query_map(params![node_id], |row| {
            Ok(Dependent {
                file: row.get(0)?,
                line: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    all.sort_by(|a, b| (&a.file, &a.line).cmp(&(&b.file, &b.line)));
    all.dedup_by(|a, b| a.file == b.file && a.line == b.line);
    Ok(all)
}

fn find_renamed_symbol<'a>(
    old: &IndexedNode,
    current: &'a [NodeRow],
    indexed_ids: &HashSet<&str>,
) -> Option<&'a NodeRow> {
    let normalized = normalize_signature(&old.kb_l0_sig, &old.name);
    let matches: Vec<_> = current
        .iter()
        .filter(|node| {
            !indexed_ids.contains(node.id.as_str())
                && node.kind == old.kind
                && normalize_signature(&node.kb_l0_sig, &node.name) == normalized
        })
        .collect();
    (matches.len() == 1).then(|| matches[0])
}

fn normalize_signature(signature: &str, name: &str) -> String {
    if name.is_empty() {
        return signature.to_string();
    }
    let Some(index) = signature.find(name) else {
        return signature.to_string();
    };
    let before_ok = index == 0
        || !signature.as_bytes()[index - 1].is_ascii_alphanumeric()
            && signature.as_bytes()[index - 1] != b'_';
    let after = index + name.len();
    let after_ok = after == signature.len()
        || !signature.as_bytes()[after].is_ascii_alphanumeric()
            && signature.as_bytes()[after] != b'_';
    if before_ok && after_ok {
        format!("{}<symbol>{}", &signature[..index], &signature[after..])
    } else {
        signature.to_string()
    }
}

fn has_variadic_kwargs(signature: &str) -> bool {
    let open = match signature.find('(') {
        Some(open) => open,
        None => return false,
    };
    let close = match matching_paren(signature, open) {
        Some(close) => close,
        None => return false,
    };
    split_top_level(&signature[open + 1..close], ',')
        .into_iter()
        .any(|parameter| parameter.trim().starts_with("**"))
}

fn signature_arity(signature: &str) -> Option<(usize, Option<usize>)> {
    let open = signature.find('(')?;
    let close = matching_paren(signature, open)?;
    let params = &signature[open + 1..close];
    let mut required = 0;
    let mut total = 0;
    let mut variadic = false;
    for parameter in split_top_level(params, ',') {
        let parameter = parameter.trim();
        if parameter.is_empty() || parameter == "/" || parameter == "*" {
            continue;
        }
        let parameter_name = parameter
            .split([':', '=', '?'])
            .next()
            .unwrap_or(parameter)
            .trim()
            .trim_start_matches('*');
        if parameter_name == "self" || parameter_name == "cls" {
            continue;
        }
        if parameter.starts_with("**") || parameter.starts_with("...") {
            variadic = true;
            continue;
        }
        let optional =
            parameter.starts_with('*') || parameter.contains('=') || parameter.contains('?');
        total += 1;
        if !optional {
            required += 1;
        }
    }
    Some((required, if variadic { None } else { Some(total) }))
}

#[cfg(test)]
fn call_argument_count(expression: &str) -> Option<usize> {
    let open = expression.find('(')?;
    let close = matching_paren(expression, open)?;
    let args = expression[open + 1..close].trim();
    if args.is_empty() {
        return Some(0);
    }
    Some(split_top_level(args, ',').len())
}

fn find_call_argument_count_any(node: Node<'_>, line: usize) -> Option<usize> {
    if matches!(node.kind(), "call" | "call_expression")
        && node.start_position().row + 1 == line
        && let Some(arguments) = node.child_by_field_name("arguments")
    {
        return Some(arguments.named_child_count());
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(count) = find_call_argument_count_any(child, line) {
            return Some(count);
        }
    }
    None
}

fn call_argument_count_at_site_any(repo_root: &Path, site: &Dependent) -> Result<Option<usize>> {
    let path = Path::new(&site.file);
    let Some(language) = language_for_path(path) else {
        return Ok(None);
    };
    let source = fs::read(repo_root.join(path))
        .with_context(|| format!("reading dependent call-site file {}", path.display()))?;
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let Some(tree) = parser.parse(&source, None) else {
        return Ok(None);
    };
    Ok(find_call_argument_count_any(
        tree.root_node(),
        site.line as usize,
    ))
}

fn call_argument_count_at_site(
    repo_root: &Path,
    site: &Dependent,
    symbol: &str,
) -> Result<Option<usize>> {
    let path = Path::new(&site.file);
    let Some(language) = language_for_path(path) else {
        return Ok(None);
    };
    let source = fs::read(repo_root.join(path))
        .with_context(|| format!("reading dependent call-site file {}", path.display()))?;
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let Some(tree) = parser.parse(&source, None) else {
        return Ok(None);
    };
    Ok(find_call_argument_count(
        tree.root_node(),
        &source,
        site.line as usize,
        symbol,
    ))
}

fn language_for_path(path: &Path) -> Option<Language> {
    match path.extension().and_then(|ext| ext.to_str()).unwrap_or("") {
        "py" => Some(tree_sitter_python::LANGUAGE.into()),
        "ts" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" | "jsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "js" | "mjs" | "cjs" => Some(tree_sitter_javascript::LANGUAGE.into()),
        _ => None,
    }
}

fn syntax_error_locations(file: &str, source: &[u8]) -> Result<Vec<(i64, String, String)>> {
    let Some(language) = language_for_path(Path::new(file)) else {
        return Ok(Vec::new());
    };
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let Some(tree) = parser.parse(source, None) else {
        return Ok(Vec::new());
    };
    let mut errors = Vec::new();
    collect_syntax_errors(tree.root_node(), source, &mut errors);
    Ok(errors)
}

fn collect_syntax_errors(node: Node<'_>, source: &[u8], output: &mut Vec<(i64, String, String)>) {
    if node.is_error() || node.is_missing() {
        let kind = if node.is_missing() {
            "MISSING"
        } else {
            "ERROR"
        }
        .to_string();
        let snippet = node
            .utf8_text(source)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        output.push((node.start_position().row as i64 + 1, kind, snippet));
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_syntax_errors(child, source, output);
    }
}

fn find_call_keyword_names(
    node: Node<'_>,
    source: &[u8],
    line: usize,
    symbol: &str,
) -> Option<HashSet<String>> {
    if matches!(node.kind(), "call" | "call_expression")
        && node.start_position().row + 1 == line
        && let Some(function) = node.child_by_field_name("function")
        && let Ok(function_name) = function.utf8_text(source)
    {
        let called_name = function_name.trim().rsplit(['.', ':']).next()?;
        if called_name == symbol
            && let Some(arguments) = node.child_by_field_name("arguments")
        {
            let mut names = HashSet::new();
            let mut cursor = arguments.walk();
            for child in arguments.named_children(&mut cursor) {
                if child.kind() == "keyword_argument"
                    && let Some(name) = child.child_by_field_name("name")
                    && let Ok(name) = name.utf8_text(source)
                {
                    names.insert(name.to_string());
                }
            }
            return Some(names);
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(names) = find_call_keyword_names(child, source, line, symbol) {
            return Some(names);
        }
    }
    None
}

fn call_keyword_names_at_site(
    repo_root: &Path,
    site: &Dependent,
    symbol: &str,
) -> Result<Option<HashSet<String>>> {
    let path = Path::new(&site.file);
    let Some(language) = language_for_path(path) else {
        return Ok(None);
    };
    if path.extension().and_then(|ext| ext.to_str()) != Some("py") {
        return Ok(None);
    }
    let source = fs::read(repo_root.join(path)).with_context(|| {
        format!(
            "reading dependent keyword call-site file {}",
            path.display()
        )
    })?;
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let Some(tree) = parser.parse(&source, None) else {
        return Ok(None);
    };
    Ok(find_call_keyword_names(
        tree.root_node(),
        &source,
        site.line as usize,
        symbol,
    ))
}

fn find_call_argument_count(
    node: Node<'_>,
    source: &[u8],
    line: usize,
    symbol: &str,
) -> Option<usize> {
    if matches!(node.kind(), "call" | "call_expression")
        && node.start_position().row + 1 == line
        && let Some(function) = node.child_by_field_name("function")
        && let Ok(function_name) = function.utf8_text(source)
    {
        let called_name = function_name.trim().rsplit(['.', ':']).next()?;
        if called_name == symbol
            && let Some(arguments) = node.child_by_field_name("arguments")
        {
            return Some(arguments.named_child_count());
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(count) = find_call_argument_count(child, source, line, symbol) {
            return Some(count);
        }
    }
    None
}

fn signature_parameters(signature: &str) -> Option<HashSet<String>> {
    let open = signature.find('(')?;
    let close = matching_paren(signature, open)?;
    let params = &signature[open + 1..close];
    let mut names = HashSet::new();
    for parameter in split_top_level(params, ',') {
        let parameter = parameter.trim();
        if parameter.is_empty() || parameter == "/" || parameter == "*" {
            continue;
        }
        let name = parameter
            .trim_start_matches('*')
            .split([':', '=', '?'])
            .next()
            .unwrap_or("")
            .trim();
        if !name.is_empty() && name != "self" && name != "cls" {
            names.insert(name.to_string());
        }
    }
    Some(names)
}

fn matching_paren(value: &str, open: usize) -> Option<usize> {
    let bytes = value.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, &byte) in bytes.iter().enumerate().skip(open) {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == q {
                quote = None;
            }
            continue;
        }
        if byte == b'\'' || byte == b'"' || byte == b'`' {
            quote = Some(byte);
        } else if byte == b'(' {
            depth += 1;
        } else if byte == b')' {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn split_top_level(value: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut angles = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            quote = Some(ch);
            continue;
        }
        match ch {
            '(' => parens += 1,
            ')' => parens = parens.saturating_sub(1),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            '{' => braces += 1,
            '}' => braces = braces.saturating_sub(1),
            '<' => angles += 1,
            '>' => angles = angles.saturating_sub(1),
            _ => {}
        }
        if ch == separator && parens == 0 && brackets == 0 && braces == 0 && angles == 0 {
            parts.push(&value[start..index]);
            start = index + ch.len_utf8();
        }
    }
    parts.push(&value[start..]);
    parts
}

fn format_arity(required: usize, maximum: Option<usize>) -> String {
    match maximum {
        Some(max) if required == max => required.to_string(),
        Some(max) => format!("{required}..={max}"),
        None => format!("at least {required}"),
    }
}

fn import_key(import: &ImportRow) -> (String, Option<String>, Option<String>) {
    (
        import.module_path.clone(),
        import.symbol_name.clone(),
        import.alias.clone(),
    )
}

fn validate_local_import(
    conn: &Connection,
    edited_file: &str,
    import: &ImportRow,
) -> Result<Option<String>> {
    let module = import.module_path.trim();
    let is_relative = module.starts_with('.');

    let files = local_module_files(conn, edited_file, module, is_relative)?;
    if files.is_empty() {
        let is_local_python = Path::new(edited_file)
            .extension()
            .and_then(|ext| ext.to_str())
            == Some("py")
            && python_module_is_local(conn, module)?;
        if is_relative || is_local_python {
            return Ok(Some(format!(
                "Local module '{}' does not exist in the indexed repository.",
                module
            )));
        }
        return Ok(None);
    }

    if let Some(symbol) = import.symbol_name.as_deref()
        && !import.is_wildcard
    {
        let mut stmt =
            conn.prepare("SELECT EXISTS(SELECT 1 FROM nodes WHERE file_path = ?1 AND name = ?2)")?;
        let mut exists = false;
        for file in files {
            exists |= stmt.query_row(params![file, symbol], |row| row.get::<_, bool>(0))?;
        }
        if !exists {
            return Ok(Some(format!(
                "Local module '{}' exists, but does not define imported symbol '{}'.",
                module, symbol
            )));
        }
    }
    Ok(None)
}

fn python_module_is_local(conn: &Connection, module: &str) -> Result<bool> {
    let path = module.trim_start_matches('.').replace('.', "/");
    let Some(top_level) = path.split('/').next().filter(|part| !part.is_empty()) else {
        return Ok(false);
    };
    let exact = format!("{top_level}.py");
    let prefix = format!("{top_level}/%");
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM files WHERE file_path = ?1 OR file_path LIKE ?2)",
        params![exact, prefix],
        |row| row.get(0),
    )?)
}

fn local_module_files(
    conn: &Connection,
    edited_file: &str,
    module: &str,
    relative: bool,
) -> Result<Vec<String>> {
    let mut stems = Vec::new();
    if relative {
        let parent = Path::new(edited_file)
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf();
        let is_python = Path::new(edited_file)
            .extension()
            .and_then(|ext| ext.to_str())
            == Some("py");
        let base = if is_python {
            let leading_dots = module.bytes().take_while(|byte| *byte == b'.').count();
            let remainder = &module[leading_dots..];
            let mut base = parent;
            for _ in 1..leading_dots {
                base.pop();
            }
            if !remainder.is_empty() {
                base.push(remainder.replace('.', "/"));
            }
            base
        } else {
            parent.join(module)
        };
        stems.push(normalize_repo_path(&base));
    } else {
        stems.push(module.replace('.', "/"));
    }

    let mut found = HashSet::new();
    let mut stmt = conn.prepare_cached("SELECT file_path FROM files WHERE file_path = ?1")?;
    for stem in stems {
        let stem = stem.trim_start_matches("./").trim_end_matches('/');
        for candidate in [
            format!("{stem}.py"),
            format!("{stem}/__init__.py"),
            format!("{stem}.ts"),
            format!("{stem}.tsx"),
            format!("{stem}.js"),
            format!("{stem}.jsx"),
            format!("{stem}/index.ts"),
            format!("{stem}/index.tsx"),
            format!("{stem}/index.js"),
            format!("{stem}/index.jsx"),
            format!("{stem}.mjs"),
            format!("{stem}.cjs"),
        ] {
            if let Some(file) = stmt
                .query_row(params![candidate], |row| row.get::<_, String>(0))
                .optional()?
            {
                found.insert(file);
            }
        }
    }
    let mut found: Vec<_> = found.into_iter().collect();
    found.sort();
    Ok(found)
}

fn normalize_repo_path(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

fn deduplicate_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
    let mut seen = HashSet::new();
    diagnostics.retain(|d| {
        seen.insert((
            d.kind.clone(),
            d.file.clone(),
            d.line,
            d.symbol.clone(),
            d.actual.clone(),
        ))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphdb::rows::write_parsed_file;
    use indexer::parse_file;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn signature_arity_accounts_for_defaults_variadics_and_nested_commas() {
        assert_eq!(
            signature_arity("def f(a, b=1, c=(1, 2)):"),
            Some((1, Some(3)))
        );
        assert_eq!(
            signature_arity("function f(a: Map<string, number>, ...rest: any[])"),
            Some((1, None))
        );
    }

    #[test]
    fn call_argument_count_ignores_nested_commas_and_string_commas() {
        assert_eq!(call_argument_count("f(a, pair(b, c), 'x,y')"), Some(3));
        assert_eq!(call_argument_count("f()"), Some(0));
    }

    #[test]
    fn renamed_signatures_match_only_after_declaration_name_changes() {
        assert_eq!(
            normalize_signature("def old_name(value):", "old_name"),
            normalize_signature("def new_name(value):", "new_name")
        );
    }

    #[test]
    fn removed_callee_reports_the_indexed_dependent_call_site() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        fixture.edit("api.py", "def replacement():\n    return 0\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert_eq!(report.status, "fail");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| { d.kind == "removed_callee" && d.file == "caller.py" && d.line == 3 })
        );
    }

    #[test]
    fn renamed_export_reports_the_stale_import_and_call_site() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        fixture.edit("api.py", "def renamed(value):\n    return value\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert_eq!(report.status, "fail");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| { d.kind == "renamed_export" && d.file == "caller.py" && d.line == 3 })
        );
    }

    #[test]
    fn inherited_constructor_gain_reports_subclass_callers() {
        let root = std::env::temp_dir().join(format!(
            "verigraph-inherited-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("api.py"),
            "class Base:\n    def __init__(self, value):\n        self.value = value\n\nclass Child(Base):\n    pass\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.py"),
            "from api import Child\ndef run():\n    return Child(1)\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        let api = parse_file(
            "api.py",
            std::fs::read(root.join("api.py")).unwrap().as_slice(),
        )
        .unwrap();
        let caller = parse_file(
            "caller.py",
            std::fs::read(root.join("caller.py")).unwrap().as_slice(),
        )
        .unwrap();
        write_parsed_file(&conn, &api, "api-h1", 0).unwrap();
        write_parsed_file(&conn, &caller, "caller-h1", 0).unwrap();

        let base_id: String = conn
            .query_row(
                "SELECT id FROM nodes WHERE file_path='api.py' AND name='Base'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let child_id: String = conn
            .query_row(
                "SELECT id FROM nodes WHERE file_path='api.py' AND name='Child'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let caller_id: String = conn
            .query_row(
                "SELECT id FROM nodes WHERE file_path='caller.py' AND name='run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO edges (src_id,dst_id,kind,confidence,source_tier)
             VALUES (?1,?2,'inherits',1.0,'ast_scope')",
            params![child_id, base_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edges (src_id,dst_id,kind,call_line,call_expr,confidence,source_tier)
             VALUES (?1,?2,'calls',3,'Child(1)',1.0,'test')",
            params![caller_id, child_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_call_sites (src_id,dst_id,kind,call_line,call_expr)
             VALUES (?1,?2,'calls',3,'Child(1)')",
            params![caller_id, child_id],
        )
        .unwrap();

        std::fs::write(
            root.join("api.py"),
            "class Base:\n    def __init__(self, value, required):\n        self.value = value\n\nclass Child(Base):\n    pass\n",
        )
        .unwrap();
        let report = verify_file(&conn, &root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch"),
            "inherited constructor gain should report caller mismatch, got {:?}",
            report.diagnostics
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn new_required_init_parameter_reports_constructor_call() {
        let root = std::env::temp_dir().join(format!(
            "verigraph-init-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("api.py"),
            "class Target:\n    def __init__(self, value):\n        self.value = value\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.py"),
            "from api import Target\ndef run():\n    return Target(1)\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        graphdb::schema::init_db(&conn).unwrap();
        let api = parse_file(
            "api.py",
            std::fs::read(root.join("api.py")).unwrap().as_slice(),
        )
        .unwrap();
        let caller = parse_file(
            "caller.py",
            std::fs::read(root.join("caller.py")).unwrap().as_slice(),
        )
        .unwrap();
        write_parsed_file(&conn, &api, "api-h1", 0).unwrap();
        write_parsed_file(&conn, &caller, "caller-h1", 0).unwrap();

        let class_id: String = conn
            .query_row(
                "SELECT id FROM nodes WHERE file_path='api.py' AND name='Target'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let caller_id: String = conn
            .query_row(
                "SELECT id FROM nodes WHERE file_path='caller.py' AND name='run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO edges (src_id,dst_id,kind,call_line,call_expr,confidence,source_tier)
             VALUES (?1,?2,'calls',3,'Target(1)',1.0,'test')",
            params![caller_id, class_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_call_sites (src_id,dst_id,kind,call_line,call_expr)
             VALUES (?1,?2,'calls',3,'Target(1)')",
            params![caller_id, class_id],
        )
        .unwrap();

        std::fs::write(
            root.join("api.py"),
            "class Target:\n    def __init__(self, value, required):\n        self.value = value\n",
        )
        .unwrap();
        let report = verify_file(&conn, &root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch"),
            "constructor signature change should report arity mismatch, got {:?}",
            report.diagnostics
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn variadic_kwargs_change_does_not_flag_named_keyword_call() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(a=1)\n",
        );
        fixture.edit("api.py", "def target(**kw):\n    return kw\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch"),
            "variadic kwargs should accept named keyword calls, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn renamed_keyword_parameter_reports_incompatible_call() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(value=1)\n",
        );
        fixture.edit(
            "api.py",
            "def target(replacement):\n    return replacement\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report.diagnostics.iter().any(|diagnostic| {
                diagnostic.kind == "arity_mismatch" && diagnostic.actual.contains("keyword value")
            }),
            "expected keyword parameter diagnostic, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn added_required_parameter_reports_incompatible_call_arity() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        fixture.edit(
            "api.py",
            "def target(value, required):\n    return value + required\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| { d.kind == "arity_mismatch" && d.file == "caller.py" && d.line == 3 })
        );
    }

    #[test]
    fn broken_local_import_symbol_is_reported_in_the_edited_file() {
        let fixture = Fixture::new(
            "def present():\n    return 1\n",
            "from api import present\ndef run():\n    return present()\n",
        );
        fixture.edit(
            "caller.py",
            "from api import missing\ndef run():\n    return present()\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "caller.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| { d.kind == "broken_import" && d.file == "caller.py" && d.line == 1 })
        );
    }

    #[test]
    fn unchanged_file_passes_without_false_positives() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "caller.py").unwrap();
        assert_eq!(report.status, "pass");
        assert!(report.diagnostics.is_empty());
    }

    #[test]
    fn fixed_caller_does_not_trigger_stale_baseline_call_site() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();

        fixture.edit(
            "caller.py",
            "from api import target\ndef run():\n    return target(1, 2)\n",
        );
        fixture.edit(
            "api.py",
            "def target(value, required):\n    return value + required\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind == "arity_mismatch"),
            "fixed caller should not be reported from stale baseline call site"
        );
    }

    #[test]
    fn renamed_caller_does_not_trigger_stale_baseline_call_site() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();

        fixture.edit(
            "caller.py",
            "from api import replacement\ndef run():\n    return replacement(1)\n",
        );
        fixture.edit("api.py", "def replacement(value):\n    return value\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.kind != "removed_callee"),
            "fixed caller should not retain removed-symbol diagnostic"
        );
    }

    #[test]
    fn shifted_caller_line_still_reports_arity_mismatch() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target\ndef run():\n    return target(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        fixture.edit(
            "caller.py",
            "from api import target\n\n# shifted line\ndef run():\n    return target(1)\n",
        );
        fixture.edit(
            "api.py",
            "def target(value, required):\n    return value + required\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch" && d.file == "caller.py"),
            "shifted caller must be matched by reparsing"
        );
    }

    #[test]
    fn aliased_caller_still_reports_arity_mismatch() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target as alias\ndef run():\n    return alias(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        fixture.edit(
            "api.py",
            "def target(value, required):\n    return value + required\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch" && d.file == "caller.py"),
            "aliased caller must be matched through baseline import alias"
        );
    }

    #[test]
    fn aliased_fixed_caller_does_not_report_stale_rename() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target as alias\ndef run():\n    return alias(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        fixture.edit(
            "caller.py",
            "from api import replacement as alias\ndef run():\n    return alias(1)\n",
        );
        fixture.edit("api.py", "def replacement(value):\n    return value\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|d| d.kind == "removed_callee"),
            "renamed aliased caller should not retain stale diagnostics"
        );
    }

    #[test]
    fn multiline_removed_import_is_not_silently_passed() {
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import (\n    target,\n)\ndef run():\n    return target(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        fixture.edit("api.py", "def replacement(value):\n    return value\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "removed_callee" || d.kind == "renamed_export"),
            "multiline removed import should still report old target"
        );
    }

    // -----------------------------------------------------------------
    // Bug-fix tests: call-site name matching
    // -----------------------------------------------------------------

    /// get() gains a required parameter.  The real caller fixed its call.
    /// A dict method call `d.get("a")` must NOT be counted as a broken caller
    /// because `d` is not imported from `api`.
    #[test]
    fn dict_method_get_is_not_mistaken_for_module_function_get() {
        // api.py: get() gains a new required param
        // caller.py: the real call target(1) was already fixed; the file now
        // only calls d.get("a") where d is a plain dict — no import of `get`.
        let fixture = Fixture::new_named(
            "get",
            "def get(key):\n    return key\n",
            // caller imports `get` but uses it as `get(key)` — that call has been
            // removed; only d.get("a") remains, which must not match.
            "import api\ndef run(d):\n    return d.get(\"a\")\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        // api.py: get now needs two parameters
        fixture.edit("api.py", "def get(key, default):\n    return key\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report.diagnostics.iter().all(|d| d.file != "caller.py"),
            "d.get() must not be reported as a broken call to api.get; \
             got diagnostics: {:?}",
            report.diagnostics
        );
    }

    /// get() is removed from api.py.  The caller's direct call was also
    /// removed (the caller file is clean).  A leftover `d.get("a", 0)` must
    /// not generate a false removed-callee diagnostic.
    #[test]
    fn removed_symbol_not_falsely_reported_when_only_dict_method_call_remains() {
        let fixture = Fixture::new_named(
            "get",
            "def get(key):\n    return key\n",
            // The baseline had `get(key)` called on line 2 (via edge); the file
            // now no longer has that call — only `d.get("a", 0)` remains.
            "import api\ndef run(d):\n    return d.get(\"a\", 0)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        // api.py: get is gone entirely
        fixture.edit("api.py", "def other():\n    pass\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report.diagnostics.iter().all(|d| d.file != "caller.py"),
            "d.get() with no direct import of get must not be a broken caller; \
             got: {:?}",
            report.diagnostics
        );
    }

    /// The caller previously imported `target as t`.  After an edit the caller
    /// now imports `target as t2`.  api.py changes target's signature.
    /// The diagnostic must still fire because `t2.target(...)` is a call that
    /// is now arity-incompatible.
    #[test]
    fn renamed_alias_still_catches_arity_mismatch() {
        // Baseline: caller uses `from api import target as t` and calls `t(1)`
        let fixture = Fixture::new(
            "def target(value):\n    return value\n",
            "from api import target as t\ndef run():\n    return t(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        // Caller renamed the alias to `t2` — the call is now `t2(1)`
        fixture.edit(
            "caller.py",
            "from api import target as t2\ndef run():\n    return t2(1)\n",
        );
        // api.py: target gains a required second parameter
        fixture.edit(
            "api.py",
            "def target(value, required):\n    return value + required\n",
        );

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch" && d.file == "caller.py"),
            "renamed alias t2 must still be found as a broken caller; \
             got: {:?}",
            report.diagnostics
        );
    }

    /// `import api; api.get(1)` — the module-qualified call must be detected
    /// when get() gains a required parameter.
    #[test]
    fn module_qualified_call_reports_arity_mismatch() {
        let fixture = Fixture::new_named(
            "get",
            "def get(key):\n    return key\n",
            // caller uses the module name as receiver: `api.get(1)`
            "import api\ndef run():\n    return api.get(1)\n",
        );
        graphdb::reset_verification_baseline(&fixture.conn).unwrap();
        // api.py: get now needs two parameters
        fixture.edit("api.py", "def get(key, default):\n    return key\n");

        let report = verify_file(&fixture.conn, &fixture.root, "api.py").unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.kind == "arity_mismatch" && d.file == "caller.py"),
            "api.get(1) must be found as broken; got: {:?}",
            report.diagnostics
        );
    }

    struct Fixture {
        root: std::path::PathBuf,
        conn: Connection,
    }

    impl Fixture {
        fn new(api: &str, caller: &str) -> Self {
            Self::new_named("target", api, caller)
        }

        /// Like `new`, but lets the caller name the target symbol so fixtures
        /// whose function is not called `target` can still be set up.
        fn new_named(symbol: &str, api: &str, caller: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "verigraph-verifier-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("api.py"), api).unwrap();
            fs::write(root.join("caller.py"), caller).unwrap();

            let conn = Connection::open_in_memory().unwrap();
            graphdb::schema::init_db(&conn).unwrap();
            let api_parsed = parse_file("api.py", api.as_bytes()).unwrap();
            let caller_parsed = parse_file("caller.py", caller.as_bytes()).unwrap();
            write_parsed_file(&conn, &api_parsed, "api-hash", 0).unwrap();
            write_parsed_file(&conn, &caller_parsed, "caller-hash", 0).unwrap();

            let target_id = api_parsed
                .nodes()
                .iter()
                .find(|node| node.name == symbol || node.name == "present")
                .unwrap()
                .id
                .clone();
            let caller_id = caller_parsed
                .nodes()
                .iter()
                .find(|node| node.name == "run")
                .unwrap()
                .id
                .clone();
            let call_expr = format!("{symbol}(1)");
            conn.execute(
                "INSERT INTO edges (src_id, dst_id, kind, call_line, call_expr, confidence, source_tier)
                 VALUES (?1, ?2, 'calls', 3, ?3, 1.0, 'test')",
                params![caller_id, target_id, call_expr],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO edge_call_sites (src_id, dst_id, kind, call_line, call_expr)
                 VALUES (?1, ?2, 'calls', 3, ?3)",
                params![caller_id, target_id, call_expr],
            )
            .unwrap();
            conn.execute(
                "UPDATE imports SET resolved_node_id = ?1 WHERE file_path = 'caller.py'",
                params![target_id],
            )
            .unwrap();

            Self { root, conn }
        }

        fn edit(&self, file: &str, contents: &str) {
            fs::write(self.root.join(file), contents).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}
