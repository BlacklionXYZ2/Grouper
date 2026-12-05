//! Automatic and on-demand provider model synchronization.
//!
//! Calls [`crate::discover::discover_detailed`] for an API provider's preset, upserts
//! every chat-capable model with prices and metadata, tracks consecutive misses to hide
//! models absent from two successive successful listings (never deleting rows), and picks
//! initial `orchestrator` / `standard` role defaults only when the registry has no visible
//! models yet.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use core_protocol::{ModelEntry, ProviderConfig};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog;
use crate::db::{Db, now};
use crate::discover::{self, DiscoverResult, DiscoveredModel, Preset, PriceSource, ToolsSupport};
use crate::server::Hub;

/// Consecutive successful listings a model must be absent from before it is marked hidden (`gone`).
const MISSES_BEFORE_HIDE: i64 = 2;

/// Role defaults chosen when syncing into an empty registry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard: Option<String>,
}

impl SyncDefaults {
    fn is_empty(&self) -> bool {
        self.orchestrator.is_none() && self.standard.is_none()
    }
}

/// Summary of one provider model sync, returned by `POST /v1/providers/{id}/sync` and
/// stored on the provider under `options.sync`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResult {
    pub provider_id: String,
    pub added: usize,
    pub updated: usize,
    pub hidden: usize,
    pub filtered: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<SyncDefaults>,
}

/// Reason a provider cannot be synced directly by the hub's API discovery path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncError {
    NotFound(String),
    NotSyncable(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(msg) | Self::NotSyncable(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SyncError {}

/// Resolve the discovery preset for a saved provider.
pub fn resolve_preset(provider: &ProviderConfig) -> Preset {
    let opt_preset = provider
        .options
        .get("preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(raw) = opt_preset
        && let Ok(preset) = Preset::from_str(raw)
    {
        return preset;
    }
    if provider.kind == "anthropic" {
        return Preset::Anthropic;
    }
    let from_url = Preset::resolve(None, provider.base_url.as_deref());
    if from_url != Preset::Generic {
        return from_url;
    }
    if provider.base_url.as_deref().map(str::trim).is_none_or(str::is_empty)
        && let Ok(preset) = Preset::from_str(&provider.id)
    {
        return preset;
    }
    Preset::Generic
}

/// Whether this provider is an API provider that can be synced directly by the hub.
pub fn is_api_provider(provider: &ProviderConfig) -> bool {
    matches!(provider.kind.as_str(), "openai" | "anthropic") && provider.via_device().is_none()
}

/// Whether saving or running the daily tick for this provider should trigger model sync.
pub fn is_syncable(provider: &ProviderConfig) -> bool {
    if !is_api_provider(provider) {
        return false;
    }
    let has_key = provider.api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
    let is_local = provider.base_url.as_deref().is_some_and(core_registry::is_local_url);
    has_key || is_local
}

/// Spawn a background sync after `PUT /v1/providers/{id}` saves a syncable provider.
///
/// Failures are logged and stored in `providers.options.sync`; they never fail the save.
pub fn spawn_provider_sync(hub: Arc<Hub>, provider_id: String) {
    tokio::spawn(async move {
        match sync_provider(&hub, &provider_id).await {
            Ok(result) => {
                if let Some(err) = &result.error {
                    tracing::warn!(provider = %provider_id, error = %err, "background model sync failed");
                } else {
                    tracing::info!(
                        provider = %provider_id,
                        added = result.added,
                        updated = result.updated,
                        hidden = result.hidden,
                        filtered = result.filtered,
                        "background model sync complete"
                    );
                }
            }
            Err(err) => {
                tracing::debug!(provider = %provider_id, error = %err, "skipped background model sync");
            }
        }
    });
}

/// Sync all configured API providers (used by the daily periodic tick).
pub async fn sync_all_providers(hub: &Hub) -> Vec<SyncResult> {
    let providers = match hub.db.providers() {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("could not read providers for daily model sync: {err:#}");
            return Vec::new();
        }
    };
    let mut results = Vec::new();
    for provider in providers {
        if !is_syncable(&provider) {
            continue;
        }
        match sync_provider(hub, &provider.id).await {
            Ok(result) => results.push(result),
            Err(err) => {
                tracing::warn!(provider = %provider.id, "daily model sync skipped: {err}");
            }
        }
    }
    results
}

/// Sync one provider by id.
///
/// Returns `Err(SyncError::NotFound)` if no such provider exists, or
/// `Err(SyncError::NotSyncable)` for harness/scripted/via_device providers.
/// Upstream HTTP/network/empty-listing failures return `Ok(SyncResult)` with
/// `error: Some(...)`, zero counts, and no changes to the registry.
pub async fn sync_provider(hub: &Hub, provider_id: &str) -> std::result::Result<SyncResult, SyncError> {
    let provider = match hub.db.provider(provider_id) {
        Ok(Some(p)) => p,
        Ok(None) => return Err(SyncError::NotFound(format!("no provider {provider_id}"))),
        Err(err) => {
            return Ok(record_error(&hub.db, provider_id, None, format!("could not load provider: {err:#}"), 0));
        }
    };
    sync_provider_config(&hub.db, &provider).await
}

/// Sync using an already-loaded [`ProviderConfig`].
pub async fn sync_provider_config(
    db: &Db,
    provider: &ProviderConfig,
) -> std::result::Result<SyncResult, SyncError> {
    if provider.via_device().is_some() {
        return Err(SyncError::NotSyncable(format!(
            "provider {} is hosted on a device; via_device model listing is not yet supported",
            provider.id
        )));
    }
    if !matches!(provider.kind.as_str(), "openai" | "anthropic") {
        return Err(SyncError::NotSyncable(format!(
            "provider {} (kind {}) does not support API model discovery",
            provider.id, provider.kind
        )));
    }

    let preset = resolve_preset(provider);
    let discovered = discover::discover_detailed(
        preset,
        provider.base_url.as_deref(),
        provider.api_key.as_deref(),
    )
    .await;

    let synced_at = now();
    match discovered {
        Ok(res) if res.models.is_empty() => {
            let msg = if res.filtered > 0 {
                format!("provider returned no chat-capable models ({} non-chat filtered)", res.filtered)
            } else {
                "provider returned an empty model listing".to_string()
            };
            Ok(record_error(db, &provider.id, provider.api_key.as_deref(), msg, res.filtered))
        }
        Ok(res) => match apply_discovery(db, provider, &res, synced_at) {
            Ok(result) => {
                save_sync_status(db, &provider.id, &result);
                Ok(result)
            }
            Err(err) => {
                let msg = sanitize_error(&format!("{err:#}"), provider.api_key.as_deref());
                Ok(record_error(db, &provider.id, provider.api_key.as_deref(), msg, res.filtered))
            }
        },
        Err(err) => {
            let msg = sanitize_error(&format!("{err:#}"), provider.api_key.as_deref());
            Ok(record_error(db, &provider.id, provider.api_key.as_deref(), msg, 0))
        }
    }
}

fn sanitize_error(msg: &str, api_key: Option<&str>) -> String {
    match api_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => msg.replace(key, "[redacted]"),
        None => msg.to_string(),
    }
}

fn record_error(
    db: &Db,
    provider_id: &str,
    api_key: Option<&str>,
    error: String,
    filtered: usize,
) -> SyncResult {
    let result = SyncResult {
        provider_id: provider_id.to_string(),
        added: 0,
        updated: 0,
        hidden: 0,
        filtered,
        synced_at: Some(now()),
        error: Some(sanitize_error(&error, api_key)),
        defaults: None,
    };
    save_sync_status(db, provider_id, &result);
    result
}

fn price_source_str(src: PriceSource) -> &'static str {
    match src {
        PriceSource::Catalog => "catalog",
        PriceSource::Xai => "xai",
        PriceSource::Table => "table",
        PriceSource::None => "none",
    }
}

fn tools_str(tools: ToolsSupport) -> &'static str {
    match tools {
        ToolsSupport::Yes => "yes",
        ToolsSupport::No => "no",
        ToolsSupport::Unknown => "unknown",
    }
}

fn effective_rank(d: &DiscoveredModel) -> Option<u32> {
    d.rank
        .or_else(|| discover::lookup_price(&d.id).and_then(|e| e.rank))
        .or_else(|| {
            d.id.split_once('/').and_then(|(_, tail)| {
                let base = tail.split(':').next().unwrap_or(tail);
                discover::lookup_price(base).and_then(|e| e.rank)
            })
        })
}

fn allocate_registry_id(provider_id: &str, model_name: &str, used_ids: &mut HashSet<String>) -> Option<String> {
    let base = catalog::derive_registry_id(model_name);
    if base.is_empty() {
        return None;
    }
    if used_ids.insert(base.clone()) {
        return Some(base);
    }
    let prefixed = format!("{provider_id}-{base}");
    if used_ids.insert(prefixed.clone()) {
        return Some(prefixed);
    }
    for n in 2.. {
        let candidate = format!("{prefixed}-{n}");
        if used_ids.insert(candidate.clone()) {
            return Some(candidate);
        }
    }
    None
}

/// Apply a non-empty discovery result to `db` for `provider`.
///
/// - Upserts every chat-capable discovered model with prices and metadata.
/// - Preserves `use_cases`, `roles`, `local`, `price_source == "manual"` prices, and `hidden_reason == "user"`.
/// - Unhides previously `gone` models that reappear.
/// - Increments `missed_syncs` for unseen `auto` models of this provider and hides (`gone`) after 2 misses.
/// - Picks `orchestrator` and `standard` defaults only if the registry had no visible models before this sync.
pub fn apply_discovery(
    db: &Db,
    provider: &ProviderConfig,
    result: &DiscoverResult,
    synced_at: u64,
) -> Result<SyncResult> {
    if result.models.is_empty() {
        return Ok(SyncResult {
            provider_id: provider.id.clone(),
            added: 0,
            updated: 0,
            hidden: 0,
            filtered: result.filtered,
            synced_at: Some(synced_at),
            error: Some("provider returned an empty model listing".into()),
            defaults: None,
        });
    }

    let existing_all = db.models();
    let registry_was_empty = existing_all.iter().all(|m| m.hidden);
    let preset = resolve_preset(provider);
    let is_local_provider =
        preset == Preset::Generic && provider.base_url.as_deref().is_some_and(core_registry::is_local_url);

    let mut used_ids: HashSet<String> = existing_all.iter().map(|m| m.id.clone()).collect();
    let mut existing_by_model: HashMap<String, Vec<ModelEntry>> = HashMap::new();
    for m in &existing_all {
        if m.provider_id == provider.id {
            existing_by_model.entry(m.model.clone()).or_default().push(m.clone());
        }
    }

    // Deduplicate discovered models by upstream id while preserving order.
    let mut seen_upstream: HashSet<String> = HashSet::new();
    let mut unique_discovered: Vec<&DiscoveredModel> = Vec::with_capacity(result.models.len());
    for d in &result.models {
        if !d.chat_capable || d.id.trim().is_empty() {
            continue;
        }
        if seen_upstream.insert(d.id.clone()) {
            unique_discovered.push(d);
        }
    }
    if unique_discovered.is_empty() {
        return Ok(SyncResult {
            provider_id: provider.id.clone(),
            added: 0,
            updated: 0,
            hidden: 0,
            filtered: result.filtered,
            synced_at: Some(synced_at),
            error: Some("provider returned no chat-capable models".into()),
            defaults: None,
        });
    }

    let mut added = 0usize;
    let mut updated = 0usize;
    let mut seen_registry_ids: HashSet<String> = HashSet::new();
    let mut synced_entries: Vec<(ModelEntry, Option<u32>)> = Vec::new();

    for d in unique_discovered {
        let rank = effective_rank(d);
        let free = (d.price_source == PriceSource::Catalog && d.free) || is_local_provider;

        if let Some(matches) = existing_by_model.get(&d.id) {
            for existing in matches {
                let mut entry = existing.clone();
                entry.last_seen = Some(synced_at);
                if d.display_name.is_some() {
                    entry.display_name = d.display_name.clone();
                }
                if d.context_window > 0 {
                    entry.context_window = d.context_window;
                }
                if !d.modalities.is_empty() {
                    entry.modalities = d.modalities.clone();
                }
                if d.tools != ToolsSupport::Unknown {
                    entry.tools = tools_str(d.tools).to_string();
                }
                if entry.price_source != "manual" {
                    entry.input_price = d.input_price.unwrap_or(0.0);
                    entry.output_price = d.output_price.unwrap_or(0.0);
                    entry.cache_read_price = d.cache_read_price;
                    entry.cache_write_price = d.cache_write_price;
                    entry.price_source = price_source_str(d.price_source).to_string();
                    entry.free = free;
                }
                // Unhide models that were previously hidden as `gone`, never undo `user` hides.
                if entry.hidden && entry.hidden_reason.as_deref() != Some("user") {
                    entry.hidden = false;
                    entry.hidden_reason = None;
                }

                db.upsert_model(&entry)
                    .with_context(|| format!("updating model {} for provider {}", entry.id, provider.id))?;
                if entry.hidden {
                    reset_missed_syncs(db, &entry.id);
                }
                seen_registry_ids.insert(entry.id.clone());
                if !entry.hidden {
                    synced_entries.push((entry, rank));
                }
                updated += 1;
            }
        } else {
            let Some(reg_id) = allocate_registry_id(&provider.id, &d.id, &mut used_ids) else {
                continue;
            };
            let entry = ModelEntry {
                id: reg_id.clone(),
                provider_id: provider.id.clone(),
                model: d.id.clone(),
                input_price: d.input_price.unwrap_or(0.0),
                output_price: d.output_price.unwrap_or(0.0),
                cache_read_price: d.cache_read_price,
                cache_write_price: d.cache_write_price,
                context_window: d.context_window,
                use_cases: String::new(),
                free,
                roles: Vec::new(),
                local: false,
                modalities: d.modalities.clone(),
                kind: "api".to_string(),
                device_id: None,
                // API models never orchestrate through MCP; that flag is for harnesses.
                can_orchestrate: false,
                source: "auto".to_string(),
                hidden: false,
                hidden_reason: None,
                last_seen: Some(synced_at),
                display_name: d.display_name.clone(),
                price_source: price_source_str(d.price_source).to_string(),
                tools: tools_str(d.tools).to_string(),
            };
            db.upsert_model(&entry)
                .with_context(|| format!("inserting model {} for provider {}", entry.id, provider.id))?;
            seen_registry_ids.insert(reg_id);
            synced_entries.push((entry, rank));
            added += 1;
        }
    }

    let hidden = mark_missing_models(db, &provider.id, &seen_registry_ids)?;
    let defaults = if registry_was_empty {
        assign_initial_defaults(db, &synced_entries)?
    } else {
        None
    };

    Ok(SyncResult {
        provider_id: provider.id.clone(),
        added,
        updated,
        hidden,
        filtered: result.filtered,
        synced_at: Some(synced_at),
        error: None,
        defaults,
    })
}

fn reset_missed_syncs(db: &Db, model_id: &str) {
    let _ = db.c().execute("UPDATE models SET missed_syncs = 0 WHERE id = ?1", [model_id]);
}

/// Increment `missed_syncs` for visible `auto` rows of `provider_id` absent from this listing,
/// hiding rows that reach [`MISSES_BEFORE_HIDE`] (`hidden = 1, hidden_reason = 'gone'`).
fn mark_missing_models(db: &Db, provider_id: &str, seen_ids: &HashSet<String>) -> Result<usize> {
    let mut c = db.c();
    let tx = c.transaction()?;
    let candidates: Vec<(String, i64, String)> = {
        let mut st = tx.prepare(
            "SELECT id, missed_syncs, roles FROM models
             WHERE provider_id = ?1 AND source = 'auto' AND hidden = 0",
        )?;
        st.query_map([provider_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut newly_hidden = 0usize;
    for (id, missed, roles) in candidates {
        if seen_ids.contains(&id) {
            continue;
        }
        let next = missed.saturating_add(1);
        if next >= MISSES_BEFORE_HIDE {
            tx.execute(
                "UPDATE models SET missed_syncs = ?1, hidden = 1, hidden_reason = 'gone' WHERE id = ?2",
                params![next, id],
            )?;
            newly_hidden += 1;
            if !roles.trim().is_empty() {
                tracing::warn!(
                    provider = %provider_id,
                    model = %id,
                    roles = %roles,
                    "default model no longer listed by provider and was hidden; pick a new default"
                );
            }
        } else {
            tx.execute("UPDATE models SET missed_syncs = ?1 WHERE id = ?2", params![next, id])?;
        }
    }
    tx.commit()?;
    Ok(newly_hidden)
}

/// Pick initial `orchestrator` and `standard` defaults on an empty registry.
/// Never moves a role that any visible model already holds.
fn assign_initial_defaults(db: &Db, candidates: &[(ModelEntry, Option<u32>)]) -> Result<Option<SyncDefaults>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let visible = db.visible_models();
    let has_orchestrator = visible.iter().any(|m| m.roles.iter().any(|r| r == "orchestrator"));
    let has_standard = visible.iter().any(|m| m.roles.iter().any(|r| r == "standard"));

    let mut chosen = SyncDefaults::default();

    if !has_orchestrator
        && let Some(id) = pick_orchestrator_default(candidates)
    {
        add_role(db, &id, "orchestrator")?;
        chosen.orchestrator = Some(id);
    }

    if !has_standard
        && let Some(id) = pick_standard_default(candidates)
    {
        add_role(db, &id, "standard")?;
        chosen.standard = Some(id);
    }

    Ok((!chosen.is_empty()).then_some(chosen))
}

fn add_role(db: &Db, model_id: &str, role: &str) -> Result<()> {
    let Some(mut entry) = db.find_model(model_id) else {
        bail!("model {model_id} missing when assigning default role {role}");
    };
    if !entry.roles.iter().any(|r| r == role) {
        entry.roles.push(role.to_string());
        db.upsert_model(&entry)?;
    }
    Ok(())
}

/// Pick the highest-ranked tools-capable model (`tools != "no"`).
///
/// Preference order:
/// 1. `tools == "yes"` with a built-in rank (lowest `rank` number wins).
/// 2. `tools == "yes"` without a built-in rank (largest `context_window`, then id).
/// 3. `tools == "unknown"` (lowest `rank` if any, then largest `context_window`, then id).
///
/// Models with `tools == "no"` are never chosen.
fn pick_orchestrator_default(candidates: &[(ModelEntry, Option<u32>)]) -> Option<String> {
    candidates
        .iter()
        .filter(|(m, _)| !m.hidden && !m.is_harness() && m.tools != "no")
        .min_by(|(a, rank_a), (b, rank_b)| {
            let tier = |m: &ModelEntry, rank: Option<u32>| -> u8 {
                match (m.tools.as_str(), rank.is_some()) {
                    ("yes", true) => 0,
                    ("yes", false) => 1,
                    (_, true) => 2,
                    (_, false) => 3,
                }
            };
            tier(a, *rank_a)
                .cmp(&tier(b, *rank_b))
                .then_with(|| rank_a.unwrap_or(u32::MAX).cmp(&rank_b.unwrap_or(u32::MAX)))
                .then_with(|| b.context_window.cmp(&a.context_window))
                .then_with(|| a.id.cmp(&b.id))
        })
        .map(|(m, _)| m.id.clone())
}

/// Pick a free model if there is one, else the cheapest ranked model.
///
/// Falls back to the cheapest priced model (if none are ranked), then to the first
/// candidate by context window / id so an empty generic registry still gets a default.
fn pick_standard_default(candidates: &[(ModelEntry, Option<u32>)]) -> Option<String> {
    let visible: Vec<&(ModelEntry, Option<u32>)> =
        candidates.iter().filter(|(m, _)| !m.hidden && !m.is_harness()).collect();
    if visible.is_empty() {
        return None;
    }

    // 1. Prefer a free model (OpenRouter zero-priced or local provider; never price_source="none").
    if let Some((best_free, _)) = visible
        .iter()
        .copied()
        .filter(|(m, _)| m.free)
        .min_by(|(a, rank_a), (b, rank_b)| {
            rank_a
                .unwrap_or(u32::MAX)
                .cmp(&rank_b.unwrap_or(u32::MAX))
                .then_with(|| b.context_window.cmp(&a.context_window))
                .then_with(|| a.id.cmp(&b.id))
        })
    {
        return Some(best_free.id.clone());
    }

    let combined_price = |m: &ModelEntry| m.input_price + m.output_price;

    // 2. Otherwise the cheapest ranked model with known prices.
    if let Some((best_ranked, _)) = visible
        .iter()
        .copied()
        .filter(|(m, rank)| rank.is_some() && m.price_source != "none")
        .min_by(|(a, rank_a), (b, rank_b)| {
            combined_price(a)
                .total_cmp(&combined_price(b))
                .then_with(|| rank_a.unwrap_or(u32::MAX).cmp(&rank_b.unwrap_or(u32::MAX)))
                .then_with(|| a.id.cmp(&b.id))
        })
    {
        return Some(best_ranked.id.clone());
    }

    // 3. Otherwise cheapest priced model without rank.
    if let Some((best_priced, _)) = visible
        .iter()
        .copied()
        .filter(|(m, _)| m.price_source != "none")
        .min_by(|(a, _), (b, _)| combined_price(a).total_cmp(&combined_price(b)).then_with(|| a.id.cmp(&b.id)))
    {
        return Some(best_priced.id.clone());
    }

    // 4. Unpriced fallback (e.g. remote generic provider with unknown model ids).
    visible
        .into_iter()
        .min_by(|(a, _), (b, _)| b.context_window.cmp(&a.context_window).then_with(|| a.id.cmp(&b.id)))
        .map(|(m, _)| m.id.clone())
}

/// Store the latest sync summary on `providers.options["sync"]` without touching `api_key`.
fn save_sync_status(db: &Db, provider_id: &str, result: &SyncResult) {
    let c = db.c();
    let existing: Option<String> = c
        .query_row("SELECT options FROM providers WHERE id = ?1", [provider_id], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    let Some(raw) = existing else { return };
    let mut obj = match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    if let Ok(val) = serde_json::to_value(result) {
        obj.insert("sync".into(), val);
    }
    let updated = Value::Object(obj).to_string();
    let _ = c.execute("UPDATE providers SET options = ?1 WHERE id = ?2", params![updated, provider_id]);
}

