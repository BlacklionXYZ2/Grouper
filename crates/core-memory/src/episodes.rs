//! Tier 1 compacted conversation episodes (`episodes` + `episodes_fts`).
//!
//! When a persistent conversation's uncompacted history grows beyond the target
//! threshold, older turns are summarized into structured `Episode` rows while
//! raw events remain untouched in the hub log.

use anyhow::{Result, bail};
use core_protocol::Episode;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{clip, memory::fts_query, now};

pub const MAX_EPISODE_SUMMARY_CHARS: usize = 4000;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS episodes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conversation_id TEXT NOT NULL,
  seq_start INTEGER NOT NULL,
  seq_end INTEGER NOT NULL,
  summary TEXT NOT NULL,
  decisions TEXT NOT NULL DEFAULT '[]',
  open_items TEXT NOT NULL DEFAULT '[]',
  created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS episodes_conv ON episodes (conversation_id, seq_end);
CREATE VIRTUAL TABLE IF NOT EXISTS episodes_fts USING fts5(
  summary, decisions, open_items, content='episodes', content_rowid='id',
  tokenize='porter unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS episodes_ai AFTER INSERT ON episodes BEGIN
  INSERT INTO episodes_fts (rowid, summary, decisions, open_items)
  VALUES (new.id, new.summary, new.decisions, new.open_items);
END;
CREATE TRIGGER IF NOT EXISTS episodes_ad AFTER DELETE ON episodes BEGIN
  INSERT INTO episodes_fts (episodes_fts, rowid, summary, decisions, open_items)
  VALUES ('delete', old.id, old.summary, old.decisions, old.open_items);
END;
CREATE TRIGGER IF NOT EXISTS episodes_au AFTER UPDATE OF summary, decisions, open_items ON episodes BEGIN
  INSERT INTO episodes_fts (episodes_fts, rowid, summary, decisions, open_items)
  VALUES ('delete', old.id, old.summary, old.decisions, old.open_items);
  INSERT INTO episodes_fts (rowid, summary, decisions, open_items)
  VALUES (new.id, new.summary, new.decisions, new.open_items);
END;
";

/// Create the `episodes` table, `episodes_fts` virtual table, and sync triggers.
pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

const COLS: &str = "e.id, e.conversation_id, e.seq_start, e.seq_end, e.summary, e.decisions, e.open_items, e.created";

fn parse_list(json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(json).unwrap_or_default()
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Episode> {
    let decisions: String = r.get(5)?;
    let open_items: String = r.get(6)?;
    Ok(Episode {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        seq_start: r.get(2)?,
        seq_end: r.get(3)?,
        summary: r.get(4)?,
        decisions: parse_list(&decisions),
        open_items: parse_list(&open_items),
        created: r.get::<_, i64>(7)? as u64,
    })
}

fn clean_list(items: &[String]) -> Vec<String> {
    items.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

pub fn add(
    conn: &Connection,
    conversation_id: &str,
    seq_start: i64,
    seq_end: i64,
    summary: &str,
    decisions: &[String],
    open_items: &[String],
) -> Result<Episode> {
    let conv = conversation_id.trim();
    if conv.is_empty() {
        bail!("conversation_id is empty");
    }
    if seq_end < seq_start {
        bail!("seq_end ({seq_end}) must be >= seq_start ({seq_start})");
    }
    let summary = summary.trim();
    if summary.is_empty() {
        bail!("episode summary is empty");
    }
    let summary = if summary.chars().count() > MAX_EPISODE_SUMMARY_CHARS {
        clip(summary, MAX_EPISODE_SUMMARY_CHARS)
    } else {
        summary.to_string()
    };
    let decisions = clean_list(decisions);
    let open_items = clean_list(open_items);
    let decisions_json = serde_json::to_string(&decisions)?;
    let open_items_json = serde_json::to_string(&open_items)?;
    let t = now() as i64;

    conn.execute(
        "INSERT INTO episodes (conversation_id, seq_start, seq_end, summary, decisions, open_items, created)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![conv, seq_start, seq_end, summary, decisions_json, open_items_json, t],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Episode {
        id,
        conversation_id: conv.to_string(),
        seq_start,
        seq_end,
        summary,
        decisions,
        open_items,
        created: t as u64,
    })
}

pub fn get(conn: &Connection, id: i64) -> Option<Episode> {
    let sql = format!("SELECT {COLS} FROM episodes e WHERE e.id = ?1");
    conn.query_row(&sql, params![id], row).optional().ok().flatten()
}

/// Most recent `limit` episodes for `conversation_id`, returned in chronological (`seq_end ASC`) order.
pub fn list_for_conversation(conn: &Connection, conversation_id: &str, limit: usize) -> Vec<Episode> {
    let sql = format!(
        "SELECT {COLS} FROM episodes e WHERE e.conversation_id = ?1 ORDER BY e.seq_end DESC, e.id DESC LIMIT ?2"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else { return vec![] };
    let rows = stmt.query_map(params![conversation_id, limit as i64], row);
    let mut out: Vec<Episode> = rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default();
    out.reverse();
    out
}

pub fn latest_compacted_seq(conn: &Connection, conversation_id: &str) -> Option<i64> {
    conn.query_row(
        "SELECT MAX(seq_end) FROM episodes WHERE conversation_id = ?1",
        params![conversation_id],
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

pub fn search(conn: &Connection, query: &str, limit: usize) -> Vec<Episode> {
    let Some(fts) = fts_query(query) else { return vec![] };
    let sql = format!(
        "SELECT {COLS} FROM episodes_fts f
         JOIN episodes e ON e.id = f.rowid
         WHERE episodes_fts MATCH ?1
         ORDER BY bm25(episodes_fts) ASC, e.id DESC
         LIMIT ?2"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else { return vec![] };
    let rows = stmt.query_map(params![fts, limit as i64], row);
    rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default()
}

/// Render episodes into an `[Earlier Context]` block within `max_chars`, keeping the newest episodes
/// if the list exceeds the budget.
pub fn render_episodes_block(episodes: &[Episode], max_chars: usize) -> Option<String> {
    if episodes.is_empty() || max_chars < 64 {
        return None;
    }
    let header = "[Earlier Context]\n";
    let mut budget = max_chars.saturating_sub(header.chars().count());
    let mut entries = Vec::new();

    for ep in episodes.iter().rev() {
        let mut line = format!("- [turns {}..{}] {}", ep.seq_start, ep.seq_end, ep.summary);
        if !ep.decisions.is_empty() {
            line.push_str(&format!(" | Decisions: {}", ep.decisions.join("; ")));
        }
        if !ep.open_items.is_empty() {
            line.push_str(&format!(" | Open: {}", ep.open_items.join("; ")));
        }
        line.push('\n');
        let len = line.chars().count();
        if len <= budget {
            budget -= len;
            entries.push(line);
        } else if entries.is_empty() && budget > 32 {
            entries.push(format!("{}\n", clip(line.trim_end(), budget - 1)));
            break;
        } else {
            break;
        }
    }

    if entries.is_empty() {
        return None;
    }
    entries.reverse();
    let mut out = String::from(header);
    for e in entries {
        out.push_str(&e);
    }
    Some(out.trim_end().to_string())
}

