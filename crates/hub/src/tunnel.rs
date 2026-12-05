//! Cloudflare tunnel manager: sealed tunnel token, `cloudflared` discovery and supervision,
//! remote-access settings, and admin HTTP endpoints.
//!
//! - The tunnel token is kept in `hub_meta` (`tunnel_token`) encrypted with the hub's master key
//!   ([`Db::seal`] / [`Db::unseal`]), the same way provider keys and the VAPID key are sealed.
//!   No endpoint ever returns the token.
//! - `cloudflared` is started only when remote access is turned on in settings (`remote_access_enabled`),
//!   a tunnel token is stored, and this hub has not stepped down. Before spawning `cloudflared`, the
//!   supervisor runs a step-down check against the public hub address so two hubs never run the
//!   same tunnel concurrently.
//! - The token is passed exclusively through the `TUNNEL_TOKEN` environment variable, never on the
//!   command line (`cloudflared tunnel run`).
//!
//! Admin endpoints (require an admin token or admin web session):
//! - `GET /v1/tunnel` — status (`not_found` / `stopped` / `starting` / `connected` / `failed`),
//!   `last_error`, `enabled`, `token_set`, `public_address`, `cloudflared_path`, `stepped_down`.
//! - `PUT /v1/tunnel` — update `enabled` and/or `public_address` (`null` or `""` resets to default).
//! - `GET /v1/tunnel/token` — `{"token_set": true|false}`.
//! - `PUT /v1/tunnel/token` — `{"token": "..."}` seals and stores the token (never returns it).
//! - `DELETE /v1/tunnel/token` — clears the token and stops `cloudflared`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Notify, watch};

use crate::db::Db;
use crate::registry::deny_unless_admin;
use crate::server::{Hub, err};

/// Default public hub address shipped in the apps (`docs/local-first-design.md`).
pub const DEFAULT_PUBLIC_ADDRESS: &str = "https://grouper.clockmillbarn.uk";

const META_TUNNEL_TOKEN: &str = "tunnel_token";
const META_REMOTE_ENABLED: &str = "remote_access_enabled";
const META_PUBLIC_ADDRESS: &str = "public_address";

const MAX_TOKEN_LEN: usize = 4096;
const MAX_ERROR_LINE_LEN: usize = 512;

/// Lifecycle status of the supervised `cloudflared` process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelStatus {
    NotFound,
    Stopped,
    Starting,
    Connected,
    Failed,
}

/// Current snapshot of the tunnel supervisor, safe to read or expose to admin APIs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelSnapshot {
    pub status: TunnelStatus,
    pub last_error: Option<String>,
    pub cloudflared_path: Option<String>,
    pub restart_count: u64,
}

impl Default for TunnelSnapshot {
    fn default() -> Self {
        Self {
            status: TunnelStatus::Stopped,
            last_error: None,
            cloudflared_path: None,
            restart_count: 0,
        }
    }
}

/// Tuning knobs for the tunnel supervisor (tests override these for fast backoff and fake binaries).
#[derive(Clone, Debug)]
pub struct TunnelConfig {
    /// Explicit binary path; when `None`, searches `PATH` and standard install directories.
    pub binary_override: Option<PathBuf>,
    /// Initial delay before restarting after an unexpected exit.
    pub backoff_initial: Duration,
    /// Upper bound for exponential restart backoff.
    pub backoff_max: Duration,
    /// If `cloudflared` stays alive this long without logging connection, treat it as connected.
    pub connected_grace: Duration,
    /// How often to re-check for `cloudflared` when it was not found.
    pub not_found_recheck: Duration,
    /// Run a step-down check against the public address before launching `cloudflared`.
    pub check_stepdown_before_start: bool,
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            binary_override: None,
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            connected_grace: Duration::from_secs(5),
            not_found_recheck: Duration::from_secs(30),
            check_stepdown_before_start: true,
        }
    }
}

/// Per-hub tunnel supervision state held on [`Hub`].
pub struct TunnelState {
    config: Mutex<TunnelConfig>,
    snapshot: watch::Sender<TunnelSnapshot>,
    reconcile: Notify,
    token_gen: AtomicU64,
    supervisor_running: AtomicBool,
}

impl Default for TunnelState {
    fn default() -> Self {
        Self::new()
    }
}

impl TunnelState {
    pub fn new() -> Self {
        let (snapshot, _rx) = watch::channel(TunnelSnapshot::default());
        Self {
            config: Mutex::new(TunnelConfig::default()),
            snapshot,
            reconcile: Notify::new(),
            token_gen: AtomicU64::new(0),
            supervisor_running: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> TunnelConfig {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_config(&self, config: TunnelConfig) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = config;
        self.notify_changed();
    }

    pub fn snapshot(&self) -> TunnelSnapshot {
        self.snapshot.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<TunnelSnapshot> {
        self.snapshot.subscribe()
    }

    /// Wake the supervisor to re-read settings, token, and step-down state.
    pub fn notify_changed(&self) {
        self.reconcile.notify_one();
    }

    /// Bump the token generation and wake the supervisor so a running tunnel restarts with the new token.
    pub fn notify_token_changed(&self) {
        self.token_gen.fetch_add(1, Ordering::SeqCst);
        self.reconcile.notify_one();
    }

    fn token_generation(&self) -> u64 {
        self.token_gen.load(Ordering::SeqCst)
    }

    fn set_snapshot(&self, next: TunnelSnapshot) {
        self.snapshot.send_if_modified(|cur| {
            if *cur == next {
                false
            } else {
                *cur = next;
                true
            }
        });
    }

    /// Ask the supervisor to stop `cloudflared` and wait (up to `timeout`) until it reaches `Stopped`.
    pub async fn stop_and_wait(&self, timeout: Duration) {
        self.notify_changed();
        if !self.supervisor_running.load(Ordering::SeqCst) {
            let mut snap = self.snapshot();
            snap.status = TunnelStatus::Stopped;
            snap.last_error = None;
            self.set_snapshot(snap);
            return;
        }
        let mut rx = self.subscribe();
        let _ = tokio::time::timeout(
            timeout,
            rx.wait_for(|s| matches!(s.status, TunnelStatus::Stopped | TunnelStatus::NotFound)),
        )
        .await;
    }
}

// ------------------------------------------------------------------ database settings & sealed token

impl Db {
    /// Seal and save the Cloudflare tunnel token in `hub_meta`.
    pub fn set_tunnel_token(&self, token: &str) -> Result<()> {
        let token = token.trim();
        if token.is_empty() {
            bail!("tunnel token must not be empty");
        }
        if token.len() > MAX_TOKEN_LEN {
            bail!("tunnel token is too long (max {MAX_TOKEN_LEN} bytes)");
        }
        if token.chars().any(char::is_control) {
            bail!("tunnel token must not contain control characters");
        }
        let sealed = self.seal(token).context("sealing tunnel token")?;
        self.c()
            .execute(
                "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
                params![META_TUNNEL_TOKEN, sealed],
            )
            .context("saving sealed tunnel token")?;
        Ok(())
    }

    /// Remove any stored tunnel token.
    pub fn clear_tunnel_token(&self) -> Result<()> {
        self.c()
            .execute("DELETE FROM hub_meta WHERE key = ?1", [META_TUNNEL_TOKEN])
            .context("clearing tunnel token")?;
        Ok(())
    }

    /// Whether a sealed tunnel token is currently stored (never reveals the token).
    pub fn has_tunnel_token(&self) -> bool {
        self.c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [META_TUNNEL_TOKEN], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .is_some_and(|v| !v.is_empty())
    }

    /// Decrypt and return the stored tunnel token for launching `cloudflared`. Internal only.
    pub(crate) fn tunnel_token(&self) -> Result<Option<String>> {
        let sealed: Option<String> = self
            .c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [META_TUNNEL_TOKEN], |r| r.get(0))
            .optional()
            .context("reading sealed tunnel token")?;
        let Some(sealed) = sealed.filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let plain = self
            .unseal(&sealed)
            .context("cannot decrypt the tunnel token; is this the master key that sealed it?")?;
        Ok(Some(plain))
    }

    /// Whether remote access (running `cloudflared`) is enabled in hub settings. Defaults to `false`.
    pub fn remote_access_enabled(&self) -> bool {
        self.c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [META_REMOTE_ENABLED], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    /// Enable or disable remote access (`cloudflared` starts only when enabled).
    pub fn set_remote_access_enabled(&self, enabled: bool) -> Result<()> {
        let value = if enabled { "true" } else { "false" };
        self.c()
            .execute(
                "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
                params![META_REMOTE_ENABLED, value],
            )
            .context("saving remote_access_enabled")?;
        Ok(())
    }

    /// The custom public hub address if configured, or `None` when using the default.
    pub fn configured_public_address(&self) -> Option<String> {
        self.c()
            .query_row("SELECT value FROM hub_meta WHERE key = ?1", [META_PUBLIC_ADDRESS], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Effective public hub address: configured address if set, else [`DEFAULT_PUBLIC_ADDRESS`].
    pub fn public_address(&self) -> String {
        self.configured_public_address().unwrap_or_else(|| DEFAULT_PUBLIC_ADDRESS.to_string())
    }

    /// Set or clear (`None` / empty) the configured public hub address.
    pub fn set_public_address(&self, address: Option<&str>) -> Result<()> {
        let trimmed = address.map(str::trim).filter(|s| !s.is_empty());
        match trimmed {
            None => {
                self.c()
                    .execute("DELETE FROM hub_meta WHERE key = ?1", [META_PUBLIC_ADDRESS])
                    .context("clearing public_address")?;
            }
            Some(raw) => {
                let parsed = url::Url::parse(raw).context("public_address must be a valid http:// or https:// URL")?;
                if parsed.scheme() != "http" && parsed.scheme() != "https" {
                    bail!("public_address must use http:// or https://");
                }
                if parsed.host_str().is_none() {
                    bail!("public_address must include a host");
                }
                let normalized = raw.trim_end_matches('/');
                self.c()
                    .execute(
                        "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
                        params![META_PUBLIC_ADDRESS, normalized],
                    )
                    .context("saving public_address")?;
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ discovering cloudflared

/// Find `cloudflared` in `PATH` or the usual OS install directories.
pub fn find_cloudflared() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    find_cloudflared_in(path_env.as_deref(), &standard_install_paths())
}

/// Standard install locations checked after `PATH`.
pub fn standard_install_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut paths = vec![
            PathBuf::from(r"C:\Program Files (x86)\cloudflared\cloudflared.exe"),
            PathBuf::from(r"C:\Program Files\cloudflared\cloudflared.exe"),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join("cloudflared").join("cloudflared.exe"));
        }
        paths
    }
    #[cfg(not(windows))]
    {
        vec![
            PathBuf::from("/opt/homebrew/bin/cloudflared"),
            PathBuf::from("/usr/local/bin/cloudflared"),
            PathBuf::from("/usr/bin/cloudflared"),
            PathBuf::from("/snap/bin/cloudflared"),
        ]
    }
}

/// Search `path_env` directories first, then `extra_candidates`, returning the first executable file.
pub fn find_cloudflared_in(path_env: Option<&OsStr>, extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["cloudflared.exe", "cloudflared"] } else { &["cloudflared"] };
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for name in names {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    for candidate in extra_candidates {
        if is_executable_file(candidate) {
            return Some(candidate.clone());
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn resolve_binary(cfg: &TunnelConfig) -> Option<PathBuf> {
    if let Some(override_path) = &cfg.binary_override {
        return is_executable_file(override_path).then(|| override_path.clone());
    }
    find_cloudflared()
}

// ------------------------------------------------------------------ supervision loop

/// Background supervisor started by [`crate::host`]. Runs until `shutdown` becomes `true`.
pub async fn supervisor_loop(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    hub.tunnel.supervisor_running.store(true, Ordering::SeqCst);
    struct RunningGuard(Arc<Hub>);
    impl Drop for RunningGuard {
        fn drop(&mut self) {
            self.0.tunnel.supervisor_running.store(false, Ordering::SeqCst);
        }
    }
    let _guard = RunningGuard(hub.clone());

    let mut backoff = hub.tunnel.config().backoff_initial;
    let mut restart_count = 0u64;

    loop {
        if *shutdown.borrow() {
            let cfg = hub.tunnel.config();
            hub.tunnel.set_snapshot(TunnelSnapshot {
                status: TunnelStatus::Stopped,
                last_error: None,
                cloudflared_path: resolve_binary(&cfg).map(|p| p.display().to_string()),
                restart_count,
            });
            break;
        }

        let cfg = hub.tunnel.config();
        let enabled = hub.db.remote_access_enabled();
        let stepped_down = hub.stepdown.is_stepped_down();

        if !enabled || stepped_down {
            backoff = cfg.backoff_initial;
            hub.tunnel.set_snapshot(TunnelSnapshot {
                status: TunnelStatus::Stopped,
                last_error: None,
                cloudflared_path: resolve_binary(&cfg).map(|p| p.display().to_string()),
                restart_count,
            });
            if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, None).await {
                break;
            }
            continue;
        }

        let token = match hub.db.tunnel_token() {
            Ok(Some(token)) => token,
            Ok(None) => {
                backoff = cfg.backoff_initial;
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Stopped,
                    last_error: None,
                    cloudflared_path: resolve_binary(&cfg).map(|p| p.display().to_string()),
                    restart_count,
                });
                if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, None).await {
                    break;
                }
                continue;
            }
            Err(error) => {
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Failed,
                    last_error: Some(format!("could not decrypt tunnel token: {error}")),
                    cloudflared_path: resolve_binary(&cfg).map(|p| p.display().to_string()),
                    restart_count,
                });
                if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, None).await {
                    break;
                }
                continue;
            }
        };

        // Ask-before-start step-down check: never start cloudflared if a newer hub is already serving.
        if cfg.check_stepdown_before_start {
            let outcome = crate::stepdown::check_hub(&hub).await;
            if matches!(outcome, crate::stepdown::CheckOutcome::SteppedDown(_)) || hub.stepdown.is_stepped_down() {
                continue;
            }
            if *shutdown.borrow() {
                continue;
            }
        }

        let Some(binary) = resolve_binary(&cfg) else {
            hub.tunnel.set_snapshot(TunnelSnapshot {
                status: TunnelStatus::NotFound,
                last_error: Some("cloudflared binary not found in PATH or standard install folders".into()),
                cloudflared_path: None,
                restart_count,
            });
            if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, Some(cfg.not_found_recheck)).await {
                break;
            }
            continue;
        };

        let binary_str = binary.display().to_string();
        let run_gen = hub.tunnel.token_generation();
        hub.tunnel.set_snapshot(TunnelSnapshot {
            status: TunnelStatus::Starting,
            last_error: None,
            cloudflared_path: Some(binary_str.clone()),
            restart_count,
        });

        let mut cmd = build_cloudflared_command(&binary, &token);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                restart_count += 1;
                let msg = redact_token(&format!("failed to spawn cloudflared: {error}"), &token);
                tracing::warn!(path = %binary_str, backoff_ms = backoff.as_millis() as u64, "tunnel: {msg}");
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Failed,
                    last_error: Some(msg),
                    cloudflared_path: Some(binary_str),
                    restart_count,
                });
                if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, Some(backoff)).await {
                    break;
                }
                backoff = (backoff * 2).min(cfg.backoff_max);
                continue;
            }
        };

        tracing::info!(path = %binary_str, "tunnel: started cloudflared");

        let last_line: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let connected_signal = Arc::new(Notify::new());

        let stdout_task = child.stdout.take().map(|out| {
            spawn_log_reader(out, last_line.clone(), connected_signal.clone(), token.clone())
        });
        let stderr_task = child.stderr.take().map(|err_pipe| {
            spawn_log_reader(err_pipe, last_line.clone(), connected_signal.clone(), token.clone())
        });

        let grace_sleep = tokio::time::sleep(cfg.connected_grace);
        tokio::pin!(grace_sleep);
        let mut connected = false;

        enum RunExit {
            Shutdown,
            StopOrRestart,
            Exited(String),
        }

        let run_exit = loop {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        kill_and_wait(&mut child).await;
                        break RunExit::Shutdown;
                    }
                }
                _ = hub.tunnel.reconcile.notified() => {
                    let must_stop = !hub.db.remote_access_enabled()
                        || hub.stepdown.is_stepped_down()
                        || !hub.db.has_tunnel_token()
                        || hub.tunnel.token_generation() != run_gen
                        || resolve_binary(&hub.tunnel.config()).as_ref() != Some(&binary);
                    if must_stop {
                        kill_and_wait(&mut child).await;
                        break RunExit::StopOrRestart;
                    }
                }
                status = child.wait() => {
                    if let Some(t) = stdout_task {
                        let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
                    }
                    if let Some(t) = stderr_task {
                        let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
                    }
                    let tail = last_line.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let detail = match status {
                        Ok(s) => match tail {
                            Some(line) => format!("cloudflared exited ({s}): {line}"),
                            None => format!("cloudflared exited ({s})"),
                        },
                        Err(e) => format!("waiting on cloudflared failed: {e}"),
                    };
                    break RunExit::Exited(redact_token(&detail, &token));
                }
                _ = connected_signal.notified(), if !connected => {
                    connected = true;
                    backoff = cfg.backoff_initial;
                    hub.tunnel.set_snapshot(TunnelSnapshot {
                        status: TunnelStatus::Connected,
                        last_error: None,
                        cloudflared_path: Some(binary_str.clone()),
                        restart_count,
                    });
                }
                _ = &mut grace_sleep, if !connected => {
                    connected = true;
                    backoff = cfg.backoff_initial;
                    hub.tunnel.set_snapshot(TunnelSnapshot {
                        status: TunnelStatus::Connected,
                        last_error: None,
                        cloudflared_path: Some(binary_str.clone()),
                        restart_count,
                    });
                }
            }
        };

        match run_exit {
            RunExit::Shutdown => {
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Stopped,
                    last_error: None,
                    cloudflared_path: Some(binary_str),
                    restart_count,
                });
                break;
            }
            RunExit::StopOrRestart => {
                backoff = cfg.backoff_initial;
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Stopped,
                    last_error: None,
                    cloudflared_path: Some(binary_str),
                    restart_count,
                });
            }
            RunExit::Exited(err_msg) => {
                restart_count += 1;
                tracing::warn!(
                    backoff_ms = backoff.as_millis() as u64,
                    restart_count,
                    "tunnel: {err_msg}"
                );
                hub.tunnel.set_snapshot(TunnelSnapshot {
                    status: TunnelStatus::Failed,
                    last_error: Some(err_msg),
                    cloudflared_path: Some(binary_str),
                    restart_count,
                });
                if !wait_for_change_or_shutdown(&hub.tunnel.reconcile, &mut shutdown, Some(backoff)).await {
                    break;
                }
                backoff = (backoff * 2).min(cfg.backoff_max);
            }
        }
    }
}

/// Build the `cloudflared` command. Token goes exclusively via `TUNNEL_TOKEN`, never in argv.
fn build_cloudflared_command(binary: &Path, token: &str) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(["tunnel", "run"])
        .env("TUNNEL_TOKEN", token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: avoid flashing a console window when embedded in a desktop app.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

async fn kill_and_wait(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

fn spawn_log_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: R,
    last_line: Arc<Mutex<Option<String>>>,
    connected_signal: Arc<Notify>,
    token: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if is_connected_log_line(trimmed) {
                connected_signal.notify_one();
            }
            let safe = truncate_line(&redact_token(trimmed, &token), MAX_ERROR_LINE_LEN);
            *last_line.lock().unwrap_or_else(|e| e.into_inner()) = Some(safe);
        }
    })
}

fn is_connected_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("registered tunnel connection")
}

fn redact_token(msg: &str, token: &str) -> String {
    if token.is_empty() {
        msg.to_string()
    } else {
        msg.replace(token, "[redacted]")
    }
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        line.to_string()
    } else {
        let prefix: String = line.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

/// Wait for `reconcile`, an optional `delay`, or `shutdown`. Returns `false` if shutting down.
async fn wait_for_change_or_shutdown(
    reconcile: &Notify,
    shutdown: &mut watch::Receiver<bool>,
    delay: Option<Duration>,
) -> bool {
    if *shutdown.borrow() {
        return false;
    }
    match delay {
        Some(d) => {
            tokio::select! {
                biased;
                changed = shutdown.changed() => !(changed.is_err() || *shutdown.borrow()),
                _ = reconcile.notified() => !*shutdown.borrow(),
                _ = tokio::time::sleep(d) => !*shutdown.borrow(),
            }
        }
        None => {
            tokio::select! {
                biased;
                changed = shutdown.changed() => !(changed.is_err() || *shutdown.borrow()),
                _ = reconcile.notified() => !*shutdown.borrow(),
            }
        }
    }
}

// ------------------------------------------------------------------ admin HTTP routes

pub(crate) fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/v1/tunnel", get(get_tunnel_status).put(update_tunnel_settings))
        .route("/v1/tunnel/token", get(get_token_status).put(set_token).delete(delete_token))
}

fn status_payload(hub: &Hub) -> serde_json::Value {
    let snap = hub.tunnel.snapshot();
    let cfg = hub.tunnel.config();
    let cloudflared_path = snap.cloudflared_path.or_else(|| resolve_binary(&cfg).map(|p| p.display().to_string()));
    let stepdown = hub.stepdown.info();
    json!({
        "status": snap.status,
        "last_error": snap.last_error,
        "cloudflared_path": cloudflared_path,
        "restart_count": snap.restart_count,
        "enabled": hub.db.remote_access_enabled(),
        "token_set": hub.db.has_tunnel_token(),
        "public_address": hub.db.public_address(),
        "custom_address": hub.db.configured_public_address(),
        "stepped_down": stepdown.is_some(),
        "stepdown": stepdown,
    })
}

async fn get_tunnel_status(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    Json(status_payload(&hub)).into_response()
}

#[derive(Deserialize)]
struct UpdateTunnelBody {
    #[serde(default)]
    enabled: Option<bool>,
    /// Use `null` or `""` to revert to the default public address.
    #[serde(default)]
    public_address: Option<Option<String>>,
}

async fn update_tunnel_settings(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(body): Json<UpdateTunnelBody>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    if let Some(addr_opt) = &body.public_address
        && let Err(e) = hub.db.set_public_address(addr_opt.as_deref())
    {
        return err(StatusCode::BAD_REQUEST, e);
    }
    if let Some(enabled) = body.enabled
        && let Err(e) = hub.db.set_remote_access_enabled(enabled)
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    hub.tunnel.notify_changed();
    Json(status_payload(&hub)).into_response()
}

async fn get_token_status(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    Json(json!({ "token_set": hub.db.has_tunnel_token() })).into_response()
}

#[derive(Deserialize)]
struct SetTokenBody {
    token: String,
}

async fn set_token(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(body): Json<SetTokenBody>,
) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    if let Err(e) = hub.db.set_tunnel_token(&body.token) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    hub.tunnel.notify_token_changed();
    Json(json!({ "token_set": true })).into_response()
}

async fn delete_token(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if let Some(r) = deny_unless_admin(&hub, &headers) {
        return r;
    }
    if let Err(e) = hub.db.clear_tunnel_token() {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    hub.tunnel.notify_token_changed();
    Json(json!({ "token_set": false })).into_response()
}

