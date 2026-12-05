//! Durable delivery records for wakes, approvals, and cross-device dispatches.
//!
//! Ensures sleeping devices/agents or reconnecting clients can inspect and ack
//! pending deliveries without losing or double-executing work.

use std::sync::Arc;

use anyhow::{Result, bail};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use core_protocol::DeliveryRecord;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::Value;

use crate::db::{Db, now, random_hex};
use crate::registry::deny_unless_admin;
use crate::server::{Hub, err};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS deliveries (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  conversation_id TEXT,
  target TEXT NOT NULL,
  payload TEXT NOT NULL,
  created INTEGER NOT NULL,
  delivered_at INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS deliveries_target_pending ON deliveries (target, delivered_at, created);
";

fn row(r: &rusqlite::Row) -> rusqlite::Result<DeliveryRecord> {
    let payload_str: String = r.get(4)?;
    let payload = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
    Ok(DeliveryRecord {
        id: r.get(0)?,
        kind: r.get(1)?,
        conversation_id: r.get(2)?,
        target: r.get(3)?,
        payload,
        created: r.get::<_, i64>(5)? as u64,
        delivered_at: r.get::<_, Option<i64>>(6)?.map(|v| v as u64),
        attempts: r.get::<_, i64>(7)? as u64,
    })
}

impl Db {
    pub fn enqueue_delivery(
        &self,
        kind: &str,
        conversation_id: Option<&str>,
        target: &str,
        payload: &Value,
    ) -> Result<DeliveryRecord> {
        let kind = kind.trim();
        let target = target.trim();
        if kind.is_empty() || target.is_empty() {
            bail!("kind and target are required");
        }
        let id = format!("dlv_{}", random_hex(8));
        let payload_str = serde_json::to_string(payload)?;
        let t = now() as i64;
        self.c().execute(
            "INSERT INTO deliveries (id, kind, conversation_id, target, payload, created, delivered_at, attempts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0)",
            params![id, kind, conversation_id, target, payload_str, t],
        )?;
        Ok(DeliveryRecord {
            id,
            kind: kind.to_string(),
            conversation_id: conversation_id.map(String::from),
            target: target.to_string(),
            payload: payload.clone(),
            created: t as u64,
            delivered_at: None,
            attempts: 0,
        })
    }

    pub fn pending_deliveries(&self, target: Option<&str>, pending_only: bool, limit: usize) -> Vec<DeliveryRecord> {
        let r = self.r();
        let limit = limit.clamp(1, 500) as i64;
        let sql = match (target, pending_only) {
            (Some(_), true) => {
                "SELECT id, kind, conversation_id, target, payload, created, delivered_at, attempts
                 FROM deliveries WHERE target = ?1 AND delivered_at IS NULL ORDER BY created ASC LIMIT ?2"
            }
            (Some(_), false) => {
                "SELECT id, kind, conversation_id, target, payload, created, delivered_at, attempts
                 FROM deliveries WHERE target = ?1 ORDER BY created DESC LIMIT ?2"
            }
            (None, true) => {
                "SELECT id, kind, conversation_id, target, payload, created, delivered_at, attempts
                 FROM deliveries WHERE delivered_at IS NULL ORDER BY created ASC LIMIT ?1"
            }
            (None, false) => {
                "SELECT id, kind, conversation_id, target, payload, created, delivered_at, attempts
                 FROM deliveries ORDER BY created DESC LIMIT ?1"
            }
        };
        let Ok(mut st) = r.prepare(sql) else { return vec![] };
        let rows = match target {
            Some(t) => st.query_map(params![t, limit], row),
            None => st.query_map(params![limit], row),
        };
        rows.map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    pub fn mark_delivered(&self, id: &str) -> Result<Option<DeliveryRecord>> {
        let t = now() as i64;
        let c = self.c();
        c.execute(
            "UPDATE deliveries SET delivered_at = COALESCE(delivered_at, ?1) WHERE id = ?2",
            params![t, id],
        )?;
        c.query_row(
            "SELECT id, kind, conversation_id, target, payload, created, delivered_at, attempts
             FROM deliveries WHERE id = ?1",
            params![id],
            row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn record_delivery_attempt(&self, id: &str) -> Result<bool> {
        let changed = self.c().execute("UPDATE deliveries SET attempts = attempts + 1 WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }
}

#[derive(Deserialize)]
struct DeliveriesQuery {
    target: Option<String>,
    #[serde(default = "default_pending")]
    pending: bool,
    limit: Option<usize>,
}

fn default_pending() -> bool {
    true
}

pub fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/deliveries", get(list_deliveries))
        .route("/v1/deliveries/{id}/ack", post(ack_delivery))
}

async fn list_deliveries(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<DeliveriesQuery>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let list = hub.db.pending_deliveries(q.target.as_deref(), q.pending, q.limit.unwrap_or(50));
    Json(list).into_response()
}

async fn ack_delivery(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.mark_delivered(&id) {
        Ok(Some(rec)) => Json(rec).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, format!("no delivery {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

