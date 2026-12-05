//! Switch-inspired Rooms: standing instructions, named roles, attached references,
//! and room-to-room navigation links per conversation.

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use core_agent::{Tool, ToolOutput};
use core_protocol::{RoomInfo, RoomLink, RoomReference, RoomRole, ToolDef};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::{Db, now};
use crate::registry::deny_unless_admin;
use crate::server::{Hub, err};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS room_meta (
  conversation_id TEXT PRIMARY KEY,
  instructions TEXT NOT NULL DEFAULT '',
  roles TEXT NOT NULL DEFAULT '[]',
  updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS room_references (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conversation_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  target TEXT NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS room_references_conv ON room_references (conversation_id, id);
CREATE TABLE IF NOT EXISTS room_links (
  from_conversation_id TEXT NOT NULL,
  to_conversation_id TEXT NOT NULL,
  label TEXT NOT NULL DEFAULT '',
  created INTEGER NOT NULL,
  PRIMARY KEY (from_conversation_id, to_conversation_id)
);
";

impl Db {
    pub fn room_info(&self, conversation_id: &str) -> RoomInfo {
        let r = self.r();
        let (instructions, roles, updated) = r
            .query_row(
                "SELECT instructions, roles, updated FROM room_meta WHERE conversation_id = ?1",
                params![conversation_id],
                |row| {
                    let roles_json: String = row.get(1)?;
                    let roles = serde_json::from_str::<Vec<RoomRole>>(&roles_json).unwrap_or_default();
                    Ok((row.get::<_, String>(0)?, roles, row.get::<_, i64>(2)? as u64))
                },
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default();

        let references = r
            .prepare(
                "SELECT id, conversation_id, kind, target, note, created
                 FROM room_references WHERE conversation_id = ?1 ORDER BY id ASC",
            )
            .ok()
            .and_then(|mut st| {
                st.query_map(params![conversation_id], |row| {
                    Ok(RoomReference {
                        id: row.get(0)?,
                        conversation_id: row.get(1)?,
                        kind: row.get(2)?,
                        target: row.get(3)?,
                        note: row.get(4)?,
                        created: row.get::<_, i64>(5)? as u64,
                    })
                })
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default();

        let links = r
            .prepare(
                "SELECT from_conversation_id, to_conversation_id, label, created
                 FROM room_links WHERE from_conversation_id = ?1 ORDER BY created ASC",
            )
            .ok()
            .and_then(|mut st| {
                st.query_map(params![conversation_id], |row| {
                    Ok(RoomLink {
                        from_conversation_id: row.get(0)?,
                        to_conversation_id: row.get(1)?,
                        label: row.get(2)?,
                        created: row.get::<_, i64>(3)? as u64,
                    })
                })
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default();

        RoomInfo {
            conversation_id: conversation_id.to_string(),
            instructions,
            roles,
            references,
            links,
            updated,
        }
    }

    pub fn set_room_meta(&self, conversation_id: &str, instructions: &str, roles: &[RoomRole]) -> Result<RoomInfo> {
        let conv = conversation_id.trim();
        if conv.is_empty() {
            bail!("conversation_id is empty");
        }
        let instructions = instructions.trim().to_string();
        let roles_json = serde_json::to_string(roles)?;
        let t = now() as i64;
        self.c().execute(
            "INSERT INTO room_meta (conversation_id, instructions, roles, updated)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(conversation_id) DO UPDATE SET
               instructions = excluded.instructions,
               roles = excluded.roles,
               updated = excluded.updated",
            params![conv, instructions, roles_json, t],
        )?;
        Ok(self.room_info(conv))
    }

    pub fn add_room_reference(
        &self,
        conversation_id: &str,
        kind: &str,
        target: &str,
        note: &str,
    ) -> Result<RoomReference> {
        let conv = conversation_id.trim();
        let kind = kind.trim();
        let target = target.trim();
        if conv.is_empty() || kind.is_empty() || target.is_empty() {
            bail!("conversation_id, kind, and target are required");
        }
        let note = note.trim().to_string();
        let t = now() as i64;
        let c = self.c();
        c.execute(
            "INSERT INTO room_references (conversation_id, kind, target, note, created) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![conv, kind, target, note, t],
        )?;
        let id = c.last_insert_rowid();
        Ok(RoomReference {
            id,
            conversation_id: conv.to_string(),
            kind: kind.to_string(),
            target: target.to_string(),
            note,
            created: t as u64,
        })
    }

    pub fn delete_room_reference(&self, conversation_id: &str, ref_id: i64) -> Result<bool> {
        let changed = self.c().execute(
            "DELETE FROM room_references WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id, ref_id],
        )?;
        Ok(changed > 0)
    }

    pub fn add_room_link(&self, from_id: &str, to_id: &str, label: &str) -> Result<RoomLink> {
        let from = from_id.trim();
        let to = to_id.trim();
        if from.is_empty() || to.is_empty() || from == to {
            bail!("valid distinct from/to conversation ids are required");
        }
        let label = label.trim().to_string();
        let t = now() as i64;
        self.c().execute(
            "INSERT INTO room_links (from_conversation_id, to_conversation_id, label, created)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(from_conversation_id, to_conversation_id) DO UPDATE SET
               label = excluded.label",
            params![from, to, label, t],
        )?;
        Ok(RoomLink {
            from_conversation_id: from.to_string(),
            to_conversation_id: to.to_string(),
            label,
            created: t as u64,
        })
    }

    pub fn delete_room_link(&self, from_id: &str, to_id: &str) -> Result<bool> {
        let changed = self.c().execute(
            "DELETE FROM room_links WHERE from_conversation_id = ?1 AND to_conversation_id = ?2",
            params![from_id, to_id],
        )?;
        Ok(changed > 0)
    }

    /// Render `[Room Context]` for prompt injection. Returns `None` when the room has no
    /// standing instructions, roles, references, or links.
    pub fn render_room_context(&self, conversation_id: &str) -> Option<String> {
        let info = self.room_info(conversation_id);
        if info.instructions.is_empty()
            && info.roles.is_empty()
            && info.references.is_empty()
            && info.links.is_empty()
        {
            return None;
        }
        let mut out = String::from("[Room Context]\n");
        if !info.instructions.is_empty() {
            out.push_str(&format!("Instructions: {}\n", info.instructions));
        }
        if !info.roles.is_empty() {
            let roles: Vec<String> = info
                .roles
                .iter()
                .map(|r| {
                    if r.instructions.is_empty() {
                        format!("@{} -> {}", r.role, r.agent_name)
                    } else {
                        format!("@{} -> {} ({})", r.role, r.agent_name, r.instructions)
                    }
                })
                .collect();
            out.push_str(&format!("Roles: {}\n", roles.join("; ")));
        }
        if !info.references.is_empty() {
            out.push_str("References:\n");
            for r in &info.references {
                if r.note.is_empty() {
                    out.push_str(&format!("- [{}] {}\n", r.kind, r.target));
                } else {
                    out.push_str(&format!("- [{}] {} — {}\n", r.kind, r.target, r.note));
                }
            }
        }
        if !info.links.is_empty() {
            let links: Vec<String> = info
                .links
                .iter()
                .map(|l| {
                    if l.label.is_empty() {
                        l.to_conversation_id.clone()
                    } else {
                        format!("{} ({})", l.to_conversation_id, l.label)
                    }
                })
                .collect();
            out.push_str(&format!("Linked rooms: {}\n", links.join(", ")));
        }
        Some(out.trim_end().to_string())
    }
}

// ---- HTTP API

#[derive(Deserialize)]
struct SetRoomBody {
    instructions: String,
    #[serde(default)]
    roles: Option<Vec<RoomRole>>,
}

#[derive(Deserialize)]
struct AddReferenceBody {
    kind: String,
    target: String,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
struct AddLinkBody {
    to_conversation_id: String,
    #[serde(default)]
    label: String,
}

pub fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/conversations/{id}/room", get(get_room).put(put_room))
        .route("/v1/conversations/{id}/room/references", post(post_reference))
        .route("/v1/conversations/{id}/room/references/{ref_id}", delete(delete_reference))
        .route("/v1/conversations/{id}/room/links", post(post_link))
        .route("/v1/conversations/{id}/room/links/{to_id}", delete(delete_link))
}

async fn get_room(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    Json(hub.db.room_info(&id)).into_response()
}

async fn put_room(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SetRoomBody>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let roles = body.roles.unwrap_or_else(|| hub.db.room_info(&id).roles);
    match hub.db.set_room_meta(&id, &body.instructions, &roles) {
        Ok(info) => Json(info).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn post_reference(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AddReferenceBody>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.add_room_reference(&id, &body.kind, &body.target, &body.note) {
        Ok(r) => Json(r).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_reference(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path((id, ref_id)): Path<(String, i64)>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.delete_room_reference(&id, ref_id) {
        Ok(true) => Json(json!({"deleted": ref_id})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no reference #{ref_id}")),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn post_link(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AddLinkBody>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.add_room_link(&id, &body.to_conversation_id, &body.label) {
        Ok(l) => Json(l).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_link(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path((id, to_id)): Path<(String, String)>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match hub.db.delete_room_link(&id, &to_id) {
        Ok(true) => Json(json!({"deleted": to_id})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no link to {to_id}")),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

// ---- Orchestrator tools

pub fn room_tools(hub: &Arc<Hub>, conversation_id: &str) -> Vec<Arc<dyn Tool>> {
    let ctx = || RoomCtx { hub: hub.clone(), conversation_id: conversation_id.to_string() };
    vec![
        Arc::new(RoomInfoTool(ctx())),
        Arc::new(RoomSetInstructionsTool(ctx())),
        Arc::new(RoomAddReferenceTool(ctx())),
        Arc::new(RoomLinkTool(ctx())),
    ]
}

struct RoomCtx {
    hub: Arc<Hub>,
    conversation_id: String,
}

struct RoomInfoTool(RoomCtx);
#[async_trait]
impl Tool for RoomInfoTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "room_info".into(),
            description: "Inspect this room's standing instructions, roles, attached references, and linked rooms."
                .into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }
    async fn call(&self, _input: Value) -> ToolOutput {
        let info = self.0.hub.db.room_info(&self.0.conversation_id);
        ToolOutput::ok(serde_json::to_string_pretty(&info).unwrap_or_default())
    }
}

struct RoomSetInstructionsTool(RoomCtx);
#[async_trait]
impl Tool for RoomSetInstructionsTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "room_set_instructions".into(),
            description: "Set standing instructions (and optional roles) for this room.".into(),
            input_schema: json!({"type": "object", "properties": {
                "instructions": {"type": "string", "description": "Standing rules/context for this room"},
                "roles": {"type": "array", "items": {"type": "object", "properties": {
                    "role": {"type": "string"},
                    "agent_name": {"type": "string"},
                    "instructions": {"type": "string"}
                }, "required": ["role", "agent_name"]}}
            }, "required": ["instructions"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let instructions = input.get("instructions").and_then(Value::as_str).unwrap_or_default();
        let roles: Vec<RoomRole> = input
            .get("roles")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_else(|| self.0.hub.db.room_info(&self.0.conversation_id).roles);
        match self.0.hub.db.set_room_meta(&self.0.conversation_id, instructions, &roles) {
            Ok(info) => ToolOutput::ok(serde_json::to_string_pretty(&info).unwrap_or_default()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct RoomAddReferenceTool(RoomCtx);
#[async_trait]
impl Tool for RoomAddReferenceTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "room_add_reference".into(),
            description: "Attach a folder, repo, doc, or URL reference to this room with a note on when to consult it."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "kind": {"type": "string", "description": "e.g. folder, repo, doc, url"},
                "target": {"type": "string", "description": "e.g. @projects/Grouper or https://..."},
                "note": {"type": "string", "description": "When and why to consult this reference"}
            }, "required": ["kind", "target"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let kind = input.get("kind").and_then(Value::as_str).unwrap_or_default();
        let target = input.get("target").and_then(Value::as_str).unwrap_or_default();
        let note = input.get("note").and_then(Value::as_str).unwrap_or_default();
        match self.0.hub.db.add_room_reference(&self.0.conversation_id, kind, target, note) {
            Ok(r) => ToolOutput::ok(serde_json::to_string_pretty(&r).unwrap_or_default()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct RoomLinkTool(RoomCtx);
#[async_trait]
impl Tool for RoomLinkTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "room_link".into(),
            description: "Link this room to another conversation/room with an optional label.".into(),
            input_schema: json!({"type": "object", "properties": {
                "to_conversation_id": {"type": "string"},
                "label": {"type": "string"}
            }, "required": ["to_conversation_id"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let to = input.get("to_conversation_id").and_then(Value::as_str).unwrap_or_default();
        let label = input.get("label").and_then(Value::as_str).unwrap_or_default();
        match self.0.hub.db.add_room_link(&self.0.conversation_id, to, label) {
            Ok(l) => ToolOutput::ok(serde_json::to_string_pretty(&l).unwrap_or_default()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

