/// Manifest & config file parser → asset_refs only.
///
/// Parses structured metadata from Cargo.toml, pyproject.toml, package.json,
/// and Dockerfile. All rows go into `asset_refs` with `ref_kind` values:
///   - 'depends_on'  : declared dependency name + version
///   - 'entrypoint'  : scripts/entrypoints/CMD
///   - 'base_image'  : Dockerfile FROM
///   - 'exposes_port': Dockerfile EXPOSE
///
/// No semantic edges are emitted — manifests never touch the calls/imports/inherits pool.
use anyhow::Result;
use rusqlite::{params, Connection};

/// Dispatch to the right parser based on filename.
pub fn parse_manifest(conn: &Connection, file_path: &str, source: &[u8]) -> Result<bool> {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    match name {
        "Cargo.toml"       => parse_cargo_toml(conn, file_path, source),
        "pyproject.toml"   => parse_pyproject_toml(conn, file_path, source),
        "package.json"     => parse_package_json(conn, file_path, source),
        "Dockerfile"       => parse_dockerfile(conn, file_path, source),
        _                  => return Ok(false),
    }?;
    Ok(true)
}

/// Returns true if `file_path` is a manifest we handle.
pub fn is_manifest(file_path: &str) -> bool {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    matches!(name, "Cargo.toml" | "pyproject.toml" | "package.json" | "Dockerfile")
}

// ---------------------------------------------------------------------------
// Cargo.toml
// ---------------------------------------------------------------------------
fn parse_cargo_toml(conn: &Connection, file_path: &str, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source).unwrap_or("");

    let mut in_deps = false;
    for line in text.lines() {
        let trimmed = line.trim();
        // Section headers
        if trimmed.starts_with('[') {
            in_deps = trimmed.contains("dependencies")
                || trimmed.contains("dev-dependencies")
                || trimmed.contains("build-dependencies");
            continue;
        }
        if !in_deps { continue; }
        // Skip blank lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') { continue; }
        // Parse `name = "version"` or `name = { version = "...", ... }`
        if let Some((name, rest)) = trimmed.split_once('=') {
            let name = name.trim();
            let version = extract_version_string(rest.trim());
            insert_asset_ref(conn, file_path, "depends_on", name, version.as_deref())?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pyproject.toml
// ---------------------------------------------------------------------------
fn parse_pyproject_toml(conn: &Connection, file_path: &str, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source).unwrap_or("");

    let mut in_deps = false;
    let mut in_scripts = false;
    let mut in_dep_array = false; // handles `dependencies = [\n  "pkg",\n]` under [project]

    for line in text.lines() {
        let trimmed = line.trim();

        // Section headers
        if trimmed.starts_with('[') {
            in_scripts = trimmed.contains("scripts") || trimmed.contains("entry");
            // Reset dep tracking on new section
            in_deps = (trimmed.contains("dependencies") || trimmed.contains("requires"))
                && !trimmed.contains("optional")
                && !trimmed.contains("build");
            in_dep_array = false;
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') { continue; }

        // `dependencies = [` inline under [project] (PEP 621)
        if !in_dep_array && trimmed.starts_with("dependencies") && trimmed.contains('[') {
            in_dep_array = true;
            // Handle single-line: `dependencies = ["a", "b"]`
            let content = trimmed.split('[').nth(1).unwrap_or("").trim_end_matches(']');
            for item in content.split(',') {
                let name = extract_dep_name(item);
                if !name.is_empty() {
                    insert_asset_ref(conn, file_path, "depends_on", name, None)?;
                }
            }
            if trimmed.contains(']') { in_dep_array = false; }
            continue;
        }

        // End of inline dep array
        if in_dep_array {
            if trimmed == "]" { in_dep_array = false; continue; }
            let name = extract_dep_name(trimmed);
            if !name.is_empty() {
                insert_asset_ref(conn, file_path, "depends_on", name, None)?;
            }
            continue;
        }

        if in_deps {
            // Poetry/pdm table format: `package = ">=1.0"`
            let name = extract_dep_name(trimmed);
            if !name.is_empty() && !name.starts_with('[') && !name.starts_with('{') {
                insert_asset_ref(conn, file_path, "depends_on", name, None)?;
            }
        } else if in_scripts {
            if let Some((key, val)) = trimmed.split_once('=') {
                let key = key.trim().trim_matches('"');
                let val = val.trim().trim_matches('"');
                insert_asset_ref(conn, file_path, "entrypoint", key, Some(val))?;
            }
        }
    }
    Ok(())
}

fn extract_dep_name(s: &str) -> &str {
    let s = s.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',');
    // Stop at any version specifier, extras bracket, or whitespace
    s.split(|c: char| c == '>' || c == '<' || c == '=' || c == '!' || c == '[' || c == ' ' || c == ';')
        .next()
        .unwrap_or(s)
        .trim()
}

// ---------------------------------------------------------------------------
// package.json  (minimal line-based parser — no serde_json dep needed)
// ---------------------------------------------------------------------------
fn parse_package_json(conn: &Connection, file_path: &str, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source).unwrap_or("");

    let mut section = "";
    for line in text.lines() {
        let trimmed = line.trim();
        // Detect section by key
        if trimmed.contains("\"dependencies\"")
            || trimmed.contains("\"devDependencies\"")
            || trimmed.contains("\"peerDependencies\"")
        {
            section = "deps";
            continue;
        }
        if trimmed.contains("\"scripts\"") {
            section = "scripts";
            continue;
        }
        // End of section
        if trimmed == "}" { section = ""; continue; }

        match section {
            "deps" => {
                // `"name": "^1.2.3",`
                if let Some((key, val)) = trimmed.split_once(':') {
                    let name = key.trim().trim_matches('"');
                    let ver = val.trim().trim_matches(|c| c == '"' || c == ',').to_string();
                    if !name.is_empty() {
                        insert_asset_ref(conn, file_path, "depends_on", name, Some(&ver))?;
                    }
                }
            }
            "scripts" => {
                if let Some((key, val)) = trimmed.split_once(':') {
                    let name = key.trim().trim_matches('"');
                    let cmd  = val.trim().trim_matches(|c| c == '"' || c == ',');
                    if !name.is_empty() {
                        insert_asset_ref(conn, file_path, "entrypoint", name, Some(cmd))?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dockerfile
// ---------------------------------------------------------------------------
fn parse_dockerfile(conn: &Connection, file_path: &str, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source).unwrap_or("");
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') { continue; }

        let upper = trimmed.to_uppercase();
        if upper.starts_with("FROM ") {
            let image = trimmed[5..].split_whitespace().next().unwrap_or("").trim();
            // Strip alias: `FROM ubuntu:22.04 AS base` → `ubuntu:22.04`
            let image = image.split_whitespace().next().unwrap_or(image);
            if !image.is_empty() {
                insert_asset_ref(conn, file_path, "base_image", image, None)?;
            }
        } else if upper.starts_with("EXPOSE ") {
            for port in trimmed[7..].split_whitespace() {
                insert_asset_ref(conn, file_path, "exposes_port", port, None)?;
            }
        } else if upper.starts_with("ENTRYPOINT ") || upper.starts_with("CMD ") {
            let cmd = trimmed.splitn(2, ' ').nth(1).unwrap_or("").trim();
            insert_asset_ref(conn, file_path, "entrypoint", cmd, None)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn insert_asset_ref(
    conn: &Connection,
    src_file: &str,
    ref_kind: &str,
    ref_key: &str,
    dst: Option<&str>,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO asset_refs (src_file, dst_file, ref_kind, ref_key, line)
         VALUES (?1, ?2, ?3, ?4, NULL)",
    )?
    .execute(params![src_file, dst, ref_kind, ref_key])?;
    Ok(())
}

/// Extract a version string from TOML value syntax.
/// Handles: `"1.0"`, `{ version = "1.0", features = [...] }`, `{ path = "..." }`
fn extract_version_string(s: &str) -> Option<String> {
    if s.starts_with('"') {
        // Bare string: `"1.0.0"`
        return Some(s.trim_matches('"').to_string());
    }
    if s.contains("version") {
        // Inline table: `{ version = "1.0", ... }`
        if let Some(start) = s.find("version") {
            let after = &s[start + 7..]; // skip "version"
            if let Some(eq) = after.find('=') {
                let val = after[eq + 1..].trim();
                if val.starts_with('"') {
                    let end = val[1..].find('"').unwrap_or(val.len() - 1);
                    return Some(val[1..=end].to_string());
                }
            }
        }
    }
    None
}
