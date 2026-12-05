//! Device selection hub glue and install-level hub-candidate listing:
//! - Builds [`DeviceProfile`]s from live presence and the tool/folder registry, delegating
//!   ranking and need matching to [`core_registry::devices`].
//! - Groups active device rows by `install_id` and exposes `GET /v1/devices/installs` so
//!   clients can show which installs are eligible to become the hub (section 4a of
//!   `docs/local-first-design.md`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use core_protocol::{DeviceInfo, FILE_TOOLS, NodeHostInfo, Permission};
pub use core_registry::devices::{DevicePick, DeviceSuggestion, RankedDevice};
use core_registry::devices::{DeviceProfile, Need, lack_error, missing_needs, parse_needs, satisfied_tokens, suggest_from_conn};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::registry::{By, stats_line};
use crate::server::{HUB_DEVICE, Hub, err};

const HUB_VERSION: &str = env!("CARGO_PKG_VERSION");
const HOST_META_PREFIX: &str = "device_host:";
const HUB_SINCE_KEY: &str = "hub_since";

/// One underlying device row inside an [`InstallDevice`] group.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InstallDeviceRow {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_kind: Option<String>,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    pub is_hub: bool,
}

/// One install-level device entry returned by `GET /v1/devices/installs`.
/// An app's admin client row and plain node row share an `install_id` and appear once.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InstallDevice {
    /// Representative device id (the node row if present, else the hub row, else the first row).
    pub device_id: String,
    /// All non-revoked device row ids belonging to this install.
    pub device_ids: Vec<String>,
    /// All non-revoked device rows belonging to this install (admin UI row, node row, etc.).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<InstallDeviceRow>,
    /// The node device id that accepts WebSocket connections and move tickets, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<String>,
    pub name: String,
    pub platform: String,
    pub is_hub: bool,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<NodeHostInfo>,
    /// True when the platform can host (`macos`, `windows`, `linux`) and the node reported `can_host: true`
    /// (or this install is the current hub).
    pub eligible: bool,
    /// True when this install can be picked as a hub-move target right now.
    pub selectable: bool,
    /// Machine-readable reason when `selectable` is `false`:
    /// `current_hub`, `cannot_host`, `offline`, or `older_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Non-blocking advisories (e.g. missing `cloudflared` or low disk headroom).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Response payload for `GET /v1/devices/installs`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InstallDevicesResponse {
    pub hub_device_id: String,
    pub epoch: u64,
    pub hub_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_since: Option<u64>,
    pub estimated_snapshot_bytes: u64,
    pub installs: Vec<InstallDevice>,
}

impl InstallDevicesResponse {
    /// Installs eligible and ready to be offered as hub-move targets right now (never includes the hub's own install).
    pub fn move_targets(&self) -> Vec<&InstallDevice> {
        self.installs.iter().filter(|d| !d.is_hub && d.selectable).collect()
    }
}

#[derive(Clone, Debug)]
struct DeviceRow {
    id: String,
    name: String,
    platform: String,
    last_seen: Option<u64>,
    admin: bool,
    install_id: Option<String>,
    install_kind: Option<String>,
    /// Set by `grouper-hub device merge`: the device row this one is the same machine as.
    merged_into: Option<String>,
    created: u64,
}

/// Rows that are one machine, in the order each machine's first row was made: rows that share an
/// `install_id` (an app's older `<id>-node` spelling counts as `<id>`) or that were joined by
/// `grouper-hub device merge`. A merge pointing at a row that isn't in `rows` (revoked) joins nothing.
fn group_machines(rows: Vec<DeviceRow>) -> Vec<Vec<DeviceRow>> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..rows.len()).collect();
    let by_id: HashMap<&str, usize> = rows.iter().enumerate().map(|(i, r)| (r.id.as_str(), i)).collect();
    let mut by_install: HashMap<&str, usize> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let mut join = |j: usize| {
            let (a, b) = (root(&mut parent, i), root(&mut parent, j));
            if a != b {
                parent[a.max(b)] = a.min(b);
            }
        };
        if let Some(install) = row.install_id.as_deref() {
            let canon = crate::db::canonical_install_id(install, row.install_kind.as_deref(), row.admin);
            match by_install.get(canon) {
                Some(&j) => join(j),
                None => {
                    by_install.insert(canon, i);
                }
            }
        }
        if let Some(&j) = row.merged_into.as_deref().and_then(|target| by_id.get(target)) {
            join(j);
        }
    }
    let mut groups: Vec<Vec<DeviceRow>> = Vec::new();
    let mut slot: HashMap<usize, usize> = HashMap::new();
    for (i, row) in rows.iter().cloned().enumerate() {
        let r = root(&mut parent, i);
        let at = *slot.entry(r).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[at].push(row);
    }
    groups
}

/// The live device rows that count as devices (a browser session's `web` row doesn't), oldest first.
fn live_device_rows(db: &crate::db::Db) -> Vec<DeviceRow> {
    let c = db.c();
    let mut st = c
        .prepare(
            "SELECT id, name, platform, last_seen, admin, install_id, install_kind, merged_into, created
             FROM devices WHERE revoked = 0 AND lower(platform) != 'web' ORDER BY created, rowid",
        )
        .unwrap();
    st.query_map([], |r| {
        Ok(DeviceRow {
            id: r.get(0)?,
            name: r.get(1)?,
            platform: r.get(2)?,
            last_seen: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
            admin: r.get::<_, i64>(4)? != 0,
            install_id: r.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
            install_kind: r.get::<_, Option<String>>(6)?.filter(|s| !s.is_empty()),
            merged_into: r.get::<_, Option<String>>(7)?.filter(|s| !s.is_empty()),
            created: r.get::<_, i64>(8)? as u64,
        })
    })
    .unwrap()
    .filter_map(Result::ok)
    .collect()
}

/// One machine as the Devices list shows it. The entry is the credential threads run on (a node
/// before an app's admin sign-in, a connected one before an idle one) under the machine's own
/// name, online when any credential is connected, with the other credentials' ids as `aliases`.
fn machine_entry(mut members: Vec<(DeviceRow, DeviceInfo)>) -> DeviceInfo {
    let rank = |m: &(DeviceRow, DeviceInfo)| {
        (m.0.admin, !m.1.online, m.0.install_kind.as_deref() != Some(crate::db::NODE_INSTALL), std::cmp::Reverse(m.0.created))
    };
    let primary = (0..members.len()).min_by_key(|&i| rank(&members[i])).unwrap_or(0);
    let admin = members.iter().any(|m| m.0.admin);
    let runs_threads = members.iter().any(|m| !m.0.admin || !m.1.capabilities.is_empty());
    let online = members.iter().any(|m| m.1.online);
    let last_seen = members.iter().filter_map(|m| m.1.last_seen).max();
    let platform = members.iter().map(|m| &m.1.platform).find(|p| is_host_platform(p)).cloned();
    let (_, mut entry) = members.remove(primary);
    let aliases = members.into_iter().map(|m| m.1.id).collect();
    entry.name = crate::db::machine_name(&entry.name).to_string();
    if let Some(platform) = platform {
        entry.platform = platform;
    }
    entry.aliases = aliases;
    entry.admin = admin;
    entry.runs_threads = runs_threads;
    entry.online = online;
    entry.last_seen = last_seen;
    entry
}

/// One machine in `grouper-hub device list`, with the credentials it holds.
pub struct MachineSummary {
    pub name: String,
    pub platform: String,
    pub credentials: Vec<CredentialSummary>,
}

/// One live device row (a token) of a [`MachineSummary`].
pub struct CredentialSummary {
    pub id: String,
    pub name: String,
    pub admin: bool,
}

/// The live devices grouped by machine, as the Devices list groups them (no browser sessions).
pub fn list_machines(db: &crate::db::Db) -> Vec<MachineSummary> {
    group_machines(live_device_rows(db))
        .into_iter()
        .map(|group| {
            let lead = group.iter().find(|r| !r.admin).unwrap_or(&group[0]);
            let platform = group.iter().map(|r| &r.platform).find(|p| is_host_platform(p)).unwrap_or(&lead.platform);
            MachineSummary {
                name: crate::db::machine_name(&lead.name).to_string(),
                platform: platform.clone(),
                credentials: group.iter().map(|r| CredentialSummary { id: r.id.clone(), name: r.name.clone(), admin: r.admin }).collect(),
            }
        })
        .collect()
}

/// Platforms that can run the Grouper hub (`macos`, `windows`, `linux`).
pub fn is_host_platform(platform: &str) -> bool {
    matches!(platform.trim().to_ascii_lowercase().as_str(), "macos" | "windows" | "linux")
}

/// Compare two semver-like version strings (`major.minor.patch`, ignoring any `-pre`/`+build` suffix).
pub(crate) fn compare_versions(left: &str, right: &str) -> Ordering {
    fn parse(v: &str) -> (u64, u64, u64) {
        let core = v.trim().trim_start_matches('v').split(['-', '+']).next().unwrap_or("");
        let mut parts = core.split('.');
        let major = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        (major, minor, patch)
    }
    parse(left).cmp(&parse(right))
}

/// Estimate the uncompressed size of `grouper.db` (plus WAL) and `workspaces/`.
pub(crate) fn estimate_snapshot_bytes(data_dir: &std::path::Path) -> u64 {
    fn dir_bytes(path: &std::path::Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        let mut total = 0u64;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            } else if ft.is_dir() {
                total = total.saturating_add(dir_bytes(&entry.path()));
            }
        }
        total
    }
    let mut bytes = 0u64;
    for name in ["grouper.db", "grouper.db-wal"] {
        if let Ok(meta) = std::fs::metadata(data_dir.join(name)) {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    bytes.saturating_add(dir_bytes(&data_dir.join("workspaces")))
}

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new().route("/v1/devices/installs", get(list_install_devices))
}

async fn list_install_devices(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if hub.auth(&headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "invalid or missing device token");
    }
    Json(hub.install_devices().await).into_response()
}

impl Hub {
    pub(crate) async fn device_profiles(&self) -> Vec<DeviceProfile> {
        let hosts: Vec<String> = self
            .db
            .providers()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.via_device().map(str::to_ascii_lowercase))
            .collect();
        let mut out = Vec::new();
        for device in self.devices().await {
            let hub = device.id == HUB_DEVICE;
            let tools = if hub {
                FILE_TOOLS.iter().map(|name| (*name).to_string()).collect()
            } else {
                self.db.tools(Some(&device.id)).into_iter().map(|tool| tool.name).collect()
            };
            let hosts_models = !hub
                && hosts.iter().any(|h| *h == device.id.to_ascii_lowercase() || *h == device.name.to_ascii_lowercase());
            out.push(DeviceProfile {
                hosts_models,
                id: device.id,
                name: device.name,
                platform: device.platform,
                online: device.online,
                hub,
                tools,
                folders: device.folders.into_iter().map(|folder| folder.name).collect(),
            });
        }
        out
    }

    async fn suggest_parsed(&self, task_type: Option<&str>, needs: &[Need]) -> DeviceSuggestion {
        let profiles = self.device_profiles().await;
        suggest_from_conn(&self.db.c(), &profiles, task_type, needs)
    }

    /// Rank devices for a task. Does not start a thread. Unknown needs are an error;
    /// a brief no online device can take is `choice: null` plus `error`.
    pub async fn suggest_device(&self, task_type: Option<&str>, needs: &[String]) -> Result<DeviceSuggestion, String> {
        let parsed = parse_needs(needs)?;
        Ok(self.suggest_parsed(task_type, &parsed).await)
    }

    /// `(device id, display name, routing reason)`. The reason is set only when the
    /// caller left the device unset and the hub chose.
    pub(crate) async fn resolve_thread_device(
        &self,
        requested: &str,
        task_type: Option<&str>,
        needs: &[String],
    ) -> Result<(String, String, Option<String>), String> {
        let parsed = parse_needs(needs)?;
        let requested = requested.trim();
        if requested.is_empty() {
            let suggestion = self.suggest_parsed(task_type, &parsed).await;
            let Some(pick) = suggestion.choice else {
                return Err(suggestion.error.unwrap_or_else(|| "no device fits this brief".into()));
            };
            return Ok((pick.id, pick.name, Some(pick.reason)));
        }
        let (id, name) = self.resolve_device(requested).ok_or_else(|| format!("no device called {requested:?}"))?;
        let profiles = self.device_profiles().await;
        let Some(profile) = profiles.iter().find(|profile| profile.id == id) else {
            return Err(format!("no device called {requested:?}"));
        };
        let missing = missing_needs(profile, &parsed);
        if !missing.is_empty() {
            return Err(lack_error(&name, &missing, &parsed, &profiles, &id));
        }
        Ok((id, name, None))
    }

    /// `list_devices`: tools and permissions, scoped folders, outcome stats per task
    /// type, and the need tokens the device satisfies.
    pub(crate) async fn device_list_rows(&self) -> Vec<Value> {
        let profiles = self.device_profiles().await;
        let stats = self.db.outcome_stats(By::Device, None, None);
        let mut rows = Vec::new();
        for profile in &profiles {
            let thread_tools: Vec<Value> = if profile.hub {
                FILE_TOOLS.iter().map(|name| json!({"name": name, "permission": Permission::Auto})).collect()
            } else {
                self.db
                    .tools(Some(&profile.id))
                    .into_iter()
                    .map(|tool| json!({"name": tool.name, "permission": tool.permission}))
                    .collect()
            };
            let mut row = json!({
                "id": profile.id,
                "name": profile.name,
                "platform": profile.platform,
                "online": profile.online,
                "thread_tools": thread_tools,
                "satisfies": satisfied_tokens(profile),
            });
            if !profile.hub {
                let folders = self.db.device_folders(&profile.id);
                if !folders.is_empty() {
                    row["scoped_folders"] = json!(
                        folders
                            .iter()
                            .map(|folder| json!({"name": format!("@{}", folder.name), "mode": folder.mode}))
                            .collect::<Vec<_>>()
                    );
                }
            }
            let lines: Vec<String> = stats
                .iter()
                .filter(|stats| stats.subject == profile.id && !stats.task_type.is_empty())
                .map(stats_line)
                .collect();
            if !lines.is_empty() {
                row["stats"] = json!(lines);
            }
            rows.push(row);
        }
        rows
    }

    /// Record host capability metadata reported in a device's `NodeMessage::Hello` frame.
    /// Cached in memory and persisted in `hub_meta` so offline installs remember whether they can host.
    pub fn record_host_info(&self, device_id: &str, host: NodeHostInfo) {
        if let Ok(json) = serde_json::to_string(&host) {
            let key = format!("{HOST_META_PREFIX}{device_id}");
            let _ = self.db.c().execute(
                "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
                params![key, json],
            );
        }
        self.host_info.lock().unwrap_or_else(|e| e.into_inner()).insert(device_id.to_string(), host);
    }

    /// Last-known host metadata for `device_id` (memory cache first, then `hub_meta`).
    pub fn host_info_for(&self, device_id: &str) -> Option<NodeHostInfo> {
        if let Some(info) = self.host_info.lock().unwrap_or_else(|e| e.into_inner()).get(device_id).cloned() {
            return Some(info);
        }
        let key = format!("{HOST_META_PREFIX}{device_id}");
        let raw: Option<String> = self
            .db
            .c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        let parsed: NodeHostInfo = serde_json::from_str(&raw?).ok()?;
        self.host_info.lock().unwrap_or_else(|e| e.into_inner()).insert(device_id.to_string(), parsed.clone());
        Some(parsed)
    }

    /// Record when the current device became the hub (`hub_since` in `hub_meta`).
    pub(crate) fn record_hub_since(&self, ts: u64) {
        let _ = self.db.c().execute(
            "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
            params![HUB_SINCE_KEY, ts.to_string()],
        );
    }

    fn hub_since(&self, hub_device_created: Option<u64>) -> Option<u64> {
        let stored: Option<u64> = self
            .db
            .c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [HUB_SINCE_KEY], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok());
        stored.or(hub_device_created)
    }

    /// The Devices list: the hub, then one entry per machine (see [`machine_entry`]). A person's
    /// phone or Mac is one device however many credentials it holds; browser sessions aren't
    /// devices. Routing, approvals and permissions still work per credential ([`Hub::devices`]).
    pub async fn machines(&self) -> Vec<DeviceInfo> {
        let mut infos: HashMap<String, DeviceInfo> = self.devices().await.into_iter().map(|d| (d.id.clone(), d)).collect();
        let mut out: Vec<DeviceInfo> = infos.remove(HUB_DEVICE).into_iter().collect();
        for group in group_machines(live_device_rows(&self.db)) {
            let members: Vec<_> = group.into_iter().filter_map(|row| infos.remove(&row.id).map(|info| (row, info))).collect();
            if !members.is_empty() {
                out.push(machine_entry(members));
            }
        }
        out
    }

    /// List devices grouped by install (`install_id`), reporting hub eligibility, online state,
    /// version compatibility, and non-blocking advisories (`GET /v1/devices/installs`).
    pub async fn install_devices(&self) -> InstallDevicesResponse {
        let (hub_device_id, epoch) = self.db.ensure_hub_device().unwrap_or_else(|_| (String::new(), 1));
        let estimated_snapshot_bytes = estimate_snapshot_bytes(&self.data_dir);
        let rows = live_device_rows(&self.db);

        let hub_device_created = rows.iter().find(|r| r.id == hub_device_id).map(|r| r.created);
        let hub_since = self.hub_since(hub_device_created);

        // One entry per machine: rows sharing a canonical install_id (an app's admin, node and hub
        // rows, including the legacy `<install_id>-node` spelling) or joined by `device merge`.
        let groups = group_machines(rows);

        let live = self.live.lock().await;
        let local_host = NodeHostInfo {
            can_host: true,
            app_version: HUB_VERSION.to_string(),
            free_bytes: None,
            cloudflared: crate::tunnel::find_cloudflared().is_some(),
        };

        let mut installs = Vec::with_capacity(groups.len());
        for group in groups {
            let is_hub = group.iter().any(|r| r.id == hub_device_id);
            let install_id = group
                .iter()
                .find_map(|r| {
                    let raw = r.install_id.as_deref()?;
                    let canon = crate::db::canonical_install_id(raw, r.install_kind.as_deref(), r.admin);
                    (raw == canon).then(|| raw.to_string())
                })
                .or_else(|| {
                    group.iter().find_map(|r| {
                        let raw = r.install_id.as_deref()?;
                        Some(crate::db::canonical_install_id(raw, r.install_kind.as_deref(), r.admin).to_string())
                    })
                });
            let device_ids: Vec<String> = group.iter().map(|r| r.id.clone()).collect();
            let install_rows: Vec<InstallDeviceRow> = group
                .iter()
                .map(|r| InstallDeviceRow {
                    id: r.id.clone(),
                    name: r.name.clone(),
                    platform: r.platform.clone(),
                    admin: r.admin,
                    install_kind: r.install_kind.clone(),
                    online: live.contains_key(&r.id),
                    last_seen: r.last_seen,
                    is_hub: r.id == hub_device_id,
                })
                .collect();

            // Pick the node row (plain device or install_kind == "node") for WebSocket / move tickets.
            let node_row = group
                .iter()
                .find(|r| !r.admin && live.contains_key(&r.id))
                .or_else(|| group.iter().find(|r| r.install_kind.as_deref() == Some(crate::db::NODE_INSTALL)))
                .or_else(|| group.iter().find(|r| !r.admin));
            let node_device_id = node_row.map(|r| r.id.clone());

            let rep = if is_hub {
                group.iter().find(|r| r.id == hub_device_id).unwrap_or(&group[0])
            } else {
                node_row.unwrap_or(&group[0])
            };

            let online = is_hub || group.iter().any(|r| live.contains_key(&r.id));
            let last_seen = if is_hub {
                Some(crate::db::now())
            } else {
                group.iter().filter_map(|r| r.last_seen).max()
            };

            let host = if is_hub {
                Some(local_host.clone())
            } else {
                group.iter().find_map(|r| self.host_info_for(&r.id))
            };

            // Pick a desktop platform if any row in the install has one (e.g. macos + node).
            let platform = group
                .iter()
                .find(|r| is_host_platform(&r.platform))
                .map(|r| r.platform.clone())
                .unwrap_or_else(|| rep.platform.clone());

            let eligible = is_hub
                || (is_host_platform(&platform)
                    && host.as_ref().is_some_and(|h| h.can_host)
                    && node_device_id.is_some());
            let version_older = !is_hub
                && host
                    .as_ref()
                    .is_some_and(|h| compare_versions(&h.app_version, HUB_VERSION) == Ordering::Less);

            let (selectable, reason) = if is_hub {
                (false, Some("current_hub".to_string()))
            } else if !eligible {
                (false, Some("cannot_host".to_string()))
            } else if !online {
                (false, Some("offline".to_string()))
            } else if version_older {
                (false, Some("older_version".to_string()))
            } else {
                (true, None)
            };

            let mut warnings = Vec::new();
            if eligible && !is_hub && let Some(h) = &host {
                if !h.cloudflared {
                    warnings.push(
                        "Remote access will stop until cloudflared is installed there".to_string(),
                    );
                }
                let needed = estimated_snapshot_bytes.saturating_mul(2);
                if let Some(free) = h.free_bytes && free < needed {
                    warnings.push(format!(
                        "Low disk space: {} bytes free, need at least {} bytes for the move",
                        free, needed
                    ));
                }
            }

            installs.push(InstallDevice {
                device_id: rep.id.clone(),
                device_ids,
                rows: install_rows,
                node_device_id,
                install_id,
                name: crate::db::machine_name(&rep.name).to_string(),
                platform,
                is_hub,
                online,
                last_seen,
                host,
                eligible,
                selectable,
                reason,
                warnings,
            });
        }

        // Order: current hub first, then selectable, then eligible (offline/older), then ineligible; tie-break by name.
        installs.sort_by(|a, b| {
            let rank = |d: &InstallDevice| -> u8 {
                if d.is_hub {
                    0
                } else if d.selectable {
                    1
                } else if d.eligible {
                    2
                } else {
                    3
                }
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                .then_with(|| a.device_id.cmp(&b.device_id))
        });

        InstallDevicesResponse {
            hub_device_id,
            epoch,
            hub_version: HUB_VERSION.to_string(),
            hub_since,
            estimated_snapshot_bytes,
            installs,
        }
    }
}

