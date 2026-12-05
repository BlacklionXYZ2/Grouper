//! Model-agnostic Context Compiler & rolling conversation compaction.
//!
//! Assembles the prompt for any target model's context window from:
//! 1. Base system prompt + Tier 0 `[Core State]` (global + room blocks)
//! 2. Tier 1 `[Earlier Context]` compacted episode summaries
//! 3. Recent verbatim turns packed newest-to-oldest within the token budget
//!    (preserving `ToolUse` / `ToolResult` pairs)

use std::sync::Arc;

use core_protocol::ModelEntry;
use providers::{Block, Message, Request, Role};
use serde::Deserialize;

use crate::db::Db;
use crate::server::Hub;

pub const DEFAULT_CONTEXT_WINDOW: usize = 128_000;
pub const COMPACT_TRIGGER_RATIO: f64 = 0.60;
pub const MIN_COMPACT_MESSAGES: usize = 12;
pub const KEEP_RECENT_MESSAGES: usize = 6;

pub fn estimate_tokens(text: &str) -> usize {
    // ~4 chars per token conservative estimate.
    text.chars().count().div_ceil(4)
}

pub fn estimate_message_tokens(msg: &Message) -> usize {
    let mut chars = 16usize;
    for b in &msg.content {
        match b {
            Block::Text { text } => chars += text.chars().count(),
            Block::ToolUse { name, input, .. } => {
                chars += name.chars().count() + input.to_string().chars().count() + 16;
            }
            Block::ToolResult { content, .. } => {
                chars += content.chars().count() + 16;
            }
        }
    }
    chars.div_ceil(4)
}

pub struct CompiledContext {
    pub system: String,
    pub messages: Vec<Message>,
    pub episodes_included: usize,
    pub dropped_messages: usize,
}

fn has_tool_result(msg: &Message) -> bool {
    msg.role == Role::User && msg.content.iter().any(|b| matches!(b, Block::ToolResult { .. }))
}

/// Group `history` into atomic units so a `User(ToolResult)` is never separated from
/// its preceding `Assistant(ToolUse)`.
fn atomic_ranges(history: &[Message]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < history.len() {
        if i + 1 < history.len() && history[i].role == Role::Assistant && has_tool_result(&history[i + 1]) {
            ranges.push((i, i + 2));
            i += 2;
        } else {
            ranges.push((i, i + 1));
            i += 1;
        }
    }
    ranges
}

/// Compile the system prompt and budgeted message window for one turn.
pub fn compile_turn_context(
    db: &Db,
    conversation_id: &str,
    base_system: &str,
    context_window: usize,
    max_output_tokens: usize,
    history: &[Message],
) -> CompiledContext {
    let window = if context_window == 0 { DEFAULT_CONTEXT_WINDOW } else { context_window };
    let mut system = base_system.to_string();

    if let Some(core_state) = db.render_core_blocks(Some(conversation_id)) {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&core_state);
    }
    if let Some(room_ctx) = db.render_room_context(conversation_id) {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&room_ctx);
    }

    let total_budget = window.saturating_sub(max_output_tokens + 2048).max(4096);
    let system_tokens = estimate_tokens(&system);
    let mut remaining = total_budget.saturating_sub(system_tokens);

    // Reserve up to 15% of the remaining budget for Tier 1 episode summaries.
    let episodes = db.list_episodes(conversation_id, 20);
    let mut episodes_included = 0usize;
    if !episodes.is_empty() {
        let ep_char_budget = ((remaining * 15) / 100).max(256) * 4;
        if let Some(ep_block) = core_memory::episodes::render_episodes_block(&episodes, ep_char_budget) {
            episodes_included = episodes.len().min(ep_block.lines().count().saturating_sub(1));
            let ep_tokens = estimate_tokens(&ep_block);
            if ep_tokens < remaining {
                remaining -= ep_tokens;
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&ep_block);
            }
        }
    }

    if history.is_empty() {
        return CompiledContext { system, messages: vec![], episodes_included, dropped_messages: 0 };
    }

    // If episodes cover up to `seq_end`, skip verbatim messages already compacted
    // (while still keeping at least `KEEP_RECENT_MESSAGES` if available).
    let compacted_end = episodes.last().map(|e| e.seq_end.max(0) as usize);
    let min_keep_start = history.len().saturating_sub(KEEP_RECENT_MESSAGES);
    let floor_idx = compacted_end.map(|end| (end + 1).min(min_keep_start)).unwrap_or(0);

    let slice = &history[floor_idx..];
    let ranges = atomic_ranges(slice);
    let mut chosen_ranges = Vec::new();
    let mut used = 0usize;

    for &(start, end) in ranges.iter().rev() {
        let unit_tokens: usize = slice[start..end].iter().map(estimate_message_tokens).sum();
        if chosen_ranges.is_empty() || used + unit_tokens <= remaining {
            used += unit_tokens;
            chosen_ranges.push((start, end));
        } else {
            break;
        }
    }
    chosen_ranges.reverse();

    let mut messages = Vec::new();
    for (start, end) in chosen_ranges {
        messages.extend(slice[start..end].iter().cloned());
    }
    let dropped_messages = history.len().saturating_sub(messages.len());

    CompiledContext { system, messages, episodes_included, dropped_messages }
}

/// Build a concise, self-contained handoff brief for external CLI harnesses or subagent threads.
pub fn compile_handoff_brief(db: &Db, conversation_id: &str, goal: &str, extra_context: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(core_state) = db.render_core_blocks(Some(conversation_id)) {
        out.push_str(&core_state);
        out.push_str("\n\n");
    }
    if let Some(room_ctx) = db.render_room_context(conversation_id) {
        out.push_str(&room_ctx);
        out.push_str("\n\n");
    }
    let memories = db.search_memories(goal, 5);
    if !memories.is_empty() {
        out.push_str("[Relevant Memories]\n");
        for m in memories {
            out.push_str(&format!("- #{}: {}\n", m.id, m.content));
        }
        out.push('\n');
    }
    out.push_str("[Goal]\n");
    out.push_str(goal.trim());
    if let Some(extra) = extra_context.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\n[Additional Context]\n");
        out.push_str(extra);
    }
    out
}

#[derive(Deserialize)]
struct CompactionJson {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    decisions: Vec<String>,
    #[serde(default)]
    open_items: Vec<String>,
}

fn parse_compaction_output(raw: &str) -> (String, Vec<String>, Vec<String>) {
    let trimmed = raw.trim();
    let json_candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);

    if let Ok(parsed) = serde_json::from_str::<CompactionJson>(json_candidate)
        && !parsed.summary.trim().is_empty()
    {
        return (parsed.summary.trim().to_string(), parsed.decisions, parsed.open_items);
    }
    (trimmed.to_string(), vec![], vec![])
}

/// Summarize older uncompacted turns into a Tier 1 `Episode` in the background when
/// the uncompacted history exceeds `COMPACT_TRIGGER_RATIO` of the model's context window.
pub async fn maybe_compact_conversation(
    hub: &Arc<Hub>,
    conversation_id: &str,
    model: &ModelEntry,
    history: &[Message],
) {
    let last_seq = hub.db.latest_compacted_seq(conversation_id);
    let start_idx = last_seq.map(|s| (s + 1).max(0) as usize).unwrap_or(0);
    if history.len() <= start_idx + KEEP_RECENT_MESSAGES {
        return;
    }
    let uncompacted_count = history.len() - start_idx;
    if uncompacted_count < MIN_COMPACT_MESSAGES {
        return;
    }

    let window = if model.context_window == 0 { DEFAULT_CONTEXT_WINDOW } else { model.context_window as usize };
    let trigger_tokens = ((window as f64) * COMPACT_TRIGGER_RATIO) as usize;
    let uncompacted_tokens: usize = history[start_idx..].iter().map(estimate_message_tokens).sum();
    if uncompacted_tokens < trigger_tokens {
        return;
    }

    let mut end_idx = history.len().saturating_sub(KEEP_RECENT_MESSAGES);
    // Avoid splitting a ToolUse/ToolResult pair at the compaction boundary.
    if end_idx > start_idx && end_idx < history.len() && has_tool_result(&history[end_idx]) {
        end_idx = end_idx.saturating_sub(1);
    }
    if end_idx <= start_idx {
        return;
    }

    let provider = match hub
        .db
        .provider(&model.provider_id)
        .ok()
        .flatten()
        .and_then(|p| hub.build_model_provider(&p, &model.model).ok())
    {
        Some(p) => p,
        None => return,
    };

    let mut transcript = String::new();
    for (offset, msg) in history[start_idx..end_idx].iter().enumerate() {
        let role = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        let text = msg.text();
        if !text.trim().is_empty() {
            transcript.push_str(&format!("[{}] {role}: {}\n", start_idx + offset, text.trim()));
        }
    }
    if transcript.trim().is_empty() {
        return;
    }

    let req = Request {
        model: model.model.clone(),
        system: "Summarize the conversation segment concisely as JSON: \
                 {\"summary\": \"...\", \"decisions\": [\"...\"], \"open_items\": [\"...\"]}. \
                 Keep only durable facts, decisions, and open tasks."
            .to_string(),
        messages: vec![Message::user_text(transcript)],
        tools: vec![],
        max_tokens: 1024,
        effort: None,
    };

    match provider.complete(&req).await {
        Ok(resp) => {
            let text = resp.message.text();
            if text.trim().is_empty() {
                return;
            }
            let (summary, decisions, open_items) = parse_compaction_output(&text);
            let seq_start = start_idx as i64;
            let seq_end = (end_idx - 1) as i64;
            if let Err(e) = hub.db.add_episode(conversation_id, seq_start, seq_end, &summary, &decisions, &open_items) {
                tracing::warn!("compaction episode save failed for {conversation_id}: {e:#}");
            }
        }
        Err(e) => {
            tracing::warn!("compaction summarization failed for {conversation_id}: {e}");
        }
    }
}

