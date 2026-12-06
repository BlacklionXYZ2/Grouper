//! The hub: device connections, presence, the HTTP API and the live event stream.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use core_agent::thread::ThreadControl;
use core_protocol::{
    ChatRequest, ChatResponse, DeviceInfo, Event, EventBody, HubMessage, IDLE_TIMEOUT_SECS, MAX_WS_MESSAGE_BYTES,
    ModelEntry, NodeMessage, PROTOCOL_VERSION, PendingApproval, Permission, ProviderConfig, ProviderInfo,
    ToolCallRequest, ToolDef, ToolSummary,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};

use crate::db::{Auth, Db};
use crate::device_provider::ModelRoute;
use crate::mcp::McpSession;
use crate::orchestrator::Wake;

const HUB_VERSION: &str = env!("CARGO_PKG_VERSION");
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum outgoing frames buffered per device connection before dropping a slow peer.
pub(crate) const CONN_QUEUE_CAP: usize = 1024;
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// The hub's own id in the device and tool registries.
pub const HUB_DEVICE: &str = "hub";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseReason {
    Replaced,
    Overflow,
    /// The device's token was revoked (`DELETE /v1/devices/{id}`).
    Revoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueResult {
    Sent,
    Full,
    Gone,
}

/// One-shot trigger to close a live device session from outside its read loop.
#[derive(Clone)]
pub(crate) struct CloseHandle(Arc<std::sync::Mutex<Option<oneshot::Sender<CloseReason>>>>);

impl CloseHandle {
    pub(crate) fn new() -> (Self, oneshot::Receiver<CloseReason>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(std::sync::Mutex::new(Some(tx)))), rx)
    }

    pub(crate) fn trigger(&self, reason: CloseReason) {
        if let Some(tx) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(reason);
        }
    }
}

pub(crate) struct Live {
    pub(crate) conn_id: u64,
    pub(crate) tx: mpsc::Sender<HubMessage>,
    /// The device's tools, as its MCP server last listed them.
    pub(crate) tools: Vec<ToolDef>,
    /// The hub's MCP client for this connection, once initialized.
    pub(crate) mcp: Option<rmcp::Peer<rmcp::RoleClient>>,
    /// Whether this device opted in to read-only subscription usage probes.
    pub(crate) usage_probes: bool,
    pub(crate) close: CloseHandle,
    /// Becomes `true` once the session has sent any final error, dropped its writer and aborted its tasks.
    pub(crate) closed: watch::Receiver<bool>,
}

/// Where to deliver `WorkspaceFileResult` frames for an in-flight hand-over.
pub(crate) struct HandoverAckRoute {
    pub(crate) device_id: String,
    pub(crate) conn_id: u64,
    pub(crate) tx: mpsc::Sender<(String, bool, Option<String>)>,
}

/// What the hub tells whoever is waiting on an approval.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApprovalAnswer {
    Allow,
    Deny,
    /// Nobody answered within `secs`.
    TimedOut { secs: u64 },
}

/// Where to send the answer to an approval request.
pub(crate) struct ApprovalRoute {
    pub(crate) device_id: String,
    pub(crate) conversation_id: String,
    pub(crate) thread_id: String,
    pub(crate) tool: String,
    pub(crate) input: Value,
    pub(crate) reason: String,
    pub(crate) requested_at: u64,
    pub(crate) timeout_secs: Option<u64>,
    /// Set for threads running on the hub itself (and for the hub's hand-over copy).
    pub(crate) local: Option<oneshot::Sender<ApprovalAnswer>>,
    /// The approval id the remote device sent, when the hub assigned its own random id.
    pub(crate) device_approval_id: Option<String>,
    /// Distinguishes this route from any later request that happens to use the same id.
    pub(crate) generation: u64,
    /// Cancelled whenever the request is answered or cleared.
    pub(crate) timer: Option<tokio::task::AbortHandle>,
}

pub struct Hub {
    pub db: Db,
    pub data_dir: PathBuf,
    pub(crate) live: Mutex<HashMap<String, Live>>,
    pub(crate) approvals: Mutex<HashMap<String, ApprovalRoute>>,
    pub(crate) handover_acks: Mutex<HashMap<String, HandoverAckRoute>>,
    /// Concurrent model calls currently relayed through hosting devices.
    pub(crate) model_calls: Mutex<HashMap<String, ModelRoute>>,
    /// In-flight standard-chat harness turns waiting on a hosting device, keyed by conversation id.
    pub(crate) harness_turns: Mutex<HashMap<String, crate::harness::PendingHarnessTurn>>,
    /// Requester call ids already used on each live connection; prevents reuse
    /// after a route finishes as well as simultaneous duplicates.
    pub(crate) model_request_ids: Mutex<HashMap<(String, u64), HashSet<String>>>,
    /// Usage already accounted from a relayed ModelResponse, awaiting the device's
    /// matching informational AgentEvent::Usage.
    pub(crate) relayed_usage: std::sync::Mutex<HashMap<String, Vec<providers::Usage>>>,
    /// Model ids with an in-progress built-in probe suite.
    pub(crate) probe_runs: std::sync::Mutex<HashSet<String>>,
    /// Calls (tool + input) the user denied, per conversation. The same call from any
    /// thread of that conversation is refused without asking again until the user next
    /// speaks in it, so a model can't get a denial re-asked by starting a new thread.
    pub(crate) denied_calls: std::sync::Mutex<HashMap<String, HashSet<String>>>,
    handover_ack_timeout: std::sync::Mutex<Duration>,
    pub(crate) hub_threads: Mutex<HashMap<String, ThreadControl>>,
    pub(crate) orchestrators: Mutex<HashMap<String, mpsc::UnboundedSender<Wake>>>,
    events: broadcast::Sender<Event>,
    session_invalidations: broadcast::Sender<String>,
    /// Held while an event is stored and broadcast, so subscribers receive stored
    /// events in `seq` order (they drop a seq lower than one they've already seen).
    emit_order: std::sync::Mutex<()>,
    pub(crate) next_id: AtomicU64,
    pub(crate) limits: crate::limits::LimitState,
    /// Sign in with Google: trusted clients, nonces, `state`s and Google's signing keys.
    pub(crate) google: crate::google_auth::GoogleAuth,
    /// Web Push notifications for approvals ([`crate::push`]).
    pub(crate) push: crate::push::PushState,
    /// Device link rate limits ([`crate::link`]).
    pub(crate) link: crate::link::LinkState,
    /// Cloudflare tunnel supervisor state ([`crate::tunnel`]).
    pub(crate) tunnel: crate::tunnel::TunnelState,
    /// Relay connector state ([`crate::relay`]).
    pub(crate) relay: crate::relay::RelayState,
    /// Step-down detection state ([`crate::stepdown`]).
    pub(crate) stepdown: crate::stepdown::StepDownState,
    /// Hub move state machine ([`crate::migrate`]).
    pub(crate) migrate: crate::migrate::MigrateState,
    /// Last-seen host capability metadata per device id ([`crate::devices`]).
    pub(crate) host_info: std::sync::Mutex<HashMap<String, core_protocol::NodeHostInfo>>,
    /// Ephemeral live context pushed by connected devices (`NodeMessage::ContextUpdate`).
    pub(crate) device_contexts: tokio::sync::RwLock<HashMap<String, core_protocol::DeviceContext>>,
    /// Streamable HTTP session store for `/mcp/orchestrator`. One per hub, created on first use.
    pub(crate) orchestrator_mcp: std::sync::OnceLock<crate::mcp_server::OrchestratorHttp>,
    /// Loopback port serving `/mcp/orchestrator`. Zero until a listener is bound.
    pub(crate) loopback_port: AtomicU16,
}

impl Hub {
    pub fn new(db: Db, data_dir: PathBuf) -> Arc<Self> {
        let initial_push_subs = db.push_subscription_count();
        Arc::new_cyclic(|hub| Self {
            db,
            data_dir,
            live: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            handover_acks: Mutex::new(HashMap::new()),
            model_calls: Mutex::new(HashMap::new()),
            harness_turns: Mutex::new(HashMap::new()),
            model_request_ids: Mutex::new(HashMap::new()),
            relayed_usage: std::sync::Mutex::new(HashMap::new()),
            probe_runs: std::sync::Mutex::new(HashSet::new()),
            denied_calls: std::sync::Mutex::new(HashMap::new()),
            handover_ack_timeout: std::sync::Mutex::new(crate::offline::HANDOVER_ACK_TIMEOUT),
            hub_threads: Mutex::new(HashMap::new()),
            orchestrators: Mutex::new(HashMap::new()),
            // Roomy: streamed text sends many small events.
            events: broadcast::channel(8192).0,
            session_invalidations: broadcast::channel(128).0,
            emit_order: std::sync::Mutex::new(()),
            next_id: AtomicU64::new(1),
            limits: Default::default(),
            google: crate::google_auth::GoogleAuth::from_env(),
            push: crate::push::PushState::new(hub.clone(), initial_push_subs),
            link: Default::default(),
            tunnel: crate::tunnel::TunnelState::new(),
            relay: crate::relay::RelayState::new(),
            stepdown: crate::stepdown::StepDownState::new(),
            migrate: crate::migrate::MigrateState::new(),
            host_info: std::sync::Mutex::new(HashMap::new()),
            device_contexts: tokio::sync::RwLock::new(HashMap::new()),
            orchestrator_mcp: std::sync::OnceLock::new(),
            loopback_port: AtomicU16::new(0),
        })
    }

    /// Record the loopback port that serves `/mcp/orchestrator` for harness orchestrators.
    pub(crate) fn set_loopback_port(&self, port: u16) {
        self.loopback_port.store(port, Ordering::Relaxed);
    }

    pub(crate) fn loopback_port(&self) -> u16 {
        self.loopback_port.load(Ordering::Relaxed)
    }

    /// Delete a chat, revoke its orchestrator tokens, and stop its worker.
    pub async fn delete_conversation(self: &Arc<Self>, id: &str) -> anyhow::Result<bool> {
        let deleted = self.db.delete_conversation(id)?;
        if deleted {
            self.orchestrators.lock().await.remove(id);
        }
        Ok(deleted)
    }

    /// Cloudflare tunnel supervisor state and status.
    pub fn tunnel(&self) -> &crate::tunnel::TunnelState {
        &self.tunnel
    }

    /// Relay connector state and status.
    pub fn relay(&self) -> &crate::relay::RelayState {
        &self.relay
    }

    /// Step-down state (whether a newer hub for this account replaced us).
    pub fn stepdown(&self) -> &crate::stepdown::StepDownState {
        &self.stepdown
    }

    /// Whether this hub has stepped down after detecting a higher-epoch peer hub.
    pub fn is_stepped_down(&self) -> bool {
        self.stepdown.is_stepped_down()
    }

    /// Hub move state machine and progress.
    pub fn migrate(&self) -> &crate::migrate::MigrateState {
        &self.migrate
    }

    /// Whether writes are currently paused for an active hub move.
    pub fn is_move_paused(&self) -> bool {
        self.migrate.is_paused()
    }

    /// [`Db::issue_device`], then the live side of a reused device: its old token's browser sessions
    /// and node connection close as on revocation, and clients see the presence change.
    pub(crate) async fn issue_device(
        &self,
        name: &str,
        platform: &str,
        admin: bool,
        install: Option<crate::db::Install<'_>>,
        max_live: Option<usize>,
    ) -> anyhow::Result<crate::db::IssuedDevice> {
        let issued = self.db.issue_device(name, platform, admin, install, max_live)?;
        if issued.reused {
            for session in &issued.ended_sessions {
                self.invalidate_session(session);
            }
            self.sync_push_sub_count();
            if let Some(live) = self.live.lock().await.get(&issued.device.id) {
                live.close.trigger(CloseReason::Revoked);
            }
            tracing::info!(device = %issued.device.id, "same install signed in again: new token, the old one is revoked");
        }
        self.broadcast_presence(&issued.device.id).await;
        Ok(issued)
    }

    /// A globally unique approval id that never collides across hub restarts.
    pub(crate) fn new_approval_id() -> String {
        format!("a_{}", crate::db::random_hex(12))
    }

    /// Override how long a hand-over waits for `WorkspaceFileResult` acknowledgements.
    pub fn set_handover_ack_timeout(&self, timeout: Duration) {
        *self.handover_ack_timeout.lock().unwrap_or_else(|e| e.into_inner()) = timeout;
    }

    pub(crate) fn handover_ack_timeout(&self) -> Duration {
        *self.handover_ack_timeout.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Store an event and send it to everyone watching.
    pub fn emit(&self, conversation_id: &str, thread_id: Option<&str>, body: EventBody) -> Event {
        let _order = self.emit_order.lock().unwrap_or_else(|e| e.into_inner());
        let e = self.db.add_event(conversation_id, thread_id, body);
        let _ = self.events.send(e.clone());
        self.push_on_event(&e);
        e
    }

    /// Send an event to everyone watching without storing it: streamed text, whose
    /// full message is stored separately once complete. Live-only events have seq 0.
    pub fn emit_live(&self, conversation_id: &str, thread_id: Option<&str>, body: EventBody) {
        let _ = self.events.send(Event {
            seq: 0,
            conversation_id: conversation_id.into(),
            thread_id: thread_id.map(String::from),
            ts: crate::db::now(),
            body,
        });
    }

    /// Every credential (device row) as its own entry, the hub first. This is what routing,
    /// approvals and tool permissions use; what people see is [`Hub::machines`].
    pub async fn devices(&self) -> Vec<DeviceInfo> {
        let live = self.live.lock().await;
        let mut out = vec![DeviceInfo {
            id: HUB_DEVICE.into(),
            name: "Hub".into(),
            platform: std::env::consts::OS.into(),
            online: true,
            capabilities: vec![],
            last_seen: Some(crate::db::now()),
            folders: vec![],
            usage_probes: false,
            usage_probe_providers: vec![],
            aliases: vec![],
            admin: false,
            runs_threads: true,
        }];
        out.extend(self.db.devices().into_iter().filter(|d| !d.revoked).map(|d| {
            let l = live.get(&d.id);
            let folders = self.db.device_folders(&d.id);
            let (usage_probes, usage_probe_providers) = self.db.device_usage_probes(&d.id);
            DeviceInfo {
                aliases: vec![],
                admin: d.admin,
                runs_threads: !d.admin,
                id: d.id,
                name: d.name,
                platform: d.platform,
                online: l.is_some(),
                capabilities: l
                    .map(|l| {
                        l.tools
                            .iter()
                            .map(|t| ToolSummary {
                                name: t.name.clone(),
                                description: t.description.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                last_seen: d.last_seen,
                folders,
                usage_probes,
                usage_probe_providers,
            }
        }));
        out
    }

    pub async fn is_online(&self, device_id: &str) -> bool {
        device_id == HUB_DEVICE || self.live.lock().await.contains_key(device_id)
    }

    pub(crate) async fn is_live_conn(&self, device_id: &str, conn_id: u64) -> bool {
        self.live.lock().await.get(device_id).is_some_and(|l| l.conn_id == conn_id)
    }

    pub async fn send_to(&self, device_id: &str, msg: HubMessage) -> bool {
        let mut live = self.live.lock().await;
        let Some(l) = live.get(device_id) else { return false };
        match l.tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(device = %device_id, conn_id = l.conn_id, "connection queue full; dropping slow peer");
                if let Some(dropped) = live.remove(device_id) {
                    dropped.close.trigger(CloseReason::Overflow);
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    pub(crate) async fn send_to_conn(&self, device_id: &str, conn_id: u64, msg: HubMessage) -> bool {
        let mut live = self.live.lock().await;
        let Some(l) = live.get(device_id).filter(|l| l.conn_id == conn_id) else { return false };
        match l.tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(device = %device_id, conn_id, "connection queue full; dropping slow peer");
                if let Some(dropped) = live.remove(device_id) {
                    dropped.close.trigger(CloseReason::Overflow);
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Queue a model-control frame without treating backpressure as a reason to
    /// disconnect the provider host. Callers turn `Full` into a busy response.
    pub(crate) async fn queue_to_model_host(&self, device_id: &str, conn_id: u64, msg: HubMessage) -> QueueResult {
        let live = self.live.lock().await;
        let Some(connection) = live.get(device_id).filter(|connection| connection.conn_id == conn_id) else {
            return QueueResult::Gone;
        };
        match connection.tx.try_send(msg) {
            Ok(()) => QueueResult::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => QueueResult::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => QueueResult::Gone,
        }
    }

    pub(crate) async fn broadcast(&self, msg: HubMessage) {
        let mut live = self.live.lock().await;
        let mut overflowed = Vec::new();
        for (device_id, l) in live.iter() {
            if let Err(mpsc::error::TrySendError::Full(_)) = l.tx.try_send(msg.clone()) {
                tracing::warn!(
                    device = %device_id,
                    conn_id = l.conn_id,
                    "connection queue full during broadcast; dropping slow peer"
                );
                overflowed.push(device_id.clone());
            }
        }
        for device_id in overflowed {
            if let Some(dropped) = live.remove(&device_id) {
                dropped.close.trigger(CloseReason::Overflow);
            }
        }
    }

    pub(crate) async fn workspace_file_result(
        &self,
        device_id: &str,
        conn_id: u64,
        thread_id: &str,
        path: String,
        ok: bool,
        error: Option<String>,
    ) {
        let tx = self
            .handover_acks
            .lock()
            .await
            .get(thread_id)
            .filter(|r| r.device_id == device_id && r.conn_id == conn_id)
            .map(|r| r.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send((path, ok, error));
        }
    }

    pub(crate) async fn broadcast_presence(&self, changed_device: &str) {
        let devices = self.machines().await;
        let changed = devices.iter().find(|d| d.id == changed_device || d.aliases.iter().any(|a| a == changed_device)).cloned();
        let online = changed.as_ref().is_some_and(|d| d.online);
        self.broadcast(HubMessage::Presence { devices }).await;
        self.emit_live(
            "",
            None,
            EventBody::DevicePresence { device_id: changed_device.to_string(), online, device: changed },
        );
    }

    pub async fn broadcast_providers(&self) {
        match self.db.providers() {
            Ok(providers) => self.broadcast(HubMessage::Providers { providers }).await,
            Err(error) => tracing::error!("could not decrypt provider configuration: {error:#}"),
        }
    }

    /// Who is calling: the `Authorization: Bearer` token when there is one (used alone,
    /// as for every API client), otherwise the web client's session cookie
    /// ([`crate::session`]), which carries its device's admin flag.
    pub(crate) fn auth(&self, headers: &HeaderMap) -> Option<Auth> {
        if headers.contains_key(header::AUTHORIZATION) {
            return self.auth_bearer(headers);
        }
        crate::session::cookie_sessions(headers).into_iter().find_map(|id| self.db.session_auth(id))
    }

    pub(crate) fn invalidate_session(&self, id: &str) {
        let _ = self.session_invalidations.send(id.to_string());
    }

    /// Only a Bearer token: for the device connection, which a browser session never opens.
    pub(crate) fn auth_bearer(&self, headers: &HeaderMap) -> Option<Auth> {
        let token = headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?;
        self.db.authenticate(token)
    }

    /// A user's message: create the conversation if needed and wake its agent.
    pub async fn chat(self: &Arc<Self>, req: ChatRequest) -> anyhow::Result<String> {
        anyhow::ensure!(!self.is_move_paused(), "Your hub is moving");
        let text = req.text.trim().to_string();
        anyhow::ensure!(!text.is_empty(), "message is empty");
        let requested = req.model.as_deref().map(str::trim).filter(|model| !model.is_empty()).map(str::to_string);
        let requested_model = match &requested {
            Some(model) => {
                let Some(found) = self.db.find_model(model) else {
                    anyhow::bail!("no model {model:?} in the registry");
                };
                if found.hidden {
                    anyhow::bail!("model {} is hidden and cannot be selected", found.id);
                }
                Some(found)
            }
            None => None,
        };
        let target_mode = match &req.conversation_id {
            Some(id) => {
                let Some(conv) = self.db.conversation(id) else {
                    anyhow::bail!("no such conversation");
                };
                if requested.is_some() && !self.db.history(id).is_empty() {
                    anyhow::bail!(
                        "model can be set on the first message; use POST /v1/conversations/{id}/model to change it"
                    );
                }
                conv.mode
            }
            None => {
                let mode = req.mode.as_deref().unwrap_or("project");
                anyhow::ensure!(mode == "project" || mode == "standard", "mode must be project or standard");
                mode.to_string()
            }
        };
        if target_mode == "project"
            && let Some(found) = &requested_model
        {
            crate::db::check_orchestrator_eligible(found)?;
        }
        let id = match &req.conversation_id {
            Some(id) => id.clone(),
            None => {
                let title: String = text.chars().take(60).collect();
                self.db.create_conversation(&target_mode, &title)?
            }
        };
        if let Some(model) = &requested {
            self.db.set_conversation_model(&id, Some(model))?;
        }
        if let Some(effort) = req.effort.as_deref() {
            self.db.set_conversation_effort(&id, Some(effort))?;
        }
        if req.ultracode {
            self.db.set_conversation_ultracode(&id, true)?;
        }
        self.forget_denials(&id);
        self.emit(&id, None, EventBody::UserMessage { text: text.clone() });
        self.wake(&id, Wake::User(text)).await;
        Ok(id)
    }

    /// Pending approvals, oldest first, optionally filtered to one conversation.
    pub async fn pending_approvals(&self, conversation: Option<&str>) -> Vec<PendingApproval> {
        let limits = self.db.limits();
        let approvals = self.approvals.lock().await;
        let mut out: Vec<PendingApproval> = approvals
            .iter()
            .filter(|(_, r)| conversation.is_none_or(|c| r.conversation_id == c))
            .map(|(approval_id, r)| {
                let active_timeout = r.timeout_secs.filter(|_| limits.approval_timeout_secs.is_some());
                PendingApproval {
                    approval_id: approval_id.clone(),
                    device_id: r.device_id.clone(),
                    thread_id: r.thread_id.clone(),
                    conversation_id: r.conversation_id.clone(),
                    tool: r.tool.clone(),
                    input: r.input.clone(),
                    reason: r.reason.clone(),
                    requested_at: r.requested_at,
                    timeout_secs: active_timeout,
                    timeout_at: active_timeout.map(|secs| r.requested_at.saturating_add(secs)),
                    timeout_action: active_timeout.map(|_| limits.approval_timeout_action),
                }
            })
            .collect();
        out.sort_by(|a, b| a.requested_at.cmp(&b.requested_at).then_with(|| a.approval_id.cmp(&b.approval_id)));
        out
    }

    /// Resolve an approval request. Returns false if it doesn't exist (any more).
    ///
    /// A denial also denies any other pending request for the same call in the same
    /// conversation (e.g. a model turn that asked for it twice at once).
    pub async fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let mut resolved = Vec::new();
        {
            let mut approvals = self.approvals.lock().await;
            let Some(route) = approvals.remove(approval_id) else { return false };
            if !approved {
                let key = crate::threads::denial_key(&route.tool, &route.input);
                let twins: Vec<String> = approvals
                    .iter()
                    .filter(|(_, r)| {
                        r.conversation_id == route.conversation_id && crate::threads::denial_key(&r.tool, &r.input) == key
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                // Remembered while the routes are locked, so a request can't slip in between.
                self.denied_calls.lock().unwrap().entry(route.conversation_id.clone()).or_default().insert(key);
                resolved.extend(twins.into_iter().filter_map(|id| approvals.remove(&id).map(|r| (id, r))));
            }
            resolved.insert(0, (approval_id.to_string(), route));
        }
        for (id, route) in resolved {
            self.answer_route(&id, route, approved).await;
        }
        true
    }

    /// Tell whoever waits on a resolved approval, and the clients.
    async fn answer_route(&self, approval_id: &str, mut route: ApprovalRoute, approved: bool) {
        if let Some(timer) = route.timer.take() {
            timer.abort();
        }
        match route.local {
            Some(tx) => {
                let _ = tx.send(if approved { ApprovalAnswer::Allow } else { ApprovalAnswer::Deny });
            }
            None => {
                let device_id_to_send = route.device_approval_id.as_deref().unwrap_or(approval_id);
                self.send_to(
                    &route.device_id,
                    HubMessage::ApprovalResult { approval_id: device_id_to_send.into(), approved, timeout_secs: None },
                )
                .await;
            }
        }
        self.emit(
            &route.conversation_id,
            Some(&route.thread_id),
            EventBody::ApprovalResolved { approval_id: approval_id.into(), approved, reason: None },
        );
    }
}

#[derive(Debug, PartialEq)]
pub enum CallError {
    Offline,
    UnknownTool,
    Timeout,
    /// Arguments must be a JSON object.
    BadArguments,
}

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/hub", get(hub_info))
        .route("/v1/hub/pending-syncs", get(list_pending_syncs).post(create_pending_sync))
        .route(core_protocol::CONNECT_PATH, any(connect))
        .route("/v1/events", any(events_ws))
        .route("/v1/devices", get(list_devices).post(register_device))
        .route("/v1/devices/{id}", delete(revoke_device))
        .route("/v1/devices/{id}/call", post(call_device))
        .route("/v1/devices/{id}/tools/{tool}", put(set_permission))
        .route("/v1/tools", get(list_tools))
        .route("/v1/providers", get(list_providers))
        .route("/v1/providers/{id}", put(put_provider))
        .route("/v1/providers/{id}/color", put(put_provider_color))
        .route("/v1/providers/{id}/sync", post(sync_provider_models))
        .route("/v1/providers/{id}/sync-models", post(sync_provider_models))
        .route("/v1/models", get(list_models))
        .route("/v1/models/{id}", put(put_model).delete(delete_model))
        .route("/v1/usage", get(list_usage))
        .route("/v1/usage/summary", get(usage_summary))
        .route("/v1/usage/snapshots", get(list_usage_snapshots))
        .route("/v1/usage/refresh", post(refresh_usage))
        .route("/v1/usage/free-requests", get(free_requests_today))
        .route("/v1/chat", post(chat))
        .route("/v1/conversations", get(list_conversations))
        .route("/v1/conversations/{id}", delete(delete_conversation_route))
        .route("/v1/conversations/{id}/model", post(set_conversation_model))
        .route("/v1/conversations/{id}/events", get(conversation_events))
        .route("/v1/conversations/{id}/episodes", get(list_conversation_episodes))
        .route("/v1/threads", get(list_threads))
        .route("/v1/threads/{id}", get(get_thread))
        .route("/v1/threads/{id}/message", post(thread_message))
        .route("/v1/threads/{id}/stop", post(thread_stop))
        .route("/v1/approvals", get(list_approvals))
        .route("/v1/approvals/{id}", post(approval))
        .route("/v1/memories", get(list_memories).post(add_memory))
        .route("/v1/memories/{id}", put(update_memory).delete(delete_memory))
        .route("/v1/memory/blocks", get(list_core_blocks))
        .route("/v1/memory/blocks/{scope}/{key}", put(set_core_block).delete(delete_core_block))
        .merge(crate::registry::routes())
        .merge(crate::catalog::routes())
        .merge(crate::probes::routes())
        .merge(crate::skills::routes())
        .merge(crate::limits::routes())
        .merge(crate::files::routes())
        .merge(crate::session::routes())
        .merge(crate::mcp_server::routes())
        .merge(crate::google_auth::routes())
        .merge(crate::link::routes())
        .merge(crate::push::routes())
        .merge(crate::tunnel::routes())
        .merge(crate::relay::routes())
        .merge(crate::rooms::routes())
        .merge(crate::delivery::routes())
        .route("/v1/devices/contexts", get(list_device_contexts))
        .route("/v1/devices/{id}/context", get(get_device_context))
        .merge(crate::devices::routes())
        .merge(crate::migrate::routes())
        .merge(crate::web::routes())
        .with_state(hub.clone())
        .layer(axum::middleware::from_fn_with_state(hub, crate::migrate::pause_guard))
        .layer(axum::middleware::from_fn(crate::session::guard))
        .layer(axum::middleware::from_fn(crate::session::response_security))
}

pub(crate) fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

pub(crate) fn model_rule_err(status: StatusCode, error: anyhow::Error) -> Response {
    if error.downcast_ref::<crate::db::HarnessCannotOrchestrate>().is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": error.to_string(),
                "code": crate::db::HARNESS_CANNOT_ORCHESTRATE_CODE,
            })),
        )
            .into_response();
    }
    err(status, error)
}

/// Any valid token: a device or the user's client. Enough to connect and to read.
macro_rules! authed {
    ($hub:expr, $headers:expr) => {
        match $hub.auth(&$headers) {
            Some(a) => a,
            None => return err(StatusCode::UNAUTHORIZED, "invalid or missing device token"),
        }
    };
}

/// An admin token (`grouper-hub device add --admin`). Required for anything that
/// changes access, answers approvals, touches provider keys, or acts on the user's
/// behalf, so a thread that reads its own device's token can't raise its access.
macro_rules! admin {
    ($hub:expr, $headers:expr) => {{
        let a = authed!($hub, $headers);
        if !a.admin {
            return err(StatusCode::FORBIDDEN, "this needs an admin token (grouper-hub device add --admin)");
        }
        a
    }};
}

async fn list_devices(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    authed!(hub, headers);
    Json(hub.machines().await).into_response()
}

/// Most devices `POST /v1/devices` lets one hub keep registered (revoked devices don't count).
pub const MAX_DEVICES: usize = 100;
const REVOKED_MESSAGE: &str = "this device's token was revoked on the hub";

#[derive(Deserialize)]
struct NewDevice {
    name: String,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    install_id: Option<String>,
}

/// A device name as clients send it: 1 to 64 characters, no control characters.
pub(crate) fn check_device_name(name: &str) -> Result<&str, &'static str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("name must be 1 to 64 characters, without control characters");
    }
    Ok(name)
}

/// A platform as clients send it: one short word (`unknown` when left out).
pub(crate) fn check_platform(platform: Option<&str>) -> Result<&str, &'static str> {
    let platform = platform.map(str::trim).filter(|p| !p.is_empty()).unwrap_or("unknown");
    if platform.len() > 32 || !platform.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("platform must be one short word, such as macos, windows, linux or ios");
    }
    Ok(platform)
}

/// An optional `install_id` as clients send it (absent or null is none; anything else must be valid).
pub(crate) fn check_install_id(install_id: Option<&str>) -> Result<Option<&str>, &'static str> {
    match install_id {
        None => Ok(None),
        Some(id) if crate::db::valid_install_id(id) => Ok(Some(id)),
        Some(_) => Err("install_id must be 16 to 64 characters of letters, digits, - and _"),
    }
}

/// How a failed [`Hub::issue_device`] is answered.
pub(crate) fn issue_error(e: anyhow::Error) -> Response {
    if e.downcast_ref::<crate::db::DeviceCapReached>().is_some() {
        return err(StatusCode::CONFLICT, e);
    }
    err(StatusCode::BAD_REQUEST, e)
}

/// `POST /v1/devices` (admin): register a plain device and return its token, which is shown only
/// here. The Mac app calls it so the owner never pastes a device token. Admin tokens are made only
/// on the hub's CLI. The body is read after the admin check, so a device token always gets 403.
/// With an `install_id` that a live plain device already has, that device gets a fresh token (the
/// old one is revoked) instead of a new device being made.
async fn register_device(State(hub): State<Arc<Hub>>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let caller = admin!(hub, headers).device_id;
    let Ok(req) = serde_json::from_slice::<NewDevice>(&body) else {
        return err(StatusCode::BAD_REQUEST, r#"body must be {"name": "...", "platform": "macos"}"#);
    };
    let (name, platform, install_id) =
        match (check_device_name(&req.name), check_platform(req.platform.as_deref()), check_install_id(req.install_id.as_deref())) {
            (Ok(n), Ok(p), Ok(i)) => (n, p, i),
            (Err(why), _, _) | (_, Err(why), _) | (_, _, Err(why)) => return err(StatusCode::BAD_REQUEST, why),
        };
    let install = install_id.map(|id| crate::db::Install { id, kind: crate::db::NODE_INSTALL });
    let device = match hub.issue_device(name, platform, false, install, Some(MAX_DEVICES)).await {
        Ok(issued) => issued,
        Err(e) => return issue_error(e),
    };
    let (token, reused, device) = (device.token, device.reused, device.device);
    tracing::info!(%caller, device = %device.id, name = %device.name, platform = %device.platform, reused, "device registered");
    let info = hub.devices().await.into_iter().find(|d| d.id == device.id);
    Json(json!({ "device": info, "token": token })).into_response()
}

/// `DELETE /v1/devices/{id}` (admin): revoke a device's token. Its web sessions stop working at
/// once and its live connection, if any, is closed. The caller can't revoke its own token here.
async fn revoke_device(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let caller = admin!(hub, headers).device_id;
    if !hub.db.devices().iter().any(|d| d.id == id && !d.revoked) {
        return err(StatusCode::NOT_FOUND, "no such device");
    }
    if id == caller {
        return err(
            StatusCode::CONFLICT,
            "that is the token making this request; revoke it from another admin client or the hub's CLI",
        );
    }
    let active_hub_id = hub.db.hub_device_id();
    if id == "hub" || id == active_hub_id {
        return err(
            StatusCode::CONFLICT,
            "cannot remove the active hub device; swap the hub to another computer first",
        );
    }
    if let Err(e) = hub.db.revoke_device(&id) {
        return err(StatusCode::NOT_FOUND, e);
    }
    tracing::info!(%caller, device = %id, "device revoked");
    if let Some(live) = hub.live.lock().await.get(&id) {
        live.close.trigger(CloseReason::Revoked);
    }
    hub.broadcast_presence(&id).await;
    Json(json!({ "revoked": id })).into_response()
}

#[derive(Deserialize)]
struct PendingSyncInput {
    old_hub_device_id: String,
    #[serde(default)]
    new_hub_device_id: Option<String>,
}

async fn list_pending_syncs(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    Json(hub.db.pending_hub_syncs()).into_response()
}

async fn create_pending_sync(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(body): Json<PendingSyncInput>,
) -> Response {
    let caller = admin!(hub, headers).device_id;
    let old_id = body.old_hub_device_id.trim();
    if old_id.is_empty() {
        return err(StatusCode::BAD_REQUEST, "old_hub_device_id is required");
    }
    let new_id = body
        .new_hub_device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&caller);
    match hub.db.record_pending_hub_sync(old_id, new_id) {
        Ok(sync) => Json(sync).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn call_device(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ToolCallRequest>,
) -> Response {
    let caller = admin!(hub, headers).device_id;
    tracing::info!(%caller, device = %id, tool = %req.tool, "tool call");
    match hub.call_tool(&id, &req.tool, req.args).await {
        Ok(r) => Json(r).into_response(),
        Err(CallError::Offline) => err(StatusCode::CONFLICT, "device is offline"),
        Err(CallError::UnknownTool) => err(StatusCode::NOT_FOUND, "device does not offer that tool"),
        Err(CallError::Timeout) => err(StatusCode::GATEWAY_TIMEOUT, "device did not answer in time"),
        Err(CallError::BadArguments) => err(StatusCode::BAD_REQUEST, "args must be a JSON object"),
    }
}

#[derive(Deserialize)]
struct ToolsFilter {
    device: Option<String>,
    #[serde(default)]
    all: bool,
}

async fn list_tools(State(hub): State<Arc<Hub>>, headers: HeaderMap, Query(q): Query<ToolsFilter>) -> Response {
    authed!(hub, headers);
    let tools = if q.all { hub.db.all_tools(q.device.as_deref()) } else { hub.db.tools(q.device.as_deref()) };
    Json(tools).into_response()
}

#[derive(Deserialize)]
struct PermissionBody {
    permission: String,
}

/// Only reachable with an admin token (that is, by the user); no model has a tool for this.
async fn set_permission(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path((device, tool)): Path<(String, String)>,
    Json(body): Json<PermissionBody>,
) -> Response {
    admin!(hub, headers);
    let Some(p) = Permission::parse(&body.permission) else {
        return err(StatusCode::BAD_REQUEST, "permission must be manual, auto or bypass");
    };
    match hub.db.set_permission(&device, &tool, p) {
        Ok(()) => Json(json!({"device_id": device, "tool": tool, "permission": p})).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

async fn list_providers(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    let providers = match hub.db.providers() {
        Ok(providers) => providers,
        Err(error) => return err(StatusCode::INTERNAL_SERVER_ERROR, error),
    };
    let mut colors = hub.db.provider_colors();
    let list: Vec<ProviderInfo> = providers
        .into_iter()
        .map(|p| {
            let color = colors.remove(&p.id);
            provider_info(p, color)
        })
        .collect();
    Json(list).into_response()
}

fn provider_info(p: ProviderConfig, color: Option<String>) -> ProviderInfo {
    ProviderInfo {
        via_device: p.via_device().map(String::from),
        id: p.id,
        kind: p.kind,
        base_url: p.base_url,
        has_key: p.api_key.as_deref().is_some_and(|k| !k.is_empty()),
        options: p.options,
        color,
    }
}

/// `PUT /v1/providers/{id}/color` with `{"color": "purple"}`, or `{"color": null}` to pick one
/// automatically. 400 for a name outside the palette (or a body without `color`), 404 for an
/// unknown provider; 200 with the updated provider as listed by `GET /v1/providers`.
///
/// The hub has no client-facing "providers changed" event (`broadcast_providers` sends provider
/// configs to devices, which carry no colour), so nothing is emitted here.
async fn put_provider_color(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    admin!(hub, headers);
    let color = match body.get("color") {
        Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.as_str()),
        _ => return err(StatusCode::BAD_REQUEST, "body must be {\"color\": <name>} or {\"color\": null}"),
    };
    if let Some(name) = color
        && core_protocol::parse_key_color(name).is_none()
    {
        return err(
            StatusCode::BAD_REQUEST,
            format!("color must be one of {}, or null", core_protocol::KEY_COLORS.join(", ")),
        );
    }
    match hub.db.set_provider_color(&id, color) {
        Ok(true) => {}
        Ok(false) => return err(StatusCode::NOT_FOUND, format!("no provider {id}")),
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    }
    match hub.db.provider(&id) {
        Ok(Some(p)) => {
            let color = hub.db.provider_colors().remove(&id);
            Json(provider_info(p, color)).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, format!("no provider {id}")),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn put_provider(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut p): Json<ProviderConfig>,
) -> Response {
    admin!(hub, headers);
    p.id = id;
    if let Err(e) = hub.db.upsert_provider(&p) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    hub.broadcast_providers().await;
    if let Ok(Some(saved)) = hub.db.provider(&p.id)
        && crate::sync::is_syncable(&saved)
    {
        crate::sync::spawn_provider_sync(hub.clone(), p.id.clone());
    }
    Json(json!({"id": p.id, "saved": true})).into_response()
}

async fn sync_provider_models(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    admin!(hub, headers);
    match crate::sync::sync_provider(&hub, &id).await {
        Ok(result) => Json(result).into_response(),
        Err(crate::sync::SyncError::NotFound(msg)) => err(StatusCode::NOT_FOUND, msg),
        Err(crate::sync::SyncError::NotSyncable(msg)) => err(StatusCode::BAD_REQUEST, msg),
    }
}

#[derive(Deserialize, Default)]
struct ModelsFilter {
    #[serde(default)]
    all: bool,
    #[serde(default)]
    include_hidden: bool,
}

async fn list_models(State(hub): State<Arc<Hub>>, headers: HeaderMap, Query(q): Query<ModelsFilter>) -> Response {
    authed!(hub, headers);
    let models = if q.all || q.include_hidden { hub.db.models() } else { hub.db.visible_models() };
    Json(models).into_response()
}

async fn put_model(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut m): Json<ModelEntry>,
) -> Response {
    admin!(hub, headers);
    m.id = id;
    match hub.db.upsert_model(&m) {
        Ok(()) => {
            let saved = hub.db.find_model(&m.id).unwrap_or(m);
            match hub.db.reprice_unpriced_usage(&saved) {
                Ok(0) => {}
                Ok(n) => tracing::info!("re-priced {n} past calls of model {}", saved.id),
                Err(e) => tracing::warn!("re-pricing past calls of model {} failed: {e}", saved.id),
            }
            Json(saved).into_response()
        }
        Err(e) => model_rule_err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_model(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    admin!(hub, headers);
    match hub.db.delete_model(&id) {
        Ok(()) => Json(json!({"deleted": id})).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

#[derive(Deserialize)]
struct UsageQuery {
    since: Option<String>,
    until: Option<String>,
    group: Option<String>,
    conversation: Option<String>,
    /// Only calls through this provider id.
    provider: Option<String>,
}

/// Metered totals. Dates are UTC; the end of the range is exclusive unless a
/// date-only `until` is supplied, in which case that whole day is included.
async fn list_usage(State(hub): State<Arc<Hub>>, headers: HeaderMap, Query(q): Query<UsageQuery>) -> Response {
    admin!(hub, headers);
    let current = crate::db::now();
    let since = match crate::usage::parse_time(q.since.as_deref(), current, false) {
        Ok(value) => value,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let until = match crate::usage::parse_time(q.until.as_deref(), current, true) {
        Ok(value) => value,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    if since >= until {
        return err(StatusCode::BAD_REQUEST, "since must be before until");
    }
    let provider = q.provider.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match hub.db.usage_totals(since, until, q.group.as_deref().unwrap_or("day"), q.conversation.as_deref(), provider) {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => err(StatusCode::BAD_REQUEST, error),
    }
}

#[derive(Deserialize)]
struct UsageSummaryQuery {
    since: Option<String>,
    until: Option<String>,
    conversation: Option<String>,
}

/// One call for the Usage tab's donut and key list: API-billed totals per key and model in the
/// half-open range `[since, until)`. `since` and `until` take the forms `GET /v1/usage` does plus
/// RFC 3339; `until` defaults to now.
async fn usage_summary(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<UsageSummaryQuery>,
) -> Response {
    admin!(hub, headers);
    let current = crate::db::now();
    let since = match crate::usage::parse_time(q.since.as_deref(), current, false) {
        Ok(value) => value,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let until = if q.until.as_deref().is_none_or(|value| value.trim().is_empty()) {
        current
    } else {
        match crate::usage::parse_time(q.until.as_deref(), current, true) {
            Ok(value) => value,
            Err(error) => return err(StatusCode::BAD_REQUEST, error),
        }
    };
    if since >= until {
        return err(StatusCode::BAD_REQUEST, "since must be before until");
    }
    let conversation = q.conversation.as_deref().map(str::trim).filter(|c| !c.is_empty());
    match hub.db.usage_summary(since, until, conversation) {
        Ok(summary) => Json(summary).into_response(),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn list_usage_snapshots(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    match hub.db.latest_usage_snapshots() {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// Calls Grouper sent to OpenRouter `:free` models today (UTC), per OpenRouter provider.
/// Grouper's own count, not OpenRouter's allowance.
async fn free_requests_today(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    match crate::usage::free_requests_today(&hub.db, crate::db::now()) {
        Ok(report) => Json(report).into_response(),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn refresh_usage(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    Json(crate::usage::refresh(&hub).await).into_response()
}

async fn chat(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(req): Json<ChatRequest>) -> Response {
    admin!(hub, headers);
    match hub.chat(req).await {
        Ok(conversation_id) => Json(ChatResponse { conversation_id }).into_response(),
        Err(e) => model_rule_err(StatusCode::BAD_REQUEST, e),
    }
}

async fn list_conversations(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    authed!(hub, headers);
    Json(hub.db.conversations()).into_response()
}

async fn delete_conversation_route(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    admin!(hub, headers);
    match hub.delete_conversation(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such conversation"),
        Err(error) => err(StatusCode::BAD_REQUEST, error),
    }
}

#[derive(Deserialize)]
struct ConversationModelBody {
    /// Registry id, or null to use the role default again.
    model: Option<String>,
    /// Optional reasoning/thinking effort (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`, or `""` to clear).
    #[serde(default)]
    effort: Option<String>,
    /// Optional Claude Code `--ultracode` toggle.
    #[serde(default)]
    ultracode: Option<bool>,
}

/// Set or clear the model (and optional effort / ultracode) this conversation's orchestrator or standard chat uses.
async fn set_conversation_model(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ConversationModelBody>,
) -> Response {
    admin!(hub, headers);
    let model = body.model.as_deref().map(str::trim).filter(|model| !model.is_empty());
    let res = match hub.db.set_conversation_model(&id, model) {
        Ok(info) => match body.effort.as_deref() {
            Some(effort) => hub.db.set_conversation_effort(&id, Some(effort)),
            None => Ok(info),
        },
        Err(e) => Err(e),
    };
    let res = match res {
        Ok(info) => match body.ultracode {
            Some(uc) => hub.db.set_conversation_ultracode(&id, uc),
            None => Ok(info),
        },
        Err(e) => Err(e),
    };
    match res {
        Ok(info) => Json(info).into_response(),
        Err(error) => {
            let status = if error.to_string().contains("no such conversation") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            model_rule_err(status, error)
        }
    }
}

#[derive(Deserialize)]
struct EventQuery {
    #[serde(default)]
    after: i64,
    thread: Option<String>,
}

async fn conversation_events(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<EventQuery>,
) -> Response {
    authed!(hub, headers);
    Json(hub.db.events(&id, q.after, q.thread.as_deref())).into_response()
}

#[derive(Deserialize)]
struct ConversationFilter {
    conversation: Option<String>,
}

async fn list_threads(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<ConversationFilter>,
) -> Response {
    authed!(hub, headers);
    Json(hub.db.threads(q.conversation.as_deref())).into_response()
}

async fn get_thread(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    authed!(hub, headers);
    match hub.db.thread(&id) {
        Some(t) => Json(t).into_response(),
        None => err(StatusCode::NOT_FOUND, "no such thread"),
    }
}

#[derive(Deserialize)]
struct TextBody {
    text: String,
}

async fn thread_message(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<TextBody>,
) -> Response {
    admin!(hub, headers);
    match hub.user_thread_message(&id, &body.text).await {
        Ok(()) => Json(json!({"sent": true})).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

async fn thread_stop(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    admin!(hub, headers);
    match hub.stop_thread(&id, "user").await {
        Ok(()) => Json(json!({"stopped": true})).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

async fn list_approvals(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<ConversationFilter>,
) -> Response {
    admin!(hub, headers);
    Json(hub.pending_approvals(q.conversation.as_deref()).await).into_response()
}

#[derive(Deserialize)]
struct ApprovalBody {
    approve: bool,
}

async fn approval(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ApprovalBody>,
) -> Response {
    admin!(hub, headers);
    if hub.resolve_approval(&id, body.approve).await {
        Json(json!({"approval_id": id, "approved": body.approve})).into_response()
    } else {
        err(StatusCode::NOT_FOUND, "no pending approval with that id")
    }
}

/// Live event stream for clients: `GET /v1/events?conversation=<id>` (optional filter).
async fn events_ws(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<ConversationFilter>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(credential) = EventCredential::from_headers(&hub, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "invalid or missing device token");
    };
    let mut last_seq = hub.db.last_event_seq();
    let mut rx = hub.events.subscribe();
    let mut invalidations = hub.session_invalidations.subscribe();
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |mut socket| async move {
        let mut revalidate = tokio::time::interval(Duration::from_secs(30));
        revalidate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        revalidate.tick().await;
        loop {
            tokio::select! {
                _ = revalidate.tick() => {
                    if !credential.valid(&hub) {
                        close_policy(&mut socket).await;
                        break;
                    }
                }
                invalidated = invalidations.recv() => {
                    let must_check = match invalidated {
                        Ok(id_hash) => credential.session_hash().is_some_and(|mine| mine == id_hash),
                        Err(broadcast::error::RecvError::Lagged(_)) => credential.session_hash().is_some(),
                        Err(broadcast::error::RecvError::Closed) => false,
                    };
                    if must_check && !credential.valid(&hub) {
                        close_policy(&mut socket).await;
                        break;
                    }
                }
                e = rx.recv() => match e {
                    Ok(e) => {
                        if q.conversation.as_ref().is_some_and(|c| *c != e.conversation_id) {
                            continue;
                        }
                        if e.seq > 0 && e.seq <= last_seq {
                            continue;
                        }
                        if !credential.valid(&hub) {
                            close_policy(&mut socket).await;
                            break;
                        }
                        let text = serde_json::to_string(&e).unwrap();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                        if e.seq > 0 {
                            last_seq = e.seq;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("event subscriber lagged by {n}");
                        let mut failed = false;
                        for e in hub.db.events_since(last_seq, q.conversation.as_deref()) {
                            if !credential.valid(&hub) {
                                close_policy(&mut socket).await;
                                failed = true;
                                break;
                            }
                            let text = serde_json::to_string(&e).unwrap();
                            if socket.send(Message::Text(text.into())).await.is_err() {
                                failed = true;
                                break;
                            }
                            if e.seq > 0 {
                                last_seq = e.seq;
                            }
                        }
                        if failed {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                incoming = socket.recv() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    _ => {}
                },
            }
        }
    })
}

#[derive(Clone)]
enum EventCredential {
    Bearer(String),
    Session { id: String, id_hash: String },
}

impl EventCredential {
    fn from_headers(hub: &Hub, headers: &HeaderMap) -> Option<Self> {
        if headers.contains_key(header::AUTHORIZATION) {
            let token = headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?;
            hub.db.authenticate(token)?;
            return Some(Self::Bearer(token.to_string()));
        }
        crate::session::cookie_sessions(headers)
            .into_iter()
            .find(|id| hub.db.session_auth(id).is_some())
            .map(|id| Self::Session { id: id.to_string(), id_hash: crate::session::hash(id) })
    }

    fn valid(&self, hub: &Hub) -> bool {
        match self {
            Self::Bearer(token) => hub.db.authenticate(token).is_some(),
            Self::Session { id, .. } => hub.db.session_auth(id).is_some(),
        }
    }

    fn session_hash(&self) -> Option<&str> {
        match self {
            Self::Bearer(_) => None,
            Self::Session { id_hash, .. } => Some(id_hash),
        }
    }
}

async fn close_policy(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: close_code::POLICY,
            reason: "authentication expired or was revoked".into(),
        })))
        .await;
}

async fn connect(State(hub): State<Arc<Hub>>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let Some(Auth { device_id, .. }) = hub.auth_bearer(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "invalid or missing device token");
    };
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            if let Err(e) = session(hub, device_id.clone(), socket).await {
                tracing::info!(device = %device_id, "session ended: {e}");
            }
        })
}

async fn session(hub: Arc<Hub>, device_id: String, socket: WebSocket) -> Result<(), String> {
    let (mut sink, mut stream) = socket.split();

    let first = tokio::time::timeout(HELLO_TIMEOUT, stream.next())
        .await
        .map_err(|_| "no hello")?
        .ok_or("closed before hello")?
        .map_err(|e| e.to_string())?;
    let hello_host = match first {
        Message::Text(t) => match serde_json::from_str::<NodeMessage>(&t) {
            Ok(NodeMessage::Hello { protocol_version, client_version, host }) => {
                if protocol_version != PROTOCOL_VERSION {
                    let msg = HubMessage::Error {
                        message: format!("protocol {protocol_version} unsupported, hub speaks {PROTOCOL_VERSION}"),
                    };
                    let _ = sink.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                    return Err("protocol mismatch".into());
                }
                tracing::info!(device = %device_id, %client_version, "connected");
                host
            }
            _ => return Err("first frame was not hello".into()),
        },
        _ => return Err("first frame was not text".into()),
    };
    if let Some(ref info) = hello_host {
        hub.record_host_info(&device_id, info.clone());
    }

    let providers = hub.db.providers().map_err(|error| error.to_string())?;
    // Close any live connection for this device before registering the new one and
    // before collecting orphan threads, so old tasks stop and cannot race the new session.
    let (conn_id, tx, mut rx, close_handle, mut close_rx, closed_tx, orphans) = loop {
        let mut live = hub.live.lock().await;
        if let Some(mut old) = live.remove(&device_id) {
            drop(live);
            old.close.trigger(CloseReason::Replaced);
            let _ = tokio::time::timeout(Duration::from_secs(2), old.closed.wait_for(|done| *done)).await;
            hub.drop_approvals(|r| r.device_id == device_id).await;
            continue;
        }
        let conn_id = hub.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<HubMessage>(CONN_QUEUE_CAP);
        let (close_handle, close_rx) = CloseHandle::new();
        let (closed_tx, closed_rx) = watch::channel(false);
        // A device runs one connection: threads still marked running from an earlier one
        // died with it on the device (and any live older connection is now closed).
        let orphans = hub.db.running_threads_on(&device_id);
        live.insert(
            device_id.clone(),
            Live {
                conn_id,
                tx: tx.clone(),
                tools: Vec::new(),
                mcp: None,
                usage_probes: false,
                close: close_handle.clone(),
                closed: closed_rx,
            },
        );
        break (conn_id, tx, rx, close_handle, close_rx, closed_tx, orphans);
    };
    hub.db.touch(&device_id);
    if hub.db.pending_hub_syncs().iter().any(|s| s.old_hub_device_id == device_id) {
        tracing::info!(device = %device_id, "reconciling deferred hub sync for reconnected old hub");
        hub.db.delete_pending_hub_syncs_for_device(&device_id);
    }
    let _ = tx.try_send(HubMessage::Welcome {
        device_id: device_id.clone(),
        device_name: hub
            .db
            .devices()
            .into_iter()
            .find(|device| device.id == device_id)
            .map(|device| device.name)
            .unwrap_or_else(|| device_id.clone()),
        hub_version: HUB_VERSION.into(),
        protocol_version: PROTOCOL_VERSION,
    });
    let _ = tx.try_send(HubMessage::Providers { providers });
    hub.broadcast_presence(&device_id).await;
    // The hub's MCP client: lists the device's tools now and on every change.
    let mcp = McpSession::start(&hub, device_id.clone(), conn_id, tx.clone(), close_handle);
    // Threads waiting for this device continue here once its tools are known.
    tokio::spawn(crate::offline::device_connected(Arc::downgrade(&hub), device_id.clone(), conn_id, orphans));

    let (writer_close_tx, mut writer_close_rx) = oneshot::channel::<Option<HubMessage>>();
    let mut writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                final_msg = &mut writer_close_rx => {
                    if let Ok(Some(msg)) = final_msg {
                        let text = serde_json::to_string(&msg).expect("serialize");
                        let _ = tokio::time::timeout(CLOSE_GRACE, sink.send(Message::Text(text.into()))).await;
                    }
                    break;
                }
                msg = rx.recv() => match msg {
                    Some(msg) => {
                        let text = serde_json::to_string(&msg).expect("serialize");
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
        let _ = tokio::time::timeout(CLOSE_GRACE, sink.close()).await;
    });

    let mut close_reason: Option<CloseReason> = None;
    let result = loop {
        let next = tokio::select! {
            biased;
            reason = &mut close_rx => {
                let r = reason.unwrap_or(CloseReason::Replaced);
                close_reason = Some(r);
                break Err(match r {
                    CloseReason::Replaced => "replaced by a newer connection".to_string(),
                    CloseReason::Overflow => "connection queue full".to_string(),
                    CloseReason::Revoked => REVOKED_MESSAGE.to_string(),
                });
            }
            next = tokio::time::timeout(Duration::from_secs(IDLE_TIMEOUT_SECS), stream.next()) => match next {
                Err(_) => break Err("idle timeout".to_string()),
                Ok(None) => break Ok(()),
                Ok(Some(Err(e))) => break Err(e.to_string()),
                Ok(Some(Ok(m))) => m,
            }
        };
        let text = match next {
            Message::Text(t) => t,
            Message::Close(_) => break Ok(()),
            _ => continue,
        };
        match serde_json::from_str::<NodeMessage>(&text) {
            Ok(NodeMessage::Ping) => {
                if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(HubMessage::Pong) {
                    close_reason = Some(CloseReason::Overflow);
                    break Err("connection queue full".to_string());
                }
            }
            Ok(NodeMessage::Mcp { message }) => {
                if hub.is_live_conn(&device_id, conn_id).await
                    && let Err(mpsc::error::TrySendError::Full(_)) = mcp.incoming.try_send(message)
                {
                    close_reason = Some(CloseReason::Overflow);
                    break Err("MCP incoming queue full".to_string());
                }
            }
            Ok(NodeMessage::ModelRequest { call_id, thread_id, provider_id, request }) => {
                if hub.is_live_conn(&device_id, conn_id).await {
                    hub.relay_model_request(&device_id, conn_id, call_id, thread_id, provider_id, request).await;
                }
            }
            Ok(NodeMessage::ModelDelta { call_id, delta }) => {
                hub.model_delta(&device_id, conn_id, &call_id, delta).await;
            }
            Ok(NodeMessage::ModelResponse { call_id, response, error }) => {
                hub.model_response(&device_id, conn_id, &call_id, response, error).await;
            }
            Ok(NodeMessage::ModelCancel { call_id }) => {
                hub.relay_model_cancel(&device_id, conn_id, &call_id).await;
            }
            Ok(
                msg @ (NodeMessage::ThreadEvent { .. }
                | NodeMessage::ThreadFinished { .. }
                | NodeMessage::ApprovalRequest { .. }
                | NodeMessage::AskOrchestrator { .. }
                | NodeMessage::ThreadHarnessSession { .. }),
            ) => {
                handle_thread_frame(&hub, &device_id, conn_id, msg).await;
            }
            Ok(NodeMessage::WorkspaceFileResult { thread_id, path, ok, error }) => {
                if hub.is_live_conn(&device_id, conn_id).await {
                    hub.workspace_file_result(&device_id, conn_id, &thread_id, path, ok, error).await;
                }
            }
            Ok(NodeMessage::HubMoveStatus { move_id, stage, progress_pct, error, target_url }) => {
                if hub.is_live_conn(&device_id, conn_id).await {
                    hub.handle_move_status(&device_id, &move_id, &stage, progress_pct, error, target_url).await;
                }
            }
            Ok(NodeMessage::HarnessReport { harnesses }) => {
                if hub.is_live_conn(&device_id, conn_id).await
                    && let Err(e) = crate::harness::apply_report(&hub.db, &device_id, &harnesses)
                {
                    tracing::warn!(device = %device_id, "applying harness report failed: {e:#}");
                }
            }
            Ok(NodeMessage::HarnessFinished { conversation_id, text, session_id, usage }) => {
                hub.harness_finished(&device_id, conn_id, &conversation_id, text, session_id, usage).await;
            }
            Ok(NodeMessage::HarnessFailed { conversation_id, error }) => {
                hub.harness_failed(&device_id, conn_id, &conversation_id, error).await;
            }
            Ok(NodeMessage::ContextUpdate { context }) => {
                if hub.is_live_conn(&device_id, conn_id).await {
                    hub.device_contexts.write().await.insert(device_id.clone(), context);
                }
            }
            Ok(NodeMessage::Hello { .. }) => {
                if let Err(mpsc::error::TrySendError::Full(_)) =
                    tx.try_send(HubMessage::Error { message: "already said hello".into() })
                {
                    close_reason = Some(CloseReason::Overflow);
                    break Err("connection queue full".to_string());
                }
            }
            Err(e) => {
                if let Err(mpsc::error::TrySendError::Full(_)) =
                    tx.try_send(HubMessage::Error { message: format!("bad frame: {e}") })
                {
                    close_reason = Some(CloseReason::Overflow);
                    break Err("connection queue full".to_string());
                }
            }
        }
    };

    hub.model_connection_gone(&device_id, conn_id).await;
    hub.harness_connection_gone(&device_id, conn_id).await;

    let call_device_gone = {
        let mut live = hub.live.lock().await;
        if live.get(&device_id).is_some_and(|l| l.conn_id == conn_id) {
            live.remove(&device_id);
            true
        } else {
            matches!(close_reason, Some(CloseReason::Overflow)) && !live.contains_key(&device_id)
        }
    };
    if call_device_gone {
        hub.device_contexts.write().await.remove(&device_id);
    }
    hub.handover_acks.lock().await.retain(|_, r| !(r.device_id == device_id && r.conn_id == conn_id));
    hub.db.touch(&device_id);
    if hub.db.pending_hub_syncs().iter().any(|s| s.old_hub_device_id == device_id) {
        tracing::info!(device = %device_id, "reconciling deferred hub sync for reconnected old hub");
        hub.db.delete_pending_hub_syncs_for_device(&device_id);
    }
    drop(mcp);
    let final_error = match close_reason {
        Some(CloseReason::Replaced) => Some(HubMessage::Error { message: "replaced by a newer connection".into() }),
        Some(CloseReason::Overflow) => Some(HubMessage::Error { message: "connection queue full".into() }),
        Some(CloseReason::Revoked) => Some(HubMessage::Error { message: REVOKED_MESSAGE.into() }),
        None => None,
    };
    let _ = writer_close_tx.send(final_error);
    drop(tx);
    if tokio::time::timeout(CLOSE_GRACE + Duration::from_millis(200), &mut writer).await.is_err() {
        writer.abort();
    }
    let _ = closed_tx.send(true);
    if call_device_gone {
        hub.device_gone(&device_id).await;
        hub.broadcast_presence(&device_id).await;
    }
    tracing::info!(device = %device_id, "disconnected");
    result
}

/// Process a device thread frame only when `conn_id` is still the live connection for `device_id`.
async fn handle_thread_frame(hub: &Arc<Hub>, device_id: &str, conn_id: u64, msg: NodeMessage) {
    if !hub.is_live_conn(device_id, conn_id).await {
        return;
    }
    match msg {
        NodeMessage::ThreadEvent { thread_id, event } if hub.owns_thread(device_id, &thread_id) => {
            hub.thread_event(&thread_id, event);
        }
        NodeMessage::ThreadFinished { thread_id, ok, summary } if hub.owns_thread(device_id, &thread_id) => {
            if !ok {
                crate::usage::note_thread_failure(hub, &thread_id, &summary);
            }
            hub.thread_finished(&thread_id, ok, &summary).await;
            crate::usage::after_device_thread(hub, device_id, &thread_id);
        }
        NodeMessage::ApprovalRequest { approval_id, thread_id, tool, input, reason }
            if hub.owns_thread(device_id, &thread_id) =>
        {
            if !hub.request_device_approval(device_id, &thread_id, &approval_id, &tool, input, &reason).await {
                hub.send_to(
                    device_id,
                    HubMessage::ApprovalResult { approval_id, approved: false, timeout_secs: None },
                )
                .await;
            }
        }
        NodeMessage::AskOrchestrator { thread_id, question } if hub.owns_thread(device_id, &thread_id) => {
            hub.thread_ask(&thread_id, &question).await;
        }
        NodeMessage::ThreadHarnessSession { thread_id, session_id } if hub.owns_thread(device_id, &thread_id) => {
            hub.note_thread_harness_session(&thread_id, &session_id);
        }
        _ => {}
    }
}

// ---- long-term memory (personal, so admin only, reads included)

#[derive(Deserialize)]
struct MemoryQuery {
    q: Option<String>,
    limit: Option<usize>,
}

/// `GET /v1/memories?q=&limit=`: search, or the most recently changed without `q`.
async fn list_memories(State(hub): State<Arc<Hub>>, headers: HeaderMap, Query(q): Query<MemoryQuery>) -> Response {
    admin!(hub, headers);
    let limit = q.limit.unwrap_or(50).clamp(1, 1000);
    let list = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => hub.db.search_memories(text, limit),
        None => hub.db.memories(limit),
    };
    Json(list).into_response()
}

async fn add_memory(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(body): Json<core_protocol::MemoryInput>,
) -> Response {
    admin!(hub, headers);
    match hub.db.add_memory(&body.content, &body.tags.unwrap_or_default(), None) {
        Ok(m) => Json(m).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn update_memory(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<core_protocol::MemoryInput>,
) -> Response {
    admin!(hub, headers);
    match hub.db.update_memory(id, &body.content, body.tags.as_deref()) {
        Ok(Some(m)) => Json(m).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, format!("no memory #{id}")),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_memory(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    admin!(hub, headers);
    match hub.db.delete_memory(id) {
        Ok(true) => Json(json!({"deleted": id})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no memory #{id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct CoreBlocksQuery {
    scope: Option<String>,
}

#[derive(Deserialize)]
struct SetCoreBlockBody {
    content: String,
    #[serde(default)]
    expected_version: Option<u64>,
}

async fn list_core_blocks(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(q): Query<CoreBlocksQuery>,
) -> Response {
    admin!(hub, headers);
    Json(hub.db.list_core_blocks(q.scope.as_deref())).into_response()
}

async fn set_core_block(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path((scope, key)): Path<(String, String)>,
    Json(body): Json<SetCoreBlockBody>,
) -> Response {
    admin!(hub, headers);
    match hub.db.set_core_block(&scope, &key, &body.content, body.expected_version) {
        Ok(b) => Json(b).into_response(),
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.starts_with("version conflict") { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
            err(status, msg)
        }
    }
}

async fn delete_core_block(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path((scope, key)): Path<(String, String)>,
) -> Response {
    admin!(hub, headers);
    match hub.db.delete_core_block(&scope, &key) {
        Ok(true) => Json(json!({"deleted": true, "scope": scope, "key": key})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no block '{scope}/{key}'")),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn list_conversation_episodes(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    admin!(hub, headers);
    Json(hub.db.list_episodes(&id, 50)).into_response()
}

async fn list_device_contexts(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    admin!(hub, headers);
    let map = hub.device_contexts.read().await.clone();
    Json(map).into_response()
}

async fn get_device_context(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    admin!(hub, headers);
    match hub.device_contexts.read().await.get(&id).cloned() {
        Some(ctx) => Json(ctx).into_response(),
        None => err(StatusCode::NOT_FOUND, format!("no live context for device {id}")),
    }
}

/// `GET /v1/hub`: public identity (no token needed; nothing private).
/// `key_sha256` is omitted while no hub identity key exists (arrives with LAN TLS).
/// The account as `GET /v1/hub` shows it: an opaque id, the first 16 bytes of
/// SHA-256("grouper-account:" + provider + ":" + sub) in hex. `/v1/hub` needs no sign-in, so it
/// never carries the owner's email; two hubs of one account still get the same id (step-down).
pub(crate) fn account_id(provider: &str, sub: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("grouper-account:{provider}:{sub}").as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

async fn hub_info(State(hub): State<Arc<Hub>>) -> Response {
    let (hub_device_id, epoch) = match hub.db.ensure_hub_device() {
        Ok(state) => state,
        Err(error) => return err(StatusCode::INTERNAL_SERVER_ERROR, error),
    };
    Json(core_protocol::HubInfo {
        hub_id: hub.db.hub_id(),
        hub_version: HUB_VERSION.into(),
        protocol_version: PROTOCOL_VERSION,
        account: hub.db.owner().map(|owner| account_id(&owner.provider, &owner.sub)),
        hub_device_id,
        epoch,
        key_sha256: hub.db.identity_key_sha256(),
    })
    .into_response()
}

