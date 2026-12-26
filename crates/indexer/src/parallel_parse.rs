//! Worker-side parsing for the parallel index path: hash-check against the
//! preloaded snapshot, read each file once, parse into rows. No SQL, no locks.
//! Each worker processes one chunk of files and returns one `ParsedFileBox`
//! per file (changed files carry rows; unchanged files carry a skip marker).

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

/// Parse one chunk of files. Returns one `ParsedFileBox` per file in the
/// chunk (maintaining order so the flush phase can correlate them back).
pub(crate) fn parse_chunk(
    repo_root: &Path,
    chunk: &[String],
    existing_hashes: &HashMap<String, String>,
) -> Result<Vec<ParsedFileBox>> {
    let mut out = Vec::with_capacity(chunk.len());

    for rel_path in chunk {
        let path = repo_root.join(rel_path);
        let file_size = std::fs::metadata(&path)?.len();
        if file_size > lang::MAX_FILE_BYTES as u64 {
            out.push(ParsedFileBox {
                parsed: None,
                hash: None,
                skip_reason: Some(lang::SkipReason::TooLarge),
                size_bytes: usize::try_from(file_size).unwrap_or(usize::MAX),
            });
            continue;
        }
        let bytes = std::fs::read(path)?;
        let size_bytes = bytes.len();
        if size_bytes > lang::MAX_FILE_BYTES {
            out.push(ParsedFileBox {
                parsed: None,
                hash: None,
                skip_reason: Some(lang::SkipReason::TooLarge),
                size_bytes,
            });
            continue;
        }
        if lang::is_binary(&bytes) {
            out.push(ParsedFileBox {
                parsed: None,
                hash: None,
                skip_reason: Some(lang::SkipReason::Binary),
                size_bytes,
            });
            continue;
        }

        let hash = content_hash(&bytes);
        if existing_hashes.get(rel_path).map(String::as_str) == Some(hash.as_str()) {
            out.push(ParsedFileBox {
                parsed: None,
                hash: Some(hash),
                skip_reason: None,
                size_bytes,
            });
            continue;
        }
        match parse_candidate_file(rel_path, &bytes)? {
            Some(file) => out.push(ParsedFileBox {
                parsed: Some(file),
                hash: Some(hash),
                skip_reason: None,
                size_bytes,
            }),
            None => out.push(ParsedFileBox {
                parsed: None,
                hash: None,
                skip_reason: Some(lang::SkipReason::UnsupportedExt),
                size_bytes,
            }),
        }
    }

    Ok(out)
}
