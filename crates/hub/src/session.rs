//! Browser sessions for the web client.
//!
//! Browsers can't put an `Authorization` header on a WebSocket upgrade, so the web
//! client trades a token for a session cookie once:
//!
//! - `POST /v1/session` with `{"token": "<id>.<secret>"}` checks the token and sets an
//!   `HttpOnly`, `SameSite=Strict` cookie holding a random session id (`Secure` when the
//!   request came over HTTPS, as `X-Forwarded-Proto: https` says behind Cloudflare). The
//!   hub keeps only a SHA-256 of the id, in `sessions`, with the token's device, and the
//!   session expires after 30 days. The token itself is never stored by the browser.
//!   A session opened by `POST /v1/auth/google/return` also stores that Google account's
//!   `sub`; `created` is when the sign-in happened. Token sessions leave `google_sub` empty.
//! - `GET /v1/session` says who the caller is; `DELETE /v1/session` logs out.
//! - [`crate::server::Hub::auth`] accepts the cookie wherever a Bearer token is
//!   accepted. A Bearer header, when present, is used alone, as before. The session
//!   inherits the device's current admin flag, and dies with the device's token.
//! - [`guard`] stops cross-site use of the cookie: a cookie-authenticated POST, PUT,
//!   PATCH or DELETE needs `X-Grouper: 1` (a header other sites can't send without a
//!   CORS preflight the hub never grants) and an `Origin`/`Referer` from this host;
//!   a cookie-authenticated WebSocket upgrade needs an `Origin` that is this host.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Once};

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use core_protocol::SessionInfo;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::db::{Auth, Db, now, random_hex};
use crate::registry::deny_unless_admin;
use crate::server::{Hub, err};

/// The session cookie's name.
pub const COOKIE: &str = "grouper_session";
/// The session cookie used when the browser reached the hub over HTTPS.
pub const SECURE_COOKIE: &str = "__Host-grouper_session";
/// How long a session lasts.
pub const SESSION_TTL_SECS: u64 = 30 * 24 * 3600;
/// The header the web client sends on every state-changing request.
pub const CSRF_HEADER: &str = "x-grouper";
/// `last_used` is written at most this often per session.
const TOUCH_EVERY_SECS: u64 = 60;
static PLAIN_HTTP_WARNING: Once = Once::new();

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id_hash TEXT PRIMARY KEY, device_id TEXT NOT NULL, created INTEGER NOT NULL,
  last_used INTEGER NOT NULL, expires INTEGER NOT NULL, google_sub TEXT);
CREATE INDEX IF NOT EXISTS sessions_device ON sessions (device_id);
";

pub(crate) fn hash(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

/// A session id as the hub makes them: 64 hex characters.
fn well_formed(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A live browser session. `google_sub` is set only when `POST /v1/auth/google/return` opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveSession {
    pub google_sub: Option<String>,
    pub created: u64,
}

impl Db {
    fn insert_session(&self, device_id: &str, google_sub: Option<&str>) -> anyhow::Result<(String, u64)> {
        let id = random_hex(32);
        let created = now();
        let expires = created + SESSION_TTL_SECS;
        let c = self.c();
        c.execute("DELETE FROM sessions WHERE expires <= ?1", [created as i64])?;
        c.execute(
            "INSERT INTO sessions (id_hash, device_id, created, last_used, expires, google_sub)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5)",
            params![hash(&id), device_id, created as i64, expires as i64, google_sub],
        )?;
        Ok((id, expires))
    }

    /// Start a session for `device_id`. Returns the raw id (for the cookie only) and
    /// when it expires. Expired sessions are cleared on the way. This is not a Google sign-in.
    pub fn create_session(&self, device_id: &str) -> anyhow::Result<(String, u64)> {
        self.insert_session(device_id, None)
    }

    /// Start the session `POST /v1/auth/google/return` just verified. `google_sub` is that
    /// account's `sub`. `created` is the sign-in time a hub move checks against.
    pub fn create_google_session(&self, device_id: &str, google_sub: &str) -> anyhow::Result<(String, u64)> {
        self.insert_session(device_id, Some(google_sub))
    }

    /// A live, unexpired session whose device is not revoked.
    pub(crate) fn live_session(&self, id: &str) -> Option<LiveSession> {
        if !well_formed(id) {
            return None;
        }
        let key = hash(id);
        let (google_sub, created, expires): (Option<String>, i64, i64) = self
            .c()
            .query_row(
                "SELECT s.google_sub, s.created, s.expires FROM sessions s
                 JOIN devices d ON d.id = s.device_id WHERE s.id_hash = ?1 AND d.revoked = 0",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        if expires <= now() as i64 {
            return None;
        }
        Some(LiveSession {
            google_sub: google_sub.filter(|s| !s.is_empty()),
            created: created as u64,
        })
    }

    /// Who a session belongs to, if it exists, hasn't expired and its device's token
    /// is still valid. The admin flag is the device's current one.
    pub fn session_auth(&self, id: &str) -> Option<Auth> {
        if !well_formed(id) {
            return None;
        }
        let key = hash(id);
        let c = self.c();
        let (device_id, admin, expires, last_used): (String, i64, i64, i64) = c
            .query_row(
                "SELECT s.device_id, d.admin, s.expires, s.last_used FROM sessions s
                 JOIN devices d ON d.id = s.device_id WHERE s.id_hash = ?1 AND d.revoked = 0",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        let current = now() as i64;
        if expires <= current {
            let _ = c.execute("DELETE FROM sessions WHERE id_hash = ?1", [&key]);
            return None;
        }
        if current - last_used >= TOUCH_EVERY_SECS as i64 {
            let _ = c.execute("UPDATE sessions SET last_used = ?1 WHERE id_hash = ?2", params![current, key]);
        }
        Some(Auth { device_id, admin: admin != 0 })
    }

    /// End a session. Returns whether it existed. Also removes any push subscriptions owned by it.
    pub fn delete_session(&self, id: &str) -> bool {
        if !well_formed(id) {
            return false;
        }
        let key = hash(id);
        let c = self.c();
        let _ = c.execute("DELETE FROM push_subscriptions WHERE session_id = ?1", [&key]);
        c.execute("DELETE FROM sessions WHERE id_hash = ?1", [&key]).unwrap_or(0) > 0
    }

    /// Active, non-expired browser sessions for non-revoked devices, most recently used first.
    pub fn list_sessions(&self, current_hash: Option<&str>) -> Vec<SessionInfo> {
        let current = now() as i64;
        let c = self.c();
        let _ = c.execute("DELETE FROM sessions WHERE expires <= ?1", [current]);
        let mut st = c
            .prepare(
                "SELECT s.id_hash, s.device_id, d.name, d.admin, s.created, s.last_used, s.expires
                 FROM sessions s
                 JOIN devices d ON d.id = s.device_id
                 WHERE d.revoked = 0 AND s.expires > ?1
                 ORDER BY s.last_used DESC, s.created DESC",
            )
            .unwrap();
        st.query_map([current], |r| {
            let id_hash: String = r.get(0)?;
            Ok(SessionInfo {
                current: current_hash.is_some_and(|h| h == id_hash),
                id: id_hash,
                device_id: r.get(1)?,
                device_name: r.get(2)?,
                admin: r.get::<_, i64>(3)? != 0,
                created: r.get::<_, i64>(4)? as u64,
                last_used: r.get::<_, i64>(5)? as u64,
                expires: r.get::<_, i64>(6)? as u64,
            })
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// Revoke a session by its stored hash (`SessionInfo::id`). Returns whether it existed.
    /// Also removes any push subscriptions owned by it.
    pub fn delete_session_by_hash(&self, id_hash: &str) -> bool {
        if !well_formed(id_hash) {
            return false;
        }
        let key = id_hash.to_ascii_lowercase();
        let c = self.c();
        let _ = c.execute("DELETE FROM push_subscriptions WHERE session_id = ?1", [&key]);
        c.execute("DELETE FROM sessions WHERE id_hash = ?1", [&key]).unwrap_or(0) > 0
    }
}

/// Every possible session id in the request's `Cookie` headers. Browsers can send
/// duplicate cookies (for example after a name migration), so callers must try all
/// of them rather than trusting the first one.
pub(crate) fn cookie_sessions(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE || *name == SECURE_COOKIE)
        .map(|(_, value)| value.trim().trim_matches('"'))
        .collect()
}

/// Whether the request reached the hub over HTTPS (directly or via a proxy that says so).
pub(crate) fn is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

fn set_cookie(value: &str, max_age: u64, secure: bool) -> HeaderValue {
    let (name, secure) = if secure { (SECURE_COOKIE, "; Secure") } else { (COOKIE, "") };
    HeaderValue::from_str(&format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"))
        .expect("cookie header is ASCII")
}

fn clear_legacy_cookie() -> HeaderValue {
    HeaderValue::from_static("grouper_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure")
}

/// The `host[:port]` of an `Origin` or `Referer` value.
fn authority(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some(&rest[..end]).filter(|a| !a.is_empty())
}

/// Whether `url` (an `Origin` or `Referer`) names this hub's `Host`. In particular,
/// do not trust `X-Forwarded-Host`: Cloudflare passes client-supplied values through.
pub(crate) fn same_host(headers: &HeaderMap, url: &str) -> bool {
    let Some(origin) = authority(url) else { return false };
    headers.get(header::HOST).and_then(|h| h.to_str().ok()).is_some_and(|host| host.trim().eq_ignore_ascii_case(origin))
}

fn header_has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case(token))
}

/// `None` when the request may go on; otherwise why not.
fn csrf_refusal(method: &Method, path: &str, headers: &HeaderMap) -> Option<&'static str> {
    // Google's sign-in result arrives as a cross-site form POST by design: at the shared return page, which only
    // forwards it, and then at the hub, which accepts it only with a one-time `state` and nonce it issued itself
    // (see `crate::google_auth`). Those two paths, and only those, skip the cookie CSRF rules.
    if crate::google_auth::CROSS_SITE_PATHS.contains(&path) {
        return None;
    }
    let bearer = headers.contains_key(header::AUTHORIZATION);
    let cookie = !cookie_sessions(headers).is_empty();
    let session_route = path == "/v1/session";
    if bearer || !(cookie || session_route) {
        return None;
    }
    if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("cross-site") {
        return Some("cross-site request refused");
    }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let upgrade = header_has_token(headers, header::UPGRADE, "websocket");
    if upgrade {
        return match origin {
            Some(o) if same_host(headers, o) => None,
            _ => Some("WebSocket with a session cookie needs an Origin from this hub"),
        };
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    if headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) != Some("1") {
        return Some("cookie-authenticated changes need the X-Grouper: 1 header");
    }
    match (origin, headers.get(header::REFERER).and_then(|v| v.to_str().ok())) {
        (Some(o), _) if same_host(headers, o) => {}
        (None, Some(r)) if same_host(headers, r) => {}
        (None, None) => return Some("cookie-authenticated changes need an Origin or Referer from this hub"),
        _ => return Some("request came from another site"),
    }
    None
}

/// Middleware: refuse cross-site use of the session cookie (see the module docs).
/// Requests with a Bearer token, or with no cookie, pass through untouched.
pub(crate) async fn guard(req: Request, next: Next) -> Response {
    if let Some(why) = csrf_refusal(req.method(), req.uri().path(), req.headers()) {
        return err(StatusCode::FORBIDDEN, why);
    }
    next.run(req).await
}

/// Add response headers that are part of the HTTP security boundary. This layer is
/// outside [`guard`], so it also decorates authentication, routing and CSRF errors.
pub(crate) async fn response_security(req: Request, next: Next) -> Response {
    let v1 = req.uri().path().starts_with("/v1/");
    let https = is_https(req.headers());
    let mut response = next.run(req).await;
    if v1 {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    }
    if https {
        response
            .headers_mut()
            .insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    response
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

fn who(hub: &Hub, auth: &Auth) -> serde_json::Value {
    let name = hub.db.devices().into_iter().find(|d| d.id == auth.device_id).map(|d| d.name);
    json!({"signed_in": true, "device_id": auth.device_id, "name": name, "admin": auth.admin})
}

/// The CSRF rules of `POST /v1/session`, for other endpoints that sign a browser in.
pub(crate) fn login_csrf_refusal(headers: &HeaderMap) -> Option<&'static str> {
    csrf_refusal(&Method::POST, "/v1/session", headers)
}

fn issue_session(
    hub: &Hub,
    headers: &HeaderMap,
    auth: &Auth,
    google_sub: Option<&str>,
) -> anyhow::Result<(Vec<HeaderValue>, u64)> {
    let (id, expires) = match google_sub {
        Some(sub) => hub.db.create_google_session(&auth.device_id, sub)?,
        None => hub.db.create_session(&auth.device_id)?,
    };
    tracing::info!(device = %auth.device_id, admin = auth.admin, google = google_sub.is_some(), "web session started");
    let secure = is_https(headers);
    if !secure {
        PLAIN_HTTP_WARNING.call_once(|| {
            tracing::warn!("web sessions over plain HTTP can be sniffed; use HTTPS outside a trusted LAN")
        });
    }
    let mut cookies = vec![set_cookie(&id, SESSION_TTL_SECS, secure)];
    if secure {
        // Remove the old LAN-cookie name as the browser migrates to the __Host- cookie.
        cookies.push(clear_legacy_cookie());
    }
    Ok((cookies, expires))
}

/// Start a browser session for `auth`: the `Set-Cookie` values to send and when it expires.
pub(crate) fn start_session(hub: &Hub, headers: &HeaderMap, auth: &Auth) -> anyhow::Result<(Vec<HeaderValue>, u64)> {
    issue_session(hub, headers, auth, None)
}

/// Start the session created by `POST /v1/auth/google/return`, recording `google_sub`.
pub(crate) fn start_google_session(
    hub: &Hub,
    headers: &HeaderMap,
    auth: &Auth,
    google_sub: &str,
) -> anyhow::Result<(Vec<HeaderValue>, u64)> {
    issue_session(hub, headers, auth, Some(google_sub))
}

/// The first live session cookie on this request. A bearer token is not consulted.
pub(crate) fn first_live_cookie_session(hub: &Hub, headers: &HeaderMap) -> Option<LiveSession> {
    cookie_sessions(headers).into_iter().find_map(|id| hub.db.live_session(id))
}

/// Start a session and answer the way `POST /v1/session` does: who signed in, plus the cookie.
pub(crate) fn session_response(hub: &Hub, headers: &HeaderMap, auth: &Auth) -> Response {
    let (cookies, expires) = match start_session(hub, headers, auth) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut body = who(hub, auth);
    body["expires"] = json!(expires);
    let mut response = Json(body).into_response();
    for cookie in cookies {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Whether the request came directly from loopback (not from another machine or a reverse proxy / tunnel).
pub(crate) fn is_loopback_request(headers: &HeaderMap, ext: &Extensions) -> bool {
    let Some(peer) = ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()) else {
        return false;
    };
    if !is_loopback_ip(peer) || headers.contains_key("cf-ray") {
        return false;
    }
    for name in ["cf-connecting-ip", "x-forwarded-for"] {
        for val in headers.get_all(name) {
            let Ok(s) = val.to_str() else { return false };
            if !s.split(',').all(|part| part.trim().parse::<IpAddr>().is_ok_and(is_loopback_ip)) {
                return false;
            }
        }
    }
    true
}

/// `POST /v1/session`: trade a token for a session cookie.
async fn login(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<LoginBody>,
) -> Response {
    if hub.is_local_mode() && !is_loopback_request(&headers, &ext) {
        return err(StatusCode::FORBIDDEN, "token sign-in is only accepted from loopback in local mode");
    }
    let Some(auth) = hub.db.authenticate(&body.token) else {
        return err(StatusCode::UNAUTHORIZED, "that token isn't valid on this hub");
    };
    session_response(&hub, &headers, &auth)
}

/// `GET /v1/session`: who this cookie (or Bearer token) belongs to. Answers 200 with
/// `signed_in: false` rather than 401, so the web app's first look isn't an error.
async fn whoami(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let body = match hub.auth(&headers) {
        Some(auth) => who(&hub, &auth),
        None => json!({"signed_in": false}),
    };
    Json(body).into_response()
}

/// The hash of the session cookie authenticating this request, if any (Bearer requests have none).
pub(crate) fn current_session_hash(hub: &Hub, headers: &HeaderMap) -> Option<String> {
    if headers.contains_key(header::AUTHORIZATION) {
        return None;
    }
    cookie_sessions(headers)
        .into_iter()
        .find(|id| hub.db.session_auth(id).is_some())
        .map(hash)
}

/// `DELETE /v1/session`: forget this browser's session and clear its cookie.
async fn logout(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let mut ended = false;
    for id in cookie_sessions(&headers) {
        let deleted = hub.db.delete_session(id);
        if deleted {
            hub.invalidate_session(&hash(id));
            ended = true;
        }
    }
    if ended {
        hub.sync_push_sub_count();
    }
    let mut response = Json(json!({"signed_out": ended})).into_response();
    let secure = is_https(&headers);
    response.headers_mut().insert(header::SET_COOKIE, set_cookie("", 0, secure));
    if secure {
        response.headers_mut().append(header::SET_COOKIE, clear_legacy_cookie());
    }
    response
}

/// `GET /v1/sessions` (admin): active browser sessions on this hub.
async fn list_sessions(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let current = current_session_hash(&hub, &headers);
    Json(hub.db.list_sessions(current.as_deref())).into_response()
}

/// `DELETE /v1/sessions/{id}` (admin): revoke a browser session and close its live sockets.
async fn revoke_session(State(hub): State<Arc<Hub>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    let target = id.to_ascii_lowercase();
    let is_current = current_session_hash(&hub, &headers).as_deref() == Some(target.as_str());
    if !hub.db.delete_session_by_hash(&target) {
        return err(StatusCode::NOT_FOUND, "no such session");
    }
    hub.sync_push_sub_count();
    hub.invalidate_session(&target);
    let mut response = Json(json!({"revoked": target, "current": is_current})).into_response();
    if is_current {
        let secure = is_https(&headers);
        response.headers_mut().insert(header::SET_COOKIE, set_cookie("", 0, secure));
        if secure {
            response.headers_mut().append(header::SET_COOKIE, clear_legacy_cookie());
        }
    }
    response
}

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/session", post(login).get(whoami).delete(logout))
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/sessions/{id}", delete(revoke_session))
}

