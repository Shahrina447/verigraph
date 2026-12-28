//! Manifest & config parsers → `ParsedFile` asset rows only (typed parsing:
//! serde_json for package.json, the `toml` crate for Cargo/pyproject, line
//! parsers for pip requirements and Dockerfiles). Asset refs never touch the
//! semantic call graph; version/command payloads live in `asset_refs.detail`.

use anyhow::Result;
use graphdb::rows::{AssetRow, ParsedFile};
use lang::{LANGUAGE_CONFIG, kinds};

/// Dispatch to the right parser based on filename.
pub fn parse_manifest(file_path: &str, source: &[u8]) -> Result<ParsedFile> {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    let mut parsed = ParsedFile::new(file_path, LANGUAGE_CONFIG, source);
    match name {
        "Cargo.toml" => parse_cargo_toml(&mut parsed, source)?,
        "pyproject.toml" => parse_pyproject_toml(&mut parsed, source)?,
        "package.json" => parse_package_json(&mut parsed, source)?,
        "Dockerfile" => parse_dockerfile(&mut parsed, source)?,
        "Makefile" => {
            entrypoint(&mut parsed, "make", None);
        }
        _ if is_requirements_file(name) => parse_requirements_txt(&mut parsed, source)?,
        _ => {}
    }
    Ok(parsed)
}

/// Returns true if `file_path` is a manifest we handle.
pub fn is_manifest(file_path: &str) -> bool {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    matches!(
        name,
        "Cargo.toml" | "pyproject.toml" | "package.json" | "Dockerfile" | "Makefile"
    ) || is_requirements_file(name)
}

/// requirements.txt, requirements-dev.txt, requirements/*.txt, …
fn is_requirements_file(name: &str) -> bool {
    name.starts_with("requirements") && name.ends_with(".txt")
}

fn depends_on(parsed: &mut ParsedFile, key: &str, detail: Option<String>) {
    parsed.push_asset(AssetRow {
        ref_kind: kinds::ASSET_DEPENDS_ON,
        ref_key: key.to_string(),
        detail,
    });
}

fn entrypoint(parsed: &mut ParsedFile, key: &str, detail: Option<String>) {
    parsed.push_asset(AssetRow {
        ref_kind: kinds::ASSET_ENTRYPOINT,
        ref_key: key.to_string(),
        detail,
    });
}

// ---------------------------------------------------------------------------
// Cargo.toml (typed TOML)
// ---------------------------------------------------------------------------

fn parse_cargo_toml(parsed: &mut ParsedFile, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source)?;
    let value: toml::Value = toml::from_str(text)?;
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(table) = value.get(section).and_then(|v| v.as_table()) else {
            continue;
        };
        for (name, spec) in table {
            let version = match spec {
                toml::Value::String(version) => Some(version.clone()),
                toml::Value::Table(entry) => entry
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                _ => None,
            };
            depends_on(parsed, name, version);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pyproject.toml (typed TOML): [project].dependencies, [project].scripts,
// and Poetry's [tool.poetry.dependencies] table.
// ---------------------------------------------------------------------------

fn parse_pyproject_toml(parsed: &mut ParsedFile, source: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(source)?;
    let value: toml::Value = toml::from_str(text)?;

    if let Some(deps) = value
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for dep in deps {
            if let Some(spec) = dep.as_str() {
                let (name, constraint) = split_requirement(spec);
                depends_on(parsed, &name, constraint);
            }
        }
    }
    if let Some(scripts) = value
        .get("project")
        .and_then(|p| p.get("scripts"))
        .and_then(|s| s.as_table())
    {
        for (name, target) in scripts {
            entrypoint(parsed, name, target.as_str().map(str::to_string));
        }
    }
    if let Some(deps) = value
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_table())
    {
        for (name, spec) in deps {
            let constraint = match spec {
                toml::Value::String(version) => Some(version.clone()),
                toml::Value::Table(entry) => entry
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                _ => None,
            };
            depends_on(parsed, name, constraint);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// requirements*.txt (pip line format)
// ---------------------------------------------------------------------------

fn parse_requirements_txt(parsed: &mut ParsedFile, source: &[u8]) -> Result<()> {
    for raw_line in std::str::from_utf8(source).unwrap_or("").lines() {
        // Editable/VCS installs carry their package name in an `#egg=` fragment
        // that must be read before generic comment stripping removes it.
        if raw_line.contains("#egg=") {
            if let Some(egg) = extract_egg_name(raw_line) {
                depends_on(parsed, &egg, None);
            }
            continue;
        }

        let mut spec = raw_line.split('#').next().unwrap_or("").trim().to_string();
        if spec.is_empty() {
            continue;
        }

        // Include/constraint directives: -r base.txt / -c constraints.txt
        if let Some(rest) = spec
            .strip_prefix("-r ")
            .or_else(|| spec.strip_prefix("--requirement "))
            .or_else(|| spec.strip_prefix("-c "))
        {
            entrypoint(parsed, rest.trim(), None);
            continue;
        }

        // Other pip options carry no dependency name.
        if spec.starts_with('-') {
            continue;
        }

        // Environment markers are not part of the stored constraint.
        if let Some((head, _marker)) = spec.clone().split_once(';') {
            spec = head.trim().to_string();
        }

        let (name, constraint) = split_requirement(&spec);
        if !name.is_empty() {
            depends_on(parsed, &name, constraint);
        }
    }
    Ok(())
}

/// Split a requirement specifier into (name, constraint). Handles extras,
/// comparators, and version ranges without pinning to one format.
fn split_requirement(spec: &str) -> (String, Option<String>) {
    let spec = spec.trim();
    let name_end = spec
        .find(['<', '>', '=', '!', '~', '[', ' ', ';'])
        .unwrap_or(spec.len());
    let name = spec[..name_end].trim().trim_matches(',').to_string();
    if name.is_empty() {
        return (String::new(), None);
    }
    let mut rest = spec[name_end..].trim();
    if rest.starts_with('[')
        && let Some(end) = rest.find(']')
    {
        rest = rest[end + 1..].trim();
    }
    let rest = rest.trim_matches(',');
    let constraint = (!rest.is_empty()).then(|| rest.to_string());
    (name, constraint)
}

fn extract_egg_name(spec: &str) -> Option<String> {
    let egg = spec.split("#egg=").nth(1)?;
    let name = egg
        .split(['#', '&', ' '])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() { None } else { Some(name) }
}

// ---------------------------------------------------------------------------
// package.json (typed serde_json)
// ---------------------------------------------------------------------------

fn parse_package_json(parsed: &mut ParsedFile, source: &[u8]) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(source)?;
    for section in ["dependencies", "devDependencies", "peerDependencies"] {
        let Some(table) = value.get(section).and_then(|v| v.as_object()) else {
            continue;
        };
        for (name, version) in table {
            depends_on(parsed, name, version.as_str().map(str::to_string));
        }
    }
    if let Some(scripts) = value.get("scripts").and_then(|v| v.as_object()) {
        for (name, command) in scripts {
            entrypoint(parsed, name, command.as_str().map(str::to_string));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dockerfile (line parser)
// ---------------------------------------------------------------------------

fn parse_dockerfile(parsed: &mut ParsedFile, source: &[u8]) -> Result<()> {
    for line in std::str::from_utf8(source).unwrap_or("").lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let upper = trimmed.to_uppercase();
        if let Some(_rest) = upper.strip_prefix("FROM ") {
            let image = trimmed[5..].split_whitespace().next().unwrap_or("").trim();
            // Strip alias: FROM ubuntu:22.04 AS base → ubuntu:22.04
            let image = image.split_whitespace().next().unwrap_or(image);
            if !image.is_empty() {
                parsed.push_asset(AssetRow {
                    ref_kind: kinds::ASSET_BASE_IMAGE,
                    ref_key: image.to_string(),
                    detail: None,
                });
            }
        } else if let Some(_rest) = upper.strip_prefix("EXPOSE ") {
            for port in trimmed[7..].split_whitespace() {
                parsed.push_asset(AssetRow {
                    ref_kind: kinds::ASSET_EXPOSES_PORT,
                    ref_key: port.to_string(),
                    detail: None,
                });
            }
        } else if upper.starts_with("ENTRYPOINT ") || upper.starts_with("CMD ") {
            let command = trimmed.split_once(' ').map(|x| x.1).unwrap_or("").trim();
            entrypoint(parsed, command, None);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets_of(source: &[u8], file: &str) -> Vec<(String, String, Option<String>)> {
        let parsed = parse_manifest(file, source).unwrap();
        parsed
            .assets()
            .iter()
            .map(|a| (a.ref_kind.to_string(), a.ref_key.clone(), a.detail.clone()))
            .collect()
    }

    #[test]
    fn requirements_edge_cases_parse_to_typed_rows() {
        let src = b"# core\nrequests>=2.31,<3\nurllib3==2.2.1\ncertifi[ssl]~=2024.2\nboto3  # inline\npkg==1.0 ; python_version >= \"3.10\"\n-r base.txt\n--index-url https://example.invalid/simple\n-e git+https://github.com/psf/requests.git#egg=requests\n";
        let rows = assets_of(src, "requirements.txt");
        let names: Vec<&str> = rows.iter().map(|(_, k, _)| k.as_str()).collect();
        assert!(names.contains(&"requests"));
        assert!(names.contains(&"urllib3"));
        assert!(names.contains(&"certifi"));
        assert!(names.contains(&"boto3"));
        assert!(names.contains(&"pkg"));
        assert!(names.contains(&"base.txt"));
        assert!(names.contains(&"requests")); // egg-derived
        let constraint = rows
            .iter()
            .find(|(_, k, _)| k == "requests")
            .and_then(|(_, _, d)| d.clone())
            .expect("requests constraint");
        assert_eq!(constraint, ">=2.31,<3");
        let certifi = rows.iter().find(|(_, k, _)| k == "certifi").unwrap();
        assert_eq!(certifi.2.as_deref(), Some("~=2024.2"));
    }

    #[test]
    fn cargo_toml_versions_include_inline_tables() {
        let src = b"[dependencies]\nanyhow = \"1.0\"\nserde = { version = \"1.0\", features = [\"derive\"] }\n\n[dev-dependencies]\ntempfile = \"3\"\n";
        let rows = assets_of(src, "Cargo.toml");
        assert_eq!(rows.len(), 3);
        let serde_detail = rows.iter().find(|(_, k, _)| k == "serde").unwrap();
        assert_eq!(serde_detail.2.as_deref(), Some("1.0"));
    }

    #[test]
    fn makefile_is_a_handled_manifest() {
        assert!(is_manifest("Makefile"));
        assert!(is_manifest("build/Makefile"));
        let rows = assets_of(b"all:\n\techo ok\n", "Makefile");
        assert!(
            rows.iter()
                .any(|(kind, key, _)| { kind == "entrypoint" && key == "make" })
        );
    }

    #[test]
    fn package_json_scripts_and_deps_parse() {
        let src = b"{\"dependencies\":{\"express\":\"^4.18.2\"},\"devDependencies\":{\"vitest\":\"^1.0.0\"},\"scripts\":{\"start\":\"node dist/index.js\"}}";
        let rows = assets_of(src, "package.json");
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|(kind, key, detail)| kind == "depends_on"
            && key == "express"
            && detail.as_deref() == Some("^4.18.2")));
        assert!(rows.iter().any(|(kind, key, detail)| kind == "entrypoint"
            && key == "start"
            && detail.as_deref() == Some("node dist/index.js")));
    }

    #[test]
    fn audit_malformed_manifest_data_is_returned_as_an_error() {
        assert!(parse_manifest("Cargo.toml", b"[dependencies\nserde = \"1\"").is_err());
        assert!(parse_manifest("pyproject.toml", b"[project\nname = \"demo\"").is_err());
        assert!(parse_manifest("package.json", b"{\"dependencies\":").is_err());
        assert!(parse_manifest("package.json", &[0xff]).is_err());
    }
}
