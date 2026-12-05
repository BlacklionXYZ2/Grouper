//! Step-down detection for local-first hubs.
//!
//! Two hubs for the same account must never run the Cloudflare tunnel at the same time (Cloudflare
//! balances traffic across every active connector). Whenever a hub starts, before it launches
//! `cloudflared`, and periodically while it runs, it fetches `<public_address>/v1/hub`.
//!
//! If the peer answers with:
//! - the **same account** (matching opaque account id from `GET /v1/hub`),
//! - a **different `hub_device_id`**, and
//! - a **strictly higher `epoch`**,
//!
//! then this hub has been replaced. It stops `cloudflared`, records the stepped-down state so other
//! code can read or watch it, and logs the event. It never steps down on a lower or equal epoch, a
//! different account, the same `hub_device_id`, or when the address is unreachable.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use core_protocol::HubInfo;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::server::Hub;

/// How often a running hub polls its public address for a newer hub.
pub const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Timeout for a single `GET /v1/hub` check.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long step-down waits for the tunnel supervisor to stop `cloudflared`.
const STOP_TUNNEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Details recorded when this hub steps down because a newer hub replaced it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepDownInfo {
    pub account: String,
    pub local_hub_device_id: String,
    pub local_epoch: u64,
    pub peer_hub_device_id: String,
    pub peer_epoch: u64,
    pub address: String,
    pub detected_at: u64,
}

/// Result of a single step-down check against the public address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    /// A peer hub with the same account, a different `hub_device_id`, and a higher `epoch` answered.
    SteppedDown(StepDownInfo),
    /// The peer did not supersede this hub (same device, lower/equal epoch, or different account).
    KeepServing,
    /// The public address could not be reached or did not return a valid `/v1/hub` response.
    Unreachable(String),
    /// This hub has no owner yet, so there is no account to compare against.
    NoOwner,
}

/// Shared step-down state held on [`Hub`]; other code can read or subscribe to it.
pub struct StepDownState {
    tx: watch::Sender<Option<StepDownInfo>>,
}

impl Default for StepDownState {
    fn default() -> Self {
        Self::new()
    }
}

impl StepDownState {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(None);
        Self { tx }
    }

    /// Whether this hub has stepped down after seeing a newer hub for the same account.
    pub fn is_stepped_down(&self) -> bool {
        self.tx.borrow().is_some()
    }

    /// Details of the peer hub that caused step-down, if stepped down.
    pub fn info(&self) -> Option<StepDownInfo> {
        self.tx.borrow().clone()
    }

    /// Watch channel notified when this hub transitions into the stepped-down state.
    pub fn subscribe(&self) -> watch::Receiver<Option<StepDownInfo>> {
        self.tx.subscribe()
    }

    /// Record step-down. Returns `true` if this call caused the transition from active to stepped down.
    pub(crate) fn mark_stepped_down(&self, info: StepDownInfo) -> bool {
        let mut transitioned = false;
        self.tx.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(info);
                transitioned = true;
                true
            }
        });
        transitioned
    }
}

/// Pure step-down predicate: returns `true` only when `remote` is the same account,
/// a different `hub_device_id`, and a strictly higher `epoch`.
pub fn should_step_down(
    local_account: Option<&str>,
    local_hub_device_id: &str,
    local_epoch: u64,
    remote: &HubInfo,
) -> bool {
    let Some(local_acct) = local_account.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(remote_acct) = remote.account.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    local_acct.eq_ignore_ascii_case(remote_acct)
        && !remote.hub_device_id.is_empty()
        && remote.hub_device_id != local_hub_device_id
        && remote.epoch > local_epoch
}

/// Build the HTTP client used for `/v1/hub` step-down checks.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(FETCH_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Fetch `<base_url>/v1/hub` and parse it as [`HubInfo`].
pub async fn fetch_hub_info(client: &reqwest::Client, base_url: &str) -> Result<HubInfo> {
    let url = format!("{}/v1/hub", base_url.trim_end_matches('/'));
    let resp = client.get(&url).send().await.with_context(|| format!("fetching {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("{url} answered with HTTP {status}");
    }
    resp.json::<HubInfo>().await.with_context(|| format!("decoding HubInfo from {url}"))
}

/// Run one step-down check against this hub's public address (configured or default).
pub async fn check_hub(hub: &Arc<Hub>) -> CheckOutcome {
    let client = http_client();
    check_hub_with_client(hub, &client).await
}

/// Run one step-down check using an existing [`reqwest::Client`].
pub async fn check_hub_with_client(hub: &Arc<Hub>, client: &reqwest::Client) -> CheckOutcome {
    if let Some(info) = hub.stepdown.info() {
        return CheckOutcome::SteppedDown(info);
    }
    let Some(owner) = hub.db.owner() else {
        return CheckOutcome::NoOwner;
    };
    let (local_hub_device_id, local_epoch) = match hub.db.ensure_hub_device() {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!("stepdown: could not read local hub device state: {error:#}");
            return CheckOutcome::KeepServing;
        }
    };
    let address = hub.db.public_address();
    let remote = match fetch_hub_info(client, &address).await {
        Ok(info) => info,
        Err(error) => {
            tracing::debug!(address = %address, "stepdown: public address unreachable: {error:#}");
            return CheckOutcome::Unreachable(error.to_string());
        }
    };

    let local_account = crate::server::account_id(&owner.provider, &owner.sub);
    if should_step_down(Some(&local_account), &local_hub_device_id, local_epoch, &remote) {
        let info = StepDownInfo {
            account: local_account,
            local_hub_device_id,
            local_epoch,
            peer_hub_device_id: remote.hub_device_id,
            peer_epoch: remote.epoch,
            address,
            detected_at: crate::db::now(),
        };
        if hub.stepdown.mark_stepped_down(info.clone()) {
            tracing::warn!(
                account = %info.account,
                local_hub_device_id = %info.local_hub_device_id,
                local_epoch = info.local_epoch,
                peer_hub_device_id = %info.peer_hub_device_id,
                peer_epoch = info.peer_epoch,
                address = %info.address,
                "hub replaced by a newer hub; stepping down and stopping cloudflared"
            );
        }
        hub.tunnel.stop_and_wait(STOP_TUNNEL_TIMEOUT).await;
        return CheckOutcome::SteppedDown(info);
    }

    CheckOutcome::KeepServing
}

/// Background loop started by [`crate::host`]: checks on startup and every [`DEFAULT_CHECK_INTERVAL`].
pub async fn stepdown_loop(hub: Arc<Hub>, shutdown: watch::Receiver<bool>) {
    run_loop(hub, DEFAULT_CHECK_INTERVAL, shutdown).await;
}

/// Configurable step-down loop (used directly in tests with a short interval).
pub async fn run_loop(hub: Arc<Hub>, interval: Duration, mut shutdown: watch::Receiver<bool>) {
    let client = http_client();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if *shutdown.borrow() {
                    break;
                }
                if let CheckOutcome::SteppedDown(_) = check_hub_with_client(&hub, &client).await {
                    break;
                }
            }
        }
    }
}

