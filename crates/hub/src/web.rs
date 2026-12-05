//! The web client, served by the hub from files embedded in the binary.
//!
//! `GET /` and `GET /app` serve the page; `GET /app/<file>` its scripts, styles,
//! icon and web app manifest. `GET /sw.js` serves the service worker (approval
//! notifications only: no fetch handler, no cache) from the site root; the app registers it with scope `/app/` (a worker's scope can't reach above its
//! own path, and `/app/` is under `/`, so no `Service-Worker-Allowed` header is needed; the hub never controls `/`). The source is plain HTML, CSS and ES modules in `crates/hub/web/` (no build
//! step, no CDN). Every response carries a strict Content-Security-Policy (no inline
//! script or style, nothing from other origins, no framing), `nosniff` and
//! `Referrer-Policy: no-referrer`. The page signs in through `/v1/session`
//! (see [`crate::session`]).

use std::sync::OnceLock;

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use sha2::{Digest, Sha256};

/// `connect-src 'self'` covers the event socket too: in CSP Level 3 'self' matches
/// ws:/wss: on the page's own host and port (checked in Edge/Chromium).
pub const CSP: &str = "default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self'; \
                       script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";

macro_rules! assets {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!("../web/", $path)) as &[u8])),*]
    };
}

/// Every file of the web client, by its path under `/app/`.
const ASSETS: &[(&str, &[u8])] = assets![
    "index.html",
    "app.css",
    "app.js",
    // Per-area stylesheets, linked after app.css (one owner each; see docs/gui-concept-plan.md).
    "css/chat.css",
    "css/thread.css",
    "css/approval.css",
    "css/models.css",
    "css/brand.css",
    "css/link.css",
    "css/hub.css",
    "css/usage.css",
    "css/statusline.css",
    "css/offline.css",
    "icon.svg",
    "logo.svg",
    "logo-glyph.svg",
    "manifest.webmanifest",
    "privacy.css",
    "privacy.html",
    "sw.js",
    "lib/api.js",
    "lib/dom.js",
    "lib/family.js",
    "lib/format.js",
    "lib/live.js",
    "lib/md.js",
    "lib/offline.js",
    "lib/push.js",
    "lib/store.js",
    "lib/ui.js",
    "views/approvals.js",
    "views/chat.js",
    "views/devices.js",
    "views/inbox.js",
    "views/key-color.js",
    "views/link.js",
    "views/login.js",
    "views/memory.js",
    "views/model-picker.js",
    "views/models.js",
    "views/more.js",
    "views/palette.js",
    "views/statusline.js",
    "views/settings.js",
    "views/skills.js",
    "views/thread.js",
    "views/threads-panel.js",
    "views/usage-breakdown.js",
    "views/usage-common.js",
    "views/usage-limits.js",
    "views/usage.js",
];

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

fn etags() -> &'static [String] {
    static TAGS: OnceLock<Vec<String>> = OnceLock::new();
    TAGS.get_or_init(|| {
        ASSETS.iter().map(|(_, body)| format!("\"{}\"", hex::encode(&Sha256::digest(body)[..12]))).collect()
    })
}

/// The security headers every web client response carries.
pub(crate) fn secure_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
}

fn serve(path: &str, request: &HeaderMap) -> Response {
    let Some(index) = ASSETS.iter().position(|(p, _)| *p == path) else {
        let mut r = (StatusCode::NOT_FOUND, "not found").into_response();
        secure_headers(r.headers_mut());
        return r;
    };
    let etag = &etags()[index];
    let fresh = request
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    let mut response = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, content_type(path))], ASSETS[index].1).into_response()
    };
    let h = response.headers_mut();
    secure_headers(h);
    h.insert(header::ETAG, HeaderValue::from_str(etag).expect("hex etag"));
    // Revalidate every time: the files are small and change with the hub binary.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

async fn index(headers: HeaderMap) -> Response {
    serve("index.html", &headers)
}

async fn asset(Path(path): Path<String>, headers: HeaderMap) -> Response {
    serve(&path, &headers)
}

/// `GET /sw.js`: the service worker, at the root so it may control `/` and `/app`.
async fn service_worker(headers: HeaderMap) -> Response {
    serve("sw.js", &headers)
}

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(index))
        .route("/sw.js", get(service_worker))
        // The public privacy policy (linked from Grouper's Google sign-in consent screen).
        .route("/privacy", get(|headers: HeaderMap| async move { serve("privacy.html", &headers) }))
        .route("/favicon.ico", get(|headers: HeaderMap| async move { serve("icon.svg", &headers) }))
        .route("/app", get(index))
        .route("/app/", get(index))
        .route("/app/{*path}", get(asset))
}

