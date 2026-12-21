//! Worker-side parsing for the parallel index path: hash-check against the
//! preloaded snapshot, read each file once, parse into rows. No SQL, no locks.
//! Each worker processes one chunk of files and returns one `ParsedFileBox`
//! per file (changed files carry rows; unchanged files carry a skip marker).

use anyhow::Result;
use graphdb::rows::ParsedFile;
use std::collections::HashMap;
use std::path::Path;

use crate::{content_hash, parse_file};

pub(crate) struct ParsedFileBox {
    /// Some when the file changed and was parsed; None when hash matched.
    pub parsed: Option<ParsedFile>,
    pub hash: String,
}

/// Parse one chunk of files. Returns one `ParsedFileBox` per file in the
/// chunk (maintaining order so the flush phase can correlate them back).
pub(crate) fn parse_chunk(
    repo_root: &Path,
    chunk: &[String],
    existing_hashes: &HashMap<String, String>,
) -> Result<Vec<ParsedFileBox>> {
    let mut out = Vec::with_capacity(chunk.len());

    for rel_path in chunk {
        let bytes = std::fs::read(repo_root.join(rel_path))?;
        let hash = content_hash(&bytes);
        if existing_hashes.get(rel_path).map(String::as_str) == Some(hash.as_str()) {
            out.push(ParsedFileBox { parsed: None, hash });
            continue;
        }
        match parse_file(rel_path, &bytes) {
            Ok(file) => out.push(ParsedFileBox { parsed: Some(file), hash }),
            Err(err) if err.to_string().contains("no parser registered") => {
                // Extension that lost support between walk and parse: skip.
                out.push(ParsedFileBox { parsed: None, hash: String::new() });
            }
            Err(err) => return Err(err),
        }
    }

    Ok(out)
}
