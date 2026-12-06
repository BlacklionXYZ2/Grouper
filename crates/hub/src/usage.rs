//! Metered usage queries, official provider balance collectors, and device subscription probes.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use core_protocol::tunnel::result_text;
use core_protocol::{
    AgentEvent, EventBody, ModelEntry, ProviderConfig, USAGE_PROBE_TOOL, UsageProbeEntry, UsageProbeResponse,
    UsageSnapshot, UsageSummary, UsageSummaryKey, UsageSummaryModel, UsageSummarySubscription, UsageTotal,
    UsageTotals, mcp_server_of,
};
use providers::{OnDelta, Provider, ProviderError, Request, Response};
use rmcp::model::CallToolRequestParams;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::{Db, now};
use crate::server::Hub;

const COLLECT_INTERVAL: Duration = Duration::from_secs(60 * 60);
const PROBE_INTERVAL: Duration = Duration::from_secs(10 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROBE_RESULTS: usize = 8;
const MAX_SNAPSHOTS_PER_ENTRY: usize = 32;
const MAX_PROBE_STRING_BYTES: usize = 256;
const MAX_LABEL_BYTES: usize = 64;
const MAX_ACCOUNT_KEY_LEN: usize = 64;
pub(crate) const PROBE_PROVIDERS: &[&str] = &["claude", "codex", "grok", "antigravity"];
const PROBE_KINDS: &[&str] = &["window", "spend", "balance", "status"];

/// OpenRouter's account-wide daily free-model allowance, as a usage snapshot.
pub const FREE_LIMIT_KIND: &str = "requests";
pub const FREE_LIMIT_WINDOW: &str = "free requests/day";
pub const FREE_LIMIT_SOURCE: &str = "OpenRouter rate-limit response";
/// Only this much of an error body (untrusted) is looked at.
const MAX_LIMIT_TEXT_BYTES: usize = 16 * 1024;
/// Header objects longer than this are not searched further.
const MAX_LIMIT_HEADERS: usize = 64;
/// A request limit above this isn't a plausible daily allowance; it is dropped.
const MAX_FREE_LIMIT: u64 = 10_000_000;
/// The same reading again within this many seconds isn't stored twice.
const FREE_LIMIT_DEDUPE_SECS: u64 = 60;

pub use core_registry::cost::parse_time;

/// A provider row `(id, kind, base_url, via_device)` that is a billed API key.
fn is_billed_key(p: &ProviderRow) -> bool {
    p.1 != "harness" && p.1 != "scripted" && p.3.is_none() && !p.2.as_deref().is_some_and(core_registry::is_local_url)
}

impl Db {
    /// Totals in the half-open time range `[since, until)`, optionally for one
    /// conversation and/or one provider id.
    pub fn usage_totals(
        &self,
        since: u64,
        until: u64,
        group: &str,
        conversation: Option<&str>,
        provider: Option<&str>,
    ) -> Result<Vec<UsageTotal>> {
        core_registry::cost::usage_totals(&self.c(), since, until, group, conversation, provider)
    }

    /// The Usage tab's donut and key list in one value (`GET /v1/usage/summary`), for `[since, until)`.
    ///
    /// Only `billing = 'api'` rows feed `total` and `keys`; `billing = 'subscription'` rows are grouped
    /// by harness provider into `subscriptions`. Every non-harness provider is listed, used or not,
    /// and a provider id found in the rows with no registry entry is listed as removed. Model names and
    /// the free / local / priced flags come from the current registry.
    pub fn usage_summary(&self, since: u64, until: u64, conversation: Option<&str>) -> Result<UsageSummary> {
        let (api, subscription) = {
            let c = self.c();
            (
                core_registry::cost::usage_by_provider_model(&c, since, until, conversation, "api")?,
                core_registry::cost::usage_by_provider_model(&c, since, until, conversation, "subscription")?,
            )
        };
        // Providers without their keys, so the summary does not depend on the master key.
        let providers: Vec<ProviderRow> = {
            let c = self.c();
            let mut statement = c.prepare("SELECT id, kind, base_url, options FROM providers ORDER BY id")?;
            statement
                .query_map([], |r| {
                    let options: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null);
                    let via = options.get("via_device").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, via.map(String::from)))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let colors = self.provider_colors();
        let models = self.models();
        // The first registry row for a provider and model name, as `record_usage` prices calls.
        let mut registry: HashMap<(&str, &str), &ModelEntry> = HashMap::new();
        for model in &models {
            registry.entry((model.provider_id.as_str(), model.model.as_str())).or_insert(model);
        }
        let provider_by_id: HashMap<&str, &ProviderRow> = providers.iter().map(|p| (p.0.as_str(), p)).collect();

        // Only a billed API key is listed: not a harness, the scripted test fake, or a local server.
        let mut keys: Vec<UsageSummaryKey> = providers
            .iter()
            .filter(|p| is_billed_key(p))
            .map(|(id, kind, base_url, via)| UsageSummaryKey {
                provider: id.clone(),
                kind: kind.clone(),
                color: colors.get(id).cloned(),
                local: via.is_some() || base_url.as_deref().is_some_and(core_registry::is_local_url),
                removed: false,
                totals: UsageTotals::default(),
                models: Vec::new(),
            })
            .collect();
        let mut total = UsageTotals::default();
        let mut unpriced_calls = 0u64;
        for slice in api {
            // Rows of a provider that is not a billed key (scripted, local) stay out of the totals.
            if provider_by_id.get(slice.provider_id.as_str()).is_some_and(|p| !is_billed_key(p) && p.1 != "harness") {
                continue;
            }
            let position = match keys.iter().position(|k| k.provider == slice.provider_id) {
                Some(position) => position,
                None => {
                    // Either a harness provider that somehow has API-billed rows, or one that was removed.
                    let known = provider_by_id.get(slice.provider_id.as_str());
                    keys.push(UsageSummaryKey {
                        provider: slice.provider_id.clone(),
                        kind: known.map(|p| p.1.clone()).unwrap_or_else(|| "unknown".into()),
                        color: colors.get(&slice.provider_id).cloned(),
                        local: false,
                        removed: known.is_none(),
                        totals: UsageTotals::default(),
                        models: Vec::new(),
                    });
                    keys.len() - 1
                }
            };
            let entry = registry.get(&(slice.provider_id.as_str(), slice.model.as_str())).copied();
            let (name, free, local, priced) = match entry {
                Some(entry) => {
                    let (url, via) = provider_by_id
                        .get(slice.provider_id.as_str())
                        .map(|p| (p.2.as_deref(), p.3.is_some()))
                        .unwrap_or((None, false));
                    let local = core_registry::model_is_local(entry, url, via);
                    let name = entry
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(&entry.model)
                        .to_string();
                    let priced = entry.free || local || entry.input_price > 0.0 || entry.output_price > 0.0;
                    (name, entry.free, local, priced)
                }
                None => (slice.model.clone(), false, false, true),
            };
            if !priced {
                unpriced_calls += slice.totals.calls;
            }
            add_totals(&mut total, &slice.totals);
            add_totals(&mut keys[position].totals, &slice.totals);
            keys[position].models.push(UsageSummaryModel {
                model: slice.model,
                name,
                free,
                local,
                priced,
                totals: slice.totals,
            });
        }
        for key in &mut keys {
            key.models.sort_by(|a, b| {
                b.totals
                    .cost
                    .total_cmp(&a.totals.cost)
                    .then_with(|| tokens(&b.totals).cmp(&tokens(&a.totals)))
                    .then_with(|| a.model.cmp(&b.model))
            });
        }
        keys.sort_by(|a, b| {
            b.totals
                .cost
                .total_cmp(&a.totals.cost)
                .then_with(|| tokens(&b.totals).cmp(&tokens(&a.totals)))
                .then_with(|| a.provider.cmp(&b.provider))
        });

        let mut subscriptions: Vec<UsageSummarySubscription> = Vec::new();
        for slice in subscription {
            if let Some(existing) = subscriptions.iter_mut().find(|s| s.provider == slice.provider_id) {
                add_totals(&mut existing.totals, &slice.totals);
                continue;
            }
            let (slug, suffix) = match slice.provider_id.split_once('@') {
                Some((slug, device)) => (slug.to_string(), Some(device.to_string())),
                None => (slice.provider_id.clone(), None),
            };
            let via = provider_by_id.get(slice.provider_id.as_str()).and_then(|p| p.3.clone());
            let mut totals = UsageTotals::default();
            add_totals(&mut totals, &slice.totals);
            subscriptions.push(UsageSummarySubscription {
                harness: probe_name_of_harness(&slug).to_string(),
                device_id: via.or(suffix).filter(|device| !device.is_empty()),
                provider: slice.provider_id,
                totals,
            });
        }
        subscriptions.sort_by(|a, b| a.provider.cmp(&b.provider));

        Ok(UsageSummary { since, until, total, unpriced_calls, keys, subscriptions })
    }

    /// Give past API calls of a model that were recorded at cost 0 (no price then) the cost its
    /// current prices imply. Rows that already have a cost are left alone. Returns the rows changed.
    pub fn reprice_unpriced_usage(&self, m: &ModelEntry) -> Result<usize> {
        let kind = self.provider(&m.provider_id)?.map(|p| p.kind);
        let c = self.c();
        let rows: Vec<(i64, u64, u64, u64, u64)> = {
            let mut statement = c.prepare(
                "SELECT rowid, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens FROM usage
                 WHERE provider_id = ?1 AND model = ?2 AND billing = 'api' AND cost = 0",
            )?;
            statement
                .query_map(params![m.provider_id, m.model], |r| {
                    Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64, r.get::<_, i64>(4)? as u64))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut changed = 0;
        for (rowid, input, output, read, write) in rows {
            let cost = core_registry::cost::estimate_cost(m, kind.as_deref(), input, output, read, write);
            if cost > 0.0 {
                changed += c.execute("UPDATE usage SET cost = ?1 WHERE rowid = ?2", params![cost, rowid])?;
            }
        }
        Ok(changed)
    }

    /// Calls to `:free` models recorded in `[since, until)`, per provider id. The usage
    /// table holds calls that returned usage, so failed calls aren't counted.
    pub fn free_model_calls(&self, since: u64, until: u64) -> Result<HashMap<String, u64>> {
        let c = self.c();
        let mut statement = c.prepare(
            "SELECT provider_id, COUNT(*) FROM usage
             WHERE ts >= ?1 AND ts < ?2 AND model LIKE '%:free'
             GROUP BY provider_id",
        )?;
        Ok(statement
            .query_map(params![since as i64, until as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    /// Store what an OpenRouter 429 said about the daily free-model allowance. The same
    /// reading again within a minute is skipped, so a burst of failures stays one row.
    /// Returns whether a row was stored.
    pub fn record_free_limit(&self, provider: &str, limit: &FreeLimit, fetched_at: u64) -> Result<bool> {
        let last: Option<(Option<f64>, Option<i64>, i64)> = self
            .c()
            .query_row(
                "SELECT limit_amount, resets_at, fetched_at FROM usage_snapshots
                 WHERE provider = ?1 AND account = ?1 AND kind = ?2 AND window = ?3 AND device_id IS NULL
                 ORDER BY fetched_at DESC, id DESC LIMIT 1",
                params![provider, FREE_LIMIT_KIND, FREE_LIMIT_WINDOW],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((last_limit, last_reset, last_at)) = last
            && last_limit == limit.limit.map(|l| l as f64)
            && last_reset == limit.resets_at.map(|r| r as i64)
            && (last_at.max(0) as u64).saturating_add(FREE_LIMIT_DEDUPE_SECS) > fetched_at
        {
            return Ok(false);
        }
        self.add_usage_snapshots(&[free_limit_snapshot(provider, limit, fetched_at)])?;
        Ok(true)
    }

    pub fn add_usage_snapshots(&self, snapshots: &[UsageSnapshot]) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        for snapshot in snapshots {
            tx.execute(
                "INSERT INTO usage_snapshots
                 (account, provider, kind, window, used_pct, used_amount, limit_amount, currency,
                  resets_at, source, device_id, fetched_at, label, account_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    snapshot.account,
                    snapshot.provider,
                    snapshot.kind,
                    snapshot.window,
                    snapshot.used_pct,
                    snapshot.used_amount,
                    snapshot.limit_amount,
                    snapshot.currency,
                    snapshot.resets_at.map(|v| v as i64),
                    snapshot.source,
                    snapshot.device_id,
                    snapshot.fetched_at as i64,
                    snapshot.label.as_deref().and_then(clean_label),
                    snapshot.account_key.as_deref().and_then(clean_account_key),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Store one device's probe results, stamping `device_id` and `source = "probe"`.
    ///
    /// Healthy results clear any prior `kind = "status"` rows for `(device_id, provider)`.
    /// Non-ok results (`not_signed_in`, `expired`, `unavailable`) replace the single
    /// `kind = "status"` row for `(device_id, provider)` while keeping any earlier
    /// `kind = "window"` observations intact (marked by their age).
    pub fn store_device_probe_results(
        &self,
        device_id: &str,
        results: &[UsageProbeEntry],
        fetched_at: u64,
    ) -> Result<usize> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let mut stored = 0usize;
        for entry in results.iter().take(MAX_PROBE_RESULTS) {
            let provider = entry.provider.trim().to_ascii_lowercase();
            if !PROBE_PROVIDERS.contains(&provider.as_str()) {
                continue;
            }
            tx.execute(
                "DELETE FROM usage_snapshots WHERE device_id = ?1 AND provider = ?2 AND kind = 'status'",
                params![device_id, provider],
            )?;
            if entry.status == "ok" && !entry.snapshots.is_empty() {
                for snap in entry.snapshots.iter().take(MAX_SNAPSHOTS_PER_ENTRY) {
                    let snap_provider = if snap.provider.trim().is_empty() {
                        provider.clone()
                    } else {
                        snap.provider.trim().to_ascii_lowercase()
                    };
                    if !PROBE_PROVIDERS.contains(&snap_provider.as_str()) {
                        continue;
                    }
                    let kind = snap.kind.trim().to_ascii_lowercase();
                    if !PROBE_KINDS.contains(&kind.as_str()) {
                        continue;
                    }
                    let account = cap_probe_string(if snap.account.trim().is_empty() {
                        snap_provider.clone()
                    } else {
                        snap.account.trim().to_string()
                    });
                    let window = cap_probe_string(snap.window.trim().to_string());
                    let currency = snap.currency.as_deref().map(|s| cap_probe_string(s.trim().to_string()));
                    let label = snap.label.as_deref().and_then(clean_label);
                    let account_key = snap.account_key.as_deref().and_then(clean_account_key);
                    tx.execute(
                        "INSERT INTO usage_snapshots
                         (account, provider, kind, window, used_pct, used_amount, limit_amount, currency,
                          resets_at, source, device_id, fetched_at, label, account_key)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                        params![
                            account,
                            snap_provider,
                            kind,
                            window,
                            snap.used_pct,
                            snap.used_amount,
                            snap.limit_amount,
                            currency,
                            snap.resets_at.map(|v| v as i64),
                            "probe",
                            Some(device_id),
                            fetched_at as i64,
                            label,
                            account_key,
                        ],
                    )?;
                    stored += 1;
                }
            } else {
                let status_text = cap_probe_string(
                    entry
                        .message
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&entry.status)
                        .to_string(),
                );
                tx.execute(
                    "INSERT INTO usage_snapshots
                     (account, provider, kind, window, used_pct, used_amount, limit_amount, currency,
                      resets_at, source, device_id, fetched_at)
                     VALUES (?1, ?2, 'status', ?3, NULL, NULL, NULL, NULL, NULL, 'probe', ?4, ?5)",
                    params![provider, provider, status_text, device_id, fetched_at as i64],
                )?;
                stored += 1;
            }
        }
        tx.commit()?;
        Ok(stored)
    }

    /// The newest observation for each provider/account/device/kind/window/currency tuple.
    pub fn prune_disabled_probe_snapshots(&self, device_id: &str, enabled: bool, providers: &[String]) {
        let c = self.c();
        if !enabled {
            let _ = c.execute(
                "DELETE FROM usage_snapshots WHERE device_id = ?1 AND source = 'probe'",
                [device_id],
            );
            return;
        }
        if providers.is_empty() {
            return;
        }
        let allowed: std::collections::HashSet<String> =
            providers.iter().map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()).collect();
        if allowed.is_empty() {
            return;
        }
        let existing: Vec<String> = {
            let Ok(mut st) = c.prepare(
                "SELECT DISTINCT provider FROM usage_snapshots WHERE device_id = ?1 AND source = 'probe'",
            ) else {
                return;
            };
            st.query_map([device_id], |r| r.get::<_, String>(0))
                .map(|rows| rows.filter_map(Result::ok).collect())
                .unwrap_or_default()
        };
        for prov in existing {
            if !allowed.contains(&prov.to_ascii_lowercase()) {
                let _ = c.execute(
                    "DELETE FROM usage_snapshots WHERE device_id = ?1 AND source = 'probe' AND provider = ?2",
                    params![device_id, prov],
                );
            }
        }
    }

    pub fn latest_usage_snapshots(&self) -> Result<Vec<UsageSnapshot>> {
        let c = self.c();
        let mut statement = c.prepare(
            "SELECT account, provider, kind, window, used_pct, used_amount, limit_amount, currency,
                    resets_at, source, device_id, fetched_at, label, account_key
             FROM usage_snapshots s
             WHERE (s.device_id IS NULL OR s.device_id NOT IN (SELECT id FROM devices WHERE revoked = 1))
               AND id = (
               SELECT id FROM usage_snapshots newest
               WHERE newest.account = s.account AND newest.provider = s.provider
                 AND newest.kind = s.kind AND newest.window = s.window
                 AND newest.currency IS s.currency AND newest.device_id IS s.device_id
               ORDER BY fetched_at DESC, id DESC LIMIT 1
             )
             ORDER BY provider, account, device_id, kind, window, currency",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(UsageSnapshot {
                    account: row.get(0)?,
                    provider: row.get(1)?,
                    kind: row.get(2)?,
                    window: row.get(3)?,
                    used_pct: row.get(4)?,
                    used_amount: row.get(5)?,
                    limit_amount: row.get(6)?,
                    currency: row.get(7)?,
                    resets_at: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
                    source: row.get(9)?,
                    device_id: row.get(10)?,
                    fetched_at: row.get::<_, i64>(11)? as u64,
                    label: row.get(12)?,
                    account_key: row.get(13)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// A provider row without its key: id, kind, base URL, `options.via_device`.
type ProviderRow = (String, String, Option<String>, Option<String>);

fn add_totals(into: &mut UsageTotals, from: &UsageTotals) {
    into.calls += from.calls;
    into.input_tokens += from.input_tokens;
    into.output_tokens += from.output_tokens;
    into.cache_read_tokens += from.cache_read_tokens;
    into.cache_write_tokens += from.cache_write_tokens;
    into.cost += from.cost;
}

fn tokens(totals: &UsageTotals) -> u64 {
    totals.input_tokens + totals.output_tokens + totals.cache_read_tokens + totals.cache_write_tokens
}

/// The probe provider name that reads a harness's plan (`claude-code` -> `claude`); a harness
/// without a probe keeps its own slug.
fn probe_name_of_harness(slug: &str) -> &str {
    match slug {
        "claude-code" => "claude",
        other => other,
    }
}

/// A window label from a device: control characters removed, trimmed, at most 64 bytes.
/// `None` when nothing is left.
fn clean_label(value: &str) -> Option<String> {
    let text: String = value.chars().filter(|c| !c.is_control()).collect();
    let mut text = text.trim().to_string();
    let mut end = text.len().min(MAX_LABEL_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    let text = text.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

/// An account fingerprint: at most 64 hex characters, else dropped. Lower-cased.
fn clean_account_key(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= MAX_ACCOUNT_KEY_LEN && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn cap_probe_string(mut value: String) -> String {
    if value.len() <= MAX_PROBE_STRING_BYTES {
        return value;
    }
    let mut end = MAX_PROBE_STRING_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Collector {
    OpenRouter,
    DeepSeek,
}

fn collector(provider: &ProviderConfig) -> Option<Collector> {
    if provider.kind != "openai" || provider.api_key.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    // Includes the provider called "openrouter" with no base_url, which `providers::openai`
    // points at OpenRouter.
    if is_openrouter(provider) {
        return Some(Collector::OpenRouter);
    }
    let host = provider
        .base_url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))?;
    (host == "api.deepseek.com").then_some(Collector::DeepSeek)
}

#[derive(Debug, Serialize)]
pub struct RefreshResult {
    pub providers_checked: usize,
    pub devices_probed: usize,
    pub snapshots_stored: usize,
}

/// Probe one online opted-in device over its unlisted internal MCP tool and store snapshots.
pub async fn probe_device(hub: &Hub, device_id: &str, providers: Option<&[&str]>) -> usize {
    let peer = {
        let live = hub.live.lock().await;
        match live.get(device_id) {
            Some(l) if l.usage_probes => l.mcp.clone(),
            _ => None,
        }
    };
    let Some(peer) = peer else { return 0 };
    // Only ask for readings the device advertised; the hub never widens what a device reads.
    let advertised = hub.db.device_usage_probes(device_id).1;
    let wanted: Option<Vec<&str>> = providers
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().copied().filter(|p| advertised.iter().any(|a| a == p)).collect());
    if wanted.as_ref().is_some_and(|list| list.is_empty()) {
        return 0;
    }
    let args = match wanted {
        Some(list) => json!({"providers": list}),
        None => json!({}),
    };
    let Value::Object(arguments) = args else { return 0 };
    let params = CallToolRequestParams::new(USAGE_PROBE_TOOL.to_string()).with_arguments(arguments);
    let result = match tokio::time::timeout(PROBE_TIMEOUT, peer.call_tool(params)).await {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            tracing::warn!(device = %device_id, "device usage probe failed: {err}");
            return 0;
        }
        Err(_) => {
            tracing::warn!(device = %device_id, "device usage probe timed out");
            return 0;
        }
    };
    let (ok, output) = result_text(&result);
    if !ok {
        tracing::warn!(device = %device_id, "device usage probe returned error: {output}");
        return 0;
    }
    let parsed: UsageProbeResponse = match serde_json::from_str(&output) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(device = %device_id, "unreadable device usage probe response: {err}");
            return 0;
        }
    };
    match hub.db.store_device_probe_results(device_id, &parsed.results, now()) {
        Ok(count) => {
            for entry in &parsed.results {
                tracing::debug!(
                    device = %device_id,
                    provider = %entry.provider,
                    status = %entry.status,
                    snapshots = entry.snapshots.len(),
                    "device usage probe complete"
                );
            }
            count
        }
        Err(err) => {
            tracing::warn!(device = %device_id, "failed to store device usage snapshots: {err:#}");
            0
        }
    }
}

/// Probe all online devices that opted in to subscription usage probes.
pub async fn refresh_device_probes(hub: &Hub) -> (usize, usize) {
    let device_ids: Vec<String> = {
        let live = hub.live.lock().await;
        live.iter()
            .filter(|(_, l)| l.usage_probes && l.mcp.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    };
    let mut stored = 0usize;
    for device_id in &device_ids {
        stored += probe_device(hub, device_id, None).await;
    }
    (device_ids.len(), stored)
}

fn classify_probe_provider(provider_id: &str, kind: Option<&str>, model: &str) -> Option<&'static str> {
    if kind == Some("anthropic") {
        return Some("claude");
    }
    let p = provider_id.to_ascii_lowercase();
    // Grok and Antigravity are only matched as harness providers (`grok@<device>`): the same models
    // reached with an API key don't spend the subscription those probes read.
    if kind == Some("harness") {
        match p.split('@').next() {
            Some("grok") => return Some("grok"),
            Some("antigravity") => return Some("antigravity"),
            _ => {}
        }
    }
    let m = model.to_ascii_lowercase();
    if p.contains("anthropic") || p.contains("claude") || m.contains("claude") {
        return Some("claude");
    }
    if p.contains("codex") || p.contains("openai") || p.contains("chatgpt") || m.contains("codex") || m.starts_with("gpt-") {
        return Some("codex");
    }
    None
}

/// Determine which subscription probe providers (`claude`, `codex`, `grok`, `antigravity`) a device thread used.
pub(crate) fn matching_probe_providers(db: &Db, thread_id: &str) -> Vec<&'static str> {
    let mut providers: Vec<&'static str> = Vec::new();
    let mut push = |p: &'static str| {
        if !providers.contains(&p) {
            providers.push(p);
        }
    };
    let Some(t) = db.thread(thread_id) else { return providers };
    if let Some(m) = db.find_model(&t.model) {
        let kind = db.provider(&m.provider_id).ok().flatten().map(|p| p.kind);
        if let Some(p) = classify_probe_provider(&m.provider_id, kind.as_deref(), &m.model) {
            push(p);
        }
    } else if let Some(p) = classify_probe_provider("", None, &t.model) {
        push(p);
    }
    for event in db.events(&t.conversation_id, 0, Some(thread_id)) {
        if let EventBody::ThreadActivity { event } = event.body {
            match event {
                AgentEvent::ToolCall { name, .. } => match mcp_server_of(&name) {
                    Some("claude-code") => push("claude"),
                    Some("codex") => push("codex"),
                    Some("grok") => push("grok"),
                    Some("antigravity") => push("antigravity"),
                    _ => {}
                },
                AgentEvent::Usage { provider_id, model, .. } => {
                    let kind = db.provider(&provider_id).ok().flatten().map(|p| p.kind);
                    if let Some(p) = classify_probe_provider(&provider_id, kind.as_deref(), &model) {
                        push(p);
                    }
                }
                _ => {}
            }
        }
    }
    providers
}

/// Called right after a device thread finishes: if the thread used a probed harness
/// and the device opted in to usage probes, refresh the matching probe(s) right away.
pub(crate) fn after_device_thread(hub: &Arc<Hub>, device_id: &str, thread_id: &str) {
    let providers = matching_probe_providers(&hub.db, thread_id);
    if providers.is_empty() {
        return;
    }
    let hub = Arc::clone(hub);
    let device_id = device_id.to_string();
    tokio::spawn(async move {
        probe_device(&hub, &device_id, Some(&providers)).await;
    });
}

/// Refresh all supported providers and online opted-in device probes. One failure doesn't
/// affect the others, and a failed provider writes no partial observations.
pub async fn refresh(hub: &Hub) -> RefreshResult {
    // Ask all connected devices to rescan installed CLI harnesses and sign-in states immediately.
    hub.broadcast(core_protocol::HubMessage::RescanHarnesses).await;
    let providers = match hub.db.providers() {
        Ok(providers) => providers,
        Err(error) => {
            tracing::warn!("could not read providers for usage refresh: {error:#}");
            Vec::new()
        }
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("HTTP client");
    let mut result = RefreshResult { providers_checked: 0, devices_probed: 0, snapshots_stored: 0 };
    for provider in providers {
        let Some(kind) = collector(&provider) else { continue };
        result.providers_checked += 1;
        let fetched_at = now();
        let snapshots = match kind {
            Collector::OpenRouter => collect_openrouter(&client, &provider, fetched_at).await,
            Collector::DeepSeek => collect_deepseek(&client, &provider, fetched_at).await,
        };
        match snapshots.and_then(|rows| {
            hub.db.add_usage_snapshots(&rows)?;
            Ok(rows.len())
        }) {
            Ok(count) => result.snapshots_stored += count,
            Err(error) => tracing::warn!(provider = %provider.id, "usage refresh failed: {error:#}"),
        }
    }
    let (devices_probed, probe_snapshots) = refresh_device_probes(hub).await;
    result.devices_probed = devices_probed;
    result.snapshots_stored += probe_snapshots;
    result
}

pub async fn collector_loop(hub: Arc<Hub>) {
    // Official API balances are collected every hour; opted-in device subscription probes
    // run every 10 minutes (plus on connect and after matching device threads). OpenRouter
    // model prices and API provider model listings refresh on the first pass and then once a day.
    let mut hours_until_prices = 0u32;
    let mut hours_until_sync = 0u32;
    let mut official_tick = tokio::time::interval(COLLECT_INTERVAL);
    official_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut probe_tick = tokio::time::interval(PROBE_INTERVAL);
    probe_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Avoid duplicating the immediate startup pass on the first probe tick.
    probe_tick.tick().await;
    loop {
        tokio::select! {
            _ = official_tick.tick() => {
                let result = refresh(&hub).await;
                tracing::debug!(
                    providers = result.providers_checked,
                    devices = result.devices_probed,
                    snapshots = result.snapshots_stored,
                    "usage refresh complete"
                );
                if hours_until_prices == 0 {
                    let prices = crate::catalog::refresh_openrouter_prices(&hub).await;
                    tracing::debug!(models = prices.updated, failed = prices.failed, "model price refresh complete");
                    if !prices.failed {
                        hours_until_prices = 24;
                    }
                }
                if hours_until_prices > 0 {
                    hours_until_prices = hours_until_prices.saturating_sub(1);
                }
                if hours_until_sync == 0 {
                    let synced = crate::sync::sync_all_providers(&hub).await;
                    let failed = synced.iter().filter(|r| r.error.is_some()).count();
                    tracing::debug!(providers = synced.len(), failed, "daily provider model sync complete");
                    hours_until_sync = 24;
                }
                if hours_until_sync > 0 {
                    hours_until_sync = hours_until_sync.saturating_sub(1);
                }
            }
            _ = probe_tick.tick() => {
                let (devices, snapshots) = refresh_device_probes(&hub).await;
                tracing::debug!(devices, snapshots, "device usage probe tick complete");
            }
        }
    }
}

async fn get_json(client: &reqwest::Client, url: &str, key: &str) -> Result<Value> {
    let response = client.get(url).bearer_auth(key).send().await.context("request failed")?;
    if !response.status().is_success() {
        bail!("provider returned HTTP {}", response.status());
    }
    response.json().await.context("provider returned invalid JSON")
}

async fn collect_openrouter(client: &reqwest::Client, provider: &ProviderConfig, fetched_at: u64) -> Result<Vec<UsageSnapshot>> {
    let key = provider.api_key.as_deref().context("provider has no key")?;
    let key_info = get_json(client, "https://openrouter.ai/api/v1/key", key).await?;
    let credits = get_json(client, "https://openrouter.ai/api/v1/credits", key).await?;
    parse_openrouter(&provider.id, &key_info, &credits, fetched_at)
}

async fn collect_deepseek(client: &reqwest::Client, provider: &ProviderConfig, fetched_at: u64) -> Result<Vec<UsageSnapshot>> {
    let key = provider.api_key.as_deref().context("provider has no key")?;
    let balance = get_json(client, "https://api.deepseek.com/user/balance", key).await?;
    parse_deepseek(&provider.id, &balance, fetched_at)
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| value.as_f64().or_else(|| value.as_str()?.parse().ok()))
}

fn percentage(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let (used, limit) = (used?, limit?);
    (limit > 0.0).then_some(used / limit * 100.0)
}

fn snapshot(provider: &str, kind: &str, window: &str, fetched_at: u64) -> UsageSnapshot {
    UsageSnapshot {
        account: provider.into(),
        provider: provider.into(),
        kind: kind.into(),
        window: window.into(),
        label: None,
        account_key: None,
        used_pct: None,
        used_amount: None,
        limit_amount: None,
        currency: Some("USD".into()),
        resets_at: None,
        source: "admin_api".into(),
        device_id: None,
        fetched_at,
    }
}

fn parse_openrouter(provider: &str, key_info: &Value, credits: &Value, fetched_at: u64) -> Result<Vec<UsageSnapshot>> {
    let key = key_info.get("data").context("OpenRouter key response has no data")?;
    let credit = credits.get("data").context("OpenRouter credits response has no data")?;
    let used = number(key.get("usage"));
    let limit = number(key.get("limit"));
    let mut spend = snapshot(
        provider,
        "spend",
        key.get("limit_reset").and_then(Value::as_str).unwrap_or("total"),
        fetched_at,
    );
    spend.used_amount = used;
    spend.limit_amount = limit;
    spend.used_pct = percentage(used, limit);

    let total_credits = number(credit.get("total_credits"));
    let total_usage = number(credit.get("total_usage"));
    let mut balance = snapshot(provider, "balance", "total", fetched_at);
    balance.used_amount = total_usage;
    balance.limit_amount = total_credits;
    balance.used_pct = percentage(total_usage, total_credits);
    Ok(vec![spend, balance])
}

fn parse_deepseek(provider: &str, balance: &Value, fetched_at: u64) -> Result<Vec<UsageSnapshot>> {
    let entries = balance
        .get("balance_infos")
        .and_then(Value::as_array)
        .context("DeepSeek balance response has no balance_infos")?;
    let mut snapshots = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut row = snapshot(provider, "balance", "current", fetched_at);
        row.currency = entry.get("currency").and_then(Value::as_str).map(String::from);
        row.used_amount = number(entry.get("total_balance"));
        snapshots.push(row);
    }
    Ok(snapshots)
}

// ---- OpenRouter's daily free-model allowance
//
// The allowance is account-wide and its size depends on the account, so Grouper
// never assumes a number. Two real sources exist:
// - When it runs out, OpenRouter answers 429 with `error.metadata.limit_source =
//   "openrouter_free_tier_daily"` and the limit, remaining count and reset time
//   in `error.metadata.headers`. A hook on hub-side OpenRouter providers (and on
//   device thread failures) records that as a snapshot.
// - Grouper's own count of calls it sent to `:free` models today (UTC), from the
//   usage table. That is not the allowance and is labelled as Grouper's count.
//
// `/api/v1/key` isn't used for this: of its fields only `is_free_tier` (whether the
// account ever bought credits) touches it, and turning that into a number would
// mean hard-coding OpenRouter's current policy. Successful completions aren't read
// either: the providers crate doesn't hand response headers back to the hub.

/// What an OpenRouter daily free-model 429 said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreeLimit {
    /// `X-RateLimit-Limit`, when present and plausible.
    pub limit: Option<u64>,
    /// `X-RateLimit-Remaining`; 0 when absent (the 429 itself says it ran out).
    pub remaining: u64,
    /// `X-RateLimit-Reset` in Unix seconds, when present and within a week of now.
    pub resets_at: Option<u64>,
}

/// Whether a provider config talks to OpenRouter.
pub(crate) fn is_openrouter(provider: &ProviderConfig) -> bool {
    if provider.kind != "openai" {
        return false;
    }
    match provider.base_url.as_deref() {
        Some(url) => reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(|host| host.eq_ignore_ascii_case("openrouter.ai")))
            .unwrap_or(false),
        // `providers::openai` defaults the provider called "openrouter" to OpenRouter.
        None => provider.id == "openrouter",
    }
}

fn cap_str(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A header value as a whole number: JSON numbers or short numeric strings only.
fn header_number(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if s.len() <= 32 => s.trim().parse().ok(),
        _ => None,
    }
}

/// Parse OpenRouter's daily free-model 429 from an error body, or from text with that
/// body embedded (a device reports "<provider> returned HTTP 429: <body>"). The text is
/// untrusted: only its first 16 KiB are read and every field is checked.
pub fn parse_free_limit(text: &str, now: u64) -> Option<FreeLimit> {
    let text = cap_str(text, MAX_LIMIT_TEXT_BYTES);
    if !providers::account_wide_limit(text) {
        return None;
    }
    let start = text.find('{')?;
    let value: Value = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>().next()?.ok()?;
    let error = value.get("error")?;
    let metadata = error.get("metadata");
    let daily = metadata.and_then(|m| m.get("limit_source")).and_then(Value::as_str) == Some("openrouter_free_tier_daily")
        || error.get("message").and_then(Value::as_str).is_some_and(|m| m.contains("free-models-per-day"));
    if !daily {
        return None;
    }
    let headers = metadata.and_then(|m| m.get("headers")).and_then(Value::as_object);
    let header = |name: &str| {
        headers?
            .iter()
            .take(MAX_LIMIT_HEADERS)
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| header_number(value))
    };
    let limit = header("x-ratelimit-limit").filter(|l| (1..=MAX_FREE_LIMIT).contains(l));
    let remaining = header("x-ratelimit-remaining").unwrap_or(0);
    let remaining = limit.map_or(remaining, |l| remaining.min(l));
    // OpenRouter sends milliseconds; accept seconds too. Anything not within a day
    // before or a week after now is not a plausible daily reset and is dropped.
    let resets_at = header("x-ratelimit-reset")
        .map(|r| if r >= 100_000_000_000 { r / 1000 } else { r })
        .filter(|r| r.saturating_add(86_400) > now && *r <= now.saturating_add(7 * 86_400));
    Some(FreeLimit { limit, remaining, resets_at })
}

/// The free-model limit in a provider error, if that is what the error is.
pub fn free_limit_from_error(error: &ProviderError, now: u64) -> Option<FreeLimit> {
    match error {
        ProviderError::Http { status: 429, body, .. } => parse_free_limit(body, now),
        // A device-hosted provider's error comes back as text.
        ProviderError::Unavailable(message) if message.contains("HTTP 429") => parse_free_limit(message, now),
        _ => None,
    }
}

pub fn free_limit_snapshot(provider: &str, limit: &FreeLimit, fetched_at: u64) -> UsageSnapshot {
    let used = limit.limit.map(|l| l.saturating_sub(limit.remaining) as f64);
    let used_pct = match limit.limit {
        Some(l) => percentage(used, Some(l as f64)),
        None if limit.remaining == 0 => Some(100.0),
        None => None,
    };
    UsageSnapshot {
        account: provider.into(),
        provider: provider.into(),
        kind: FREE_LIMIT_KIND.into(),
        window: FREE_LIMIT_WINDOW.into(),
        label: None,
        account_key: None,
        used_pct,
        used_amount: used,
        limit_amount: limit.limit.map(|l| l as f64),
        currency: None,
        resets_at: limit.resets_at,
        source: FREE_LIMIT_SOURCE.into(),
        device_id: None,
        fetched_at,
    }
}

fn store_free_limit(db: &Db, provider_id: &str, limit: &FreeLimit, now: u64) -> bool {
    match db.record_free_limit(provider_id, limit, now) {
        Ok(stored) => {
            if stored {
                tracing::info!(
                    provider = %provider_id,
                    limit = ?limit.limit,
                    resets_at = ?limit.resets_at,
                    "OpenRouter daily free-model limit reached"
                );
            }
            stored
        }
        Err(error) => {
            tracing::warn!(provider = %provider_id, "could not record the free-model limit: {error:#}");
            false
        }
    }
}

/// Record the snapshot when `error` is OpenRouter's daily free-model 429.
pub fn note_provider_error(db: &Db, provider_id: &str, error: &ProviderError) -> bool {
    let now = crate::db::now();
    match free_limit_from_error(error, now) {
        Some(limit) => store_free_limit(db, provider_id, &limit, now),
        None => false,
    }
}

/// A device thread failed. Its summary carries the provider error as text ("Error:
/// <provider> returned HTTP 429: <body>"); when that is OpenRouter's daily free-model
/// limit, record it for the thread's provider.
pub(crate) fn note_thread_failure(hub: &Hub, thread_id: &str, summary: &str) -> bool {
    if !summary.contains("HTTP 429") || !providers::account_wide_limit(cap_str(summary, MAX_LIMIT_TEXT_BYTES)) {
        return false;
    }
    let Some(thread) = hub.db.thread(thread_id) else { return false };
    let Some(model) = hub.db.find_model(&thread.model) else { return false };
    let Ok(Some(config)) = hub.db.provider(&model.provider_id) else { return false };
    if !is_openrouter(&config) {
        return false;
    }
    let now = crate::db::now();
    match parse_free_limit(summary, now) {
        Some(limit) => store_free_limit(&hub.db, &config.id, &limit, now),
        None => false,
    }
}

/// Wraps an OpenRouter provider used on the hub so its daily free-model 429 is recorded.
struct WatchFreeLimit {
    inner: Arc<dyn Provider>,
    hub: Weak<Hub>,
    provider_id: String,
}

impl WatchFreeLimit {
    fn check(&self, result: Result<Response, ProviderError>) -> Result<Response, ProviderError> {
        if let Err(error) = &result
            && let Some(hub) = self.hub.upgrade()
        {
            note_provider_error(&hub.db, &self.provider_id, error);
        }
        result
    }
}

#[async_trait]
impl Provider for WatchFreeLimit {
    async fn complete(&self, req: &Request) -> Result<Response, ProviderError> {
        self.check(self.inner.complete(req).await)
    }

    async fn complete_stream(&self, req: &Request, on_delta: OnDelta<'_>) -> Result<Response, ProviderError> {
        self.check(self.inner.complete_stream(req, on_delta).await)
    }
}

/// `provider`, watched for OpenRouter's daily free-model 429 when `config` is OpenRouter.
pub(crate) fn watch_free_limit(hub: &Arc<Hub>, config: &ProviderConfig, provider: Arc<dyn Provider>) -> Arc<dyn Provider> {
    if !is_openrouter(config) {
        return provider;
    }
    Arc::new(WatchFreeLimit { inner: provider, hub: Arc::downgrade(hub), provider_id: config.id.clone() })
}

/// Grouper's own count of calls to OpenRouter `:free` models in one UTC day.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FreeRequestsToday {
    /// The UTC day, `[since, until)` in Unix seconds.
    pub since: u64,
    pub until: u64,
    pub providers: Vec<FreeRequestCount>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FreeRequestCount {
    pub provider: String,
    /// Calls Grouper sent to `:free` models through this provider that returned usage.
    pub sent: u64,
}

/// Calls Grouper sent to `:free` models today (UTC) on each OpenRouter provider.
pub fn free_requests_today(db: &Db, now: u64) -> Result<FreeRequestsToday> {
    let since = now - now % 86_400;
    let until = since + 86_400;
    let counts = db.free_model_calls(since, until)?;
    let providers = db
        .providers()?
        .into_iter()
        .filter(is_openrouter)
        .map(|p| FreeRequestCount { sent: counts.get(&p.id).copied().unwrap_or(0), provider: p.id })
        .collect();
    Ok(FreeRequestsToday { since, until, providers })
}

