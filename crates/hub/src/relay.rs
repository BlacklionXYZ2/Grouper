//! Relay connector: the hub's side of the Grouper relay (`docs/relay-design.md`).
//!
//! The hub dials **out** to the relay over one WebSocket (`<relay>/relay/v1/hub/connect`, with
//! `Authorization: Bearer <hub secret>` and `Grouper-Hub-Id`). The relay forwards phones' and
//! browsers' HTTP requests and WebSockets down that socket as JSON frames; this module serves them
//! by calling the hub's own loopback listener, exactly as a reverse proxy would. The hub still checks
//! every request itself: the relay is a router, not an authority.
//!
//! - Settings live in `hub_meta`: `relay_url`, `relay_enabled`, `relay_hub_secret` (sealed with the
//!   master key like the tunnel token; no endpoint ever returns it) and `relay_account_email`.
//! - Relayed requests must look **remote** to the hub. The connector replaces `x-forwarded-for` with
//!   the relay's client IP (never loopback; `0.0.0.0` when missing), sets `cf-connecting-ip` to the
//!   same, sets `x-forwarded-proto` and adds `x-grouper-relayed: 1`, so the hub's loopback-only rules
//!   (token sign-in in local mode, the orchestrator MCP endpoint) don't apply and rate limits count
//!   the real client.
//! - The supervisor runs while relaying is enabled, the hub is linked and it has not stepped down. It
//!   reconnects with a 1 s to 60 s backoff. Close code 4001 means another hub replaced this one on
//!   the relay: that is a failure to show, not something to retry in a loop.
//!
//! Admin endpoints (admin token or admin web session; browser cookies need the CSRF header like any
//! other admin write):
//! - `GET /v1/relay` — `{enabled, url, linked, status, last_error, account_email}`.
//! - `PUT /v1/relay` — `{url?, enabled?}`.
//! - `POST /v1/relay/nonce` — asks the relay for a nonce (the app runs Google sign-in with it).
//! - `POST /v1/relay/link` — `{id_token, relay_nonce}`: the owner's Google ID token (its nonce is the hash of `relay_nonce`); claims the hub on the relay.
//! - `DELETE /v1/relay` — forgets the hub on the relay and clears the secret.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::db::Db;
use crate::registry::deny_unless_admin;
use crate::server::{Hub, err};

const META_URL: &str = "relay_url";
/// The address a hub uses until told otherwise (`PUT /v1/relay {url}`).
pub const DEFAULT_RELAY_URL: &str = "https://grouper.clockmillbarn.uk";
const META_ENABLED: &str = "relay_enabled";
const META_SECRET: &str = "relay_hub_secret";
const META_EMAIL: &str = "relay_account_email";

/// Response and WebSocket data frames carry at most this many raw bytes.
const CHUNK_BYTES: usize = 48 * 1024;
/// Request bodies reach 16 MiB and are sent whole (base64 in one frame).
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_REQUESTS: usize = 128;
const MAX_WEBSOCKETS: usize = 64;
const RELAY_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ERROR_CHARS: usize = 300;

/// Lifecycle of the connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStatus {
    /// Not running: relaying is off, the hub isn't linked, or it has stepped down.
    Off,
    Connecting,
    Connected,
    /// Not connected; `last_error` says why. The supervisor keeps retrying unless the relay said
    /// this hub was replaced.
    Failed,
}

/// Current snapshot of the connector, safe to read or expose to admin APIs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelaySnapshot {
    pub status: RelayStatus,
    pub last_error: Option<String>,
}

/// Tuning knobs for the connector (tests shorten these).
#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// How often the hub pings the relay (the relay closes sockets silent for 90 s).
    pub ping_interval: Duration,
    /// Drop the socket when the relay has sent nothing at all for this long.
    pub idle_timeout: Duration,
    /// How often an idle or running supervisor re-reads settings it wasn't told about (the CLI
    /// changes them straight in the database).
    pub recheck: Duration,
    /// A connection that lasted this long starts the next backoff from the beginning.
    pub stable_after: Duration,
    pub connect_timeout: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            ping_interval: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(100),
            recheck: Duration::from_secs(30),
            stable_after: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// Per-hub relay connector state held on [`Hub`].
pub struct RelayState {
    config: Mutex<RelayConfig>,
    snapshot: watch::Sender<RelaySnapshot>,
    reconcile: Notify,
    supervisor_running: AtomicBool,
}

impl Default for RelayState {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayState {
    pub fn new() -> Self {
        let (snapshot, _rx) = watch::channel(RelaySnapshot { status: RelayStatus::Off, last_error: None });
        Self {
            config: Mutex::new(RelayConfig::default()),
            snapshot,
            reconcile: Notify::new(),
            supervisor_running: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> RelayConfig {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_config(&self, config: RelayConfig) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = config;
        self.notify_changed();
    }

    pub fn snapshot(&self) -> RelaySnapshot {
        self.snapshot.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<RelaySnapshot> {
        self.snapshot.subscribe()
    }

    /// Wake the supervisor to re-read settings, the secret and step-down state.
    pub fn notify_changed(&self) {
        self.reconcile.notify_one();
    }

    fn set(&self, status: RelayStatus, last_error: Option<String>) {
        let next = RelaySnapshot { status, last_error };
        self.snapshot.send_if_modified(|cur| {
            if *cur == next {
                false
            } else {
                *cur = next;
                true
            }
        });
    }
}

// ------------------------------------------------------------------ settings

/// Normalize a relay address: `http(s)://host[:port][/prefix]` (`ws(s)://` is accepted and means the
/// same), no query, no trailing slash.
pub fn normalize_relay_url(raw: &str) -> Result<String> {
    let parsed = url::Url::parse(raw.trim()).context("the relay address must be a URL like https://relay.example.com")?;
    let scheme = match parsed.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => bail!("the relay address must start with https:// (or http:// for a local relay)"),
    };
    let Some(host) = parsed.host_str() else { bail!("the relay address must include a host") };
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("the relay address must not have a query or fragment");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("the relay address must not contain a user name or password");
    }
    // `host_str` already brackets IPv6 addresses.
    let host = host.to_string();
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{scheme}://{host}{port}{}", parsed.path().trim_end_matches('/')))
}

/// The hub tunnel socket address for a normalized relay URL.
fn hub_connect_url(base: &str) -> String {
    let ws = if let Some(rest) = base.strip_prefix("https://") { format!("wss://{rest}") } else { base.replacen("http://", "ws://", 1) };
    format!("{ws}/relay/v1/hub/connect")
}

impl Db {
    fn relay_meta(&self, key: &str) -> Option<String> {
        self.c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [key], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
    }

    fn set_relay_meta(&self, key: &str, value: &str) -> Result<()> {
        self.c()
            .execute("INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)", params![key, value])
            .with_context(|| format!("saving {key}"))?;
        Ok(())
    }

    fn del_relay_meta(&self, key: &str) -> Result<()> {
        self.c().execute("DELETE FROM hub_meta WHERE key = ?1", [key]).with_context(|| format!("clearing {key}"))?;
        Ok(())
    }

    /// The relay's address (normalized): the one set, else [`DEFAULT_RELAY_URL`]. Always `Some`.
    pub fn relay_url(&self) -> Option<String> {
        Some(self.relay_meta(META_URL).unwrap_or_else(|| DEFAULT_RELAY_URL.to_string()))
    }

    /// Set the relay address, or clear it (`None` or empty) to go back to the default.
    pub fn set_relay_url(&self, url: Option<&str>) -> Result<()> {
        match url.map(str::trim).filter(|s| !s.is_empty()) {
            None => self.del_relay_meta(META_URL),
            Some(raw) => self.set_relay_meta(META_URL, &normalize_relay_url(raw)?),
        }
    }

    /// Whether the hub should keep a relay connection open. Defaults to `false`.
    pub fn relay_enabled(&self) -> bool {
        self.relay_meta(META_ENABLED).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    pub fn set_relay_enabled(&self, enabled: bool) -> Result<()> {
        self.set_relay_meta(META_ENABLED, if enabled { "true" } else { "false" })
    }

    /// Whether a sealed relay hub secret is stored (never reveals it).
    pub fn has_relay_secret(&self) -> bool {
        self.relay_meta(META_SECRET).is_some()
    }

    /// Decrypt the hub secret for the relay connection. Internal only.
    pub(crate) fn relay_secret(&self) -> Result<Option<String>> {
        let Some(sealed) = self.relay_meta(META_SECRET) else { return Ok(None) };
        let plain = self
            .unseal(&sealed)
            .context("cannot decrypt the relay secret; is this the master key that sealed it?")?;
        Ok(Some(plain))
    }

    /// The Google account the relay link belongs to, as the relay reported it.
    pub fn relay_account_email(&self) -> Option<String> {
        self.relay_meta(META_EMAIL)
    }

    /// Seal and store the hub secret and the account email from a successful claim.
    fn set_relay_link(&self, secret: &str, email: &str) -> Result<()> {
        let sealed = self.seal(secret).context("sealing the relay secret")?;
        self.set_relay_meta(META_SECRET, &sealed)?;
        self.set_relay_meta(META_EMAIL, email)
    }

    /// Forget the relay link (secret and account) and turn relaying off.
    fn clear_relay_link(&self) -> Result<()> {
        self.del_relay_meta(META_SECRET)?;
        self.del_relay_meta(META_EMAIL)?;
        self.set_relay_enabled(false)
    }
}

// ------------------------------------------------------------------ talking to the relay over HTTP

fn relay_http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(RELAY_CALL_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// What a relay error response says, short and safe to show.
async fn relay_error(resp: reqwest::Response) -> String {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["error"].as_str().map(String::from))
        .unwrap_or_else(|| text.trim().to_string());
    let detail: String = detail.chars().take(MAX_ERROR_CHARS).collect();
    if detail.is_empty() { format!("the relay answered {status}") } else { format!("the relay answered {status}: {detail}") }
}

/// Tell the relay to forget this hub (best effort), then clear the link and turn relaying off.
/// Returns whether the relay confirmed. Shared by `DELETE /v1/relay` and `grouper-hub relay unlink`.
pub async fn unlink(db: &Db) -> Result<bool> {
    let mut forgot = false;
    if let (Some(url), Ok(Some(secret))) = (db.relay_url(), db.relay_secret()) {
        let result =
            relay_http().delete(format!("{url}/relay/v1/hubs")).header("authorization", format!("Bearer {secret}")).send().await;
        match result {
            Ok(resp) if resp.status().is_success() => forgot = true,
            Ok(resp) => tracing::warn!("relay: unlink: {}", relay_error(resp).await),
            Err(error) => tracing::warn!("relay: unlink: couldn't reach the relay: {error}"),
        }
    }
    db.clear_relay_link()?;
    Ok(forgot)
}

// ------------------------------------------------------------------ header rules

/// Headers neither side forwards (connection-level, or recomputed).
fn is_hop_by_hop(name: &str) -> bool {
    matches!(name, "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "te" | "trailer" | "content-length")
        || name.starts_with("proxy-")
        || name.starts_with("sec-websocket-")
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// The headers to send to the hub's loopback listener for a relayed request: the relay's end-to-end
/// headers (`host`, `origin`, `cookie`, `authorization`, …) minus hop-by-hop ones, with the
/// forwarding headers set so the hub treats the caller as remote.
///
/// The client IP is the **last** `x-forwarded-for` entry (the relay sets or appends its own, so
/// anything a client put earlier in the list is ignored); a missing, unparseable or loopback value
/// becomes `0.0.0.0`. `x-forwarded-proto` keeps the relay's `http`/`https`, else `relay_scheme`.
pub(crate) fn forwarded_headers(headers: &[(String, String)], relay_scheme: &str) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len() + 4);
    let mut client: Option<IpAddr> = None;
    let mut proto: Option<String> = None;
    for (name, value) in headers {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || is_hop_by_hop(&name) {
            continue;
        }
        match name.as_str() {
            "x-forwarded-for" => {
                client = value.rsplit(',').next().and_then(|v| v.trim().parse::<IpAddr>().ok()).filter(|ip| !is_loopback(*ip));
            }
            "x-forwarded-proto" => {
                let v = value.trim().to_ascii_lowercase();
                if v == "http" || v == "https" {
                    proto = Some(v);
                }
            }
            "cf-connecting-ip" | "x-grouper-relayed" => {}
            _ => out.push((name, value.clone())),
        }
    }
    let ip = client.map(|ip| ip.to_string()).unwrap_or_else(|| "0.0.0.0".into());
    out.push(("x-forwarded-for".into(), ip.clone()));
    out.push(("cf-connecting-ip".into(), ip));
    out.push(("x-forwarded-proto".into(), proto.unwrap_or_else(|| relay_scheme.to_string())));
    out.push(("x-grouper-relayed".into(), "1".into()));
    out
}

fn frame(v: Value) -> Message {
    Message::text(v.to_string())
}

fn frame_headers(v: &Value) -> Vec<(String, String)> {
    v["headers"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    Some((pair.first()?.as_str()?.to_string(), pair.get(1)?.as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------ calling the hub's loopback listener

/// The hub's own listener, which relayed traffic is replayed against.
struct Local {
    addr: SocketAddr,
    http: reqwest::Client,
}

impl Local {
    fn new(addr: SocketAddr) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self { addr, http }
    }

    fn checked_path(path: &str) -> Result<&str, String> {
        if path.starts_with('/') && !path.starts_with("//") && !path.chars().any(|c| c.is_control() || c == ' ') {
            Ok(path)
        } else {
            Err(format!("bad request path {path:?}"))
        }
    }

    fn http_url(&self, path: &str) -> Result<String, String> {
        Ok(format!("http://{}{}", self.addr, Self::checked_path(path)?))
    }

    fn ws_url(&self, path: &str) -> Result<String, String> {
        Ok(format!("ws://{}{}", self.addr, Self::checked_path(path)?))
    }
}

fn ws_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_FRAME_BYTES);
    config.max_frame_size = Some(MAX_FRAME_BYTES);
    config
}

enum WsCmd {
    Text(String),
    Binary(Vec<u8>),
    Close(u16, String),
}

struct WsEntry {
    cmds: mpsc::UnboundedSender<WsCmd>,
    abort: AbortHandle,
}

#[derive(Default)]
struct Active {
    reqs: HashMap<u64, AbortHandle>,
    wss: HashMap<u64, WsEntry>,
}

/// Aborts every in-flight request and WebSocket when a relay connection ends.
struct AbortAll(Arc<Mutex<Active>>);

impl Drop for AbortAll {
    fn drop(&mut self) {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for (_, handle) in active.reqs.drain() {
            handle.abort();
        }
        for (_, ws) in active.wss.drain() {
            ws.abort.abort();
        }
    }
}

/// One relay connection's shared handles, cloned into each request task.
#[derive(Clone)]
struct Conn {
    local: Arc<Local>,
    out: mpsc::Sender<Message>,
    active: Arc<Mutex<Active>>,
    scheme: Arc<str>,
}

impl Conn {
    fn active(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a frame without waiting (for errors raised while reading the relay's frames).
    fn send_later(&self, v: Value) {
        let out = self.out.clone();
        tokio::spawn(async move {
            let _ = out.send(frame(v)).await;
        });
    }

    /// Act on one text frame from the relay. Returns a frame to send straight back (`pong`).
    fn handle(&self, text: &str) -> Option<Message> {
        let v: Value = serde_json::from_str(text).ok()?;
        match v["t"].as_str()? {
            "ping" => return Some(frame(json!({"t": "pong"}))),
            "req" => self.open_request(v["id"].as_u64()?, &v),
            "cancel" => {
                if let Some(handle) = self.active().reqs.remove(&v["id"].as_u64()?) {
                    handle.abort();
                }
            }
            "ws_open" => self.open_websocket(v["id"].as_u64()?, &v),
            "ws_msg" => {
                let cmd = if let Some(text) = v["text"].as_str() {
                    WsCmd::Text(text.to_string())
                } else {
                    WsCmd::Binary(B64.decode(v["b64"].as_str()?).ok()?)
                };
                if let Some(ws) = self.active().wss.get(&v["id"].as_u64()?) {
                    let _ = ws.cmds.send(cmd);
                }
            }
            "ws_close" => {
                let code = v["code"].as_u64().and_then(|c| u16::try_from(c).ok()).unwrap_or(1000);
                let reason = v["reason"].as_str().unwrap_or("").to_string();
                if let Some(ws) = self.active().wss.get(&v["id"].as_u64()?) {
                    let _ = ws.cmds.send(WsCmd::Close(code, reason));
                }
            }
            _ => {}
        }
        None
    }

    fn open_request(&self, id: u64, v: &Value) {
        let mut active = self.active();
        if active.reqs.len() >= MAX_REQUESTS {
            self.send_later(json!({"t": "err", "id": id, "message": "the hub is handling too many relayed requests"}));
            return;
        }
        let body = match v["body"].as_str() {
            None => Vec::new(),
            Some(b64) => match B64.decode(b64) {
                Ok(bytes) => bytes,
                Err(_) => {
                    self.send_later(json!({"t": "err", "id": id, "message": "the request body isn't valid base64"}));
                    return;
                }
            },
        };
        let req = Request {
            method: v["method"].as_str().unwrap_or("GET").to_string(),
            path: v["path"].as_str().unwrap_or("/").to_string(),
            headers: frame_headers(v),
            body,
        };
        let conn = self.clone();
        let task = tokio::spawn(async move {
            if let Err(message) = proxy_request(&conn, id, req).await {
                let _ = conn.out.send(frame(json!({"t": "err", "id": id, "message": message}))).await;
            }
            conn.active().reqs.remove(&id);
        });
        active.reqs.insert(id, task.abort_handle());
    }

    fn open_websocket(&self, id: u64, v: &Value) {
        let mut active = self.active();
        if active.wss.len() >= MAX_WEBSOCKETS {
            self.send_later(json!({"t": "ws_fail", "id": id, "status": 503, "message": "too many relayed WebSockets"}));
            return;
        }
        let path = v["path"].as_str().unwrap_or("/").to_string();
        let headers = frame_headers(v);
        let (cmds, rx) = mpsc::unbounded_channel();
        let conn = self.clone();
        let task = tokio::spawn(async move {
            serve_websocket(&conn, id, &path, &headers, rx).await;
            conn.active().wss.remove(&id);
        });
        active.wss.insert(id, WsEntry { cmds, abort: task.abort_handle() });
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn header_map(list: &[(String, String)]) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in list {
        if let (Ok(name), Ok(value)) =
            (reqwest::header::HeaderName::from_bytes(name.as_bytes()), reqwest::header::HeaderValue::from_str(value))
        {
            map.append(name, value);
        }
    }
    map
}

/// Serve one `req` frame: call the loopback listener and stream the answer back as `res`, `data`
/// chunks and `end`. An `Err` becomes an `err` frame.
async fn proxy_request(conn: &Conn, id: u64, req: Request) -> Result<(), String> {
    let closed = |_| "the relay connection closed".to_string();
    let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|_| format!("bad method {:?}", req.method))?;
    let url = conn.local.http_url(&req.path)?;
    let mut builder =
        conn.local.http.request(method, url).headers(header_map(&forwarded_headers(&req.headers, &conn.scheme)));
    if !req.body.is_empty() {
        builder = builder.body(req.body);
    }
    let resp = builder.send().await.map_err(|e| format!("the hub didn't answer: {e}"))?;
    let headers: Vec<Value> = resp
        .headers()
        .iter()
        .filter(|(name, _)| !is_hop_by_hop(name.as_str()))
        .map(|(name, value)| json!([name.as_str(), String::from_utf8_lossy(value.as_bytes())]))
        .collect();
    let head = json!({"t": "res", "id": id, "status": resp.status().as_u16(), "headers": headers});
    conn.out.send(frame(head)).await.map_err(closed)?;
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| format!("the hub's response broke off: {e}"))?;
        for part in chunk.chunks(CHUNK_BYTES) {
            conn.out.send(frame(json!({"t": "data", "id": id, "b64": B64.encode(part)}))).await.map_err(closed)?;
        }
    }
    conn.out.send(frame(json!({"t": "end", "id": id}))).await.map_err(closed)?;
    Ok(())
}

/// Serve one `ws_open`: open a WebSocket to the same path on the loopback listener and pass messages
/// both ways until either side closes.
async fn serve_websocket(
    conn: &Conn,
    id: u64,
    path: &str,
    headers: &[(String, String)],
    mut cmds: mpsc::UnboundedReceiver<WsCmd>,
) {
    let out = &conn.out;
    let fail = |status: u16, message: String| frame(json!({"t": "ws_fail", "id": id, "status": status, "message": message}));
    let request = conn.local.ws_url(path).map_err(|e| e.to_string()).and_then(|url| {
        let mut request = url.into_client_request().map_err(|e| e.to_string())?;
        for (name, value) in forwarded_headers(headers, &conn.scheme) {
            if let (Ok(name), Ok(value)) = (
                tungstenite::http::HeaderName::from_bytes(name.as_bytes()),
                tungstenite::http::HeaderValue::from_str(&value),
            ) {
                // `host` replaces the one for the loopback address, so the hub sees the relay's.
                if name == tungstenite::http::header::HOST {
                    request.headers_mut().insert(name, value);
                } else {
                    request.headers_mut().append(name, value);
                }
            }
        }
        Ok(request)
    });
    let request = match request {
        Ok(r) => r,
        Err(message) => {
            let _ = out.send(fail(400, message)).await;
            return;
        }
    };
    let connect = tokio_tungstenite::connect_async_with_config(request, Some(ws_config()), false);
    let ws = match tokio::time::timeout(Duration::from_secs(15), connect).await {
        Err(_) => {
            let _ = out.send(fail(504, "the hub didn't answer the WebSocket".into())).await;
            return;
        }
        Ok(Err(tungstenite::Error::Http(resp))) => {
            // A non-error answer (the path isn't a WebSocket route) is still a failure to the relay.
            let status = if resp.status().as_u16() >= 400 { resp.status().as_u16() } else { 502 };
            let _ = out.send(fail(status, "the hub refused the WebSocket".into())).await;
            return;
        }
        Ok(Err(e)) => {
            let _ = out.send(fail(502, format!("couldn't open the WebSocket to the hub: {e}"))).await;
            return;
        }
        Ok(Ok((ws, _))) => ws,
    };
    if out.send(frame(json!({"t": "ws_ok", "id": id}))).await.is_err() {
        return;
    }
    let (mut sink, mut stream) = ws.split();
    let close_frame = |code: u16, reason: &str| {
        let code = CloseCode::from(code);
        code.is_allowed().then(|| CloseFrame { code, reason: reason.to_string().into() })
    };
    loop {
        tokio::select! {
            cmd = cmds.recv() => match cmd {
                None => {
                    let _ = sink.send(Message::Close(None)).await;
                    return;
                }
                Some(WsCmd::Text(text)) => {
                    if sink.send(Message::text(text)).await.is_err() {
                        break;
                    }
                }
                Some(WsCmd::Binary(bytes)) => {
                    if sink.send(Message::Binary(bytes.into())).await.is_err() {
                        break;
                    }
                }
                Some(WsCmd::Close(code, reason)) => {
                    let _ = sink.send(Message::Close(close_frame(code, &reason))).await;
                    return;
                }
            },
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    if out.send(frame(json!({"t": "ws_msg", "id": id, "text": text.as_str()}))).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    if out.send(frame(json!({"t": "ws_msg", "id": id, "b64": B64.encode(&bytes)}))).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(close))) => {
                    let (code, reason) = match close {
                        Some(f) if f.code.is_allowed() => (u16::from(f.code), f.reason.to_string()),
                        _ => (1000, String::new()),
                    };
                    let _ = out.send(frame(json!({"t": "ws_close", "id": id, "code": code, "reason": reason}))).await;
                    return;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            },
        }
    }
    let _ = out.send(frame(json!({"t": "ws_close", "id": id, "code": 1011, "reason": "the hub's WebSocket ended"}))).await;
}

// ------------------------------------------------------------------ supervision loop

/// What the settings ask the connector to do right now.
enum Wanted {
    Off,
    Failed(String),
    Run(Plan),
}

/// Everything a connection depends on; a connection ends when this changes.
#[derive(Clone, PartialEq, Eq)]
struct Plan {
    /// Normalized relay base URL (`http(s)://…`).
    url: String,
    secret: String,
    hub_id: String,
}

fn wanted(hub: &Hub) -> Wanted {
    if !hub.db.relay_enabled() || hub.stepdown.is_stepped_down() {
        return Wanted::Off;
    }
    let secret = match hub.db.relay_secret() {
        Ok(Some(secret)) => secret,
        Ok(None) => return Wanted::Off,
        Err(error) => return Wanted::Failed(format!("{error:#}")),
    };
    let Some(url) = hub.db.relay_url() else { return Wanted::Off };
    Wanted::Run(Plan { url, secret, hub_id: hub.db.hub_id() })
}

enum Exit {
    Shutdown,
    /// Settings changed: start over from the current ones.
    Reconcile,
    /// The relay closed the socket with 4001: another hub claimed this account.
    Replaced,
    Dropped { message: String, connected_for: Option<Duration> },
}

fn redact(message: &str, secret: &str) -> String {
    if secret.is_empty() { message.to_string() } else { message.replace(secret, "[redacted]") }
}

/// Wait for a settings change, an optional `delay` or shutdown. Returns `false` when shutting down.
async fn wait(reconcile: &Notify, shutdown: &mut watch::Receiver<bool>, delay: Option<Duration>) -> bool {
    if *shutdown.borrow() {
        return false;
    }
    let sleep = async {
        match delay {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        changed = shutdown.changed() => !(changed.is_err() || *shutdown.borrow()),
        _ = reconcile.notified() => !*shutdown.borrow(),
        _ = sleep => !*shutdown.borrow(),
    }
}

/// Background supervisor started by [`crate::host`] next to the tunnel's. `loopback` is the hub's own
/// listener. Runs until `shutdown` becomes `true`.
pub async fn supervisor_loop(hub: Arc<Hub>, loopback: SocketAddr, mut shutdown: watch::Receiver<bool>) {
    hub.relay.supervisor_running.store(true, Ordering::SeqCst);
    struct RunningGuard(Arc<Hub>);
    impl Drop for RunningGuard {
        fn drop(&mut self) {
            self.0.relay.supervisor_running.store(false, Ordering::SeqCst);
        }
    }
    let _guard = RunningGuard(hub.clone());

    let local = Arc::new(Local::new(loopback));
    let mut backoff = hub.relay.config().backoff_initial;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let cfg = hub.relay.config();
        let plan = match wanted(&hub) {
            Wanted::Off => {
                backoff = cfg.backoff_initial;
                hub.relay.set(RelayStatus::Off, None);
                if !wait(&hub.relay.reconcile, &mut shutdown, Some(cfg.recheck)).await {
                    break;
                }
                continue;
            }
            Wanted::Failed(message) => {
                hub.relay.set(RelayStatus::Failed, Some(message));
                if !wait(&hub.relay.reconcile, &mut shutdown, Some(cfg.recheck)).await {
                    break;
                }
                continue;
            }
            Wanted::Run(plan) => plan,
        };

        hub.relay.set(RelayStatus::Connecting, None);
        match run_connection(&hub, &plan, &local, &cfg, &mut shutdown).await {
            Exit::Shutdown => break,
            Exit::Reconcile => backoff = cfg.backoff_initial,
            Exit::Replaced => {
                tracing::warn!("relay: another hub replaced this one on the relay; not reconnecting");
                hub.relay.set(
                    RelayStatus::Failed,
                    Some(
                        "another hub replaced this one on the relay (it was linked again from elsewhere); \
                         link this hub again to take the account back"
                            .into(),
                    ),
                );
                if !wait(&hub.relay.reconcile, &mut shutdown, None).await {
                    break;
                }
                backoff = cfg.backoff_initial;
            }
            Exit::Dropped { message, connected_for } => {
                if connected_for.is_some_and(|d| d >= cfg.stable_after) {
                    backoff = cfg.backoff_initial;
                }
                let message = redact(&message, &plan.secret);
                tracing::warn!(backoff_ms = backoff.as_millis() as u64, "relay: {message}");
                hub.relay.set(RelayStatus::Failed, Some(message));
                if !wait(&hub.relay.reconcile, &mut shutdown, Some(backoff)).await {
                    break;
                }
                backoff = (backoff * 2).min(cfg.backoff_max);
            }
        }
    }
    hub.relay.set(RelayStatus::Off, None);
}

fn still_wanted(hub: &Hub, plan: &Plan) -> bool {
    matches!(wanted(hub), Wanted::Run(current) if current == *plan)
}

/// One relay connection: connect, say hello, serve frames until it ends.
async fn run_connection(
    hub: &Arc<Hub>,
    plan: &Plan,
    local: &Arc<Local>,
    cfg: &RelayConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> Exit {
    let dropped = |message: String| Exit::Dropped { message, connected_for: None };
    let mut request = match hub_connect_url(&plan.url).into_client_request() {
        Ok(r) => r,
        Err(e) => return dropped(format!("bad relay address: {e}")),
    };
    let (Ok(auth), Ok(hub_id)) = (
        tungstenite::http::HeaderValue::from_str(&format!("Bearer {}", plan.secret)),
        tungstenite::http::HeaderValue::from_str(&plan.hub_id),
    ) else {
        return dropped("the relay secret or hub id isn't a valid header value; link the hub again".into());
    };
    request.headers_mut().insert("authorization", auth);
    request.headers_mut().insert("grouper-hub-id", hub_id);

    let connect = tokio::time::timeout(
        cfg.connect_timeout,
        tokio_tungstenite::connect_async_with_config(request, Some(ws_config()), false),
    );
    tokio::pin!(connect);
    let connected = loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Exit::Shutdown;
                }
            }
            _ = hub.relay.reconcile.notified() => {
                if !still_wanted(hub, plan) {
                    return Exit::Reconcile;
                }
            }
            r = &mut connect => break r,
        }
    };
    let ws = match connected {
        Err(_) => return dropped("timed out connecting to the relay".into()),
        Ok(Err(tungstenite::Error::Http(resp))) if resp.status().as_u16() == 401 => {
            return dropped("the relay refused this hub's secret (401); link the hub again".into());
        }
        Ok(Err(tungstenite::Error::Http(resp))) => {
            return dropped(format!("the relay refused the connection ({})", resp.status()));
        }
        Ok(Err(e)) => return dropped(format!("couldn't reach the relay: {e}")),
        Ok(Ok((ws, _))) => ws,
    };

    let (mut sink, mut stream) = ws.split();
    let hello = frame(json!({"t": "hello", "hub_id": plan.hub_id, "version": env!("CARGO_PKG_VERSION")}));
    if let Err(e) = sink.send(hello).await {
        return dropped(format!("the relay closed the connection: {e}"));
    }
    let connected_at = Instant::now();
    hub.relay.set(RelayStatus::Connected, None);
    tracing::info!("relay: connected");

    let (out, mut out_rx) = mpsc::channel::<Message>(64);
    let active = Arc::new(Mutex::new(Active::default()));
    let _abort_all = AbortAll(active.clone());
    let conn = Conn { local: local.clone(), out, active, scheme: plan.url.split(':').next().unwrap_or("https").into() };

    let mut ping = tokio::time::interval(cfg.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    let mut last_rx = Instant::now();
    let ended = |message: String| Exit::Dropped { message, connected_for: Some(connected_at.elapsed()) };

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = sink.send(Message::Close(None)).await;
                    return Exit::Shutdown;
                }
            }
            _ = hub.relay.reconcile.notified() => {
                if !still_wanted(hub, plan) {
                    let _ = sink.send(Message::Close(None)).await;
                    return Exit::Reconcile;
                }
            }
            _ = ping.tick() => {
                if !still_wanted(hub, plan) {
                    let _ = sink.send(Message::Close(None)).await;
                    return Exit::Reconcile;
                }
                if last_rx.elapsed() > cfg.idle_timeout {
                    return ended("the relay stopped answering".into());
                }
                if let Err(e) = sink.send(frame(json!({"t": "ping"}))).await {
                    return ended(format!("the relay closed the connection: {e}"));
                }
            }
            Some(message) = out_rx.recv() => {
                if let Err(e) = sink.send(message).await {
                    return ended(format!("the relay closed the connection: {e}"));
                }
            }
            incoming = stream.next() => match incoming {
                None => return ended("the relay closed the connection".into()),
                Some(Err(e)) => return ended(format!("the relay connection failed: {e}")),
                Some(Ok(message)) => {
                    last_rx = Instant::now();
                    match message {
                        Message::Text(text) => {
                            if let Some(reply) = conn.handle(text.as_str())
                                && let Err(e) = sink.send(reply).await
                            {
                                return ended(format!("the relay closed the connection: {e}"));
                            }
                        }
                        Message::Close(close) => {
                            if close.as_ref().is_some_and(|f| u16::from(f.code) == 4001) {
                                return Exit::Replaced;
                            }
                            return ended(match close {
                                Some(f) => format!("the relay closed the connection ({}: {})", u16::from(f.code), f.reason),
                                None => "the relay closed the connection".into(),
                            });
                        }
                        _ => {}
                    }
                }
            },
        }
    }
}

// ------------------------------------------------------------------ admin HTTP routes

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/relay", get(get_relay).put(put_relay).delete(delete_relay))
        .route("/v1/relay/nonce", post(post_nonce))
        .route("/v1/relay/link", post(post_link))
        .route("/v1/relay/link/start", post(post_link_start))
}

/// The status document. Never contains the hub secret.
fn status_payload(hub: &Hub) -> Value {
    let enabled = hub.db.relay_enabled();
    let linked = hub.db.has_relay_secret();
    let url = hub.db.relay_url();
    let snap = hub.relay.snapshot();
    let running = enabled && linked && url.is_some() && !hub.stepdown.is_stepped_down();
    let status = match (running, snap.status) {
        (false, _) => RelayStatus::Off,
        // The supervisor hasn't caught up with a settings change yet.
        (true, RelayStatus::Off) => RelayStatus::Connecting,
        (true, status) => status,
    };
    json!({
        "enabled": enabled,
        "url": url,
        "linked": linked,
        "status": status,
        "last_error": if running { snap.last_error } else { None },
        "account_email": hub.db.relay_account_email(),
    })
}

async fn get_relay(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    Json(status_payload(&hub)).into_response()
}

/// `null` is "clear", a string is "set", absent is "leave alone".
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(d)?))
}

#[derive(Deserialize)]
struct UpdateBody {
    #[serde(default, deserialize_with = "double_option")]
    url: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

async fn put_relay(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(body): Json<UpdateBody>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    // Check everything before changing anything.
    let new_url = match &body.url {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) if raw.trim().is_empty() => Some(None),
        Some(Some(raw)) => match normalize_relay_url(raw) {
            Ok(url) => Some(Some(url)),
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        },
    };
    if let Some(new) = &new_url
        && new.as_deref().unwrap_or(DEFAULT_RELAY_URL) != hub.db.relay_url().as_deref().unwrap_or(DEFAULT_RELAY_URL)
        && hub.db.has_relay_secret()
    {
        return err(
            StatusCode::CONFLICT,
            "this hub is linked to the current relay; unlink it (DELETE /v1/relay) before changing the address",
        );
    }
    if let Some(new) = new_url
        && let Err(e) = hub.db.set_relay_url(new.as_deref())
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Some(enabled) = body.enabled
        && let Err(e) = hub.db.set_relay_enabled(enabled)
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    hub.relay.notify_changed();
    Json(status_payload(&hub)).into_response()
}

/// Ask the relay for a fresh nonce.
async fn fetch_nonce(url: &str) -> Result<Value, (StatusCode, String)> {
    let resp = relay_http()
        .post(format!("{url}/relay/v1/nonce"))
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("couldn't get a nonce through the relay: {e}")))?;
    if !resp.status().is_success() {
        return Err((StatusCode::BAD_GATEWAY, relay_error(resp).await));
    }
    match resp.json::<Value>().await {
        Ok(v) if v["nonce"].is_string() => Ok(v),
        _ => Err((StatusCode::BAD_GATEWAY, "the relay's nonce answer wasn't understood".into())),
    }
}

async fn post_nonce(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let Some(url) = hub.db.relay_url() else {
        return err(StatusCode::BAD_REQUEST, "set the relay address first (PUT /v1/relay)");
    };
    match fetch_nonce(&url).await {
        Ok(v) => Json(json!({"nonce": v["nonce"], "expires": v["expires"]})).into_response(),
        Err((status, message)) => err(status, message),
    }
}

#[derive(Deserialize)]
struct LinkBody {
    id_token: String,
    relay_nonce: String,
}

/// Link this hub to the relay account of its owner: the hub checks the token's signature and that it
/// is the owner's, the relay checks its own nonce and claims the hub. Stores the secret and turns relaying on.
pub(crate) async fn link_hub(hub: &Hub, id_token: &str, relay_nonce: &str) -> Result<(), (StatusCode, String)> {
    let Some(url) = hub.db.relay_url() else {
        return Err((StatusCode::BAD_REQUEST, "set the relay address first (PUT /v1/relay)".into()));
    };
    crate::google_auth::verify_owner_token(hub, id_token).await?;
    let bad_gateway = |m: String| (StatusCode::BAD_GATEWAY, m);
    let claim = json!({"hub_id": hub.db.hub_id(), "id_token": id_token, "relay_nonce": relay_nonce});
    let resp = relay_http()
        .post(format!("{url}/relay/v1/hubs/claim"))
        .json(&claim)
        .send()
        .await
        .map_err(|e| bad_gateway(format!("couldn't link this hub through the relay: {e}")))?;
    if !resp.status().is_success() {
        return Err(bad_gateway(relay_error(resp).await));
    }
    let answer = resp.json::<Value>().await.unwrap_or(Value::Null);
    let (Some(secret), email) = (answer["hub_secret"].as_str(), answer["account_email"].as_str().unwrap_or("")) else {
        return Err(bad_gateway("the relay's link answer wasn't understood".into()));
    };
    hub.db
        .set_relay_link(secret, email)
        .and_then(|()| hub.db.set_relay_enabled(true))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    tracing::info!(email, "relay: hub linked");
    hub.relay.notify_changed();
    Ok(())
}

async fn post_link(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(body): Json<LinkBody>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    match link_hub(&hub, &body.id_token, &body.relay_nonce).await {
        Ok(()) => Json(status_payload(&hub)).into_response(),
        Err((status, message)) => err(status, message),
    }
}

/// `POST /v1/relay/link/start` (admin): linking from a browser. Gets a relay nonce, remembers it under a fresh
/// browser `state` with purpose "relay link", and returns the Google sign-in URL whose `nonce` is the
/// relay's domain-separated hash of it. Google returns through the shared return page to
/// `/v1/auth/google/return`, which links the hub and redirects to Settings.
async fn post_link_start(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let Some(url) = hub.db.relay_url() else {
        return err(StatusCode::BAD_REQUEST, "set the relay address first (PUT /v1/relay)");
    };
    let nonce = match fetch_nonce(&url).await {
        Ok(v) => v["nonce"].as_str().unwrap_or_default().to_string(),
        Err((status, message)) => return err(status, message),
    };
    crate::google_auth::start_relay_link(&hub, &headers, &nonce)
}

async fn delete_relay(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let forgot = match unlink(&hub.db).await {
        Ok(forgot) => forgot,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    hub.relay.notify_changed();
    let mut payload = status_payload(&hub);
    payload["relay_forgot_hub"] = json!(forgot);
    Json(payload).into_response()
}

