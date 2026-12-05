//! Pure-Rust vector storage and cosine similarity search over SQLite for Tier 2
//! hybrid retrieval (`memory_embeddings`).

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::now;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_embeddings (
  memory_id INTEGER PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  dims INTEGER NOT NULL,
  vector BLOB NOT NULL,
  updated INTEGER NOT NULL
);
";

/// Create the `memory_embeddings` table.
pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

fn encode_f32s(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for v in vec {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn decode_f32s(bytes: &[u8]) -> Option<Vec<f32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect())
}

pub fn put(conn: &Connection, memory_id: i64, model: &str, vector: &[f32]) -> Result<()> {
    let model = model.trim();
    if model.is_empty() {
        bail!("embedding model is empty");
    }
    if vector.is_empty() {
        bail!("embedding vector is empty");
    }
    let bytes = encode_f32s(vector);
    let t = now() as i64;
    conn.execute(
        "INSERT INTO memory_embeddings (memory_id, model, dims, vector, updated)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(memory_id) DO UPDATE SET
           model = excluded.model,
           dims = excluded.dims,
           vector = excluded.vector,
           updated = excluded.updated",
        params![memory_id, model, vector.len() as i64, bytes, t],
    )?;
    Ok(())
}

pub fn get(conn: &Connection, memory_id: i64) -> Option<(String, Vec<f32>)> {
    conn.query_row(
        "SELECT model, vector FROM memory_embeddings WHERE memory_id = ?1",
        params![memory_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|(model, bytes)| decode_f32s(&bytes).map(|v| (model, v)))
}

pub fn delete(conn: &Connection, memory_id: i64) -> Result<bool> {
    let changed = conn.execute("DELETE FROM memory_embeddings WHERE memory_id = ?1", params![memory_id])?;
    Ok(changed > 0)
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 { 0.0 } else { dot / denom }
}

/// Return up to `limit` `(memory_id, similarity)` pairs ordered by descending cosine similarity.
/// Only rows whose `dims` match `query_vec.len()` are compared.
pub fn search_similar(conn: &Connection, query_vec: &[f32], limit: usize) -> Vec<(i64, f32)> {
    if query_vec.is_empty() || limit == 0 {
        return vec![];
    }
    let Ok(mut stmt) = conn.prepare("SELECT memory_id, vector FROM memory_embeddings WHERE dims = ?1") else {
        return vec![];
    };
    let Ok(rows) = stmt.query_map(params![query_vec.len() as i64], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    }) else {
        return vec![];
    };
    let mut scored: Vec<(i64, f32)> = rows
        .filter_map(Result::ok)
        .filter_map(|(id, bytes)| decode_f32s(&bytes).map(|v| (id, cosine_similarity(query_vec, &v))))
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    scored.truncate(limit);
    scored
}

