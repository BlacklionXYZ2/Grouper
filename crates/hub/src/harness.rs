//! Hub-side CLI harness registration from device [`DetectedHarness`] scan reports.
//!
//! For each signed-in CLI reported by a device:
//! - Upserts one harness provider row (`id = "<harness>@<device_id>"`, `kind = "harness"`,
//!   `options.via_device = <device_id>`).
//! - Upserts one model row per reported model (`kind = "harness"`, `device_id`,
//!   `can_orchestrate`, `source = "auto"`, `free = false`, `local = false`, prices `0`,
//!   `price_source = "none"`).
//! - Hides (`hidden = true`, `hidden_reason = "gone"`) models or harnesses that disappear,
//!   sign out, or expire — never deleting rows so past threads, usage and outcomes keep
//!   resolving them. `hidden_reason = "user"` is never undone by a report.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Result, bail};
use core_protocol::{
    DetectedHarness, EventBody, HarnessSignIn, HarnessUsage, HubMessage, ModelEntry, Permission, ProviderConfig,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::catalog::derive_registry_id;
use crate::db::{Db, now};
use crate::discover::lookup_price;
use crate::orchestrator::Wake;
use crate::server::{ApprovalAnswer, Hub, QueueResult};

const HARNESS_META_PREFIX: &str = "device_harnesses:";

/// Outcome counts from applying one device's [`DetectedHarness`] report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HarnessReportOutcome {
    pub added: usize,
    pub updated: usize,
    pub hidden: usize,
}

/// Harness CLIs whose headless mode can't be confined (Hermes runs every tool; OpenCode always
/// passes `--auto`). Each turn asks the owner unless that device's chat tool for the agent is Bypass.
pub(crate) const UNCONFINABLE_HARNESSES: &[&str] = &["hermes", "opencode"];

/// Canonical provider id for a harness CLI on a specific device (`claude-code@<device_id>`).
pub fn provider_id(harness: &str, device_id: &str) -> String {
    format!("{}@{}", harness.trim(), device_id.trim())
}

/// Deterministic registry id for a harness model row (`<harness>-<device>-<model>`).
pub fn model_registry_id(harness: &str, device_id: &str, model: &str) -> String {
    let h = derive_registry_id(harness);
    let d = derive_registry_id(device_id);
    let m = derive_registry_id(model);
    format!("{h}-{d}-{m}")
}

fn valid_slug(s: &str) -> bool {
    let s = s.trim();
    (1..=48).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Last-known harness scan report stored for `device_id` (including unsigned-in CLIs).
pub fn device_report(db: &Db, device_id: &str) -> Vec<DetectedHarness> {
    let key = format!("{HARNESS_META_PREFIX}{device_id}");
    let raw: Option<String> = db
        .c()
        .query_row("SELECT value FROM hub_meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_device_report(db: &Db, device_id: &str, harnesses: &[DetectedHarness]) {
    if let Ok(text) = serde_json::to_string(harnesses) {
        let key = format!("{HARNESS_META_PREFIX}{device_id}");
        let _ = db.c().execute(
            "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
            params![key, text],
        );
    }
}

fn provider_belongs_to_device(p: &ProviderConfig, device_id: &str, device_name: &str) -> bool {
    if p.kind != "harness" {
        return false;
    }
    if p.id.ends_with(&format!("@{device_id}")) {
        return true;
    }
    p.via_device().is_some_and(|via| {
        via == device_id || (!device_name.is_empty() && via.eq_ignore_ascii_case(device_name))
    })
}

fn build_provider_options(entry: &DetectedHarness, device_id: &str, installed: bool) -> Value {
    let signed_in = installed && entry.sign_in.is_signed_in();
    let sign_in_str = if installed { entry.sign_in.as_str() } else { HarnessSignIn::NotSignedIn.as_str() };
    let mut obj = serde_json::Map::new();
    obj.insert("harness".into(), json!(entry.harness));
    if !entry.display_name.trim().is_empty() {
        obj.insert("display_name".into(), json!(entry.display_name.trim()));
    }
    obj.insert("via_device".into(), json!(device_id));
    obj.insert("installed".into(), json!(installed));
    obj.insert("signed_in".into(), json!(signed_in));
    obj.insert("sign_in".into(), json!(sign_in_str));
    if let Some(v) = entry.version.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("version".into(), json!(v));
    }
    if !signed_in
        && let Some(cmd) = entry.login_command.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        obj.insert("login_command".into(), json!(cmd));
    }
    obj.insert("can_orchestrate".into(), json!(entry.capabilities.can_orchestrate));
    obj.insert("supports_resume".into(), json!(entry.capabilities.supports_resume));
    obj.insert("supports_mcp".into(), json!(entry.capabilities.supports_mcp));
    Value::Object(obj)
}

fn hide_provider_models(db: &Db, models: &[ModelEntry], pid: &str) -> Result<usize> {
    let mut count = 0usize;
    for m in models.iter().filter(|m| m.provider_id == pid) {
        if m.hidden {
            continue;
        }
        db.set_model_hidden(&m.id, true, Some("gone"))?;
        count += 1;
    }
    Ok(count)
}

/// Apply a device's [`DetectedHarness`] scan report to the hub's provider and model tables.
pub fn apply_report(
    db: &Db,
    device_id: &str,
    harnesses: &[DetectedHarness],
) -> Result<HarnessReportOutcome> {
    let device_id = device_id.trim();
    let Some(device) = db.devices().into_iter().find(|d| d.id == device_id && !d.revoked) else {
        bail!("unknown or revoked device {device_id:?}");
    };

    let cleaned: Vec<DetectedHarness> = harnesses
        .iter()
        .filter(|h| valid_slug(&h.harness))
        .cloned()
        .collect();
    save_device_report(db, device_id, &cleaned);

    let ts = now();
    let existing_providers: HashMap<String, ProviderConfig> = db
        .providers()?
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();
    let all_models = db.models();
    let mut taken_ids: HashSet<String> = all_models.iter().map(|m| m.id.clone()).collect();

    let mut outcome = HarnessReportOutcome::default();
    let mut seen_provider_ids: HashSet<String> = HashSet::new();

    for entry in &cleaned {
        let slug = entry.harness.trim();
        let pid = provider_id(slug, device_id);
        seen_provider_ids.insert(pid.clone());

        if !entry.sign_in.is_signed_in() {
            // Installed but not signed in / expired: register nothing new; if previously
            // registered, update provider options and hide its models without deleting.
            if existing_providers.contains_key(&pid) {
                db.upsert_provider(&ProviderConfig {
                    id: pid.clone(),
                    kind: "harness".into(),
                    base_url: None,
                    api_key: None,
                    options: build_provider_options(entry, device_id, true),
                })?;
                outcome.hidden += hide_provider_models(db, &all_models, &pid)?;
            }
            continue;
        }

        db.upsert_provider(&ProviderConfig {
            id: pid.clone(),
            kind: "harness".into(),
            base_url: None,
            api_key: None,
            options: build_provider_options(entry, device_id, true),
        })?;

        let existing_for_provider: HashMap<&str, &ModelEntry> = all_models
            .iter()
            .filter(|m| m.provider_id == pid)
            .map(|m| (m.model.as_str(), m))
            .collect();

        let mut seen_models: HashSet<String> = HashSet::new();
        let tools_str = if entry.capabilities.supports_mcp || entry.capabilities.can_orchestrate {
            "yes"
        } else {
            "unknown"
        };

        for hm in &entry.models {
            let model_name = hm.id.trim();
            if model_name.is_empty() || !seen_models.insert(model_name.to_string()) {
                continue;
            }
            let table_ctx = lookup_price(model_name).map(|p| p.context_window).unwrap_or(0);

            if let Some(prev) = existing_for_provider.get(model_name) {
                let keep_user_hidden = prev.hidden && prev.hidden_reason.as_deref() == Some("user");
                let updated_entry = ModelEntry {
                    id: prev.id.clone(),
                    provider_id: pid.clone(),
                    model: model_name.to_string(),
                    input_price: 0.0,
                    output_price: 0.0,
                    cache_read_price: None,
                    cache_write_price: None,
                    context_window: if prev.context_window > 0 { prev.context_window } else { table_ctx },
                    use_cases: prev.use_cases.clone(),
                    free: false,
                    roles: prev.roles.clone(),
                    local: false,
                    modalities: prev.modalities.clone(),
                    kind: "harness".into(),
                    device_id: Some(device_id.to_string()),
                    can_orchestrate: entry.capabilities.can_orchestrate,
                    source: "auto".into(),
                    hidden: keep_user_hidden,
                    hidden_reason: keep_user_hidden.then(|| "user".to_string()),
                    last_seen: Some(ts),
                    display_name: hm.display_name.clone().or_else(|| prev.display_name.clone()),
                    price_source: "none".into(),
                    tools: tools_str.into(),
                };
                db.upsert_model(&updated_entry)?;
                outcome.updated += 1;
            } else {
                let base_id = model_registry_id(slug, device_id, model_name);
                let mut reg_id = base_id.clone();
                let mut suffix = 2u32;
                while taken_ids.contains(&reg_id) {
                    reg_id = format!("{base_id}-{suffix}");
                    suffix += 1;
                }
                taken_ids.insert(reg_id.clone());

                let new_entry = ModelEntry {
                    id: reg_id,
                    provider_id: pid.clone(),
                    model: model_name.to_string(),
                    input_price: 0.0,
                    output_price: 0.0,
                    cache_read_price: None,
                    cache_write_price: None,
                    context_window: table_ctx,
                    use_cases: String::new(),
                    free: false,
                    roles: Vec::new(),
                    local: false,
                    modalities: Vec::new(),
                    kind: "harness".into(),
                    device_id: Some(device_id.to_string()),
                    can_orchestrate: entry.capabilities.can_orchestrate,
                    source: "auto".into(),
                    hidden: false,
                    hidden_reason: None,
                    last_seen: Some(ts),
                    display_name: hm.display_name.clone(),
                    price_source: "none".into(),
                    tools: tools_str.into(),
                };
                db.upsert_model(&new_entry)?;
                outcome.added += 1;
            }
        }

        // Hide any previously registered models on this harness that disappeared from its list.
        for prev in existing_for_provider.values() {
            if !seen_models.contains(&prev.model) && !prev.hidden {
                db.set_model_hidden(&prev.id, true, Some("gone"))?;
                outcome.hidden += 1;
            }
        }
    }

    // Hide models of any harness provider on this device whose CLI disappeared from the report.
    for (pid, prov) in &existing_providers {
        if !provider_belongs_to_device(prov, device_id, &device.name) || seen_provider_ids.contains(pid) {
            continue;
        }
        let mut opts = prov.options.as_object().cloned().unwrap_or_default();
        opts.insert("installed".into(), json!(false));
        opts.insert("signed_in".into(), json!(false));
        opts.insert("sign_in".into(), json!(HarnessSignIn::NotSignedIn.as_str()));
        db.upsert_provider(&ProviderConfig {
            id: pid.clone(),
            kind: "harness".into(),
            base_url: None,
            api_key: None,
            options: Value::Object(opts),
        })?;
        outcome.hidden += hide_provider_models(db, &all_models, pid)?;
    }

    Ok(outcome)
}

// ---- Standard-chat harness turn execution & session continuity

const HARNESS_TURN_TIMEOUT: Duration = Duration::from_secs(630);
const MAX_COMPACT_MSG_CHARS: usize = 2_000;
const MAX_COMPACT_TOTAL_CHARS: usize = 16_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessTurnReply {
    pub text: String,
    pub session_id: String,
    pub usage: HarnessUsage,
}

pub(crate) struct PendingHarnessTurn {
    pub(crate) device_id: String,
    pub(crate) conn_id: u64,
    pub(crate) tx: oneshot::Sender<std::result::Result<HarnessTurnReply, String>>,
}

struct ClearPendingOnDrop {
    hub: Weak<Hub>,
    conversation_id: Option<String>,
}

impl ClearPendingOnDrop {
    fn disarm(&mut self) {
        self.conversation_id = None;
    }
}

impl Drop for ClearPendingOnDrop {
    fn drop(&mut self) {
        let (Some(hub), Some(cid)) = (self.hub.upgrade(), self.conversation_id.take()) else {
            return;
        };
        tokio::spawn(async move {
            hub.harness_turns.lock().await.remove(&cid);
        });
    }
}

/// Canonical CLI agent slug (`claude-code`, `codex`, `antigravity`, `grok`, `hermes`, …) for `model`.
pub fn harness_agent_of(model: &ModelEntry, provider: Option<&ProviderConfig>) -> Option<String> {
    if let Some(slug) = provider
        .and_then(|p| p.options.get("harness"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(slug.to_string());
    }
    model
        .provider_id
        .split_once('@')
        .map(|(slug, _)| slug.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn harness_label(model: &ModelEntry, provider: Option<&ProviderConfig>) -> String {
    let cli = provider
        .and_then(|p| p.options.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| harness_agent_of(model, provider))
        .unwrap_or_else(|| model.provider_id.clone());
    format!("{cli} ({})", model.model)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn strip_memory_block(text: &str) -> &str {
    match text.find("\n\n[Memory]\n") {
        Some(idx) => &text[..idx],
        None => text,
    }
}

/// Earlier visible `(role, text)` turns in `conversation_id` before `current_wakes`.
///
/// Used when switching into a harness mid-chat so its first turn carries a compact
/// copy of the earlier visible conversation.
pub(crate) fn prior_visible_turns(
    db: &Db,
    conversation_id: &str,
    current_wakes: &[Wake],
) -> Vec<(&'static str, String)> {
    let mut turns: Vec<(&'static str, String)> = db
        .events(conversation_id, 0, None)
        .into_iter()
        .filter_map(|ev| match ev.body {
            EventBody::UserMessage { text } => {
                let t = text.trim().to_string();
                (!t.is_empty()).then_some(("User", t))
            }
            EventBody::AssistantMessage { text } => {
                let t = text.trim().to_string();
                (!t.is_empty()).then_some(("Assistant", t))
            }
            _ => None,
        })
        .collect();

    // `Hub::chat` records the current turn's `UserMessage` event before waking the worker;
    // strip it so the current message is not duplicated in `[Earlier in this conversation]`.
    for wake in current_wakes.iter().rev() {
        if let Wake::User(u) = wake {
            let expected = u.trim();
            if turns.last().is_some_and(|(role, t)| *role == "User" && t == expected) {
                turns.pop();
            }
        }
    }

    if !turns.is_empty() {
        return turns;
    }

    // Fallback when a test calls `run_turn` directly after populating `db.save_history` without events.
    db.history(conversation_id)
        .into_iter()
        .filter_map(|m| {
            let role = match m.role {
                providers::Role::User => "User",
                providers::Role::Assistant => "Assistant",
            };
            let clean = strip_memory_block(&m.text()).trim().to_string();
            (!clean.is_empty()).then_some((role, clean))
        })
        .collect()
}

/// Build the message sent on the first turn when switching into a harness mid-chat.
pub fn format_switched_message(prior_turns: &[(&str, String)], message: &str) -> String {
    if prior_turns.is_empty() {
        return message.to_string();
    }
    let mut selected_rev: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut omitted = 0usize;
    for (idx, (role, text)) in prior_turns.iter().enumerate().rev() {
        let line = format!("{role}: {}", truncate_chars(text.trim(), MAX_COMPACT_MSG_CHARS));
        let len = line.chars().count() + 1;
        if !selected_rev.is_empty() && used + len > MAX_COMPACT_TOTAL_CHARS {
            omitted = idx + 1;
            break;
        }
        used += len;
        selected_rev.push(line);
    }
    selected_rev.reverse();

    let mut out = String::from("[Earlier in this conversation]\n");
    if omitted > 0 {
        out.push_str(&format!("({omitted} earlier message(s) omitted)\n"));
    }
    out.push_str(&selected_rev.join("\n"));
    out.push_str("\n\n[Current message]\n");
    out.push_str(message);
    out
}

/// MCP chat tool for a harness agent (`hermes` → `hermes__hermes_chat`). That row in
/// `tools` is the device's permission for the agent (`permission.rs` / `tool_permissions`).
fn agent_chat_tool(agent: &str) -> String {
    let own = agent.replace('-', "_");
    format!("{agent}__{own}_chat")
}

/// Bypass on the agent's chat tool (kept even if the tool is currently unavailable).
fn device_tool_is_bypass(db: &Db, device_id: &str, tool: &str) -> bool {
    db.all_tools(Some(device_id)).into_iter().any(|t| t.name == tool && t.permission == Permission::Bypass)
}

fn probe_provider_for_agent(agent: &str) -> Option<&'static str> {
    match agent {
        "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        _ => None,
    }
}

impl Hub {
    /// Unconfinable harnesses (Hermes, OpenCode) can run any tool on the device during the
    /// turn. Ask first, unless the owner set that agent's chat tool to Bypass. Deny and
    /// timeout skip the turn; the caller surfaces the error in the chat.
    async fn approve_unconfined_turn(
        self: &Arc<Self>,
        conversation_id: &str,
        device_id: &str,
        device_name: &str,
        agent: &str,
        label: &str,
        message: &str,
    ) -> Result<(), String> {
        if !UNCONFINABLE_HARNESSES.contains(&agent) {
            return Ok(());
        }
        let tool = agent_chat_tool(agent);
        if device_tool_is_bypass(&self.db, device_id, &tool) {
            return Ok(());
        }
        let approval_id = Hub::new_approval_id();
        let (tx, rx) = oneshot::channel();
        let preview = truncate_chars(message, 400);
        let reason = format!(
            "{label} on {device_name} can run any tool on that device during this turn. It has no safe mode, so this turn waits for you. Message: {preview}"
        );
        let input = json!({
            "harness": label,
            "agent": agent,
            "device": device_name,
            "message": message,
        });
        let asked = self
            .request_conversation_approval(device_id, conversation_id, &approval_id, &tool, input, &reason, tx)
            .await;
        if !asked {
            return Err(format!(
                "Couldn't ask for approval to run {label} on {device_name}, so this turn did not run."
            ));
        }
        match rx.await {
            Ok(ApprovalAnswer::Allow) => Ok(()),
            Ok(ApprovalAnswer::TimedOut { secs }) => {
                let phrase = core_agent::thread::approval_timeout_phrase(secs);
                Err(format!(
                    "{label} on {device_name} was not approved within {phrase}, so this turn did not run. It can run any tool on that device."
                ))
            }
            _ => Err(format!(
                "{label} on {device_name} was denied, so this turn did not run. It can run any tool on that device."
            )),
        }
    }

    /// Execute one harness turn on the device hosting `model`, resuming the
    /// conversation's stored `harness_session` (or seeding a new session with a compact
    /// copy of earlier visible turns when switching into a harness mid-chat).
    ///
    /// `orchestrator_prompt` is set for a project chat. The harness must then be on this
    /// hub's own device, and the turn carries the chat's loopback MCP token.
    pub(crate) async fn run_standard_harness_turn(
        self: &Arc<Self>,
        conversation_id: &str,
        model: &ModelEntry,
        message: &str,
        wakes: &[Wake],
        orchestrator_prompt: Option<String>,
    ) -> std::result::Result<HarnessTurnReply, String> {
        let provider = self
            .db
            .provider(&model.provider_id)
            .map_err(|e| e.to_string())?;
        let Some(agent) = harness_agent_of(model, provider.as_ref()) else {
            return Err(format!("harness model {} has no CLI agent configured", model.id));
        };
        let label = harness_label(model, provider.as_ref());
        let host_ref = model
            .device_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| provider.as_ref().and_then(|p| p.via_device()))
            .ok_or_else(|| format!("{label} has no hosting device configured"))?;

        let (device_id, device_name) = self
            .resolve_device(host_ref)
            .ok_or_else(|| format!("{label} names unknown device {host_ref:?}"))?;

        if orchestrator_prompt.is_some() {
            let hub_id = self.db.hub_device_id();
            if device_id != hub_id {
                let hub_name = self.resolve_device(&hub_id).map(|(_, name)| name).unwrap_or(hub_id);
                return Err(format!(
                    "{label} is on {device_name}, not this hub's computer ({hub_name}). A harness can orchestrate a project chat only from the hub's own device."
                ));
            }
        }

        let conn_id = {
            let live = self.live.lock().await;
            let Some(conn) = live.get(&device_id) else {
                return Err(format!(
                    "{label} runs on {device_name}, which is offline. Bring {device_name} back online or switch models to continue."
                ));
            };
            conn.conn_id
        };

        // Clear any uncommitted session if the user switched between two different harness providers,
        // and check whether this turn resumes an existing continuous session.
        let stored_session = self
            .db
            .conversation_harness_session_for(conversation_id, &model.provider_id);

        let wire_message = if stored_session.is_none() {
            let prior = prior_visible_turns(&self.db, conversation_id, wakes);
            format_switched_message(&prior, message)
        } else {
            message.to_string()
        };

        // Ask before minting an orchestrator token, so a denial leaves the previous token in place.
        self.approve_unconfined_turn(conversation_id, &device_id, &device_name, &agent, &label, &wire_message)
            .await?;

        let (mcp, allowed_tools, system_prompt) = if let Some(prompt) = orchestrator_prompt {
            let port = self.loopback_port();
            if port == 0 {
                return Err(
                    "this hub has no loopback port, so it cannot give the harness its orchestrator MCP endpoint"
                        .into(),
                );
            }
            let token = self
                .db
                .replace_orchestrator_token(conversation_id)
                .map_err(|e| e.to_string())?;
            (
                Some(core_protocol::HarnessMcp {
                    url: format!("http://127.0.0.1:{port}/mcp/orchestrator"),
                    bearer_token: token,
                }),
                vec!["mcp__grouper__*".to_string()],
                Some(prompt),
            )
        } else {
            (None, Vec::new(), None)
        };

        let (tx, rx) = oneshot::channel();
        {
            let mut turns = self.harness_turns.lock().await;
            if turns.contains_key(conversation_id) {
                return Err("a harness turn is already running for this conversation".into());
            }
            turns.insert(
                conversation_id.to_string(),
                PendingHarnessTurn {
                    device_id: device_id.clone(),
                    conn_id,
                    tx,
                },
            );
        }
        let mut guard = ClearPendingOnDrop {
            hub: Arc::downgrade(self),
            conversation_id: Some(conversation_id.to_string()),
        };

        let conv = self.db.conversation(conversation_id);
        let queued = self
            .queue_to_model_host(
                &device_id,
                conn_id,
                HubMessage::HarnessTurn {
                    conversation_id: conversation_id.to_string(),
                    agent: agent.clone(),
                    model: model.model.clone(),
                    session_id: stored_session,
                    message: wire_message,
                    mcp,
                    allowed_tools,
                    system_prompt,
                    effort: conv.as_ref().and_then(|c| c.effort.clone()),
                    ultracode: conv.as_ref().is_some_and(|c| c.ultracode),
                },
            )
            .await;

        if queued != QueueResult::Sent {
            self.harness_turns.lock().await.remove(conversation_id);
            guard.disarm();
            return Err(if queued == QueueResult::Full {
                format!("{device_name} is busy; try again shortly.")
            } else {
                format!(
                    "{label} runs on {device_name}, which is offline. Bring {device_name} back online or switch models to continue."
                )
            });
        }

        let outcome = tokio::time::timeout(HARNESS_TURN_TIMEOUT, rx).await;
        if !self.harness_turns.lock().await.contains_key(conversation_id) {
            guard.disarm();
        }
        let reply = match outcome {
            Ok(Ok(Ok(reply))) => reply,
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Err(_)) => {
                return Err(format!(
                    "{device_name} disconnected while running {label}."
                ));
            }
            Err(_) => {
                return Err(format!(
                    "{label} on {device_name} timed out."
                ));
            }
        };

        if !reply.session_id.trim().is_empty() {
            self.db.set_conversation_harness_session(
                conversation_id,
                &model.provider_id,
                Some(reply.session_id.trim()),
            );
        }
        self.db.record_subscription_usage(
            Some(conversation_id),
            None,
            &model.provider_id,
            &model.model,
            reply.usage.input_tokens,
            reply.usage.output_tokens,
            reply.usage.cache_read_tokens,
            reply.usage.cache_write_tokens,
        );
        if let Some(probe_name) = probe_provider_for_agent(&agent) {
            let hub = Arc::clone(self);
            let dev = device_id.clone();
            tokio::spawn(async move {
                crate::usage::probe_device(&hub, &dev, Some(&[probe_name])).await;
            });
        }
        Ok(reply)
    }

    pub(crate) async fn harness_finished(
        &self,
        device_id: &str,
        conn_id: u64,
        conversation_id: &str,
        text: String,
        session_id: String,
        usage: HarnessUsage,
    ) {
        let pending = {
            let mut turns = self.harness_turns.lock().await;
            if turns
                .get(conversation_id)
                .is_some_and(|p| p.device_id == device_id && p.conn_id == conn_id)
            {
                turns.remove(conversation_id)
            } else {
                None
            }
        };
        if let Some(p) = pending {
            let _ = p.tx.send(Ok(HarnessTurnReply { text, session_id, usage }));
        }
    }

    pub(crate) async fn harness_failed(
        &self,
        device_id: &str,
        conn_id: u64,
        conversation_id: &str,
        error: String,
    ) {
        let pending = {
            let mut turns = self.harness_turns.lock().await;
            if turns
                .get(conversation_id)
                .is_some_and(|p| p.device_id == device_id && p.conn_id == conn_id)
            {
                turns.remove(conversation_id)
            } else {
                None
            }
        };
        if let Some(p) = pending {
            let _ = p.tx.send(Err(error));
        }
    }

    pub(crate) async fn harness_connection_gone(&self, device_id: &str, conn_id: u64) {
        let removed: Vec<PendingHarnessTurn> = {
            let mut turns = self.harness_turns.lock().await;
            let keys: Vec<String> = turns
                .iter()
                .filter(|(_, p)| p.device_id == device_id && p.conn_id == conn_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| turns.remove(&k)).collect()
        };
        if removed.is_empty() {
            return;
        }
        let device_name = self
            .resolve_device(device_id)
            .map(|(_, name)| name)
            .unwrap_or_else(|| device_id.to_string());
        for p in removed {
            let _ = p.tx.send(Err(format!(
                "{device_name} went offline while running the harness turn."
            )));
        }
    }
}

