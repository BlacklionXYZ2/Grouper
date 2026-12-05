//! Device link: a headless device (the CLI) signs in through a browser where the owner is
//! already signed in, like `gh auth login` (`docs/accounts-design.md`, "Contract (hub ↔ clients)").
//!
//! - `POST /v1/auth/link/start` `{name, platform, install_id?}` (no auth; a few per IP per minute and
//!   at most [`MAX_PENDING`] waiting at once) → `{code, poll_secret, verify_url, expires_in, interval}`.
//! - `GET /v1/auth/link/{code}` (admin): the request, for the web client's `#/link?code=…` page.
//! - `POST /v1/auth/link/{code}/approve` or `/deny` (admin; a cookie needs the usual CSRF header and
//!   same-site origin). Approving makes a non-admin device, or reuses the live one of the same
//!   `install_id` (fresh token, old one revoked).
//! - `POST /v1/auth/link/poll` `{poll_secret}` → `pending`, `denied`, `expired`, or exactly once
//!   `approved` with the token and device. Polls faster than `interval` get 429.
//!
//! Codes are 8 characters from the setup-code alphabet (no 0/O, 1/I/L), shown `ABCD-EFGH`, single-use
//! and good for 10 minutes. Codes and poll secrets are stored as SHA-256 hashes. The token made on
//! approval is kept sealed with the master key until the poll that delivers it, then deleted.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::{Install, NODE_INSTALL, now, random_hex};
use crate::google_auth::{CODE_ALPHABET, client_ip};
use crate::registry::deny_unless_admin;
use crate::server::{Hub, MAX_DEVICES, check_device_name, check_install_id, check_platform, err, issue_error};

/// How long a link request lasts.
pub const LINK_TTL_SECS: u64 = 600;
/// How often the device polls, in seconds.
pub const POLL_INTERVAL_SECS: u64 = 3;
/// Link requests waiting for an answer at once, from anyone.
pub const MAX_PENDING: i64 = 20;
/// `start` calls per client IP per minute.
const STARTS_PER_MINUTE: u32 = 5;
const MAX_RATE_ENTRIES: usize = 4096;
const CODE_LEN: usize = 8;
/// Polls closer together than this are refused (the interval, less some network jitter).
const MIN_POLL_GAP: Duration = Duration::from_millis(POLL_INTERVAL_SECS * 1000 - 500);

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS link_requests (
  code_hash TEXT PRIMARY KEY, poll_hash TEXT NOT NULL UNIQUE, name TEXT NOT NULL, platform TEXT NOT NULL,
  install_id TEXT, created INTEGER NOT NULL, expires INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
  device_id TEXT, token TEXT);
";

/// Rate limits, kept in memory.
pub(crate) struct LinkState {
    inner: Mutex<Inner>,
}

struct Inner {
    /// Per client IP: start of the current one-minute window and starts in it.
    per_ip: HashMap<IpAddr, (u64, u32)>,
    /// Per poll secret hash: when it last polled.
    polls: HashMap<String, Instant>,
    min_poll_gap: Duration,
}

impl Default for LinkState {
    fn default() -> Self {
        LinkState { inner: Mutex::new(Inner { per_ip: HashMap::new(), polls: HashMap::new(), min_poll_gap: MIN_POLL_GAP }) }
    }
}

impl LinkState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `ip` may start another link now (and count it).
    fn allow_start(&self, ip: IpAddr) -> bool {
        let now = now();
        let mut s = self.lock();
        if s.per_ip.len() >= MAX_RATE_ENTRIES {
            s.per_ip.retain(|_, (start, _)| now < *start + 60);
            if s.per_ip.len() >= MAX_RATE_ENTRIES && !s.per_ip.contains_key(&ip) {
                return false;
            }
        }
        let window = s.per_ip.entry(ip).or_insert((now, 0));
        if now >= window.0 + 60 {
            *window = (now, 0);
        }
        if window.1 >= STARTS_PER_MINUTE {
            return false;
        }
        window.1 += 1;
        true
    }

    /// Whether this poll secret may poll now (and note it).
    fn allow_poll(&self, poll_hash: &str) -> bool {
        let at = Instant::now();
        let mut s = self.lock();
        let gap = s.min_poll_gap;
        if s.polls.len() >= MAX_RATE_ENTRIES {
            let ttl = Duration::from_secs(LINK_TTL_SECS);
            s.polls.retain(|_, last| at.duration_since(*last) < ttl);
        }
        if let Some(last) = s.polls.get(poll_hash)
            && at.duration_since(*last) < gap
        {
            return false;
        }
        s.polls.insert(poll_hash.to_string(), at);
        true
    }

}

fn sha(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// A fresh code, e.g. `K7PM-3XQR`.
fn random_code() -> String {
    let mut chars = Vec::with_capacity(CODE_LEN);
    while chars.len() < CODE_LEN {
        let mut buf = [0u8; 16];
        getrandom::fill(&mut buf).expect("system randomness");
        // 248 = 8 * 31: rejecting the rest keeps every character equally likely.
        chars.extend(buf.iter().filter(|&&b| b < 248).map(|&b| CODE_ALPHABET[b as usize % CODE_ALPHABET.len()] as char));
    }
    chars.truncate(CODE_LEN);
    let s: String = chars.into_iter().collect();
    format!("{}-{}", &s[..4], &s[4..])
}

/// A code as typed (any case, dashes or spaces) in canonical form, if it could be one.
fn normalize_code(code: &str) -> Option<String> {
    let s: String = code.chars().filter(|c| !matches!(c, '-' | ' ')).map(|c| c.to_ascii_uppercase()).collect();
    (s.len() == CODE_LEN && s.bytes().all(|b| CODE_ALPHABET.contains(&b))).then_some(s)
}

fn display_code(normalized: &str) -> String {
    format!("{}-{}", &normalized[..4], &normalized[4..])
}

/// The hub's address for the approval link: `GROUPER_PUBLIC_URL`, else the address the device used.
fn base_url(hub: &Hub, headers: &HeaderMap) -> String {
    if let Some(url) = hub.google.config().public_url {
        return url;
    }
    match headers.get(header::HOST).and_then(|v| v.to_str().ok()).map(str::trim).filter(|h| !h.is_empty()) {
        Some(host) => format!("{}://{host}", if crate::session::is_https(headers) { "https" } else { "http" }),
        None => String::new(),
    }
}

fn internal(e: impl std::fmt::Display) -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, e)
}

/// One link request as the database has it.
struct Request {
    code_hash: String,
    name: String,
    platform: String,
    install_id: Option<String>,
    created: u64,
    expires: u64,
    status: String,
    device_id: Option<String>,
}

fn request_row(r: &rusqlite::Row) -> rusqlite::Result<Request> {
    Ok(Request {
        code_hash: r.get(0)?,
        name: r.get(1)?,
        platform: r.get(2)?,
        install_id: r.get(3)?,
        created: r.get::<_, i64>(4)? as u64,
        expires: r.get::<_, i64>(5)? as u64,
        status: r.get(6)?,
        device_id: r.get(7)?,
    })
}
const REQUEST_COLS: &str = "code_hash, name, platform, install_id, created, expires, status, device_id";

/// The unexpired request for a code typed in a URL.
fn find_by_code(hub: &Hub, code: &str) -> Option<(String, Request)> {
    let code = normalize_code(code)?;
    let req = hub
        .db
        .c()
        .query_row(
            &format!("SELECT {REQUEST_COLS} FROM link_requests WHERE code_hash = ?1 AND expires > ?2"),
            params![sha(&code), now() as i64],
            request_row,
        )
        .optional()
        .ok()
        .flatten()?;
    Some((code, req))
}

fn not_found() -> Response {
    err(StatusCode::NOT_FOUND, "no device is waiting with that code; it may have expired (codes last 10 minutes)")
}

fn already(status: &str) -> Response {
    let what = if status == "denied" { "denied" } else { "approved" };
    err(StatusCode::CONFLICT, format!("this request was already {what}; each code works once"))
}

#[derive(Deserialize)]
struct StartBody {
    name: String,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    install_id: Option<String>,
}

/// `POST /v1/auth/link/start`: a device asks to be linked.
async fn start(State(hub): State<Arc<Hub>>, headers: HeaderMap, ext: Extensions, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<StartBody>(&body) else {
        return err(StatusCode::BAD_REQUEST, r#"body must be {"name": "...", "platform": "windows", "install_id": "..."}"#);
    };
    let (name, platform, install_id) =
        match (check_device_name(&req.name), check_platform(req.platform.as_deref()), check_install_id(req.install_id.as_deref())) {
            (Ok(n), Ok(p), Ok(i)) => (n, p.to_lowercase(), i),
            (Err(why), _, _) | (_, Err(why), _) | (_, _, Err(why)) => return err(StatusCode::BAD_REQUEST, why),
        };
    if !hub.link.allow_start(client_ip(&headers, &ext)) {
        return err(StatusCode::TOO_MANY_REQUESTS, "too many sign-in requests from here; wait a minute");
    }
    let created = now();
    let expires = created + LINK_TTL_SECS;
    let poll_secret = random_hex(32);
    let code = {
        let c = hub.db.c();
        if let Err(e) = c.execute("DELETE FROM link_requests WHERE expires <= ?1", [created as i64]) {
            return internal(e);
        }
        let pending: i64 = match c.query_row(
            "SELECT COUNT(*) FROM link_requests WHERE status IN ('pending', 'approving')",
            [],
            |r| r.get(0),
        ) {
            Ok(n) => n,
            Err(e) => return internal(e),
        };
        if pending >= MAX_PENDING {
            return err(StatusCode::TOO_MANY_REQUESTS, "too many devices are waiting to be linked; try again in a few minutes");
        }
        let mut made = None;
        for _ in 0..5 {
            let code = random_code();
            let inserted = c.execute(
                "INSERT OR IGNORE INTO link_requests (code_hash, poll_hash, name, platform, install_id, created, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    sha(&normalize_code(&code).expect("well formed")),
                    sha(&poll_secret),
                    name,
                    platform,
                    install_id,
                    created as i64,
                    expires as i64
                ],
            );
            match inserted {
                Ok(1) => {
                    made = Some(code);
                    break;
                }
                Ok(_) => continue,
                Err(e) => return internal(e),
            }
        }
        match made {
            Some(code) => code,
            None => return internal("couldn't make a unique code; try again"),
        }
    };
    tracing::info!(name = %name, platform = %platform, "device link requested");
    Json(json!({
        "code": code,
        "poll_secret": poll_secret,
        "verify_url": format!("{}/#/link?code={code}", base_url(&hub, &headers)),
        "expires_in": LINK_TTL_SECS,
        "interval": POLL_INTERVAL_SECS,
    }))
    .into_response()
}

/// `GET /v1/auth/link/{code}` (admin): what is asking to be linked.
async fn show(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(code): Path<String>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let Some((code, req)) = find_by_code(&hub, &code) else { return not_found() };
    let status = match req.status.as_str() {
        "pending" | "approving" => "pending",
        "denied" => "denied",
        _ => "approved",
    };
    let replaces = match (&req.install_id, status) {
        (Some(id), "pending") => hub.db.install_device_name(Install { id, kind: NODE_INSTALL }, false),
        _ => None,
    };
    Json(json!({
        "code": display_code(&code),
        "name": req.name,
        "platform": req.platform,
        "requested_at": req.created,
        "expires": req.expires,
        "status": status,
        "replaces": replaces,
    }))
    .into_response()
}

/// `POST /v1/auth/link/{code}/approve` (admin): make (or reuse) the device; its token waits for the poll.
async fn approve(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(code): Path<String>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let Some((_, req)) = find_by_code(&hub, &code) else { return not_found() };
    // Claim the request first, so two approvals can't both make a device.
    let claimed = hub.db.c().execute(
        "UPDATE link_requests SET status = 'approving' WHERE code_hash = ?1 AND status = 'pending' AND expires > ?2",
        params![req.code_hash, now() as i64],
    );
    match claimed {
        Ok(1) => {}
        Ok(_) => return already(&req.status),
        Err(e) => return internal(e),
    }
    let release = |hub: &Hub| {
        let _ = hub.db.c().execute(
            "UPDATE link_requests SET status = 'pending' WHERE code_hash = ?1 AND status = 'approving'",
            [&req.code_hash],
        );
    };
    let install = req.install_id.as_deref().map(|id| Install { id, kind: NODE_INSTALL });
    let issued = match hub.issue_device(&req.name, &req.platform, false, install, Some(MAX_DEVICES)).await {
        Ok(issued) => issued,
        Err(e) => {
            release(&hub);
            return issue_error(e);
        }
    };
    let sealed = match hub.db.seal(&issued.token) {
        Ok(s) => s,
        Err(e) => {
            release(&hub);
            return internal(e);
        }
    };
    if let Err(e) = hub.db.c().execute(
        "UPDATE link_requests SET status = 'approved', device_id = ?1, token = ?2 WHERE code_hash = ?3",
        params![issued.device.id, sealed, req.code_hash],
    ) {
        return internal(e);
    }
    let d = issued.device;
    tracing::info!(device = %d.id, name = %d.name, reused = issued.reused, "device link approved");
    Json(json!({
        "status": "approved",
        "device": {"id": d.id, "name": d.name, "platform": d.platform, "admin": d.admin},
    }))
    .into_response()
}

/// `POST /v1/auth/link/{code}/deny` (admin).
async fn deny(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(code): Path<String>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let Some((_, req)) = find_by_code(&hub, &code) else { return not_found() };
    match hub.db.c().execute(
        "UPDATE link_requests SET status = 'denied' WHERE code_hash = ?1 AND status = 'pending' AND expires > ?2",
        params![req.code_hash, now() as i64],
    ) {
        Ok(1) => {
            tracing::info!(name = %req.name, "device link denied");
            Json(json!({"status": "denied"})).into_response()
        }
        Ok(_) => already(&req.status),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct PollBody {
    poll_secret: String,
}

/// `POST /v1/auth/link/poll`: the device asks how its request went. The token comes back once.
async fn poll(State(hub): State<Arc<Hub>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<PollBody>(&body) else {
        return err(StatusCode::BAD_REQUEST, r#"body must be {"poll_secret": "..."}"#);
    };
    let secret = req.poll_secret.trim();
    if secret.is_empty() || secret.len() > 128 {
        return err(StatusCode::BAD_REQUEST, "poll_secret is missing or too long");
    }
    let poll_hash = sha(secret);
    if !hub.link.allow_poll(&poll_hash) {
        return err(StatusCode::TOO_MANY_REQUESTS, format!("slow down: poll every {POLL_INTERVAL_SECS} seconds"));
    }
    let expired = || Json(json!({"status": "expired"})).into_response();
    // Read and use up an approved token in one transaction.
    let taken: Result<Option<(Request, Option<String>)>, rusqlite::Error> = (|| {
        let mut c = hub.db.c();
        let tx = c.transaction()?;
        let row = tx
            .query_row(
                &format!("SELECT {REQUEST_COLS}, token FROM link_requests WHERE poll_hash = ?1"),
                [&poll_hash],
                |r| Ok((request_row(r)?, r.get::<_, Option<String>>(8)?)),
            )
            .optional()?;
        let Some((req, token)) = row else { return Ok(None) };
        let live = req.expires > now();
        if req.status == "approved" || !live {
            // Delivered now, or never: the sealed token doesn't stay behind either way.
            let status = if req.status == "approved" && live { "delivered" } else { req.status.as_str() };
            tx.execute("UPDATE link_requests SET status = ?1, token = NULL WHERE poll_hash = ?2", params![status, poll_hash])?;
        }
        tx.commit()?;
        Ok(Some((req, token)))
    })();
    let (req, token) = match taken {
        Ok(Some(found)) => found,
        Ok(None) => return expired(),
        Err(e) => return internal(e),
    };
    if req.expires <= now() {
        return expired();
    }
    match req.status.as_str() {
        "pending" | "approving" => Json(json!({"status": "pending"})).into_response(),
        "denied" => Json(json!({"status": "denied"})).into_response(),
        "approved" => {
            let Some(sealed) = token else { return expired() };
            let token = match hub.db.unseal(&sealed) {
                Ok(t) => t,
                Err(e) => return internal(e),
            };
            let device: Value = hub
                .db
                .devices()
                .into_iter()
                .find(|d| Some(&d.id) == req.device_id.as_ref())
                .map(|d| json!({"id": d.id, "name": d.name, "platform": d.platform, "admin": d.admin}))
                .unwrap_or(Value::Null);
            Json(json!({"status": "approved", "token": token, "device": device})).into_response()
        }
        // Delivered already: this request is finished.
        _ => expired(),
    }
}

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/auth/link/start", post(start))
        .route("/v1/auth/link/poll", post(poll))
        .route("/v1/auth/link/{code}", get(show))
        .route("/v1/auth/link/{code}/approve", post(approve))
        .route("/v1/auth/link/{code}/deny", post(deny))
}

