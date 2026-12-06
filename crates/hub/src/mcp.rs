//! The hub as the MCP client of every connected device.
//!
//! Each device is an MCP server over its own WebSocket ([`core_protocol::tunnel`]).
//! When a device connects the hub initializes a session, lists its tools into the
//! tool registry and the device's live entry, and lists them again whenever the
//! device sends `notifications/tools/list_changed`. Direct tool calls
//! ([`Hub::call_tool`], `POST /v1/devices/{id}/call`) are MCP `tools/call` requests.
//! The device's scoped folders arrive in its `initialize` result
//! (`_meta["grouper/folders"]`) and are stored with the device.

use std::sync::{Arc, Weak};
use std::time::Duration;

use core_protocol::tunnel::{Tunnel, result_text, tool_from_mcp};
use core_protocol::{
    FOLDERS_META_KEY, FolderInfo, HubMessage, MCP_GRACE_SECS, ToolCallResponse, ToolDef, USAGE_PROBES_META_KEY,
    mcp_call_timeout, mcp_server_of, valid_folder_name,
};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, JsonObject};
use rmcp::service::{NotificationContext, RoleClient};
use rmcp::{ClientHandler, Peer, ServiceError, ServiceExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::server::{CallError, CloseHandle, CloseReason, Hub};

/// How long a platform tool (Swift, CLI) may take.
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the device has to answer `initialize` and `tools/list`.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounded capacity for coalesced `tools/list_changed` notifications per device.
const REFRESH_QUEUE_CAP: usize = 16;

/// How long the hub waits for a direct call. Tools of a device's MCP servers
/// (`<server>__<tool>`) run as long as their `timeout_seconds` argument allows; the
/// hub waits a grace period beyond the device's own limit so the device answers first.
pub(crate) fn call_timeout(tool: &str, args: &Value) -> Duration {
    if mcp_server_of(tool).is_some() {
        mcp_call_timeout(args) + Duration::from_secs(MCP_GRACE_SECS)
    } else {
        TOOL_TIMEOUT
    }
}

/// The hub's side of one device's MCP session.
struct DeviceClient {
    refresh: mpsc::Sender<()>,
}

impl ClientHandler for DeviceClient {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        // Coalesced: if a refresh is already queued, dropping duplicates is intentional.
        let _ = self.refresh.try_send(());
    }

    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(ClientCapabilities::default(), Implementation::new("grouper-hub", env!("CARGO_PKG_VERSION")))
    }
}

/// The MCP session of one device connection. Dropping it ends the session.
pub(crate) struct McpSession {
    /// Feed the `message` of every [`NodeMessage::Mcp`](core_protocol::NodeMessage::Mcp) here.
    pub(crate) incoming: mpsc::Sender<Value>,
    task: JoinHandle<()>,
}

impl Drop for McpSession {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl McpSession {
    /// Start the session for connection `conn_id` of `device_id`; `out` is that
    /// connection's bounded outgoing frame queue.
    pub(crate) fn start(
        hub: &Arc<Hub>,
        device_id: String,
        conn_id: u64,
        out: mpsc::Sender<HubMessage>,
        close: CloseHandle,
    ) -> Self {
        let (tunnel, incoming) = Tunnel::new(move |message| match out.try_send(HubMessage::Mcp { message }) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                close.trigger(CloseReason::Overflow);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
        let hub = Arc::downgrade(hub);
        let task = tokio::spawn(async move {
            let (refresh, mut refreshes) = mpsc::channel(REFRESH_QUEUE_CAP);
            let client = match tokio::time::timeout(LIST_TIMEOUT, DeviceClient { refresh }.serve(tunnel)).await {
                Ok(Ok(client)) => client,
                Ok(Err(e)) => return tracing::warn!(device = %device_id, "MCP initialize failed: {e}"),
                Err(_) => return tracing::warn!(device = %device_id, "MCP initialize timed out"),
            };
            let peer = client.peer().clone();
            let meta = peer.peer_info().and_then(|i| i.meta.as_ref().map(|m| m.0.clone()));
            let folders = reported_folders(meta.clone());
            let usage_probes = reported_usage_probes(meta.as_ref());
            let usage_probe_providers = if usage_probes { reported_usage_probe_providers(meta.as_ref()) } else { Vec::new() };
            {
                let Some(h) = hub.upgrade() else { return };
                let mut live = h.live.lock().await;
                match live.get_mut(&device_id).filter(|l| l.conn_id == conn_id) {
                    Some(l) => {
                        l.mcp = Some(peer.clone());
                        l.usage_probes = usage_probes;
                        h.db.set_device_folders(&device_id, &folders);
                        // Kept after the device disconnects, so an offline device still shows it.
                        h.db.set_device_usage_probes(&device_id, usage_probes, &usage_probe_providers);
                        if usage_probes {
                            h.db.prune_disabled_probe_snapshots(&device_id, true, &usage_probe_providers);
                        }
                    }
                    None => return,
                }
                drop(live);
                if usage_probes {
                    let probe_hub = Arc::clone(&h);
                    let probe_device_id = device_id.clone();
                    tokio::spawn(async move {
                        crate::usage::probe_device(&probe_hub, &probe_device_id, None).await;
                    });
                }
            }
            loop {
                refresh_tools(&hub, &device_id, conn_id, &peer).await;
                if refreshes.recv().await.is_none() {
                    break;
                }
                // Several notifications in a row need one listing.
                while refreshes.try_recv().is_ok() {}
            }
            drop(client);
        });
        Self { incoming, task }
    }
}

/// The scoped folders in a device's `initialize` `_meta` (valid names only).
pub(crate) fn reported_folders(meta: Option<serde_json::Map<String, Value>>) -> Vec<FolderInfo> {
    let Some(v) = meta.and_then(|mut m| m.remove(FOLDERS_META_KEY)) else { return Vec::new() };
    let folders: Vec<FolderInfo> = serde_json::from_value(v).unwrap_or_default();
    folders.into_iter().filter(|f| valid_folder_name(&f.name)).collect()
}

/// Whether the device advertised opted-in subscription usage probes in `initialize` `_meta`.
pub(crate) fn reported_usage_probes(meta: Option<&serde_json::Map<String, Value>>) -> bool {
    match meta.and_then(|m| m.get(USAGE_PROBES_META_KEY)) {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}

/// The probe providers a device advertised in `initialize` `_meta`: the names in its list (lower-cased,
/// valid slugs only, no repeats, at most 16), or every provider this hub knows when it sent plain `true`.
pub(crate) fn reported_usage_probe_providers(meta: Option<&serde_json::Map<String, Value>>) -> Vec<String> {
    match meta.and_then(|m| m.get(USAGE_PROBES_META_KEY)) {
        Some(Value::Bool(true)) => crate::usage::PROBE_PROVIDERS.iter().map(|p| p.to_string()).collect(),
        Some(Value::Array(items)) => {
            let mut out: Vec<String> = Vec::new();
            for name in items.iter().filter_map(Value::as_str) {
                let name = name.trim().to_ascii_lowercase();
                let valid = (1..=32).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                if valid && !out.contains(&name) && out.len() < 16 {
                    out.push(name);
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Apply a listed tool set only if `conn_id` is still the live connection for `device_id`.
/// Checked before writing to the database so a replaced connection can't clobber a newer one.
pub(crate) async fn apply_tool_list(hub: &Hub, device_id: &str, conn_id: u64, defs: Vec<ToolDef>) -> bool {
    let mut live = hub.live.lock().await;
    let Some(l) = live.get_mut(device_id).filter(|l| l.conn_id == conn_id) else {
        return false;
    };
    hub.db.upsert_tools(device_id, &defs);
    l.tools = defs;
    true
}

/// List the device's tools into the registry and its live entry, then tell everyone.
async fn refresh_tools(hub: &Weak<Hub>, device_id: &str, conn_id: u64, peer: &Peer<RoleClient>) {
    let tools = match tokio::time::timeout(LIST_TIMEOUT, peer.list_all_tools()).await {
        Ok(Ok(tools)) => tools,
        Ok(Err(e)) => return tracing::warn!(device = %device_id, "tools/list failed: {e}"),
        Err(_) => return tracing::warn!(device = %device_id, "tools/list timed out"),
    };
    let defs: Vec<ToolDef> = tools
        .iter()
        .map(tool_from_mcp)
        .filter(|d| {
            let ok = core_protocol::valid_tool_name(&d.name);
            if !ok {
                tracing::warn!(device = %device_id, tool = %d.name, "ignoring a tool with an invalid name");
            }
            ok
        })
        .collect();
    let Some(hub) = hub.upgrade() else { return };
    if !apply_tool_list(&hub, device_id, conn_id, defs).await {
        return;
    }
    tracing::info!(device = %device_id, "tool list updated");
    hub.broadcast_presence(device_id).await;
}

impl Hub {
    /// Call one of an online device's tools (MCP `tools/call`) and wait for the answer.
    /// `args` must be a JSON object (or null for none).
    pub async fn call_tool(&self, device_id: &str, tool: &str, args: Value) -> Result<ToolCallResponse, CallError> {
        let arguments: JsonObject = match args {
            Value::Null => JsonObject::new(),
            Value::Object(o) => o,
            _ => return Err(CallError::BadArguments),
        };
        let peer = {
            let live = self.live.lock().await;
            let Some(l) = live.get(device_id) else { return Err(CallError::Offline) };
            if !l.tools.iter().any(|t| t.name == tool) {
                return Err(CallError::UnknownTool);
            }
            l.mcp.clone().ok_or(CallError::Offline)?
        };
        let timeout = call_timeout(tool, &Value::Object(arguments.clone()));
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
        // On timeout the call is dropped, which sends `notifications/cancelled`.
        match tokio::time::timeout(timeout, peer.call_tool(params)).await {
            Err(_) => Err(CallError::Timeout),
            Ok(Err(ServiceError::TransportClosed | ServiceError::TransportSend(_))) => Err(CallError::Offline),
            Ok(Err(ServiceError::McpError(e))) => Ok(ToolCallResponse { ok: false, output: e.message.to_string() }),
            Ok(Err(e)) => Ok(ToolCallResponse { ok: false, output: e.to_string() }),
            Ok(Ok(result)) => {
                let (ok, output) = result_text(&result);
                Ok(ToolCallResponse { ok, output })
            }
        }
    }
}

