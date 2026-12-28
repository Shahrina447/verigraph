//! Module-resolution strategy, driven by the indexed file set instead of
//! hardcoded layout prefixes. One algorithm serves every language family:
//!
//! - relative specifiers (`./x`, `../x`, Python's `.x`/`..x` dotted forms)
//!   walk from the importing file's directory, popping one directory per
//!   parent hop;
//! - Python absolute dotted paths use package candidates (`x.py`,
//!   `x/__init__.py`);
//! - module-style absolute/alias specifiers use the registry's extension and
//!   barrel candidates (`.ts/.tsx/.js/.jsx/.mjs` + `index.*`), plus
//!   tsconfig `paths`/`baseUrl` mappings when the repo ships a tsconfig;
//! - Rust `use` paths (`crate::…`, `self::…`, `super::…`, plain segments)
//!   resolve against crate-root candidates (`<root>/<base>.rs`, `mod.rs`,
//!   workspace `crates/<base>/src/lib.rs`).
//!
//! Every candidate is checked against `files` rows actually indexed, so
//! layout guesses can never invent edges to nonexistent files.

use lang::tuning;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;
use std::path::Path;

#[derive(Clone, Default)]
pub struct TsConfigPaths {
    pub base_url: String,
    pub mappings: Vec<(String, Vec<String>)>,
}

/// Parse `tsconfig.json` compilerOptions (comments stripped, `paths`
/// wildcards handled for trailing-`*` prefixes). Missing/invalid files yield
/// an empty mapping set. Also discovers `package.json` exports with the
/// `excalidraw-source` condition in monorepos (e.g. `@excalidraw/common` →
/// `packages/common/src/index.ts`).
pub fn load_tsconfig_paths(repo_root: Option<&Path>) -> TsConfigPaths {
    let Some(root) = repo_root else {
        return TsConfigPaths::default();
    };
    let Ok(raw) = std::fs::read_to_string(root.join("tsconfig.json")) else {
        return TsConfigPaths::default();
    };
    let cleaned: String = raw
        .lines()
        .map(|l| {
            let trimmed = l.trim_start();
            if trimmed.starts_with("//") { "" } else { l }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
        return TsConfigPaths::default();
    };
    let Some(options) = value.get("compilerOptions") else {
        return TsConfigPaths::default();
    };

    let raw_base_url = options
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches("./")
        .trim_end_matches('/');
    let base_url = if raw_base_url == "." {
        String::new()
    } else {
        raw_base_url.to_string()
    };

    let mut mappings = Vec::new();

    // 1. Explicit compilerOptions.paths entries
    if let Some(paths) = options.get("paths").and_then(|v| v.as_object()) {
        for (pattern, targets) in paths {
            if let Some(arr) = targets.as_array() {
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim_start_matches("./").to_string()))
                    .collect();
                if !targets.is_empty() {
                    mappings.push((pattern.clone(), targets));
                }
            }
        }
    }

    // 2. Discover monorepo packages via packages/*/package.json.
    //    Priority: "excalidraw-source"/"source" condition in exports → then
    //    convention: packages/<pkg>/src/index.ts (covers pinned older commits
    //    that don't yet ship the custom condition).
    if let Ok(packages_dir) = std::fs::read_dir(root.join("packages")) {
        for entry in packages_dir.flatten() {
            let pkg_json_path = entry.path().join("package.json");
            let Ok(pkg_raw) = std::fs::read_to_string(&pkg_json_path) else {
                continue;
            };
            let Ok(pkg_val) = serde_json::from_str::<serde_json::Value>(&pkg_raw) else {
                continue;
            };

            let pkg_name = pkg_val
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if pkg_name.is_empty() {
                continue;
            }

            let rel_dir = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path().as_path())
                .to_string_lossy()
                .replace('\\', "/");

            // Try exports["excalidraw-source" / "source"] first
            let source_path = pkg_val
                .get("exports")
                .and_then(|e| e.get("."))
                .and_then(|e| {
                    e.get("excalidraw-source")
                        .or_else(|| e.get("source"))
                        .or_else(|| e.get("types")) // fallback: types points at src
                })
                .and_then(|v| v.as_str())
                .and_then(|s| {
                    // Only use if it points at src/, not dist/
                    if s.contains("src/") {
                        Some(s.trim_start_matches("./").to_string())
                    } else {
                        None
                    }
                });

            // Convention fallback: packages/<pkg>/src/index.ts
            let src_index = format!("{rel_dir}/src/index.ts");
            let src_exists = root.join(&src_index).exists();

            let (target, src_dir) = if let Some(sp) = source_path {
                let dir = sp
                    .rsplit_once('/')
                    .map(|(d, _)| d)
                    .unwrap_or("src")
                    .to_string();
                (format!("{rel_dir}/{sp}"), format!("{rel_dir}/{dir}"))
            } else if src_exists {
                (src_index, format!("{rel_dir}/src"))
            } else {
                continue;
            };

            // Exact: "@excalidraw/common" → "packages/common/src/index.ts"
            if !mappings.iter().any(|(p, _)| p == &pkg_name) {
                mappings.push((pkg_name.clone(), vec![target]));
            }
            // Wildcard: "@excalidraw/common/*" → "packages/common/src/*"
            let wildcard = format!("{pkg_name}/*");
            if !mappings.iter().any(|(p, _)| p == &wildcard) {
                mappings.push((wildcard, vec![format!("{src_dir}/*")]));
            }
        }
    }

    TsConfigPaths { base_url, mappings }
}

/// Snapshot of every indexed file path, plus the tsconfig mappings — the only
/// inputs module resolution needs.
pub struct ModuleIndex {
    files: HashSet<String>,
    reexport_files: HashSet<String>,
    pub tsconfig: TsConfigPaths,
}

impl ModuleIndex {
    pub fn load(conn: &Connection, repo_root: Option<&Path>) -> anyhow::Result<Self> {
        let mut stmt = conn.prepare("SELECT file_path FROM files")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut files = HashSet::new();
        for row in rows {
            files.insert(row?);
        }
        let mut stmt =
            conn.prepare("SELECT DISTINCT file_path FROM imports WHERE is_reexport = 1")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut reexport_files = HashSet::new();
        for row in rows {
            reexport_files.insert(row?);
        }
        Ok(Self {
            files,
            reexport_files,
            tsconfig: load_tsconfig_paths(repo_root),
        })
    }

    pub fn contains(&self, path: &str) -> bool {
        self.files.contains(path)
    }

    pub fn has_reexports(&self, path: &str) -> bool {
        self.reexport_files.contains(path)
    }

    /// Resolve a module specifier to an indexed file path, or None.
    pub fn resolve_file(&self, from_file: &str, module_path: &str) -> Option<String> {
        for base in self.candidate_bases(from_file, module_path) {
            for candidate in self.candidates_for_base(from_file, &base) {
                if self.files.contains(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// All base paths a specifier can denote, in precedence order.
    pub fn candidate_bases(&self, from_file: &str, module_path: &str) -> Vec<String> {
        let mut bases: Vec<String> = Vec::new();

        // tsconfig paths mappings (module-style repos only).
        if lang::is_module_style_path(from_file) {
            for (pattern, targets) in &self.tsconfig.mappings {
                if let Some(prefix) = pattern.strip_suffix('*') {
                    if let Some(rest) = module_path.strip_prefix(prefix) {
                        for target in targets {
                            let target_prefix = target.strip_suffix('*').unwrap_or(target);
                            let joined = if self.tsconfig.base_url.is_empty() {
                                format!("{target_prefix}{rest}")
                            } else {
                                format!("{}/{target_prefix}{rest}", self.tsconfig.base_url)
                            };
                            bases.push(joined);
                        }
                    }
                } else if pattern == module_path {
                    for target in targets {
                        let joined = if self.tsconfig.base_url.is_empty() {
                            target.clone()
                        } else {
                            format!("{}/{target}", self.tsconfig.base_url)
                        };
                        // Strip file extension so candidates_for_base re-adds it
                        // correctly — prevents "index.ts.ts" double-extension.
                        let bare = joined
                            .strip_suffix(".ts")
                            .or_else(|| joined.strip_suffix(".tsx"))
                            .or_else(|| joined.strip_suffix(".js"))
                            .or_else(|| joined.strip_suffix(".jsx"))
                            .unwrap_or(&joined)
                            .to_string();
                        bases.push(bare);
                    }
                }
            }
        }

        // Relative specifiers: one shared algorithm for every language.
        // For TS/JS: `./foo`, `../bar`, `../../baz` are path-like.
        // For Python: `.foo` or `..foo` use leading dots as hop count.
        // C includes ("util.h", "../lib/util.h") are path-like even without
        // an explicit ./ prefix; force them through the same segment walk.
        let is_relative_path = module_path.starts_with("./")
            || module_path.starts_with("../")
            || lang::is_c_path(from_file);
        let (leading_dots, dotted_rest) = split_leading_dots(module_path);

        // Parse the specifier into a final path by walking segments.
        let mut segments: Vec<String> = dir_segments(from_file);

        if is_relative_path {
            // TS/JS path-like: treat the whole specifier as POSIX path segments.
            for segment in module_path.split('/') {
                match segment {
                    "" | "." => {}
                    ".." => {
                        segments.pop();
                    }
                    other => {
                        // Strip any file extension that the specifier may carry
                        // (TypeScript convention: `import x from './foo.js'`).
                        let bare = other
                            .strip_suffix(".ts")
                            .or_else(|| other.strip_suffix(".tsx"))
                            .or_else(|| other.strip_suffix(".js"))
                            .or_else(|| other.strip_suffix(".jsx"))
                            .or_else(|| other.strip_suffix(".mjs"))
                            .or_else(|| other.strip_suffix(".cjs"))
                            .or_else(|| other.strip_suffix(".h"))
                            .or_else(|| other.strip_suffix(".c"))
                            .unwrap_or(other);
                        segments.push(bare.to_string());
                    }
                }
            }
            if !segments.is_empty() {
                bases.push(segments.join("/"));
            }
        } else if leading_dots > 0 {
            // Python relative: `.foo` = same package, `..foo` = parent package.
            // Each dot beyond the first pops one directory.
            for _ in 1..leading_dots {
                segments.pop();
            }
            let effective = dotted_rest.replace('.', "/");
            if !effective.is_empty() {
                segments.push(effective);
            }
            if !segments.is_empty() {
                bases.push(segments.join("/"));
            } else {
                // Bare `from . import x` — package root.
                if let Some(dir) = dir_of(from_file) {
                    bases.push(dir.to_string());
                }
            }
        }

        // Absolute specifiers stay as-is (Python dotted packages, package
        // names, `@scope/pkg` handled above through aliases).
        if leading_dots == 0 && !module_path.starts_with("./") && !module_path.starts_with("../") {
            let absolute = module_path
                .trim_start_matches("crate::")
                .trim_start_matches("self::")
                .trim_start_matches("super::")
                .replace("::", "/")
                .replace('.', "/");
            if !absolute.is_empty() && !bases.contains(&absolute) {
                bases.push(absolute);
            }
        }

        bases
    }

    /// File candidates for one base path, language-aware but filtered by the
    /// real indexed file set at call time.
    pub fn candidates_for_base(&self, from_file: &str, base: &str) -> Vec<String> {
        if from_file.ends_with(".rs") {
            let crate_root = rust_crate_root(from_file);
            let mut out = Vec::new();
            for root in [crate_root.as_deref().unwrap_or(""), "src", ""] {
                if root.is_empty() {
                    out.push(format!("{base}.rs"));
                    out.push(format!("{base}/mod.rs"));
                    out.push(format!("{base}/lib.rs"));
                } else {
                    out.push(format!("{root}/{base}.rs"));
                    out.push(format!("{root}/{base}/mod.rs"));
                    out.push(format!("{root}/{base}/lib.rs"));
                }
            }
            out.push(format!("crates/{base}/src/lib.rs"));
            out.push(format!("{base}/src/lib.rs"));
            return out;
        }
        if lang::is_c_path(from_file) {
            // Header-first pairing across every layout root: all `.h` variants
            // precede any `.c` variant, so file-level import edges land on the
            // header when one exists. The sibling `.c` candidates carry the
            // symbol-definition node when the header only declares it, and an
            // `include/…` base also probes its `src/…` twin for layouts that
            // split public headers from implementation sources.
            let mut out = vec![
                format!("{base}.h"),
                format!("include/{base}.h"),
                format!("src/{base}.h"),
                format!("{base}.c"),
                format!("src/{base}.c"),
                format!("include/{base}.c"),
            ];
            if let Some(stripped) = base.strip_prefix("include/") {
                out.push(format!("src/{stripped}.c"));
                out.push(format!("src/{stripped}.h"));
            }
            if let Some(stripped) = base.strip_prefix("src/") {
                out.push(format!("include/{stripped}.h"));
                out.push(format!("{stripped}.c"));
            }
            return out;
        }
        if lang::is_module_style_path(from_file) {
            return lang::module_candidates_for_base(base);
        }
        // Python: package module files.
        vec![
            format!("{base}.py"),
            format!("{base}/__init__.py"),
            format!("src/{base}.py"),
            format!("src/{base}/__init__.py"),
        ]
    }
}

/// Split leading dots from dotted relative specifiers (`..pkg` → (2, "pkg")).
fn split_leading_dots(module_path: &str) -> (usize, &str) {
    let dots = module_path.chars().take_while(|c| *c == '.').count();
    (dots, &module_path[dots.min(module_path.len())..])
}

fn dir_of(file: &str) -> Option<&str> {
    file.rsplit_once('/').map(|(dir, _)| dir)
}

fn dir_segments(file: &str) -> Vec<String> {
    dir_of(file)
        .map(|dir| dir.split('/').map(str::to_string).collect())
        .unwrap_or_default()
}

/// Rust crate root guess: the `/src` directory containing the importer.
fn rust_crate_root(file: &str) -> Option<String> {
    let idx = file.find("/src/")?;
    Some(file[..idx + "/src".len()].to_string())
}

/// Look up a node id by exact primary key.
pub fn find_node(conn: &Connection, node_id: &str) -> anyhow::Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT id FROM nodes WHERE id = ?1")?
        .query_row(params![node_id], |r| r.get::<_, String>(0))
        .optional()?)
}

/// Barrel re-export check shared by the resolver: does this candidate path
/// name an index module (`__init__.py`, `index.ts/tsx/js/jsx`)?
pub fn is_barrel(candidate: &str) -> bool {
    candidate.ends_with("__init__.py")
        || lang::MODULE_EXTENSIONS
            .iter()
            .any(|ext| candidate.ends_with(&format!("index.{ext}")))
}

pub const MAX_DEPTH: usize = tuning::RESOLVE_MAX_DEPTH;
