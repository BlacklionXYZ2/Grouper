//! Long-term memory hub glue: `Db` wrappers, `providers::Message` seen-text adapter,
//! and orchestrator tools (`remember`, `recall`, `update_memory`, `forget`).
//!
//! Storage, FTS5 search, query sanitising and `[Memory]` block construction live in
//! [`core_memory::memory`].

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use core_agent::{Tool, ToolOutput};
pub use core_memory::memory::{MAX_MEMORY_CHARS, RECALL_MAX_CHARS, RECALL_TOP, SCHEMA, fts_query};
use core_protocol::{MemoryEntry, ToolDef};
use serde_json::{Value, json};

use crate::db::Db;
use crate::server::Hub;

impl Db {
    pub fn add_memory(&self, content: &str, tags: &[String], conversation_id: Option<&str>) -> Result<MemoryEntry> {
        core_memory::memory::add(&self.c(), content, tags, conversation_id)
    }

    pub fn memory(&self, id: i64) -> Option<MemoryEntry> {
        core_memory::memory::get(&self.c(), id)
    }

    /// Change a memory's text (and tags, if given). `None` if there's no such memory.
    pub fn update_memory(&self, id: i64, content: &str, tags: Option<&[String]>) -> Result<Option<MemoryEntry>> {
        core_memory::memory::update(&self.c(), id, content, tags)
    }

    /// Returns false if there was no such memory.
    pub fn delete_memory(&self, id: i64) -> Result<bool> {
        core_memory::memory::delete(&self.c(), id)
    }

    /// Most recently changed first.
    pub fn memories(&self, limit: usize) -> Vec<MemoryEntry> {
        core_memory::memory::list(&self.r(), limit)
    }

    /// Best matches for free text, by BM25. Empty when nothing in the text is searchable.
    pub fn search_memories(&self, text: &str, limit: usize) -> Vec<MemoryEntry> {
        core_memory::memory::search(&self.r(), text, limit)
    }

    /// Record that these memories were just shown to a model.
    pub fn touch_memories(&self, ids: &[i64]) {
        core_memory::memory::touch(&self.c(), ids);
    }

    pub fn hybrid_search_memories(&self, text: &str, query_vec: Option<&[f32]>, limit: usize) -> Vec<MemoryEntry> {
        core_memory::memory::hybrid_search(&self.r(), text, query_vec, limit)
    }

    pub fn get_core_block(&self, scope: &str, key: &str) -> Option<core_protocol::CoreBlock> {
        core_memory::blocks::get(&self.r(), scope, key)
    }

    pub fn list_core_blocks(&self, scope: Option<&str>) -> Vec<core_protocol::CoreBlock> {
        core_memory::blocks::list(&self.r(), scope)
    }

    pub fn set_core_block(
        &self,
        scope: &str,
        key: &str,
        content: &str,
        expected_version: Option<u64>,
    ) -> Result<core_protocol::CoreBlock> {
        core_memory::blocks::set(&self.c(), scope, key, content, expected_version)
    }

    pub fn delete_core_block(&self, scope: &str, key: &str) -> Result<bool> {
        core_memory::blocks::delete(&self.c(), scope, key)
    }

    pub fn render_core_blocks(&self, conversation_id: Option<&str>) -> Option<String> {
        core_memory::blocks::render_prompt_block(&self.r(), conversation_id)
    }

    pub fn add_episode(
        &self,
        conversation_id: &str,
        seq_start: i64,
        seq_end: i64,
        summary: &str,
        decisions: &[String],
        open_items: &[String],
    ) -> Result<core_protocol::Episode> {
        core_memory::episodes::add(&self.c(), conversation_id, seq_start, seq_end, summary, decisions, open_items)
    }

    pub fn get_episode(&self, id: i64) -> Option<core_protocol::Episode> {
        core_memory::episodes::get(&self.r(), id)
    }

    pub fn list_episodes(&self, conversation_id: &str, limit: usize) -> Vec<core_protocol::Episode> {
        core_memory::episodes::list_for_conversation(&self.r(), conversation_id, limit)
    }

    pub fn latest_compacted_seq(&self, conversation_id: &str) -> Option<i64> {
        core_memory::episodes::latest_compacted_seq(&self.r(), conversation_id)
    }

    pub fn search_episodes(&self, query: &str, limit: usize) -> Vec<core_protocol::Episode> {
        core_memory::episodes::search(&self.r(), query, limit)
    }
}

/// The `[Memory]` blocks already in a conversation's history, for [`recall_block`]'s `seen`.
pub fn seen_text(history: &[providers::Message]) -> String {
    core_memory::memory::seen_text(
        history
            .iter()
            .filter(|m| m.role == providers::Role::User)
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                providers::Block::Text { text } => Some(text.as_str()),
                _ => None,
            }),
    )
}

/// The `[Memory]` block for a turn: up to [`RECALL_TOP`] memories matching `query`,
/// capped at about [`RECALL_MAX_CHARS`]. Memories whose current text already appears
/// in `seen` (the conversation so far) are skipped, since the model already has them.
/// Marks the included memories as used. `None` when nothing new matches.
pub fn recall_block(db: &Db, query: &str, seen: &str) -> Option<String> {
    core_memory::memory::recall_block(&db.c(), query, seen)
}

// ---- orchestrator tools

pub fn memory_tools(hub: &Arc<Hub>, conversation_id: &str) -> Vec<Arc<dyn Tool>> {
    let ctx = || MemCtx { hub: hub.clone(), conversation_id: conversation_id.to_string() };
    vec![
        Arc::new(Remember(ctx())),
        Arc::new(Recall(ctx())),
        Arc::new(UpdateMemory(ctx())),
        Arc::new(Forget(ctx())),
        Arc::new(MemoryBlockGet(ctx())),
        Arc::new(MemoryBlockSet(ctx())),
        Arc::new(EpisodeSearch(ctx())),
        Arc::new(EpisodeGet(ctx())),
    ]
}

struct MemCtx {
    hub: Arc<Hub>,
    conversation_id: String,
}

/// A memory id given as a number or a numeric string (`3`, `"3"`, `"#3"`).
fn id_arg(input: &Value) -> Option<i64> {
    let v = input.get("id")?;
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().trim_start_matches('#').parse().ok()))
}

fn tags_arg(input: &Value) -> Option<Vec<String>> {
    match input.get("tags")? {
        Value::Array(a) => Some(a.iter().filter_map(Value::as_str).map(String::from).collect()),
        Value::String(s) => Some(core_memory::memory::split_tags(s)),
        _ => None,
    }
}

fn content_arg(input: &Value) -> String {
    input.get("content").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn brief(m: &MemoryEntry) -> Value {
    json!({"id": m.id, "content": m.content, "tags": m.tags, "updated": m.updated})
}

struct Remember(MemCtx);
#[async_trait]
impl Tool for Remember {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "remember".into(),
            description: "Save a lasting fact or preference about the user or their projects to long-term memory, \
                          shared by every conversation. One self-contained fact per call. Not for transient task \
                          details or secrets."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "content": {"type": "string", "description": "The fact, written so it makes sense on its own later"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional short keywords, e.g. a project name"}
            }, "required": ["content"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let tags = tags_arg(&input).unwrap_or_default();
        match self.0.hub.db.add_memory(&content_arg(&input), &tags, Some(&self.0.conversation_id)) {
            Ok(m) => ToolOutput::ok(json!({"saved": true, "id": m.id}).to_string()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct Recall(MemCtx);
#[async_trait]
impl Tool for Recall {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "recall".into(),
            description: "Search long-term memory. Relevant memories already arrive each turn in a [Memory] block; \
                          use this to look for something specific. An empty query lists the most recent memories."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "query": {"type": "string", "description": "Words to search for"},
                "limit": {"type": "integer", "description": "Most results to return (default 8)"}
            }, "required": ["query"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let query = input.get("query").and_then(Value::as_str).unwrap_or_default();
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(8).clamp(1, 50) as usize;
        let db = &self.0.hub.db;
        let found = if query.trim().is_empty() { db.memories(limit) } else { db.search_memories(query, limit) };
        db.touch_memories(&found.iter().map(|m| m.id).collect::<Vec<_>>());
        if found.is_empty() {
            return ToolOutput::ok("No memories match.");
        }
        ToolOutput::ok(serde_json::to_string_pretty(&found.iter().map(brief).collect::<Vec<_>>()).unwrap_or_default())
    }
}

struct UpdateMemory(MemCtx);
#[async_trait]
impl Tool for UpdateMemory {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "update_memory".into(),
            description: "Replace the text of a memory that's wrong or out of date (ids are shown as #id).".into(),
            input_schema: json!({"type": "object", "properties": {
                "id": {"type": "integer"},
                "content": {"type": "string", "description": "The full new text"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional; replaces the tags"}
            }, "required": ["id", "content"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(id) = id_arg(&input) else { return ToolOutput::err("id must be a memory id number") };
        let tags = tags_arg(&input);
        match self.0.hub.db.update_memory(id, &content_arg(&input), tags.as_deref()) {
            Ok(Some(m)) => ToolOutput::ok(json!({"updated": true, "id": m.id}).to_string()),
            Ok(None) => ToolOutput::err(format!("no memory #{id}")),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct Forget(MemCtx);
#[async_trait]
impl Tool for Forget {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "forget".into(),
            description: "Delete a memory (ids are shown as #id), e.g. when the user asks you to forget it.".into(),
            input_schema: json!({"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(id) = id_arg(&input) else { return ToolOutput::err("id must be a memory id number") };
        match self.0.hub.db.delete_memory(id) {
            Ok(true) => ToolOutput::ok(format!("forgot #{id}")),
            Ok(false) => ToolOutput::err(format!("no memory #{id}")),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

fn resolve_scope(input: &Value, conversation_id: &str) -> String {
    match input.get("scope").and_then(Value::as_str).map(str::trim) {
        Some("room") => core_memory::blocks::room_scope(conversation_id),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => core_memory::blocks::GLOBAL_SCOPE.to_string(),
    }
}

struct MemoryBlockGet(MemCtx);
#[async_trait]
impl Tool for MemoryBlockGet {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "memory_block_get".into(),
            description: "Read Tier 0 core state blocks ('global' or 'room'). Omit 'key' to list all blocks in that scope.".into(),
            input_schema: json!({"type": "object", "properties": {
                "scope": {"type": "string", "description": "'global' (default) or 'room'"},
                "key": {"type": "string", "description": "Optional block key, e.g. user_profile, active_goals, agent_scratchpad, instructions"}
            }}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let scope = resolve_scope(&input, &self.0.conversation_id);
        if let Some(key) = input.get("key").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            match self.0.hub.db.get_core_block(&scope, key) {
                Some(b) => ToolOutput::ok(serde_json::to_string_pretty(&b).unwrap_or_default()),
                None => ToolOutput::ok(format!("No block '{scope}/{key}'.")),
            }
        } else {
            let list = self.0.hub.db.list_core_blocks(Some(&scope));
            if list.is_empty() {
                ToolOutput::ok(format!("No core blocks in scope '{scope}'."))
            } else {
                ToolOutput::ok(serde_json::to_string_pretty(&list).unwrap_or_default())
            }
        }
    }
}

struct MemoryBlockSet(MemCtx);
#[async_trait]
impl Tool for MemoryBlockSet {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "memory_block_set".into(),
            description: "Create or update a Tier 0 core state block ('global' or 'room') injected into every turn's system prompt.".into(),
            input_schema: json!({"type": "object", "properties": {
                "scope": {"type": "string", "description": "'global' (default) or 'room'"},
                "key": {"type": "string", "description": "Block key ([a-z0-9_-]), e.g. user_profile, active_goals, agent_scratchpad"},
                "content": {"type": "string", "description": "Full updated block content"},
                "expected_version": {"type": "integer", "description": "Optional optimistic concurrency version"}
            }, "required": ["key", "content"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let scope = resolve_scope(&input, &self.0.conversation_id);
        let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
        let expected = input.get("expected_version").and_then(Value::as_u64);
        match self.0.hub.db.set_core_block(&scope, key, &content_arg(&input), expected) {
            Ok(b) => ToolOutput::ok(serde_json::to_string_pretty(&b).unwrap_or_default()),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct EpisodeSearch(MemCtx);
#[async_trait]
impl Tool for EpisodeSearch {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "episode_search".into(),
            description: "Search compacted conversation episodes by keyword.".into(),
            input_schema: json!({"type": "object", "properties": {
                "query": {"type": "string", "description": "Search terms"},
                "limit": {"type": "integer", "description": "Max results (default 6)"}
            }, "required": ["query"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let query = input.get("query").and_then(Value::as_str).unwrap_or_default();
        let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(6).clamp(1, 25) as usize;
        let hits = self.0.hub.db.search_episodes(query, limit);
        if hits.is_empty() {
            return ToolOutput::ok("No matching episodes.");
        }
        ToolOutput::ok(serde_json::to_string_pretty(&hits).unwrap_or_default())
    }
}

struct EpisodeGet(MemCtx);
#[async_trait]
impl Tool for EpisodeGet {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "episode_get".into(),
            description: "Fetch a compacted episode by id.".into(),
            input_schema: json!({"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(id) = id_arg(&input) else { return ToolOutput::err("id must be an episode id number") };
        match self.0.hub.db.get_episode(id) {
            Some(ep) => ToolOutput::ok(serde_json::to_string_pretty(&ep).unwrap_or_default()),
            None => ToolOutput::err(format!("no episode #{id}")),
        }
    }
}

