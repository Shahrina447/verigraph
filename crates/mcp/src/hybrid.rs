use rusqlite::{Connection, params};
#[cfg(feature = "embeddings")]
use serde::Serialize;

#[cfg(feature = "embeddings")]
const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:11434/api/embed";
use lang::tuning;

pub const OLLAMA_MODEL_DEFAULT: &str = "nomic-embed-text";

/// Model key stored in `node_embeddings.model` for the in-process backend.
/// Matches `EmbeddingModel::BGESmallENV15Q`'s Display output.
#[cfg(feature = "fastembed")]
pub const FASTEMBED_MODEL: &str = "BGESmallENV15Q";

#[cfg(feature = "embeddings")]
#[derive(Serialize)]
struct OllamaEmbedRequest<'a> {
    model: &'a str,
    input: Vec<&'a str>,
}

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(node_embeddings)")?;
    let table_info = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if table_info.is_empty() {
        return create_embedding_table(conn);
    }

    let (has_node_id, has_model, has_dim, has_vec, node_id_pk, model_pk) = {
        let mut stmt = conn.prepare("PRAGMA table_info(node_embeddings)")?;
        let info = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (
            info.iter().any(|(name, _)| name == "node_id"),
            info.iter().any(|(name, _)| name == "model"),
            info.iter().any(|(name, _)| name == "dim"),
            info.iter().any(|(name, _)| name == "vec"),
            info.iter()
                .find(|(name, _)| name == "node_id")
                .map_or(0, |(_, pk)| *pk),
            info.iter()
                .find(|(name, _)| name == "model")
                .map_or(0, |(_, pk)| *pk),
        )
    };

    if has_node_id && has_model && has_dim && has_vec && node_id_pk == 1 && model_pk == 2 {
        return Ok(());
    }

    let legacy_layout = table_info.iter().any(|column| column == "model_name")
        && table_info.iter().any(|column| column == "dims")
        && table_info.iter().any(|column| column == "embedding");
    if !has_node_id || !(has_model && has_dim && has_vec) && !legacy_layout {
        return Err(rusqlite::Error::InvalidQuery);
    }

    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "ALTER TABLE node_embeddings RENAME TO node_embeddings_legacy;
         CREATE TABLE node_embeddings (
             node_id TEXT NOT NULL,
             model   TEXT NOT NULL,
             dim     INTEGER NOT NULL,
             vec     BLOB NOT NULL,
             PRIMARY KEY (node_id, model),
             FOREIGN KEY(node_id) REFERENCES nodes(id) ON DELETE CASCADE
         );",
    )?;
    if has_model && has_dim && has_vec {
        tx.execute(
            "INSERT INTO node_embeddings (node_id, model, dim, vec)
             SELECT node_id, model, dim, vec FROM node_embeddings_legacy",
            [],
        )?;
    } else {
        tx.execute(
            "INSERT INTO node_embeddings (node_id, model, dim, vec)
             SELECT node_id, model_name, dims, embedding
             FROM node_embeddings_legacy",
            [],
        )?;
    }
    tx.execute_batch("DROP TABLE node_embeddings_legacy;")?;
    tx.commit()
}

fn create_embedding_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS node_embeddings (
            node_id TEXT NOT NULL,
            model   TEXT NOT NULL,
            dim     INTEGER NOT NULL,
            vec     BLOB NOT NULL,
            PRIMARY KEY (node_id, model),
            FOREIGN KEY(node_id) REFERENCES nodes(id) ON DELETE CASCADE
        );",
    )
}


/// Single node-text builder shared by the Ollama and fastembed backends so
/// their embedding inputs can never drift apart.
fn embed_node_text(kind: &str, qname: &str, sig: &str, contract: &str) -> String {
    format!("{kind} {qname}\n{sig}\n{contract}").trim().to_string()
}

#[cfg(feature = "embeddings")]
pub fn fetch_embeddings(
    endpoint: Option<&str>,
    model: &str,
    inputs: &[&str],
) -> Result<Vec<Vec<f32>>, String> {
    let url = endpoint.unwrap_or(DEFAULT_ENDPOINT);
    let mut resp = ureq::post(url)
        .send_json(&OllamaEmbedRequest {
            model,
            input: inputs.to_vec(),
        })
        .map_err(|e| format!("embedding request failed: {e}"))?;

    let parsed: serde_json::Value = resp
        .body_mut()
        .read_json()
        .map_err(|e| format!("invalid embedding response: {e}"))?;

    if let Some(embeddings) = parsed.get("embeddings").and_then(|v| v.as_array()) {
        return embeddings
            .iter()
            .map(|embedding| {
                embedding
                    .as_array()
                    .ok_or_else(|| "Ollama returned a non-array embedding".to_string())?
                    .iter()
                    .map(|value| {
                        value
                            .as_f64()
                            .map(|number| number as f32)
                            .ok_or_else(|| "Ollama returned a non-numeric embedding".to_string())
                    })
                    .collect()
            })
            .collect();
    }
    if let Some(embedding) = parsed.get("embedding").and_then(|v| v.as_array()) {
        let vec = embedding
            .iter()
            .map(|value| {
                value
                    .as_f64()
                    .map(|number| number as f32)
                    .ok_or_else(|| "Ollama returned a non-numeric embedding".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(vec![vec]);
    }
    Err("Ollama response did not contain embeddings or embedding".to_string())
}

pub fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

pub fn decode_f32_le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 { 0.0 } else { dot / denom }
}

/// Fuse ranked FTS5/BM25 node_ids and ranked vector node_ids via Reciprocal Rank Fusion.
pub fn rrf_fuse(fts_ids: &[String], vec_ids: &[String], limit: usize) -> Vec<(String, f32)> {
    use std::collections::HashMap;
    let mut scores: HashMap<&str, f32> = HashMap::new();

    for (rank, id) in fts_ids.iter().enumerate() {
        *scores.entry(id.as_str()).or_default() += 1.0 / (tuning::RRF_K + (rank as f32) + 1.0);
    }
    for (rank, id) in vec_ids.iter().enumerate() {
        *scores.entry(id.as_str()).or_default() += 1.0 / (tuning::RRF_K + (rank as f32) + 1.0);
    }

    let mut ranked: Vec<(String, f32)> = scores
        .into_iter()
        .map(|(id, s)| (id.to_string(), s))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.truncate(limit);
    ranked
}

pub fn store_embedding(
    conn: &Connection,
    node_id: &str,
    model: &str,
    vec: &[f32],
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO node_embeddings (node_id, model, dim, vec)
         VALUES (?1, ?2, ?3, ?4)",
        params![node_id, model, vec.len() as i64, encode_f32_le(vec)],
    )?;
    Ok(())
}

pub fn vector_top_k(
    conn: &Connection,
    query_vec: &[f32],
    k: usize,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT node_id, vec FROM node_embeddings")?;
    let mut scored: Vec<(String, f32)> = stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let blob: Vec<u8> = r.get(1)?;
            Ok((id, cosine_similarity(query_vec, &decode_f32_le(&blob))))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.truncate(k);
    Ok(scored.into_iter().map(|(id, _)| id).collect())
}

pub fn vector_top_k_for_model(
    conn: &Connection,
    query_vec: &[f32],
    k: usize,
    model: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT node_id, vec FROM node_embeddings WHERE model = ?1")?;
    let mut scored: Vec<(String, f32)> = stmt
        .query_map(params![model], |r| {
            let id: String = r.get(0)?;
            let blob: Vec<u8> = r.get(1)?;
            Ok((id, cosine_similarity(query_vec, &decode_f32_le(&blob))))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.truncate(k);
    Ok(scored.into_iter().map(|(id, _)| id).collect())
}

#[cfg(feature = "embeddings")]
pub fn build_embeddings(
    conn: &Connection,
    endpoint: Option<&str>,
    model: &str,
    batch_size: usize,
) -> Result<usize, String> {
    ensure_schema(conn).map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare(
            "SELECT id, kind, qualified_name, kb_l0_sig, kb_l1_contract
             FROM nodes
             WHERE kind != 'file'
             ORDER BY id",
        )
        .map_err(|e| e.to_string())?;
    let nodes = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;

    conn.execute(
        "DELETE FROM node_embeddings WHERE model = ?1",
        params![model],
    )
    .map_err(|e| e.to_string())?;

    let mut total = 0usize;
    for batch in nodes.chunks(batch_size.max(1)) {
        let texts: Vec<String> = batch
            .iter()
            .map(|(_, kind, qname, sig, contract)| embed_node_text(&kind, &qname, &sig, &contract))
            .collect();
        let inputs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let vectors = fetch_embeddings(endpoint, model, &inputs)?;
        if vectors.len() != batch.len() {
            return Err(format!(
                "embedding response contained {} vectors for {} nodes",
                vectors.len(),
                batch.len()
            ));
        }

        for (node, vec) in batch.iter().zip(vectors.iter()) {
            store_embedding(conn, &node.0, model, vec).map_err(|e| e.to_string())?;
            total += 1;
        }
    }

    Ok(total)
}

// ---------------------------------------------------------------------------
// fastembed backend — in-process ONNX inference, no Ollama HTTP server needed.
// The 384-dim quantized BGESmallENV15Q model runs in minutes on a laptop CPU.
// ---------------------------------------------------------------------------

/// Lazily initialized, process-wide model handle. Loading the ONNX session is
/// expensive, so build paths and query paths (verigraph_search_symbol) all
/// share this one instance.
#[cfg(feature = "fastembed")]
fn fastembed_model() -> Result<&'static std::sync::Mutex<fastembed::TextEmbedding>, String> {
    use std::sync::{Mutex, OnceLock};

    static MODEL: OnceLock<Result<Mutex<fastembed::TextEmbedding>, String>> = OnceLock::new();
    MODEL
        .get_or_init(|| {
            let options = fastembed::TextInitOptions::new(
                fastembed::EmbeddingModel::BGESmallENV15Q,
            )
            .with_show_download_progress(true);
            fastembed::TextEmbedding::try_new(options)
                .map(Mutex::new)
                .map_err(|e| format!("fastembed init failed: {e}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// Embed a batch of texts with the cached local model.
#[cfg(feature = "fastembed")]
pub fn embed_with_fastembed<S>(texts: Vec<S>) -> Result<Vec<Vec<f32>>, String>
where
    S: AsRef<str> + Send + Sync,
{
    let model = fastembed_model()?;
    let mut guard = model
        .lock()
        .map_err(|_| "fastembed model lock poisoned".to_string())?;
    guard
        .embed(texts, None)
        .map_err(|e| format!("fastembed inference failed: {e}"))
}

/// Embed a single query string for hybrid search reranking.
#[cfg(feature = "fastembed")]
pub fn embed_query_fastembed(query: &str) -> Result<Vec<f32>, String> {
    embed_with_fastembed(vec![query])?
        .pop()
        .ok_or_else(|| "fastembed returned no query vector".to_string())
}

/// Build local embeddings for all func/class nodes not yet embedded under
/// `FASTEMBED_MODEL`. Resumable: already-embedded nodes are skipped, and each
/// batch commits in a single transaction so an interrupted run loses at most
/// one batch of work.
#[cfg(feature = "fastembed")]
pub fn build_embeddings_fastembed(
    conn: &Connection,
    batch_size: usize,
    skip_tests: bool,
) -> Result<usize, String> {
    ensure_schema(conn).map_err(|e| e.to_string())?;

    let test_filter = if skip_tests {
        // 1: true — parameterised flag for the NOT LIKE guards below.
        "AND n.file_path NOT LIKE '%tests/%'
         AND n.file_path NOT LIKE '%test\\_%' ESCAPE '\\'"
    } else {
        ""
    };

    let sql = format!(
        "SELECT n.id, n.kind, n.qualified_name,
                COALESCE(n.kb_l0_sig, ''), COALESCE(n.kb_l1_contract, '')
         FROM nodes n
         WHERE n.kind IN ('func', 'class')
           {test_filter}
           AND NOT EXISTS (
               SELECT 1 FROM node_embeddings e
               WHERE e.node_id = n.id AND e.model = ?1
           )
         ORDER BY n.id"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let pending: Vec<(String, String)> = stmt
        .query_map([FASTEMBED_MODEL], |r| {
            let id: String = r.get(0)?;
            let kind: String = r.get(1)?;
            let qname: String = r.get(2)?;
            let sig: String = r.get(3)?;
            let doc: String = r.get(4)?;
            // Keep node text compact: signature plus at most 256 chars of the
            // docstring contract, mirroring the Ollama backend's node text.
            let doc_short: String = doc.chars().take(tuning::EMBED_DOC_MAX_CHARS).collect();
            Ok((id, embed_node_text(&kind, &qname, &sig, &doc_short)))
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;

    if pending.is_empty() {
        return Ok(0);
    }

    let batch_size = batch_size.max(1);
    let mut total = 0usize;
    for chunk in pending.chunks(batch_size) {
        let texts: Vec<String> = chunk.iter().map(|(_, text)| text.clone()).collect();
        let vectors = embed_with_fastembed(texts)?;
        if vectors.len() != chunk.len() {
            return Err(format!(
                "fastembed returned {} vectors for {} nodes",
                vectors.len(),
                chunk.len()
            ));
        }

        let tx = conn
            .unchecked_transaction()
            .map_err(|e: rusqlite::Error| e.to_string())?;
        for ((node_id, _), vector) in chunk.iter().zip(vectors.iter()) {
            store_embedding(&tx, node_id, FASTEMBED_MODEL, vector)
                .map_err(|e: rusqlite::Error| e.to_string())?;
        }
        tx.commit().map_err(|e: rusqlite::Error| e.to_string())?;

        total += chunk.len();
        eprintln!("[fastembed] embedded {total}/{}", pending.len());
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_embedding_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE nodes (id TEXT PRIMARY KEY);
             CREATE TABLE node_embeddings (
                 node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
                 model_name TEXT NOT NULL,
                 dims INTEGER NOT NULL,
                 embedding BLOB NOT NULL,
                 content_hash TEXT NOT NULL
             );
             INSERT INTO nodes (id) VALUES ('node::one');
             INSERT INTO node_embeddings
                 (node_id, model_name, dims, embedding, content_hash)
             VALUES ('node::one', 'old-model', 1, X'0000803F', 'hash');",
        )
        .unwrap();

        ensure_schema(&conn).unwrap();

        let (model, dim): (String, i64) = conn
            .query_row(
                "SELECT model, dim FROM node_embeddings WHERE node_id = 'node::one'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(model, "old-model");
        assert_eq!(dim, 1);

        store_embedding(&conn, "node::one", "new-model", &[0.5, 1.0]).unwrap();
        let model_count: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT model) FROM node_embeddings
                 WHERE node_id = 'node::one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(model_count, 2);
    }

    #[test]
    fn migrates_single_model_key_to_composite_key_without_losing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE nodes (id TEXT PRIMARY KEY);
             CREATE TABLE node_embeddings (
                 node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
                 model TEXT NOT NULL,
                 dim INTEGER NOT NULL,
                 vec BLOB NOT NULL
             );
             INSERT INTO nodes (id) VALUES ('node::one');
             INSERT INTO node_embeddings (node_id, model, dim, vec)
             VALUES ('node::one', 'first-model', 1, X'0000803F');",
        )
        .unwrap();

        ensure_schema(&conn).unwrap();
        store_embedding(&conn, "node::one", "second-model", &[0.25]).unwrap();

        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_embeddings WHERE node_id = 'node::one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let primary_key_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('node_embeddings') WHERE pk > 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);
        assert_eq!(primary_key_columns, 2);
    }
}
