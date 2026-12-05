//! Tier 0 always-on core state blocks (`global` or `room:<conversation_id>`).
//!
//! Small, structured blocks (user profile, active goals, scratchpad, room
//! instructions) that are injected into the system prompt on every turn so
//! persistent agents maintain continuity across models and sessions.

use anyhow::{Result, bail};
use core_protocol::CoreBlock;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{clip, now};

pub const GLOBAL_SCOPE: &str = "global";
pub const MAX_BLOCK_CHARS: usize = 4000;
pub const CORE_BLOCKS_MAX_CHARS: usize = 6000;

pub fn room_scope(conversation_id: &str) -> String {
    format!("room:{conversation_id}")
}

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS core_blocks (
  scope TEXT NOT NULL,
  key TEXT NOT NULL,
  content TEXT NOT NULL,
  updated INTEGER NOT NULL,
  version INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (scope, key)
);
";

/// Create the `core_blocks` table.
pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

fn validate_key(key: &str) -> Result<String> {
    let k = key.trim().to_lowercase();
    if k.is_empty() || k.len() > 64 {
        bail!("block key must be 1..=64 characters");
    }
    if !k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        bail!("block key must use [a-z0-9_-]");
    }
    Ok(k)
}

fn validate_scope(scope: &str) -> Result<String> {
    let s = scope.trim();
    if s == GLOBAL_SCOPE {
        return Ok(GLOBAL_SCOPE.to_string());
    }
    if let Some(rest) = s.strip_prefix("room:")
        && !rest.trim().is_empty()
    {
        return Ok(format!("room:{}", rest.trim()));
    }
    bail!("scope must be 'global' or 'room:<conversation_id>'");
}

fn clean_content(content: &str) -> Result<String> {
    let c = content.trim();
    if c.is_empty() {
        bail!("block content is empty");
    }
    if c.chars().count() > MAX_BLOCK_CHARS {
        bail!("block content exceeds {MAX_BLOCK_CHARS} characters");
    }
    Ok(c.to_string())
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<CoreBlock> {
    Ok(CoreBlock {
        scope: r.get(0)?,
        key: r.get(1)?,
        content: r.get(2)?,
        updated: r.get::<_, i64>(3)? as u64,
        version: r.get::<_, i64>(4)? as u64,
    })
}

pub fn get(conn: &Connection, scope: &str, key: &str) -> Option<CoreBlock> {
    let scope = validate_scope(scope).ok()?;
    let key = validate_key(key).ok()?;
    conn.query_row(
        "SELECT scope, key, content, updated, version FROM core_blocks WHERE scope = ?1 AND key = ?2",
        params![scope, key],
        row,
    )
    .optional()
    .ok()
    .flatten()
}

pub fn list(conn: &Connection, scope: Option<&str>) -> Vec<CoreBlock> {
    let mut blocks: Vec<CoreBlock> = match scope {
        Some(s) => {
            let Ok(scope) = validate_scope(s) else { return vec![] };
            let Ok(mut stmt) = conn.prepare(
                "SELECT scope, key, content, updated, version FROM core_blocks WHERE scope = ?1 ORDER BY key ASC",
            ) else {
                return vec![];
            };
            let rows = stmt.query_map(params![scope], row);
            rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default()
        }
        None => {
            let Ok(mut stmt) = conn.prepare(
                "SELECT scope, key, content, updated, version FROM core_blocks ORDER BY scope ASC, key ASC",
            ) else {
                return vec![];
            };
            let rows = stmt.query_map([], row);
            rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default()
        }
    };
    // Ensure global appears before room:* when listing all scopes.
    blocks.sort_by(|a, b| (a.scope != GLOBAL_SCOPE, &a.scope, &a.key).cmp(&(b.scope != GLOBAL_SCOPE, &b.scope, &b.key)));
    blocks
}

pub fn set(
    conn: &Connection,
    scope: &str,
    key: &str,
    content: &str,
    expected_version: Option<u64>,
) -> Result<CoreBlock> {
    let scope = validate_scope(scope)?;
    let key = validate_key(key)?;
    let content = clean_content(content)?;
    let t = now() as i64;

    let existing = get(conn, &scope, &key);
    match (existing, expected_version) {
        (None, Some(v)) if v != 0 => {
            bail!("version conflict: block '{scope}/{key}' does not exist (expected version {v})");
        }
        (Some(cur), Some(v)) if cur.version != v => {
            bail!("version conflict: block '{scope}/{key}' is at version {}, not {v}", cur.version);
        }
        (None, _) => {
            conn.execute(
                "INSERT INTO core_blocks (scope, key, content, updated, version) VALUES (?1, ?2, ?3, ?4, 1)",
                params![scope, key, content, t],
            )?;
            Ok(CoreBlock { scope, key, content, updated: t as u64, version: 1 })
        }
        (Some(cur), _) => {
            let next_version = cur.version + 1;
            let changed = conn.execute(
                "UPDATE core_blocks SET content = ?1, updated = ?2, version = ?3 WHERE scope = ?4 AND key = ?5 AND version = ?6",
                params![content, t, next_version as i64, scope, key, cur.version as i64],
            )?;
            if changed == 0 {
                bail!("version conflict updating '{scope}/{key}'");
            }
            Ok(CoreBlock { scope, key, content, updated: t as u64, version: next_version })
        }
    }
}

pub fn delete(conn: &Connection, scope: &str, key: &str) -> Result<bool> {
    let scope = validate_scope(scope)?;
    let key = validate_key(key)?;
    let changed = conn.execute("DELETE FROM core_blocks WHERE scope = ?1 AND key = ?2", params![scope, key])?;
    Ok(changed > 0)
}

/// Render `[Core State]` for prompt injection: global blocks first, then room blocks for
/// `conversation_id`, capped at [`CORE_BLOCKS_MAX_CHARS`]. Returns `None` when empty.
pub fn render_prompt_block(conn: &Connection, conversation_id: Option<&str>) -> Option<String> {
    let mut blocks = list(conn, Some(GLOBAL_SCOPE));
    if let Some(conv_id) = conversation_id {
        blocks.extend(list(conn, Some(&room_scope(conv_id))));
    }
    if blocks.is_empty() {
        return None;
    }

    let mut out = String::from("[Core State]\n");
    let mut used = out.chars().count();
    let mut added = 0usize;

    for b in blocks {
        let label = if b.scope == GLOBAL_SCOPE { b.key.clone() } else { format!("room:{}", b.key) };
        let line = format!("- {label} (v{}): {}\n", b.version, b.content);
        let len = line.chars().count();
        if used + len > CORE_BLOCKS_MAX_CHARS {
            if added == 0 {
                let remaining = CORE_BLOCKS_MAX_CHARS.saturating_sub(used + label.chars().count() + 16);
                if remaining > 20 {
                    out.push_str(&format!("- {label} (v{}): {}\n", b.version, clip(&b.content, remaining)));
                    added += 1;
                }
            }
            break;
        }
        out.push_str(&line);
        used += len;
        added += 1;
    }

    if added == 0 { None } else { Some(out.trim_end().to_string()) }
}

