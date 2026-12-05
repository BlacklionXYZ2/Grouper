//! Choosing a device for a thread, the same way [`crate::registry`] chooses a model.
//!
//! Online devices that satisfy every need are ranked by their record for the task
//! type (at least [`MIN_ROUTING_RUNS`] finished threads and a success rate of 50%
//! first, then by suitability). The hub is the fallback only for file-only work.
//!
//! # Need tokens
//!
//! | Token | A device satisfies it when |
//! |---|---|
//! | `shell` | it offers `run_shell`. The hub never does: file tools only |
//! | `gpu` | the device hosts an admin-configured model provider (`via_device`, e.g. LM Studio on its GPU) |
//! | `xcode` | its admin-set platform is macOS (`macos`, `mac`, `darwin`, `osx`). Not the hub |
//! | `folder:<name>` | it reported a scoped folder of that name (`folder:projects` is `@projects`) |
//! | `agent:<server>` | it offers an MCP tool from that server (`agent:codex` is `codex__codex_chat`) |
//! | `files` | it offers a workspace file tool, or it is the hub |
//!
//! Anything else is an error. Matching ignores case. Only tools the registry still
//! marks available count. The hub satisfies `files` and nothing else, whatever
//! platform it happens to run on.

use std::collections::HashMap;

use core_protocol::{FILE_TOOLS, OutcomeStats, mcp_server_of, valid_folder_name};
use rusqlite::Connection;
use serde::Serialize;

use crate::registry::{By, MIN_ROUTING_RUNS, outcome_stats, stats_line};

/// One capability the brief asks for. Built by [`parse_needs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    Files,
    Shell,
    Gpu,
    Xcode,
    Folder(String),
    Agent(String),
}

impl Need {
    pub fn token(&self) -> String {
        match self {
            Self::Files => "files".into(),
            Self::Shell => "shell".into(),
            Self::Gpu => "gpu".into(),
            Self::Xcode => "xcode".into(),
            Self::Folder(name) => format!("folder:{name}"),
            Self::Agent(name) => format!("agent:{name}"),
        }
    }
}

const KNOWN_NEEDS: &str = "shell, gpu, xcode, files, folder:<name>, agent:<name>";

/// Parse `start_thread` / `suggest_device` needs. Drops blanks, lower-cases, de-duplicates.
pub fn parse_needs(raw: &[String]) -> Result<Vec<Need>, String> {
    let mut out = Vec::new();
    for item in raw {
        let token = item.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let need = parse_need(&token)?;
        if !out.contains(&need) {
            out.push(need);
        }
    }
    Ok(out)
}

fn parse_need(token: &str) -> Result<Need, String> {
    if let Some(name) = token.strip_prefix("folder:") {
        if !valid_folder_name(name) {
            return Err(format!(
                "folder:{name:?} is not a folder name (1-32 letters, digits, '_' or '-'); example folder:projects"
            ));
        }
        return Ok(Need::Folder(name.to_string()));
    }
    if let Some(name) = token.strip_prefix("agent:") {
        let ok = (1..=64).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !ok {
            return Err(format!("agent:{name:?} is not an MCP server name; example agent:codex"));
        }
        return Ok(Need::Agent(name.to_string()));
    }
    match token {
        "files" => Ok(Need::Files),
        "shell" => Ok(Need::Shell),
        "gpu" => Ok(Need::Gpu),
        "xcode" => Ok(Need::Xcode),
        other => Err(format!("unknown need {other:?}. Known needs: {KNOWN_NEEDS}")),
    }
}

/// What the registry knows about a device when matching needs. `tools` are available names.
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub hub: bool,
    pub tools: Vec<String>,
    pub folders: Vec<String>,
    /// The device serves a model provider (`options.via_device`): it has a local model, so a GPU.
    pub hosts_models: bool,
}

/// Proven (enough finished threads, success rate at least 50%), not enough record, or a poor record.
/// Ordered so proven sorts first, then unproven, then poor — the same tiers as model routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Record {
    Proven,
    Unproven,
    Poor,
}

pub fn record_of(stats: &OutcomeStats) -> Record {
    let finished = stats.done + stats.failed;
    if finished < MIN_ROUTING_RUNS {
        return Record::Unproven;
    }
    if stats.success_rate.unwrap_or(0.0) >= 0.5 { Record::Proven } else { Record::Poor }
}

/// Suitability of one device for one task type. Higher is better.
///
/// No finished threads (`done + failed`; stopped threads do not count): `0.0`.
/// Otherwise
///
/// ```text
/// success_rate * 100 + mean_grade - ln(1 + median_duration_seconds)
/// ```
///
/// Grade is `0` when the threads were not graded. A missing duration counts as 0
/// seconds. The score is only compared inside a record tier: a proven device beats
/// an unproven one, and a poor record (under 50% after [`MIN_ROUTING_RUNS`]) ranks
/// last, even when its raw score is higher.
pub fn suitability_score(stats: Option<&OutcomeStats>) -> f64 {
    let Some(stats) = stats else { return 0.0 };
    if stats.done + stats.failed == 0 {
        return 0.0;
    }
    let rate = stats.success_rate.filter(|r| r.is_finite()).unwrap_or(0.0);
    let grade = stats.mean_grade.filter(|g| g.is_finite()).unwrap_or(0.0);
    let duration = stats.median_duration_s.filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
    rate * 100.0 + grade - (1.0 + duration).ln()
}

fn is_mac(platform: &str) -> bool {
    matches!(platform.trim().to_ascii_lowercase().as_str(), "macos" | "mac" | "darwin" | "osx")
}

pub fn satisfies(profile: &DeviceProfile, need: &Need) -> bool {
    match need {
        Need::Files => {
            profile.hub
                || profile.tools.iter().any(|name| FILE_TOOLS.iter().any(|tool| name.eq_ignore_ascii_case(tool)))
        }
        Need::Shell => !profile.hub && profile.tools.iter().any(|name| name.eq_ignore_ascii_case("run_shell")),
        Need::Gpu => !profile.hub && profile.hosts_models,
        Need::Xcode => !profile.hub && is_mac(&profile.platform),
        Need::Folder(name) => {
            !profile.hub && profile.folders.iter().any(|folder| folder.eq_ignore_ascii_case(name))
        }
        Need::Agent(server) => {
            !profile.hub
                && profile.tools.iter().any(|name| mcp_server_of(name).is_some_and(|s| s.eq_ignore_ascii_case(server)))
        }
    }
}

pub fn missing_needs(profile: &DeviceProfile, needs: &[Need]) -> Vec<Need> {
    needs.iter().filter(|need| !satisfies(profile, need)).cloned().collect()
}

/// Need tokens this device can honestly claim, in a stable order.
pub fn satisfied_tokens(profile: &DeviceProfile) -> Vec<String> {
    let mut out = Vec::new();
    for need in [Need::Files, Need::Shell, Need::Gpu, Need::Xcode] {
        if satisfies(profile, &need) {
            out.push(need.token());
        }
    }
    let mut folders: Vec<&str> = profile.folders.iter().map(String::as_str).collect();
    folders.sort_by_key(|name| name.to_ascii_lowercase());
    for name in folders {
        if !profile.hub {
            out.push(format!("folder:{}", name.to_ascii_lowercase()));
        }
    }
    if !profile.hub {
        let mut agents: Vec<String> = profile
            .tools
            .iter()
            .filter_map(|name| mcp_server_of(name).map(|server| server.to_ascii_lowercase()))
            .collect();
        agents.sort();
        agents.dedup();
        for server in agents {
            out.push(format!("agent:{server}"));
        }
    }
    out
}

fn explains(need: &Need) -> String {
    match need {
        Need::Files => "file tools".into(),
        Need::Shell => "the run_shell tool".into(),
        Need::Gpu => "an admin-configured hosted model".into(),
        Need::Xcode => "the admin-set macOS platform".into(),
        Need::Folder(name) => format!("scoped folder @{name}"),
        Need::Agent(name) => format!("an MCP tool from server {name} ({name}__...)"),
    }
}

fn on_off(online: bool) -> &'static str {
    if online { "online" } else { "offline" }
}

/// Devices other than `except_id` that have every need, or a partial list when none do.
fn who_has(needs: &[Need], profiles: &[DeviceProfile], except_id: &str) -> String {
    let word = if needs.len() == 1 { "it" } else { "all of them" };
    let mut full: Vec<&DeviceProfile> = profiles
        .iter()
        .filter(|profile| profile.id != except_id && missing_needs(profile, needs).is_empty())
        .collect();
    full.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()).then(a.id.cmp(&b.id)));
    if !full.is_empty() {
        let list = full
            .iter()
            .map(|profile| format!("{} ({})", profile.name, on_off(profile.online)))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("Devices that have {word}: {list}.");
    }
    let mut partial: Vec<String> = profiles
        .iter()
        .filter(|profile| profile.id != except_id && needs.iter().any(|need| satisfies(profile, need)))
        .map(|profile| {
            let has = needs
                .iter()
                .filter(|need| satisfies(profile, need))
                .map(Need::token)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} has {has} ({})", profile.name, on_off(profile.online))
        })
        .collect();
    partial.sort();
    if partial.is_empty() {
        format!("No device has {word}.")
    } else {
        format!("No device has {word}. {}.", partial.join("; "))
    }
}

pub fn lack_error(
    device_name: &str,
    missing: &[Need],
    needs: &[Need],
    profiles: &[DeviceProfile],
    except_id: &str,
) -> String {
    let lacks = missing
        .iter()
        .map(|need| format!("{} ({})", need.token(), explains(need)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{device_name} lacks {lacks}. {} Name one that has every need, or leave device out.",
        who_has(needs, profiles, except_id)
    )
}

fn file_only(needs: &[Need]) -> bool {
    needs.iter().all(|need| matches!(need, Need::Files))
}

pub fn none_fit_error(needs: &[Need], profiles: &[DeviceProfile]) -> String {
    if file_only(needs) {
        return "No online device is available for file-only work.".into();
    }
    let what = needs.iter().map(Need::token).collect::<Vec<_>>().join(", ");
    let mut msg = format!("No online device satisfies {what}. {}", who_has(needs, profiles, ""));
    if profiles.iter().any(|profile| !profile.hub && missing_needs(profile, needs).is_empty()) {
        msg.push_str(" Name one in device to wait for it.");
    }
    if !profiles.iter().any(|profile| profile.hub && missing_needs(profile, needs).is_empty()) {
        msg.push_str(" The hub only does file work, so it can't take this.");
    }
    msg
}

fn choice_reason(name: &str, hub: bool, task_type: &str, needs: &[Need], stats: Option<&OutcomeStats>) -> String {
    let needs_bit = if needs.is_empty() {
        String::new()
    } else {
        format!("; needs {}", needs.iter().map(Need::token).collect::<Vec<_>>().join(", "))
    };
    let body = if hub {
        "no other online device fits; file-only work runs on the hub".to_string()
    } else if let Some(stats) = stats.filter(|stats| record_of(stats) == Record::Proven) {
        let grade = stats.mean_grade.map(|grade| format!(", grade {grade:.1}")).unwrap_or_default();
        let duration = stats.median_duration_s.map(|secs| format!(", {secs:.0}s median")).unwrap_or_default();
        format!("best {task_type} record ({}/{} succeeded{grade}{duration})", stats.successes, stats.done + stats.failed)
    } else if stats.is_some_and(|stats| record_of(stats) == Record::Poor) {
        format!("only online fit; its {task_type} record is below 50%")
    } else if task_type.is_empty() {
        "online and can do the work".into()
    } else {
        format!("online and can do the work; no proven {task_type} record yet")
    };
    format!("device {name}: {body}{needs_bit}")
}

fn row_reason(fits: bool, missing: &[Need], online: bool, hub: bool, record: Record, task_type: &str) -> String {
    if !fits {
        return format!("lacks {}", missing.iter().map(Need::token).collect::<Vec<_>>().join(", "));
    }
    if !online {
        return "offline".into();
    }
    if hub {
        return "file tools only".into();
    }
    match record {
        Record::Proven => format!("proven for {task_type}"),
        Record::Unproven => {
            if task_type.is_empty() { "online".into() } else { format!("no proven {task_type} record yet") }
        }
        Record::Poor => format!("{task_type} record below 50%"),
    }
}

/// Where `start_thread` would run, or why it would refuse.
#[derive(Debug, Clone, Serialize)]
pub struct DevicePick {
    pub id: String,
    pub name: String,
    pub score: f64,
    pub reason: String,
}

/// One device in a [`DeviceSuggestion`], best first.
#[derive(Debug, Clone, Serialize)]
pub struct RankedDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub score: f64,
    pub fits: bool,
    pub missing: Vec<String>,
    pub satisfies: Vec<String>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<String>,
}

/// Read-only answer of `suggest_device`. `choice` is null when nothing can take the work.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceSuggestion {
    pub task_type: String,
    pub needs: Vec<String>,
    pub choice: Option<DevicePick>,
    pub ranked: Vec<RankedDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct Row {
    ranked: RankedDevice,
    hub: bool,
    online: bool,
    fits: bool,
    tier: Record,
    missing_count: usize,
    stats: Option<OutcomeStats>,
}

fn group_of(row: &Row) -> u8 {
    if row.fits && row.online && !row.hub {
        0
    } else if row.fits && row.hub {
        1
    } else if row.fits && !row.online {
        2
    } else {
        3
    }
}

/// Rank `profiles` for `task_type` and `needs`. `stats` are per-device rows; only the
/// matching task type is used. An empty task type does not consult stats.
pub fn suggest(profiles: &[DeviceProfile], stats: &[OutcomeStats], task_type: &str, needs: &[Need]) -> DeviceSuggestion {
    let task_type = task_type.trim().to_ascii_lowercase();
    let by_device: HashMap<&str, &OutcomeStats> = stats
        .iter()
        .filter(|stats| !task_type.is_empty() && stats.task_type == task_type)
        .map(|stats| (stats.subject.as_str(), stats))
        .collect();
    let mut rows: Vec<Row> = profiles
        .iter()
        .map(|profile| {
            let stats = by_device.get(profile.id.as_str()).copied().cloned();
            let record = stats.as_ref().map(record_of).unwrap_or(Record::Unproven);
            let missing = missing_needs(profile, needs);
            let fits = missing.is_empty();
            Row {
                ranked: RankedDevice {
                    id: profile.id.clone(),
                    name: profile.name.clone(),
                    platform: profile.platform.clone(),
                    online: profile.online,
                    score: suitability_score(stats.as_ref()),
                    fits,
                    missing: missing.iter().map(Need::token).collect(),
                    satisfies: satisfied_tokens(profile),
                    reason: row_reason(fits, &missing, profile.online, profile.hub, record, &task_type),
                    stats: stats.as_ref().map(stats_line),
                },
                hub: profile.hub,
                online: profile.online,
                fits,
                tier: record,
                missing_count: missing.len(),
                stats,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        group_of(a)
            .cmp(&group_of(b))
            .then_with(|| {
                if a.fits {
                    (a.tier as u8).cmp(&(b.tier as u8))
                } else {
                    a.missing_count.cmp(&b.missing_count)
                }
            })
            .then(b.ranked.score.total_cmp(&a.ranked.score))
            .then(a.ranked.id.cmp(&b.ranked.id))
    });
    let choice_at =
        rows.iter().position(|row| group_of(row) == 0).or_else(|| rows.iter().position(|row| group_of(row) == 1));
    let (choice, error) = if let Some(index) = choice_at {
        let reason = choice_reason(
            &rows[index].ranked.name,
            rows[index].hub,
            &task_type,
            needs,
            rows[index].stats.as_ref(),
        );
        rows[index].ranked.reason = reason.clone();
        let ranked = &rows[index].ranked;
        (
            Some(DevicePick {
                id: ranked.id.clone(),
                name: ranked.name.clone(),
                score: ranked.score,
                reason,
            }),
            None,
        )
    } else {
        (None, Some(none_fit_error(needs, profiles)))
    };
    DeviceSuggestion {
        task_type,
        needs: needs.iter().map(Need::token).collect(),
        choice,
        ranked: rows.into_iter().map(|row| row.ranked).collect(),
        error,
    }
}

/// Rank `profiles` using per-device outcome stats loaded from `conn`.
pub fn suggest_from_conn(
    conn: &Connection,
    profiles: &[DeviceProfile],
    task_type: Option<&str>,
    needs: &[Need],
) -> DeviceSuggestion {
    let task = task_type.unwrap_or("").trim().to_ascii_lowercase();
    let stats = if task.is_empty() {
        Vec::new()
    } else {
        outcome_stats(conn, By::Device, None, Some(&task))
    };
    suggest(profiles, &stats, &task, needs)
}

