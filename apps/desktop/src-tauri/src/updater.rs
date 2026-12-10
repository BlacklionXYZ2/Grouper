//! 1-click GitHub Releases self-updater for Grouper Windows desktop.
//!
//! Queries `BlacklionXYZ2/Grouper`'s latest GitHub Release for `Grouper-windows-x64-setup.exe`,
//! verifies its SHA-256 digest when provided by GitHub, stops the embedded hub & node cleanly,
//! and launches a detached helper that runs the NSIS installer silently (`/S`) and relaunches Grouper.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::menu::MenuItem;
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::DesktopState;

pub const TRAY_ID: &str = "app-update";
const REPOSITORY: &str = "BlacklionXYZ2/Grouper";
const ASSET_NAME: &str = "Grouper-windows-x64-setup.exe";
const CHECK_DELAY: Duration = Duration::from_secs(6);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const TOAST_TITLE: &str = "Grouper";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub download_url: String,
    pub html_url: String,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub available: Option<ReleaseInfo>,
}

struct UpdateItem(MenuItem<tauri::Wry>);

struct UpdaterState {
    available: Mutex<Option<ReleaseInfo>>,
    notified_tag: Mutex<Option<String>>,
}

static BUSY: AtomicBool = AtomicBool::new(false);

pub fn menu_item(app: &AppHandle) -> tauri::Result<MenuItem<tauri::Wry>> {
    let item = MenuItem::with_id(app, TRAY_ID, "Check for updates…", true, None::<&str>)?;
    app.manage(UpdateItem(item.clone()));
    app.manage(UpdaterState {
        available: Mutex::new(None),
        notified_tag: Mutex::new(None),
    });
    Ok(item)
}

pub fn start(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CHECK_DELAY).await;
        loop {
            if let Ok(Some(release)) = check_latest(&app).await {
                notify_once(&app, &release);
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

pub fn handle_event(app: &AppHandle, id: &str) -> bool {
    if id != TRAY_ID {
        return false;
    }
    if BUSY.swap(true, Ordering::SeqCst) {
        return true;
    }
    refresh_item(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let cached = cached_release(&app);
        let result = if let Some(release) = cached {
            install_release(&app, release).await.map(|()| None)
        } else {
            match check_latest(&app).await {
                Ok(Some(release)) => install_release(&app, release).await.map(|()| None),
                Ok(None) => Ok(Some(format!(
                    "Grouper v{} is up to date.",
                    current_version(&app)
                ))),
                Err(err) => Err(err),
            }
        };
        BUSY.store(false, Ordering::SeqCst);
        refresh_item(&app);
        match result {
            Ok(Some(msg)) => toast(&app, &msg),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("update check/install failed: {err:#}");
                toast(&app, &format!("Update failed: {err:#}"));
            }
        }
    });
    true
}

pub fn current_version(app: &AppHandle) -> String {
    app.package_info().version.to_string()
}

pub async fn check_latest(app: &AppHandle) -> Result<Option<ReleaseInfo>> {
    let local = current_version(app);
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent(format!("Grouper-Windows/{local}"))
        .build()?;
    let url = format!("https://api.github.com/repos/{REPOSITORY}/releases/latest");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("contacting GitHub Releases")?;
    if !resp.status().is_success() {
        bail!("GitHub Releases returned HTTP {}", resp.status());
    }
    let dto: GitHubReleaseDto = resp.json().await.context("parsing GitHub release JSON")?;
    let Some(asset) = dto.assets.into_iter().find(|a| a.name == ASSET_NAME) else {
        return Ok(None);
    };
    let remote_ver = normalize_version(&dto.tag_name);
    let sha256 = asset
        .digest
        .as_deref()
        .map(str::trim)
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_string)
        .filter(|s| !s.is_empty());

    let found = if is_newer(&remote_ver, &local) {
        Some(ReleaseInfo {
            version: remote_ver,
            tag_name: dto.tag_name,
            download_url: asset.browser_download_url,
            html_url: dto.html_url,
            sha256,
        })
    } else {
        None
    };

    if let Some(state) = app.try_state::<UpdaterState>() {
        *state.available.lock().unwrap_or_else(|e| e.into_inner()) = found.clone();
    }
    refresh_item(app);
    Ok(found)
}

pub async fn check_status(app: &AppHandle) -> Result<UpdateStatus> {
    let available = check_latest(app).await?;
    Ok(UpdateStatus {
        current_version: current_version(app),
        available,
    })
}

pub async fn install_latest(app: &AppHandle) -> Result<()> {
    if BUSY.swap(true, Ordering::SeqCst) {
        bail!("An update is already in progress.");
    }
    refresh_item(app);
    let outcome = async {
        let release = match cached_release(app) {
            Some(r) => r,
            None => check_latest(app)
                .await?
                .context("Grouper is already up to date.")?,
        };
        install_release(app, release).await
    }
    .await;
    if outcome.is_err() {
        BUSY.store(false, Ordering::SeqCst);
        refresh_item(app);
    }
    outcome
}

async fn install_release(app: &AppHandle, release: ReleaseInfo) -> Result<()> {
    toast(app, &format!("Downloading Grouper {}…", release.tag_name));
    let local = current_version(app);
    let client = reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent(format!("Grouper-Windows/{local}"))
        .build()?;
    let resp = client
        .get(&release.download_url)
        .send()
        .await
        .with_context(|| format!("downloading {}", release.tag_name))?;
    if !resp.status().is_success() {
        bail!("download failed with HTTP {}", resp.status());
    }
    let bytes = resp.bytes().await.context("reading installer download")?;

    if let Some(expected) = release.sha256.as_deref() {
        let actual = hex::encode(Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(expected) {
            bail!("download integrity check failed (SHA-256 mismatch)");
        }
    }

    let stage_dir = std::env::temp_dir().join(format!(
        "grouper-update-{}-{}",
        release.version.replace('.', "_"),
        hub::db::random_hex(4)
    ));
    std::fs::create_dir_all(&stage_dir)
        .with_context(|| format!("creating {}", stage_dir.display()))?;
    let installer_path = stage_dir.join(ASSET_NAME);
    std::fs::write(&installer_path, &bytes)
        .with_context(|| format!("writing {}", installer_path.display()))?;

    let current_exe = std::env::current_exe().context("locating current executable")?;

    // Stop node & embedded hub cleanly before installer replaces binaries.
    if let Some(state) = app.try_state::<DesktopState>() {
        if let Some(node) = state.take_node() {
            node.stop().await;
        }
        if let Some(hub) = state.take_hub() {
            hub.stop().await;
        }
    }

    spawn_windows_installer(&stage_dir, &installer_path, &current_exe)?;
    app.exit(0);
    Ok(())
}

#[cfg(windows)]
fn spawn_windows_installer(
    stage_dir: &Path,
    installer_path: &Path,
    current_exe: &Path,
) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let pid = std::process::id();
    let script_path = stage_dir.join("apply-update.cmd");
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         :wait\r\n\
         tasklist /FI \"PID eq {pid}\" 2>NUL | find /I \"{pid}\" >NUL\r\n\
         if not errorlevel 1 (\r\n\
           timeout /t 1 /nobreak >NUL\r\n\
           goto wait\r\n\
         )\r\n\
         \"{installer}\" /S\r\n\
         timeout /t 1 /nobreak >NUL\r\n\
         start \"\" \"{exe}\"\r\n\
         rmdir /S /Q \"{stage}\" 2>NUL\r\n",
        pid = pid,
        installer = installer_path.display(),
        exe = current_exe.display(),
        stage = stage_dir.display(),
    );
    std::fs::write(&script_path, script)
        .with_context(|| format!("writing {}", script_path.display()))?;

    std::process::Command::new("cmd.exe")
        .args(["/C", &script_path.to_string_lossy()])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("launching update helper")?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_windows_installer(
    _stage_dir: &Path,
    _installer_path: &Path,
    _current_exe: &Path,
) -> Result<()> {
    bail!("Windows installer updates are only supported on Windows")
}

fn cached_release(app: &AppHandle) -> Option<ReleaseInfo> {
    app.try_state::<UpdaterState>()
        .and_then(|s| s.available.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

fn notify_once(app: &AppHandle, release: &ReleaseInfo) {
    let Some(state) = app.try_state::<UpdaterState>() else {
        return;
    };
    let mut notified = state.notified_tag.lock().unwrap_or_else(|e| e.into_inner());
    if notified.as_deref() == Some(release.tag_name.as_str()) {
        return;
    }
    *notified = Some(release.tag_name.clone());
    drop(notified);
    toast(
        app,
        &format!(
            "Grouper {} is available. Open the tray menu and click “Install update {}…” to update automatically.",
            release.tag_name, release.tag_name
        ),
    );
}

fn refresh_item(app: &AppHandle) {
    let Some(item) = app.try_state::<UpdateItem>() else {
        return;
    };
    let busy = BUSY.load(Ordering::Relaxed);
    let label = if busy {
        "Updating…".to_string()
    } else if let Some(rel) = cached_release(app) {
        format!("Install update {}…", rel.tag_name)
    } else {
        "Check for updates…".to_string()
    };
    let _ = item.0.set_text(&label);
    let _ = item.0.set_enabled(!busy);
}

fn toast(app: &AppHandle, body: &str) {
    if let Err(err) = app
        .notification()
        .builder()
        .title(TOAST_TITLE)
        .body(body)
        .show()
    {
        tracing::warn!("could not show update toast: {err}");
    }
}

fn normalize_version(raw: &str) -> String {
    raw.trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim())
        .to_string()
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let base = normalize_version(raw);
    let core = base.split('-').next()?;
    let parts: Vec<u64> = core.split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<_>>()?;
    if parts.is_empty() {
        return None;
    }
    Some((
        parts[0],
        *parts.get(1).unwrap_or(&0),
        *parts.get(2).unwrap_or(&0),
    ))
}

fn is_newer(remote: &str, local: &str) -> bool {
    match (parse_semver(remote), parse_semver(local)) {
        (Some(r), Some(l)) => r > l,
        _ => false,
    }
}

#[derive(Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    html_url: String,
    assets: Vec<GitHubAssetDto>,
}

#[derive(Deserialize)]
struct GitHubAssetDto {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[allow(dead_code)]
fn _keep_pathbuf(_p: PathBuf) {}
