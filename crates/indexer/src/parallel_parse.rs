//! Worker-side parsing for the parallel index path: hash-check against the
//! preloaded snapshot, read each file once, parse into rows. No SQL, no locks.
//! Each worker processes one file and returns a `ParsedFileBox` (changed files
//! carry rows; unchanged files carry a skip marker). Rayon owns scheduling so
//! a fixed file chunk cannot strand otherwise idle workers.

use anyhow::Result;
use graphdb::rows::ParsedFile;
use std::collections::HashMap;
use std::path::Path;

use crate::{content_hash, parse_candidate_file};

pub(crate) struct ParsedFileBox {
    /// Some when the file changed and was parsed; None when unchanged or skipped.
    pub parsed: Option<ParsedFile>,
    pub hash: Option<String>,
    pub skip_reason: Option<lang::SkipReason>,
    pub size_bytes: usize,
}

/// Parse one candidate file. The caller may schedule many of these in
/// parallel; this function has no shared mutable state and performs no SQL.
pub(crate) fn parse_one(
    repo_root: &Path,
    rel_path: &str,
    existing_hashes: &HashMap<String, String>,
) -> Result<ParsedFileBox> {
    let path = repo_root.join(rel_path);
    let file_size = std::fs::metadata(&path)?.len();
    if file_size > lang::MAX_FILE_BYTES as u64 {
        return Ok(ParsedFileBox {
            parsed: None,
            hash: None,
            skip_reason: Some(lang::SkipReason::TooLarge),
            size_bytes: usize::try_from(file_size).unwrap_or(usize::MAX),
        });
    }
    let bytes = std::fs::read(path)?;
    let size_bytes = bytes.len();
    if size_bytes > lang::MAX_FILE_BYTES {
        return Ok(ParsedFileBox {
            parsed: None,
            hash: None,
            skip_reason: Some(lang::SkipReason::TooLarge),
            size_bytes,
        });
    }
    if lang::is_binary(&bytes) {
        return Ok(ParsedFileBox {
            parsed: None,
            hash: None,
            skip_reason: Some(lang::SkipReason::Binary),
            size_bytes,
        });
    }

    let hash = content_hash(&bytes);
    if existing_hashes.get(rel_path).map(String::as_str) == Some(hash.as_str()) {
        return Ok(ParsedFileBox {
            parsed: None,
            hash: Some(hash),
            skip_reason: None,
            size_bytes,
        });
    }

    match parse_candidate_file(rel_path, &bytes)? {
        Some(file) => Ok(ParsedFileBox {
            parsed: Some(file),
            hash: Some(hash),
            skip_reason: None,
            size_bytes,
        }),
        None => Ok(ParsedFileBox {
            parsed: None,
            hash: None,
            skip_reason: Some(lang::SkipReason::UnsupportedExt),
            size_bytes,
        }),
    }
}
