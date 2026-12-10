//! Hub state in SQLite: devices, tool registry, providers, models, conversations,
//! model history, threads, events and usage.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use core_protocol::{
    ConversationInfo, Event, EventBody, ModelEntry, Permission, ProviderConfig, ThreadInfo, ToolDef, ToolInfo,
};
use providers::Message;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::secrets::Secrets;

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system randomness");
    hex::encode(buf)
}

/// Unix seconds as SQLite stores them.
fn ts() -> i64 {
    now() as i64
}

fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub revoked: bool,
    pub last_seen: Option<u64>,
    /// Admin tokens belong to the user's own clients. Only they may change tool
    /// permissions, answer approvals, manage providers and models, chat or steer
    /// threads. Plain device tokens can connect and read.
    pub admin: bool,
    /// Google `sub` of the account this device belongs to, once the hub has an owner.
    pub account_sub: Option<String>,
}

/// The app or CLI install a device belongs to: its random `install_id` and the kind of client
/// that registered it (`ios`, `macos` or `cli` for Google sign-in; `node` for a plain device).
#[derive(Clone, Copy, Debug)]
pub struct Install<'a> {
    pub id: &'a str,
    pub kind: &'a str,
}

/// Kinds of [`Install`]: plain (non-admin) devices from `POST /v1/devices` and the device link flow.
pub const NODE_INSTALL: &str = "node";

/// An `install_id` as clients send it: 16 to 64 characters of `[A-Za-z0-9_-]`.
pub fn valid_install_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Legacy desktop builds suffixed the node row's `install_id` with `"-node"`.
pub(crate) fn legacy_node_install_id(install_id: &str) -> String {
    let base: String = install_id.chars().take(48).collect();
    format!("{base}-node")
}

/// Canonical `install_id` for grouping: strips the legacy `"-node"` suffix from non-admin node
/// rows when the base itself is a valid `install_id`.
pub(crate) fn canonical_install_id<'a>(install_id: &'a str, install_kind: Option<&str>, admin: bool) -> &'a str {
    if !admin
        && (install_kind == Some(NODE_INSTALL) || install_kind.is_none())
        && let Some(base) = install_id.strip_suffix("-node")
        && valid_install_id(base)
    {
        return base;
    }
    install_id
}

/// What older apps put in front of the name of their sign-in device ("Grouper on Alex's Mac").
const APP_NAME_PREFIX: &str = "Grouper on ";

/// A device name as people see it: the machine's own name, without the "Grouper on " that an
/// app's sign-in device used to carry (the same machine's node never had it).
pub(crate) fn machine_name(name: &str) -> &str {
    match name.strip_prefix(APP_NAME_PREFIX).map(str::trim) {
        Some(rest) if !rest.is_empty() => rest,
        _ => name,
    }
}

/// The live device row an install's registration or sign-in should take over, if any.
/// First by `install_id` (the `<id>-node` spelling older Apple builds used counts for a node);
/// failing that, the one live row of the same role (admin or not), platform and machine name
/// that predates install ids, so a machine's existing rows are attached to it, not duplicated.
/// Two or more such rows are ambiguous and match nothing: `grouper-hub device merge` settles them.
fn find_reusable_device(
    tx: &rusqlite::Transaction<'_>,
    install: &Install<'_>,
    admin: bool,
    name: &str,
    platform: &str,
) -> Result<Option<String>> {
    let canonical = canonical_install_id(install.id, Some(install.kind), admin);
    let legacy = legacy_node_install_id(canonical);
    let node = !admin && install.kind == NODE_INSTALL;
    let found: Option<String> = tx
        .query_row(
            "SELECT id FROM devices
             WHERE install_kind = ?1 AND admin = ?2 AND revoked = 0
               AND (install_id = ?3 OR (?5 AND (install_id = ?4 OR install_id = ?6)))
             ORDER BY created DESC LIMIT 1",
            params![install.kind, admin, install.id, canonical, node, legacy],
            |r| r.get(0),
        )
        .optional()?;
    if found.is_some() {
        return Ok(found);
    }
    let mut st = tx.prepare(
        "SELECT id, name FROM devices
         WHERE admin = ?1 AND revoked = 0 AND (install_id IS NULL OR install_id = '') AND lower(platform) = ?2",
    )?;
    let wanted = machine_name(name).to_lowercase();
    let candidates: Vec<String> = st
        .query_map(params![admin, platform], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, existing)| machine_name(existing).to_lowercase() == wanted)
        .map(|(id, _)| id)
        .collect();
    Ok(match candidates.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// A new device would pass the hub's device limit.
#[derive(Debug)]
pub struct DeviceCapReached(pub usize);

impl std::fmt::Display for DeviceCapReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "this hub already has {} devices; revoke one first", self.0)
    }
}

impl std::error::Error for DeviceCapReached {}

/// Machine-readable error code returned when a harness without `can_orchestrate`
/// is assigned to orchestrate a project chat or hold the `orchestrator` role.
pub const HARNESS_CANNOT_ORCHESTRATE_CODE: &str = "harness_cannot_orchestrate";

/// A harness without `can_orchestrate` was chosen as a project-chat orchestrator
/// or given the `orchestrator` default role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessCannotOrchestrate(pub String);

impl std::fmt::Display for HarnessCannotOrchestrate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is a harness and can't orchestrate a project chat; pick it in a standard chat or for threads",
            self.0
        )
    }
}

impl std::error::Error for HarnessCannotOrchestrate {}

/// Whether `model` may orchestrate a project chat or hold the `orchestrator` default role:
/// any API model, or a harness with `can_orchestrate = true`.
pub fn can_orchestrate_project(model: &ModelEntry) -> bool {
    core_registry::registry::can_orchestrate_project(model)
}

/// Refuse a harness without `can_orchestrate` when orchestrating a project chat.
pub fn check_orchestrator_eligible(model: &ModelEntry) -> Result<()> {
    if can_orchestrate_project(model) {
        Ok(())
    } else {
        Err(HarnessCannotOrchestrate(model.id.clone()).into())
    }
}

/// Refuse assigning the `orchestrator` role to a harness without `can_orchestrate`.
/// Harnesses without `can_orchestrate` may still hold `standard` and `thread`.
pub fn check_model_roles(model_id: &str, kind: &str, can_orchestrate: bool, roles: &[String]) -> Result<()> {
    let has_orchestrator = roles.iter().any(|r| r.trim().eq_ignore_ascii_case("orchestrator"));
    if has_orchestrator && kind == "harness" && !can_orchestrate {
        return Err(HarnessCannotOrchestrate(model_id.to_string()).into());
    }
    Ok(())
}

/// What [`Db::issue_device`] did.
#[derive(Debug)]
pub struct IssuedDevice {
    pub device: Device,
    /// Shown once; only its hash is kept.
    pub token: String,
    /// An existing device of the same install got this token (its old one is revoked).
    pub reused: bool,
    /// Hashes of the browser sessions that ended with the old token.
    pub ended_sessions: Vec<String>,
}

/// Who a valid token belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Auth {
    pub device_id: String,
    pub admin: bool,
}

pub struct Db {
    connection: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    read_cursor: AtomicUsize,
    secrets: Secrets,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS devices (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, platform TEXT NOT NULL, secret_hash TEXT NOT NULL,
  created INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, last_seen INTEGER,
  admin INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS tools (
  device_id TEXT NOT NULL, name TEXT NOT NULL, description TEXT NOT NULL, permission TEXT NOT NULL,
  available INTEGER NOT NULL DEFAULT 1, input_schema TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (device_id, name));
CREATE TABLE IF NOT EXISTS providers (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, base_url TEXT, api_key TEXT, options TEXT NOT NULL DEFAULT '{}', color TEXT);
CREATE TABLE IF NOT EXISTS models (
  id TEXT PRIMARY KEY, provider_id TEXT NOT NULL, model TEXT NOT NULL, input_price REAL NOT NULL DEFAULT 0,
  output_price REAL NOT NULL DEFAULT 0, cache_read_price REAL, cache_write_price REAL,
  context_window INTEGER NOT NULL DEFAULT 0,
  use_cases TEXT NOT NULL DEFAULT '', free INTEGER NOT NULL DEFAULT 0, roles TEXT NOT NULL DEFAULT '',
  modalities TEXT NOT NULL DEFAULT '',
  kind TEXT NOT NULL DEFAULT 'api', device_id TEXT, can_orchestrate INTEGER NOT NULL DEFAULT 0,
  source TEXT NOT NULL DEFAULT 'manual', hidden INTEGER NOT NULL DEFAULT 0, hidden_reason TEXT,
  missed_syncs INTEGER NOT NULL DEFAULT 0, last_seen INTEGER, display_name TEXT,
  price_source TEXT NOT NULL DEFAULT 'manual', tools TEXT NOT NULL DEFAULT 'unknown');
CREATE TABLE IF NOT EXISTS conversations (
  id TEXT PRIMARY KEY, mode TEXT NOT NULL, title TEXT NOT NULL, created INTEGER NOT NULL,
  model TEXT, harness_session TEXT);
CREATE TABLE IF NOT EXISTS history (
  conversation_id TEXT NOT NULL, idx INTEGER NOT NULL, message TEXT NOT NULL,
  PRIMARY KEY (conversation_id, idx));
CREATE TABLE IF NOT EXISTS threads (
  id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, title TEXT NOT NULL, device_id TEXT NOT NULL,
  model TEXT NOT NULL, status TEXT NOT NULL, reason TEXT, brief TEXT NOT NULL, summary TEXT,
  created INTEGER NOT NULL, finished INTEGER, harness_session TEXT);
CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id TEXT NOT NULL, thread_id TEXT,
  ts INTEGER NOT NULL, body TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS events_conv ON events (conversation_id, seq);
CREATE TABLE IF NOT EXISTS usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id TEXT, thread_id TEXT, provider_id TEXT NOT NULL,
  model TEXT NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL, cost REAL NOT NULL, ts INTEGER NOT NULL,
  billing TEXT NOT NULL DEFAULT 'api');
CREATE TABLE IF NOT EXISTS usage_snapshots (
  id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, provider TEXT NOT NULL, kind TEXT NOT NULL,
  window TEXT NOT NULL, used_pct REAL, used_amount REAL, limit_amount REAL, currency TEXT, resets_at INTEGER,
  source TEXT NOT NULL, device_id TEXT, fetched_at INTEGER NOT NULL, label TEXT, account_key TEXT);
CREATE INDEX IF NOT EXISTS usage_snapshots_latest ON usage_snapshots
  (provider, account, kind, window, fetched_at DESC);
";

fn thread_row(r: &rusqlite::Row) -> rusqlite::Result<ThreadInfo> {
    Ok(ThreadInfo {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        title: r.get(2)?,
        device_id: r.get(3)?,
        model: r.get(4)?,
        status: r.get(5)?,
        reason: r.get(6)?,
        summary: r.get(7)?,
        created: r.get::<_, i64>(8)? as u64,
        finished: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        rating: r.get(10)?,
    })
}
const THREAD_SELECT: &str = "SELECT t.id, t.conversation_id, t.title, t.device_id, t.model, t.status, t.reason, t.summary, t.created, t.finished, o.user_rating \
                             FROM threads t LEFT JOIN thread_outcomes o ON o.thread_id = t.id";

fn csv_list(value: String) -> Vec<String> {
    value.split(',').filter(|s| !s.is_empty()).map(String::from).collect()
}

fn device_ref_map(conn: &Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(mut st) = conn.prepare("SELECT id, name FROM devices WHERE revoked = 0") else {
        return map;
    };
    let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return map;
    };
    for (id, name) in rows.filter_map(Result::ok) {
        map.insert(id.clone(), id.clone());
        map.entry(name.to_ascii_lowercase()).or_insert(id);
    }
    map
}

fn resolve_device_ref(device_map: &HashMap<String, String>, host: &str) -> String {
    let host = host.trim();
    device_map
        .get(host)
        .or_else(|| device_map.get(&host.to_ascii_lowercase()))
        .cloned()
        .unwrap_or_else(|| host.to_string())
}

fn model_row(r: &rusqlite::Row, device_map: &HashMap<String, String>) -> rusqlite::Result<ModelEntry> {
    let roles: String = r.get(10)?;
    let modalities: String = r.get(12)?;
    let stored_kind: String = r.get(13)?;
    let stored_device_id: Option<String> = r.get::<_, Option<String>>(14)?.filter(|s| !s.is_empty());
    let source: String = r.get(15)?;
    let hidden: bool = r.get::<_, i64>(16)? != 0;
    let hidden_reason: Option<String> = if hidden {
        r.get::<_, Option<String>>(17)?.filter(|s| !s.is_empty())
    } else {
        None
    };
    let last_seen: Option<u64> = r.get::<_, Option<i64>>(18)?.map(|v| v as u64);
    let display_name: Option<String> = r.get::<_, Option<String>>(19)?.filter(|s| !s.is_empty());
    let price_source: String = r.get(20)?;
    let tools: String = r.get(21)?;
    let provider_kind: Option<String> = r.get(22)?;
    let provider_options: Option<String> = r.get(23)?;
    let can_orchestrate: bool = r.get::<_, i64>(24)? != 0;
    let is_harness_provider = provider_kind.as_deref() == Some("harness");
    let kind = if is_harness_provider {
        "harness".to_string()
    } else if stored_kind.is_empty() {
        "api".to_string()
    } else {
        stored_kind
    };
    let device_id = stored_device_id.or_else(|| {
        if !is_harness_provider {
            return None;
        }
        let opts: Value = provider_options.as_deref().and_then(|s| serde_json::from_str(s).ok())?;
        let via = opts.get("via_device").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
        Some(resolve_device_ref(device_map, via))
    });
    Ok(ModelEntry {
        id: r.get(0)?,
        provider_id: r.get(1)?,
        model: r.get(2)?,
        input_price: r.get(3)?,
        output_price: r.get(4)?,
        cache_read_price: r.get(5)?,
        cache_write_price: r.get(6)?,
        context_window: r.get::<_, i64>(7)? as u64,
        use_cases: r.get(8)?,
        free: r.get::<_, i64>(9)? != 0,
        roles: csv_list(roles),
        local: r.get::<_, i64>(11)? != 0,
        modalities: csv_list(modalities),
        kind,
        device_id,
        can_orchestrate,
        source: if source.is_empty() { "manual".into() } else { source },
        hidden,
        hidden_reason,
        last_seen,
        display_name,
        price_source: if price_source.is_empty() { "manual".into() } else { price_source },
        tools: if tools.is_empty() { "unknown".into() } else { tools },
    })
}
const MODEL_SELECT: &str = "SELECT m.id, m.provider_id, m.model, m.input_price, m.output_price, m.cache_read_price, \
                            m.cache_write_price, m.context_window, m.use_cases, m.free, m.roles, m.local, m.modalities, \
                            m.kind, m.device_id, m.source, m.hidden, m.hidden_reason, m.last_seen, m.display_name, \
                            m.price_source, m.tools, p.kind, p.options, m.can_orchestrate \
                            FROM models m LEFT JOIN providers p ON p.id = m.provider_id";

fn conversation_row(r: &rusqlite::Row) -> rusqlite::Result<ConversationInfo> {
    Ok(ConversationInfo {
        id: r.get(0)?,
        mode: r.get(1)?,
        title: r.get(2)?,
        created: r.get::<_, i64>(3)? as u64,
        model: r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
        effort: r.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
        ultracode: r.get::<_, i64>(6)? != 0,
    })
}
const CONVERSATION_COLS: &str = "id, mode, title, created, model, effort, ultracode";

fn migrate_provider_secrets(conn: &mut Connection, secrets: &Secrets) -> Result<()> {
    let tx = conn.transaction()?;
    let rows = {
        let mut statement = tx.prepare("SELECT id, api_key FROM providers WHERE api_key IS NOT NULL")?;
        statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, api_key) in rows {
        if Secrets::is_sealed(&api_key) {
            secrets.open(&api_key).with_context(|| format!("decrypting provider secret for {id}"))?;
        } else {
            let sealed = secrets.seal(&api_key).with_context(|| format!("encrypting provider secret for {id}"))?;
            tx.execute("UPDATE providers SET api_key = ?1 WHERE id = ?2", params![sealed, id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Whether anything is sealed with the master key (provider keys, the Web Push VAPID key), in
/// which case a missing master key must not be replaced by a fresh one.
fn has_sealed_provider_keys(conn: &Connection) -> Result<bool> {
    Ok(conn
        .prepare(
            "SELECT 1 FROM providers WHERE api_key LIKE 'enc:v1:%' UNION ALL SELECT 1 FROM hub_meta WHERE value LIKE 'enc:v1:%' LIMIT 1",
        )?
        .exists([])?)
}

fn open_read_pool(data_dir: &Path, size: usize) -> Vec<Mutex<Connection>> {
    let path = data_dir.join("grouper.db");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut pool = Vec::with_capacity(size);
    for _ in 0..size {
        if let Ok(conn) = Connection::open_with_flags(&path, flags)
            && conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA query_only=ON;").is_ok()
        {
            pool.push(Mutex::new(conn));
        }
    }
    pool
}

fn open_connection(data_dir: &Path) -> Result<Connection> {
    std::fs::create_dir_all(data_dir).with_context(|| format!("creating {}", data_dir.display()))?;
    let conn = Connection::open(data_dir.join("grouper.db"))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;",
    )?;
    conn.execute_batch(SCHEMA)?;
    core_memory::migrate(&conn)?;
    core_registry::migrate(&conn)?;
    conn.execute_batch(crate::offline::SCHEMA)?;
    conn.execute_batch(crate::limits::SCHEMA)?;
    conn.execute_batch(crate::session::SCHEMA)?;
    // Sessions opened by POST /v1/auth/google/return record the Google `sub`. Older rows stay NULL.
    ensure_column(&conn, "sessions", "google_sub", "ALTER TABLE sessions ADD COLUMN google_sub TEXT")?;
    ensure_column(&conn, "conversations", "effort", "ALTER TABLE conversations ADD COLUMN effort TEXT")?;
    ensure_column(&conn, "conversations", "ultracode", "ALTER TABLE conversations ADD COLUMN ultracode INTEGER NOT NULL DEFAULT 0")?;
    conn.execute_batch(crate::push::SCHEMA)?;
    conn.execute_batch(crate::google_auth::SCHEMA)?;
    conn.execute_batch(crate::rooms::SCHEMA)?;
    conn.execute_batch(crate::delivery::SCHEMA)?;
    // Databases made before admin tokens: every existing token becomes a plain
    // device token; grant admin with `grouper-hub device admin <id>`.
    let has_admin: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'admin'")?
        .exists([])?;
    if !has_admin {
        conn.execute_batch("ALTER TABLE devices ADD COLUMN admin INTEGER NOT NULL DEFAULT 0;")?;
    }
    for column in ["cache_read_price", "cache_write_price"] {
        let exists = conn
            .prepare("SELECT 1 FROM pragma_table_info('models') WHERE name = ?1")?
            .exists([column])?;
        if !exists {
            conn.execute(&format!("ALTER TABLE models ADD COLUMN {column} REAL"), [])?;
        }
    }
    ensure_column(&conn, "models", "modalities", "ALTER TABLE models ADD COLUMN modalities TEXT NOT NULL DEFAULT ''")?;
    ensure_column(&conn, "models", "kind", "ALTER TABLE models ADD COLUMN kind TEXT NOT NULL DEFAULT 'api'")?;
    ensure_column(&conn, "models", "device_id", "ALTER TABLE models ADD COLUMN device_id TEXT")?;
    ensure_column(&conn, "models", "source", "ALTER TABLE models ADD COLUMN source TEXT NOT NULL DEFAULT 'manual'")?;
    ensure_column(&conn, "models", "hidden", "ALTER TABLE models ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "models", "hidden_reason", "ALTER TABLE models ADD COLUMN hidden_reason TEXT")?;
    ensure_column(&conn, "models", "missed_syncs", "ALTER TABLE models ADD COLUMN missed_syncs INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "models", "last_seen", "ALTER TABLE models ADD COLUMN last_seen INTEGER")?;
    ensure_column(&conn, "models", "display_name", "ALTER TABLE models ADD COLUMN display_name TEXT")?;
    ensure_column(&conn, "models", "price_source", "ALTER TABLE models ADD COLUMN price_source TEXT NOT NULL DEFAULT 'manual'")?;
    ensure_column(&conn, "models", "tools", "ALTER TABLE models ADD COLUMN tools TEXT NOT NULL DEFAULT 'unknown'")?;
    ensure_column(&conn, "models", "can_orchestrate", "ALTER TABLE models ADD COLUMN can_orchestrate INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "conversations", "model", "ALTER TABLE conversations ADD COLUMN model TEXT")?;
    ensure_column(&conn, "conversations", "harness_session", "ALTER TABLE conversations ADD COLUMN harness_session TEXT")?;
    ensure_column(&conn, "threads", "harness_session", "ALTER TABLE threads ADD COLUMN harness_session TEXT")?;
    ensure_column(&conn, "usage", "billing", "ALTER TABLE usage ADD COLUMN billing TEXT NOT NULL DEFAULT 'api'")?;
    // Key colour (a name from `core_protocol::KEY_COLORS`); existing providers get one in creation order.
    ensure_column(&conn, "providers", "color", "ALTER TABLE providers ADD COLUMN color TEXT")?;
    assign_missing_provider_colors(&conn)?;
    // The provider's own name for a usage window's scope (Antigravity group, Grok product).
    ensure_column(&conn, "usage_snapshots", "label", "ALTER TABLE usage_snapshots ADD COLUMN label TEXT")?;
    // Opaque fingerprint of the subscription account a reading came from (merges cards across devices).
    ensure_column(&conn, "usage_snapshots", "account_key", "ALTER TABLE usage_snapshots ADD COLUMN account_key TEXT")?;
    // Subscription usage probes the device advertised on its last connection.
    ensure_column(&conn, "devices", "usage_probes", "ALTER TABLE devices ADD COLUMN usage_probes INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "devices", "usage_probe_providers", "ALTER TABLE devices ADD COLUMN usage_probe_providers TEXT NOT NULL DEFAULT '[]'")?;
    ensure_column(&conn, "tools", "available", "ALTER TABLE tools ADD COLUMN available INTEGER NOT NULL DEFAULT 1")?;
    ensure_column(&conn, "tools", "input_schema", "ALTER TABLE tools ADD COLUMN input_schema TEXT NOT NULL DEFAULT '{}'")?;
    ensure_column(&conn, "devices", "folders", "ALTER TABLE devices ADD COLUMN folders TEXT NOT NULL DEFAULT '[]'")?;
    // Which app or CLI install a device belongs to, so signing in again from it reuses the device.
    ensure_column(&conn, "devices", "install_id", "ALTER TABLE devices ADD COLUMN install_id TEXT")?;
    ensure_column(&conn, "devices", "install_kind", "ALTER TABLE devices ADD COLUMN install_kind TEXT")?;
    conn.execute_batch("CREATE INDEX IF NOT EXISTS devices_install ON devices (install_id);")?;
    // `grouper-hub device merge`: this credential belongs to the same machine as that device row.
    ensure_column(&conn, "devices", "merged_into", "ALTER TABLE devices ADD COLUMN merged_into TEXT")?;
    // Link devices to the owning Google account (`hub_owner.sub`), and track which device is the hub.
    ensure_column(&conn, "devices", "account_sub", "ALTER TABLE devices ADD COLUMN account_sub TEXT")?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS devices_account ON devices (account_sub);
         UPDATE devices SET account_sub = (SELECT sub FROM hub_owner WHERE id = 1)
           WHERE account_sub IS NULL AND EXISTS (SELECT 1 FROM hub_owner WHERE id = 1);
         CREATE TABLE IF NOT EXISTS hub_state (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           hub_device_id TEXT NOT NULL REFERENCES devices(id),
           epoch INTEGER NOT NULL CHECK (epoch >= 1)
         );",
    )?;
    conn.execute_batch(crate::link::SCHEMA)?;
    ensure_column(&conn, "push_subscriptions", "session_id", "ALTER TABLE push_subscriptions ADD COLUMN session_id TEXT")?;
    conn.execute_batch("CREATE INDEX IF NOT EXISTS push_subscriptions_session ON push_subscriptions (session_id);")?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS hub_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    // Per-chat bearer tokens for the harness orchestrator MCP endpoint. Hashes only.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS orchestrator_tokens (
           token_hash TEXT PRIMARY KEY,
           conversation_id TEXT NOT NULL,
           created INTEGER NOT NULL,
           revoked INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS orchestrator_tokens_conv ON orchestrator_tokens (conversation_id);",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_hub_syncs (
           id TEXT PRIMARY KEY,
           old_hub_device_id TEXT NOT NULL,
           new_hub_device_id TEXT NOT NULL,
           created_at INTEGER NOT NULL);",
    )?;
    Ok(conn)
}

/// Tool names lost their dots (`mac.info` → `mac_info`) when devices became MCP
/// servers. Rename old registry rows, keeping their permission; where both spellings
/// exist, the underscore row (the one devices report now) wins.
fn migrate_dotted_tool_names(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "UPDATE OR IGNORE tools SET name = replace(name, '.', '_') WHERE instr(name, '.') > 0;
         DELETE FROM tools WHERE instr(name, '.') > 0;",
    )?;
    Ok(())
}

/// The key colour a provider takes first because it clearly belongs to one maker: Anthropic pink,
/// OpenAI blue, Google teal, DeepSeek cyan, Mistral rose (`docs/usage-tab-spec.md` 4.4).
///
/// An endpoint on a known maker host decides. With an endpoint on any other host (OpenRouter, a
/// local server, a proxy) only an id that is exactly the maker's name counts. With no endpoint the
/// provider kind decides (`anthropic` is Anthropic, `openai` is OpenAI's own endpoint), then the id.
fn maker_color(id: &str, kind: &str, base_url: Option<&str>) -> Option<&'static str> {
    const MAKERS: [(&str, &[&str], &[&str]); 5] = [
        ("pink", &["anthropic.com"], &["anthropic", "claude"]),
        ("blue", &["openai.com"], &["openai"]),
        ("teal", &["googleapis.com", "google.com"], &["google", "gemini"]),
        ("cyan", &["deepseek.com"], &["deepseek"]),
        ("rose", &["mistral.ai"], &["mistral"]),
    ];
    let id = id.trim().to_ascii_lowercase();
    let host = base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .and_then(|url| url::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
    for (color, hosts, words) in MAKERS {
        let matched = match &host {
            Some(host) => {
                hosts.iter().any(|h| host == h || host.ends_with(&format!(".{h}"))) || words.contains(&id.as_str())
            }
            None => {
                (kind == "anthropic" && color == "pink")
                    || (kind == "openai" && color == "blue" && id != "scripted")
                    || words.iter().any(|w| id.contains(w))
            }
        };
        if matched {
            return Some(color);
        }
    }
    None
}

/// The colour for a provider, given how many other keys use each colour: the maker's colour if it is
/// unused, else the first unused colour in the fixed order, else the colour the fewest keys use.
fn pick_key_color(used: &HashMap<String, usize>, preferred: Option<&'static str>) -> &'static str {
    let count = |color: &str| used.get(color).copied().unwrap_or(0);
    if let Some(color) = preferred.filter(|color| count(color) == 0) {
        return color;
    }
    if let Some(color) = core_protocol::KEY_COLORS.iter().copied().find(|color| count(color) == 0) {
        return color;
    }
    // `min_by_key` keeps the first of equals, so ties go to the earlier colour in the fixed order.
    core_protocol::KEY_COLORS.iter().copied().min_by_key(|color| count(color)).unwrap_or("teal")
}

/// Give provider `id` a colour if it is a non-harness provider without a valid one. Returns its colour.
/// Harness providers (subscription entries) get none. Runs inside whatever transaction `conn` is in.
fn assign_provider_color(conn: &Connection, id: &str) -> Result<Option<String>> {
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row("SELECT kind, base_url, color FROM providers WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((kind, base_url, color)) = row else { return Ok(None) };
    if kind == "harness" {
        return Ok(None);
    }
    if let Some(color) = color.as_deref().and_then(core_protocol::parse_key_color) {
        return Ok(Some(color.to_string()));
    }
    let mut used: HashMap<String, usize> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT color, COUNT(*) FROM providers WHERE id != ?1 AND kind != 'harness' AND color IS NOT NULL GROUP BY color",
        )?;
        let rows = statement.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
        for row in rows {
            let (color, count) = row?;
            used.insert(color, count);
        }
    }
    let color = pick_key_color(&used, maker_color(id, &kind, base_url.as_deref()));
    conn.execute("UPDATE providers SET color = ?1 WHERE id = ?2", params![color, id])?;
    Ok(Some(color.to_string()))
}

/// Colour every non-harness provider that has none, oldest first, so a hub that predates key
/// colours ends up with distinct colours that stay put. Safe to repeat.
fn assign_missing_provider_colors(conn: &Connection) -> Result<()> {
    let ids: Vec<String> = {
        let mut statement = conn.prepare("SELECT id FROM providers WHERE kind != 'harness' ORDER BY rowid")?;
        statement.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        assign_provider_color(conn, &id)?;
    }
    Ok(())
}

/// `ALTER TABLE` only when the column is missing, so opening an existing database is safe to repeat.
fn ensure_column(conn: &Connection, table: &str, column: &str, alter_sql: &str) -> Result<()> {
    let exists = conn
        .prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"))?
        .exists([column])?;
    if !exists {
        conn.execute(alter_sql, [])?;
    }
    Ok(())
}

/// Default device name for the machine hosting a fresh hub: its hostname, sanitized, with a safe fallback.
fn machine_device_name() -> String {
    let mut hostname = std::process::Command::new("hostname");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        hostname.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console window from the GUI app
    }
    let raw = hostname
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).take(64).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("hub") {
        "Grouper host".into()
    } else {
        cleaned.to_string()
    }
}

/// Pick the best live device row to act as the hub for `install_id` (or its legacy `<base>-node`
/// companion id), preferring an exact-match non-admin node row, then any non-admin row, then an admin row.
fn find_install_hub_candidate(
    tx: &rusqlite::Transaction<'_>,
    install_id: &str,
    legacy_node: &str,
) -> Result<Option<(String, i64)>> {
    Ok(tx
        .query_row(
            "SELECT id, admin FROM devices
             WHERE (install_id = ?1 OR (install_id = ?2 AND admin = 0)) AND revoked = 0
             ORDER BY
               CASE
                 WHEN install_id = ?1 AND admin = 0 AND install_kind = ?3 THEN 0
                 WHEN install_id = ?2 AND admin = 0 AND install_kind = ?3 THEN 1
                 WHEN admin = 0 THEN 2
                 ELSE 3
               END,
               created DESC
             LIMIT 1",
            params![install_id, legacy_node, NODE_INSTALL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

impl Db {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let conn = open_connection(data_dir)?;
        let has_sealed = has_sealed_provider_keys(&conn)?;
        let secrets = Secrets::load_with_create(data_dir, !has_sealed)?;
        Self::finish_open(data_dir, conn, secrets)
    }

    fn finish_open(data_dir: &Path, mut conn: Connection, secrets: Secrets) -> Result<Self> {
        migrate_provider_secrets(&mut conn, &secrets)?;
        migrate_dotted_tool_names(&conn)?;
        let readers = open_read_pool(data_dir, 4);
        let db = Self { connection: Mutex::new(conn), readers, read_cursor: AtomicUsize::new(0), secrets };
        db.import_devices_json(data_dir)?;
        Ok(db)
    }

    pub(crate) fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Borrow a read-only connection from the WAL reader pool (falling back to the writer
    /// connection if the pool is empty). Never use for writes.
    pub(crate) fn r(&self) -> std::sync::MutexGuard<'_, Connection> {
        if self.readers.is_empty() {
            return self.c();
        }
        let idx = self.read_cursor.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[idx].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This hub's random id, made on first use and kept in the database.
    pub fn hub_id(&self) -> String {
        let c = self.c();
        let existing: Option<String> = c
            .query_row("SELECT value FROM hub_meta WHERE key = 'hub_id'", [], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        if let Some(id) = existing {
            return id;
        }
        let id = random_hex(16);
        let _ = c.execute("INSERT OR IGNORE INTO hub_meta (key, value) VALUES ('hub_id', ?1)", [&id]);
        c.query_row("SELECT value FROM hub_meta WHERE key = 'hub_id'", [], |r| r.get(0)).unwrap_or(id)
    }

    /// Ensure this hub has a device row for the host machine and a `(hub_device_id, epoch)` assignment.
    /// On a fresh hub, registers a non-admin device with the OS platform and machine hostname and sets
    /// `hub_device_id` to it at `epoch = 1`.
    pub fn ensure_hub_device(&self) -> Result<(String, u64)> {
        self.ensure_hub_device_for_install(None)
    }

    /// Ensure this hub has a `(hub_device_id, epoch)` assignment, optionally bound to an embedding
    /// app's `install_id`.
    ///
    /// When `install_id` is `Some`:
    /// - If `hub_state` is absent, adopts an existing live device row for `install_id` (preferring a
    ///   non-admin node row, including legacy `<install_id>-node` rows) or inserts one tagged with
    ///   `(install_id, NODE_INSTALL)` so the hub and its local node share one row.
    /// - If `hub_state` already points to an unattached synthetic hub row (`install_id IS NULL`),
    ///   adopts the install's existing node row (retiring the unused synthetic row) or attaches
    ///   `install_id` to the current hub row without bumping `epoch`.
    /// - If `hub_state` already points to a row of the same install (or a different explicit install),
    ///   reuses it without creating a duplicate row or bumping `epoch`.
    pub fn ensure_hub_device_for_install(&self, install_id: Option<&str>) -> Result<(String, u64)> {
        let install_id = match install_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                if !valid_install_id(id) {
                    bail!("install_id must be 16 to 64 characters of letters, digits, - and _");
                }
                Some(id)
            }
            None => None,
        };

        let mut c = self.c();
        if install_id.is_none()
            && let Some((id, epoch)) = c
                .query_row("SELECT hub_device_id, epoch FROM hub_state WHERE id = 1", [], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                })
                .optional()?
        {
            return Ok((id, epoch));
        }

        let tx = c.transaction()?;
        let owner_sub: Option<String> = tx
            .query_row("SELECT sub FROM hub_owner WHERE id = 1", [], |r| r.get(0))
            .optional()?;
        let existing_state: Option<(String, u64)> = tx
            .query_row("SELECT hub_device_id, epoch FROM hub_state WHERE id = 1", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .optional()?;

        if let Some((cur_id, cur_epoch)) = existing_state {
            let Some(inst) = install_id else {
                return Ok((cur_id, cur_epoch));
            };
            let legacy_node = legacy_node_install_id(inst);
            type HubDeviceRow = (Option<String>, Option<String>, i64, Option<i64>, i64);
            let cur_row: Option<HubDeviceRow> = tx
                .query_row(
                    "SELECT install_id, install_kind, admin, last_seen, revoked FROM devices WHERE id = ?1",
                    [&cur_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;

            if let Some((cur_inst, cur_kind, cur_admin, cur_last_seen, cur_revoked)) = cur_row
                && cur_revoked == 0
            {
                match cur_inst.as_deref().filter(|s| !s.is_empty()) {
                    Some(id) if id == inst => {
                        return Ok((cur_id, cur_epoch));
                    }
                    Some(id) if id == legacy_node => {
                        tx.execute(
                            "UPDATE devices SET install_id = ?1, account_sub = COALESCE(account_sub, ?2) WHERE id = ?3",
                            params![inst, owner_sub, cur_id],
                        )?;
                        tx.commit()?;
                        return Ok((cur_id, cur_epoch));
                    }
                    Some(_) => {
                        return Ok((cur_id, cur_epoch));
                    }
                    None => {
                        if let Some((cand_id, cand_admin)) = find_install_hub_candidate(&tx, inst, &legacy_node)?
                            && cur_admin == 0
                            && cur_kind.is_none()
                            && cur_last_seen.is_none()
                            && cand_admin == 0
                        {
                            tx.execute(
                                "UPDATE devices SET install_id = ?1, account_sub = COALESCE(account_sub, ?2) WHERE id = ?3",
                                params![inst, owner_sub, cand_id],
                            )?;
                            tx.execute("UPDATE hub_state SET hub_device_id = ?1 WHERE id = 1", params![cand_id])?;
                            tx.execute("UPDATE devices SET revoked = 1 WHERE id = ?1", [&cur_id])?;
                            tx.commit()?;
                            return Ok((cand_id, cur_epoch));
                        }
                        if cur_admin == 0 && cur_kind.is_none() {
                            tx.execute(
                                "UPDATE devices SET install_id = ?1, install_kind = ?2, account_sub = COALESCE(account_sub, ?3) WHERE id = ?4",
                                params![inst, NODE_INSTALL, owner_sub, cur_id],
                            )?;
                        } else {
                            tx.execute(
                                "UPDATE devices SET install_id = ?1, account_sub = COALESCE(account_sub, ?2) WHERE id = ?3",
                                params![inst, owner_sub, cur_id],
                            )?;
                        }
                        tx.commit()?;
                        return Ok((cur_id, cur_epoch));
                    }
                }
            }
            return Ok((cur_id, cur_epoch));
        }

        if let Some(inst) = install_id {
            let legacy_node = legacy_node_install_id(inst);
            if let Some((existing_id, _)) = find_install_hub_candidate(&tx, inst, &legacy_node)? {
                tx.execute(
                    "UPDATE devices SET install_id = ?1, account_sub = COALESCE(account_sub, ?2) WHERE id = ?3",
                    params![inst, owner_sub, existing_id],
                )?;
                tx.execute("INSERT INTO hub_state (id, hub_device_id, epoch) VALUES (1, ?1, 1)", params![existing_id])?;
                tx.commit()?;
                return Ok((existing_id, 1));
            }
        }

        let id = random_hex(6);
        let secret = random_hex(32);
        let name = machine_device_name();
        let platform = std::env::consts::OS;
        let install_kind = install_id.map(|_| NODE_INSTALL);
        tx.execute(
            "INSERT INTO devices (id, name, platform, secret_hash, created, admin, install_id, install_kind, account_sub)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8)",
            params![id, name, platform, hash(&secret), ts(), install_id, install_kind, owner_sub],
        )?;
        tx.execute("INSERT INTO hub_state (id, hub_device_id, epoch) VALUES (1, ?1, 1)", params![id])?;
        tx.commit()?;
        Ok((id, 1))
    }

    /// The `install_id` recorded on a device row, if any.
    pub fn device_install_id(&self, id: &str) -> Option<String> {
        self.c()
            .query_row("SELECT install_id FROM devices WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// The device id currently acting as the hub (registering this machine on first use).
    pub fn hub_device_id(&self) -> String {
        self.ensure_hub_device().expect("hub device registration").0
    }

    /// Hub assignment counter: starts at 1 and rises by 1 whenever `hub_device_id` changes.
    pub fn epoch(&self) -> u64 {
        self.ensure_hub_device().expect("hub device registration").1
    }

    /// Reassign `hub_device_id` to an active device of the account. Increments `epoch` when
    /// `hub_device_id` changes; assigning the current device is a no-op and returns the current `epoch`.
    pub fn set_hub_device_id(&self, device_id: &str) -> Result<u64> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let Some((revoked, dev_account)): Option<(i64, Option<String>)> = tx
            .query_row("SELECT revoked, account_sub FROM devices WHERE id = ?1", [device_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?
        else {
            bail!("no such device");
        };
        if revoked != 0 {
            bail!("cannot assign a revoked device as the hub");
        }
        let owner_sub: Option<String> = tx
            .query_row("SELECT sub FROM hub_owner WHERE id = 1", [], |r| r.get(0))
            .optional()?;
        if let Some(sub) = &owner_sub {
            match &dev_account {
                Some(existing) if existing != sub => bail!("device belongs to a different account"),
                None => {
                    tx.execute("UPDATE devices SET account_sub = ?1 WHERE id = ?2", params![sub, device_id])?;
                }
                _ => {}
            }
        }
        let current: Option<(String, i64)> = tx
            .query_row("SELECT hub_device_id, epoch FROM hub_state WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let epoch = match current {
            Some((cur_id, cur_epoch)) if cur_id == device_id => cur_epoch as u64,
            Some((_, cur_epoch)) => {
                let next = (cur_epoch as u64) + 1;
                tx.execute(
                    "UPDATE hub_state SET hub_device_id = ?1, epoch = ?2 WHERE id = 1",
                    params![device_id, next as i64],
                )?;
                next
            }
            None => {
                tx.execute("INSERT INTO hub_state (id, hub_device_id, epoch) VALUES (1, ?1, 1)", params![device_id])?;
                1
            }
        };
        tx.commit()?;
        Ok(epoch)
    }

    /// Ensure `hub_state.epoch` is strictly greater than both its current value and `min_epoch`.
    /// Used during a force-desync hub takeover so an old offline hub can never supersede the new hub.
    pub fn bump_hub_epoch_min(&self, min_epoch: u64) -> Result<u64> {
        let _ = self.ensure_hub_device()?;
        let mut c = self.c();
        let tx = c.transaction()?;
        let current: Option<(String, i64)> = tx
            .query_row("SELECT hub_device_id, epoch FROM hub_state WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((hub_dev_id, cur_epoch)) = current else {
            bail!("hub_state missing after ensure_hub_device");
        };
        let next = (cur_epoch.max(0) as u64).saturating_add(1).max(min_epoch).max(now()).max(2);
        tx.execute(
            "UPDATE hub_state SET epoch = ?1 WHERE id = 1 AND hub_device_id = ?2",
            params![next as i64, hub_dev_id],
        )?;
        tx.commit()?;
        Ok(next)
    }

    /// Hex SHA-256 of the hub's identity key, if one exists. No hub identity key exists yet
    /// (arrives with LAN TLS in package 13), so this returns `None` and `/v1/hub` omits `key_sha256`.
    pub fn identity_key_sha256(&self) -> Option<String> {
        None
    }

    /// The Web Push (VAPID) private key: a P-256 scalar, made on first use and kept in
    /// `hub_meta` sealed with the master key like provider keys. `generate` makes a new one.
    pub(crate) fn vapid_private_key(&self, generate: impl FnOnce() -> Result<Vec<u8>>) -> Result<Vec<u8>> {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        const KEY: &str = "vapid_private_key";
        let read = |c: &Connection| -> Result<Option<String>> {
            Ok(c.query_row("SELECT value FROM hub_meta WHERE key = ?1", [KEY], |r| r.get(0)).optional()?)
        };
        let c = self.c();
        let sealed = match read(&c)? {
            Some(sealed) => sealed,
            None => {
                let key = generate()?;
                let sealed = self.secrets.seal(&URL_SAFE_NO_PAD.encode(&key))?;
                c.execute("INSERT OR IGNORE INTO hub_meta (key, value) VALUES (?1, ?2)", params![KEY, sealed])?;
                read(&c)?.context("VAPID key missing right after it was stored")?
            }
        };
        drop(c);
        let encoded = self
            .secrets
            .open(&sealed)
            .context("cannot decrypt the Web Push VAPID key; is this the master key that sealed it?")?;
        URL_SAFE_NO_PAD.decode(encoded.trim()).context("stored VAPID key is not valid base64url")
    }

    /// Milestone 1 kept devices in devices.json; bring them over once.
    fn import_devices_json(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("devices.json");
        let Ok(text) = std::fs::read_to_string(&path) else { return Ok(()) };
        let v: Value = serde_json::from_str(&text)?;
        let c = self.c();
        for d in v.get("devices").and_then(Value::as_array).into_iter().flatten() {
            let g = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            c.execute(
                "INSERT OR IGNORE INTO devices (id, name, platform, secret_hash, created, revoked, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    g("id"),
                    g("name"),
                    g("platform"),
                    g("secret_hash"),
                    d.get("created").and_then(Value::as_i64).unwrap_or(0),
                    d.get("revoked").and_then(Value::as_bool).unwrap_or(false),
                    d.get("last_seen").and_then(Value::as_i64)
                ],
            )?;
        }
        std::fs::rename(&path, data_dir.join("devices.json.imported"))?;
        Ok(())
    }

    // ---- devices

    pub fn add_device(&self, name: &str, platform: &str, admin: bool) -> Result<(Device, String)> {
        let issued = self.issue_device(name, platform, admin, None, None)?;
        Ok((issued.device, issued.token))
    }

    /// A token for a new device, or, when `install` names a live device of the same install and
    /// kind (and admin flag), a fresh token for that device: its old token stops working and its
    /// browser sessions and push subscriptions go, as when it is revoked. `max_live` caps how many
    /// live devices a new one may join (a reused device doesn't count). The caller closes the old
    /// connection and tells live sockets ([`crate::server::Hub::issue_device`]).
    pub fn issue_device(
        &self,
        name: &str,
        platform: &str,
        admin: bool,
        install: Option<Install<'_>>,
        max_live: Option<usize>,
    ) -> Result<IssuedDevice> {
        let name = name.trim();
        if name.is_empty() {
            bail!("device name is empty");
        }
        if name.eq_ignore_ascii_case("hub") {
            bail!("\"hub\" is reserved for the hub itself");
        }
        if let Some(i) = &install
            && !valid_install_id(i.id)
        {
            bail!("install_id must be 16 to 64 characters of letters, digits, - and _");
        }
        let secret = random_hex(32);
        let platform = platform.trim().to_lowercase();
        let mut c = self.c();
        let tx = c.transaction()?;
        let owner_sub: Option<String> = tx
            .query_row("SELECT sub FROM hub_owner WHERE id = 1", [], |r| r.get(0))
            .optional()?;
        let existing: Option<String> = match &install {
            Some(i) => find_reusable_device(&tx, i, admin, name, &platform)?,
            None => None,
        };
        // Stored so every credential of one machine carries the machine's one install id.
        let stored_install = install.map(|i| (canonical_install_id(i.id, Some(i.kind), admin), i.kind));
        let (id, account_sub, ended_sessions) = match existing {
            Some(id) => {
                tx.execute(
                    "UPDATE devices SET secret_hash = ?1, name = ?2, platform = ?3,
                       account_sub = COALESCE(?4, account_sub),
                       install_id = COALESCE(?6, install_id), install_kind = COALESCE(?7, install_kind)
                     WHERE id = ?5",
                    params![
                        hash(&secret),
                        name,
                        platform,
                        owner_sub,
                        id,
                        stored_install.map(|(i, _)| i),
                        stored_install.map(|(_, k)| k)
                    ],
                )?;
                let account_sub: Option<String> =
                    tx.query_row("SELECT account_sub FROM devices WHERE id = ?1", [&id], |r| r.get(0))?;
                let sessions = {
                    let mut st = tx.prepare("SELECT id_hash FROM sessions WHERE device_id = ?1")?;
                    st.query_map([&id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
                };
                tx.execute("DELETE FROM sessions WHERE device_id = ?1", [&id])?;
                tx.execute("DELETE FROM push_subscriptions WHERE device_id = ?1", [&id])?;
                (id, account_sub, Some(sessions))
            }
            None => {
                if let Some(max) = max_live {
                    let live: i64 = tx.query_row("SELECT COUNT(*) FROM devices WHERE revoked = 0", [], |r| r.get(0))?;
                    if live as usize >= max {
                        return Err(DeviceCapReached(max).into());
                    }
                }
                let id = random_hex(6);
                tx.execute(
                    "INSERT INTO devices (id, name, platform, secret_hash, created, admin, install_id, install_kind, account_sub)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        id,
                        name,
                        platform,
                        hash(&secret),
                        ts(),
                        admin,
                        stored_install.map(|(i, _)| i),
                        stored_install.map(|(_, k)| k),
                        owner_sub,
                    ],
                )?;
                (id, owner_sub, None)
            }
        };
        tx.commit()?;
        Ok(IssuedDevice {
            token: format!("{id}.{secret}"),
            device: Device {
                id,
                name: name.into(),
                platform,
                revoked: false,
                last_seen: None,
                admin,
                account_sub,
            },
            reused: ended_sessions.is_some(),
            ended_sessions: ended_sessions.unwrap_or_default(),
        })
    }

    /// The name of the live device an install would reuse, if any (see [`Db::issue_device`]).
    pub fn install_device_name(&self, install: Install<'_>, admin: bool) -> Option<String> {
        self.c()
            .query_row(
                "SELECT name FROM devices WHERE install_id = ?1 AND install_kind = ?2 AND admin = ?3 AND revoked = 0
                 ORDER BY created DESC LIMIT 1",
                params![install.id, install.kind, admin],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Encrypt a short secret with the master key (as provider keys are).
    pub(crate) fn seal(&self, plaintext: &str) -> Result<String> {
        self.secrets.seal(plaintext)
    }

    /// Decrypt what [`Db::seal`] made.
    pub(crate) fn unseal(&self, sealed: &str) -> Result<String> {
        self.secrets.open(sealed)
    }

    /// Grant or remove admin rights for a device's token.
    pub fn set_admin(&self, id: &str, admin: bool) -> Result<()> {
        let c = self.c();
        if c.execute("UPDATE devices SET admin = ?1 WHERE id = ?2", params![admin, id])? == 0 {
            bail!("no such device");
        }
        if !admin {
            let _ = c.execute("DELETE FROM push_subscriptions WHERE device_id = ?1", [id]);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PendingHubSync {
    pub id: String,
    pub old_hub_device_id: String,
    pub new_hub_device_id: String,
    pub created_at: u64,
}

impl Db {
    pub fn record_pending_hub_sync(&self, old_hub_device_id: &str, new_hub_device_id: &str) -> Result<PendingHubSync> {
        let sync = PendingHubSync {
            id: random_hex(8),
            old_hub_device_id: old_hub_device_id.trim().to_string(),
            new_hub_device_id: new_hub_device_id.trim().to_string(),
            created_at: now(),
        };
        self.c().execute(
            "INSERT INTO pending_hub_syncs (id, old_hub_device_id, new_hub_device_id, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![sync.id, sync.old_hub_device_id, sync.new_hub_device_id, sync.created_at as i64],
        )?;
        Ok(sync)
    }

    pub fn pending_hub_syncs(&self) -> Vec<PendingHubSync> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT id, old_hub_device_id, new_hub_device_id, created_at FROM pending_hub_syncs ORDER BY created_at DESC",
        ) else {
            return Vec::new();
        };
        st.query_map([], |r| {
            Ok(PendingHubSync {
                id: r.get(0)?,
                old_hub_device_id: r.get(1)?,
                new_hub_device_id: r.get(2)?,
                created_at: r.get::<_, i64>(3)?.max(0) as u64,
            })
        })
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    pub fn delete_pending_hub_syncs_for_device(&self, device_id: &str) {
        let _ = self.c().execute(
            "DELETE FROM pending_hub_syncs WHERE old_hub_device_id = ?1 OR new_hub_device_id = ?1",
            [device_id],
        );
    }

    pub fn revoke_device(&self, id: &str) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        if tx.execute("UPDATE devices SET revoked = 1 WHERE id = ?1", [id])? == 0 {
            bail!("no such device");
        }
        let _ = tx.execute("DELETE FROM push_subscriptions WHERE device_id = ?1", [id]);
        let _ = tx.execute("DELETE FROM usage_snapshots WHERE device_id = ?1", [id]);
        let _ = tx.execute(
            "DELETE FROM pending_hub_syncs WHERE old_hub_device_id = ?1 OR new_hub_device_id = ?1",
            [id],
        );
        let harness_key = format!("device_harnesses:{id}");
        let host_key = format!("device_host_info:{id}");
        let _ = tx.execute("DELETE FROM hub_meta WHERE key IN (?1, ?2)", params![harness_key, host_key]);

        let at_suffix = format!("%@{id}");
        let provider_ids: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT id FROM providers WHERE id LIKE ?1 OR json_extract(options, '$.via_device') = ?2",
            )?;
            let rows = st.query_map(params![at_suffix, id], |r| r.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        let _ = tx.execute("DELETE FROM models WHERE device_id = ?1", [id]);
        for pid in &provider_ids {
            let _ = tx.execute("DELETE FROM models WHERE provider_id = ?1", [pid]);
            let _ = tx.execute("DELETE FROM providers WHERE id = ?1", [pid]);
        }
        tx.commit()?;
        Ok(())
    }

    /// Make `other` another credential of the machine `keep` is on, so the Devices list shows
    /// them once. Only the listing changes: neither token, permission, tool or thread placement
    /// is touched, nothing is revoked and `other` keeps whatever rights it had (it does not gain
    /// `keep`'s). Both must be live; a browser session's row is not a device and can't be merged.
    pub fn merge_devices(&self, keep: &str, other: &str) -> Result<()> {
        if keep == other {
            bail!("pick two different devices");
        }
        let mut c = self.c();
        let tx = c.transaction()?;
        let platform_of = |id: &str| -> Result<String> {
            tx.query_row("SELECT platform FROM devices WHERE id = ?1 AND revoked = 0", [id], |r| r.get::<_, String>(0))
                .optional()?
                .with_context(|| format!("no live device {id}"))
        };
        for id in [keep, other] {
            if platform_of(id)? == "web" {
                bail!("{id} is a browser session's credential, not a device; browser sessions are listed in Settings");
            }
        }
        // Don't leave `keep` pointing back at `other`.
        tx.execute("UPDATE devices SET merged_into = NULL WHERE id = ?1 AND merged_into = ?2", params![keep, other])?;
        tx.execute("UPDATE devices SET merged_into = ?1 WHERE id = ?2", params![keep, other])?;
        tx.commit()?;
        Ok(())
    }

    /// Undo [`Db::merge_devices`] for `id`: it and every device merged into it are no longer
    /// joined by a merge (devices that share an `install_id` still list together).
    pub fn unmerge_device(&self, id: &str) -> Result<()> {
        let c = self.c();
        if c.query_row("SELECT 1 FROM devices WHERE id = ?1", [id], |_| Ok(())).optional()?.is_none() {
            bail!("no such device");
        }
        c.execute("UPDATE devices SET merged_into = NULL WHERE id = ?1 OR merged_into = ?1", [id])?;
        Ok(())
    }

    pub fn devices(&self) -> Vec<Device> {
        let c = self.c();
        let mut st = c
            .prepare("SELECT id, name, platform, revoked, last_seen, admin, account_sub FROM devices ORDER BY created")
            .unwrap();
        st.query_map([], |r| {
            Ok(Device {
                id: r.get(0)?,
                name: r.get(1)?,
                platform: r.get(2)?,
                revoked: r.get::<_, i64>(3)? != 0,
                last_seen: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                admin: r.get::<_, i64>(5)? != 0,
                account_sub: r.get(6)?,
            })
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// The device a token belongs to, if valid and not revoked.
    pub fn authenticate(&self, token: &str) -> Option<Auth> {
        let (id, secret) = core_protocol::split_token(token)?;
        let (stored, admin): (String, i64) = self
            .c()
            .query_row("SELECT secret_hash, admin FROM devices WHERE id = ?1 AND revoked = 0", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .ok()?;
        ct_eq(&stored, &hash(secret)).then(|| Auth { device_id: id.to_string(), admin: admin != 0 })
    }

    /// Mint a bearer token for the harness orchestrating `conversation_id`.
    /// Only the SHA-256 is stored. The raw token is returned once.
    pub fn mint_orchestrator_token(&self, conversation_id: &str) -> Result<String> {
        if self.conversation(conversation_id).is_none() {
            bail!("no such conversation");
        }
        let token = random_hex(32);
        self.c().execute(
            "INSERT INTO orchestrator_tokens (token_hash, conversation_id, created, revoked) VALUES (?1, ?2, ?3, 0)",
            params![hash(&token), conversation_id, ts()],
        )?;
        Ok(token)
    }

    /// The conversation a live orchestrator token may act on.
    pub fn orchestrator_conversation(&self, token: &str) -> Option<String> {
        let hashed = hash(token);
        let (stored, conversation_id): (String, String) = self
            .c()
            .query_row(
                "SELECT token_hash, conversation_id FROM orchestrator_tokens WHERE token_hash = ?1 AND revoked = 0",
                [&hashed],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        ct_eq(&stored, &hashed).then_some(conversation_id)
    }

    /// Revoke one orchestrator token. False when it was already revoked or unknown.
    pub fn revoke_orchestrator_token(&self, token: &str) -> bool {
        self.c()
            .execute(
                "UPDATE orchestrator_tokens SET revoked = 1 WHERE token_hash = ?1 AND revoked = 0",
                params![hash(token)],
            )
            .is_ok_and(|n| n > 0)
    }

    /// Revoke every live orchestrator token for a chat. Returns how many changed.
    pub fn revoke_conversation_orchestrator_tokens(&self, conversation_id: &str) -> usize {
        self.c()
            .execute(
                "UPDATE orchestrator_tokens SET revoked = 1 WHERE conversation_id = ?1 AND revoked = 0",
                [conversation_id],
            )
            .unwrap_or(0)
    }

    /// Revoke the chat's current orchestrator tokens and mint a replacement.
    /// The raw token is returned once; only its hash is stored.
    pub fn replace_orchestrator_token(&self, conversation_id: &str) -> Result<String> {
        self.revoke_conversation_orchestrator_tokens(conversation_id);
        self.mint_orchestrator_token(conversation_id)
    }

    /// Delete a chat and revoke its orchestrator tokens.
    pub fn delete_conversation(&self, id: &str) -> Result<bool> {
        if self.conversation(id).is_none() {
            return Ok(false);
        }
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE orchestrator_tokens SET revoked = 1 WHERE conversation_id = ?1 AND revoked = 0",
            [id],
        )?;
        tx.execute("DELETE FROM history WHERE conversation_id = ?1", [id])?;
        tx.execute("DELETE FROM events WHERE conversation_id = ?1", [id])?;
        tx.execute("DELETE FROM threads WHERE conversation_id = ?1", [id])?;
        tx.execute("DELETE FROM conversations WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM hub_meta WHERE key = ?1", [format!("conv_harness_provider:{id}")])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn touch(&self, id: &str) {
        let _ = self.c().execute("UPDATE devices SET last_seen = ?1 WHERE id = ?2", params![ts(), id]);
    }

    /// The scoped folders a device reported on its latest connection (names and modes).
    pub fn set_device_folders(&self, id: &str, folders: &[core_protocol::FolderInfo]) {
        let json = serde_json::to_string(folders).unwrap_or_else(|_| "[]".into());
        let _ = self.c().execute("UPDATE devices SET folders = ?1 WHERE id = ?2", params![json, id]);
    }

    pub fn device_folders(&self, id: &str) -> Vec<core_protocol::FolderInfo> {
        self.c()
            .query_row("SELECT folders FROM devices WHERE id = ?1", [id], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    // ---- tool registry

    /// Record the tools a device currently offers. Rows for this device not in `defs`
    /// are marked unavailable (keeping their saved permission level so returning tools
    /// keep it); listed tools are marked available and get their default permission if new.
    pub fn upsert_tools(&self, device_id: &str, defs: &[ToolDef]) {
        let mut c = self.c();
        let Ok(tx) = c.transaction() else { return };
        let _ = tx.execute("UPDATE tools SET available = 0 WHERE device_id = ?1", [device_id]);
        for d in defs {
            let schema = if d.input_schema.is_object() {
                d.input_schema.to_string()
            } else {
                core_protocol::default_input_schema().to_string()
            };
            let _ = tx.execute(
                "INSERT INTO tools (device_id, name, description, permission, available, input_schema)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)
                 ON CONFLICT (device_id, name) DO UPDATE SET
                   description = excluded.description,
                   available = 1,
                   input_schema = excluded.input_schema",
                params![device_id, d.name, d.description, Permission::default_for(&d.name).as_str(), schema],
            );
        }
        let _ = tx.commit();
    }

    fn query_tools(&self, device_id: Option<&str>, include_unavailable: bool) -> Vec<ToolInfo> {
        let c = self.c();
        let sql = if include_unavailable {
            "SELECT device_id, name, description, permission, available, input_schema FROM tools
             WHERE ?1 IS NULL OR device_id = ?1 ORDER BY device_id, name"
        } else {
            "SELECT device_id, name, description, permission, available, input_schema FROM tools
             WHERE available != 0 AND (?1 IS NULL OR device_id = ?1) ORDER BY device_id, name"
        };
        let mut st = c.prepare(sql).unwrap();
        st.query_map([device_id], |r| {
            let p: String = r.get(3)?;
            let available: i64 = r.get(4)?;
            let schema_str: String = r.get(5)?;
            let input_schema = serde_json::from_str::<Value>(&schema_str)
                .ok()
                .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
                .unwrap_or_else(core_protocol::default_input_schema);
            Ok(ToolInfo {
                device_id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                permission: Permission::parse(&p).unwrap_or(Permission::Manual),
                available: available != 0,
                input_schema,
            })
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// Currently available tools (offered in each device's latest `tools/list`).
    pub fn tools(&self, device_id: Option<&str>) -> Vec<ToolInfo> {
        self.query_tools(device_id, false)
    }

    /// Every tool in the registry, including ones a device no longer offers (`available = false`).
    pub fn all_tools(&self, device_id: Option<&str>) -> Vec<ToolInfo> {
        self.query_tools(device_id, true)
    }

    pub fn set_permission(&self, device_id: &str, tool: &str, p: Permission) -> Result<()> {
        let n = self.c().execute(
            "UPDATE tools SET permission = ?1 WHERE device_id = ?2 AND name = ?3",
            params![p.as_str(), device_id, tool],
        )?;
        if n == 0 {
            bail!("device {device_id} has no tool {tool}");
        }
        Ok(())
    }

    /// Permission levels of a device's currently available tools.
    pub fn permissions(&self, device_id: &str) -> HashMap<String, Permission> {
        self.tools(Some(device_id)).into_iter().map(|t| (t.name, t.permission)).collect()
    }

    // ---- providers and models

    pub fn upsert_provider(&self, p: &ProviderConfig) -> Result<()> {
        if !["anthropic", "openai", "scripted", "harness"].contains(&p.kind.as_str()) {
            bail!("kind must be anthropic, openai, scripted or harness");
        }
        if let Some(value) = p.options.get("via_device") {
            let Some(host) = value.as_str().map(str::trim).filter(|host| !host.is_empty()) else {
                bail!("options.via_device must be a non-empty device id or name");
            };
            let devices: Vec<Device> = self
                .devices()
                .into_iter()
                .filter(|device| !device.revoked && (device.id == host || device.name.eq_ignore_ascii_case(host)))
                .collect();
            if devices.is_empty() {
                bail!("options.via_device names no device {host:?}");
            }
            if devices.len() > 1 && !devices.iter().any(|device| device.id == host) {
                bail!("options.via_device name {host:?} is ambiguous; use a device id");
            }
        }
        let options = if p.options.is_null() { "{}".to_string() } else { p.options.to_string() };
        let api_key = p
            .api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(|key| self.secrets.seal(key))
            .transpose()?;
        // The colour column is left out of the conflict update, so a full provider PUT keeps it; a new
        // provider gets one in the same transaction.
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO providers (id, kind, base_url, api_key, options) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET kind = excluded.kind, base_url = excluded.base_url,
               api_key = COALESCE(excluded.api_key, providers.api_key), options = excluded.options",
            params![p.id, p.kind, p.base_url, api_key, options],
        )?;
        assign_provider_color(&tx, &p.id)?;
        tx.commit()?;
        Ok(())
    }

    /// Key colours by provider id (providers without one, such as harnesses, are absent).
    pub fn provider_colors(&self) -> HashMap<String, String> {
        let c = self.c();
        let Ok(mut statement) = c.prepare("SELECT id, color FROM providers WHERE color IS NOT NULL") else {
            return HashMap::new();
        };
        statement
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Set provider `id`'s key colour to a palette name, or with `None` clear it and pick one
    /// automatically. `Ok(false)` means no such provider; a name outside the palette is an error.
    pub fn set_provider_color(&self, id: &str, color: Option<&str>) -> Result<bool> {
        let canonical = match color {
            Some(name) => Some(
                core_protocol::parse_key_color(name)
                    .with_context(|| format!("color must be one of {}", core_protocol::KEY_COLORS.join(", ")))?,
            ),
            None => None,
        };
        let mut c = self.c();
        let tx = c.transaction()?;
        let changed = tx.execute("UPDATE providers SET color = ?1 WHERE id = ?2", params![canonical, id])?;
        if changed == 0 {
            return Ok(false);
        }
        if canonical.is_none() {
            assign_provider_color(&tx, id)?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Remember the subscription usage probes a device advertised on its latest connection.
    pub fn set_device_usage_probes(&self, id: &str, enabled: bool, providers: &[String]) {
        let json = serde_json::to_string(providers).unwrap_or_else(|_| "[]".into());
        let _ = self.c().execute(
            "UPDATE devices SET usage_probes = ?1, usage_probe_providers = ?2 WHERE id = ?3",
            params![enabled, json, id],
        );
    }

    /// The probes a device advertised on its last connection (kept while it is offline).
    pub fn device_usage_probes(&self, id: &str) -> (bool, Vec<String>) {
        self.c()
            .query_row("SELECT usage_probes, usage_probe_providers FROM devices WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
            .map(|(enabled, json)| (enabled, serde_json::from_str(&json).unwrap_or_default()))
            .unwrap_or_default()
    }

    pub fn providers(&self) -> Result<Vec<ProviderConfig>> {
        let c = self.c();
        let mut st = c.prepare("SELECT id, kind, base_url, api_key, options FROM providers ORDER BY id")?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, kind, base_url, api_key, options)| {
                Ok(ProviderConfig {
                    id,
                    kind,
                    base_url,
                    api_key: api_key.map(|key| self.secrets.open(&key)).transpose()?,
                    options: serde_json::from_str(&options).unwrap_or(Value::Null),
                })
            })
            .collect()
    }

    pub fn provider(&self, id: &str) -> Result<Option<ProviderConfig>> {
        Ok(self.providers()?.into_iter().find(|p| p.id == id))
    }

    pub fn upsert_model(&self, m: &ModelEntry) -> Result<()> {
        let Some(provider) = self.provider(&m.provider_id)? else {
            bail!("no provider {}; add it first", m.provider_id);
        };
        core_registry::cost::check_price("input_price", m.input_price)?;
        core_registry::cost::check_price("output_price", m.output_price)?;
        if let Some(p) = m.cache_read_price {
            core_registry::cost::check_price("cache_read_price", p)?;
        }
        if let Some(p) = m.cache_write_price {
            core_registry::cost::check_price("cache_write_price", p)?;
        }
        let kind = if provider.kind == "harness" {
            "harness"
        } else {
            match m.kind.trim() {
                "" | "api" => "api",
                "harness" => "harness",
                other => bail!("kind must be api or harness; got {other:?}"),
            }
        };
        check_model_roles(&m.id, kind, m.can_orchestrate, &m.roles)?;
        let source = match m.source.trim() {
            "" | "manual" => "manual",
            "auto" => "auto",
            other => bail!("source must be manual or auto; got {other:?}"),
        };
        let hidden_reason = if !m.hidden {
            None
        } else {
            match m.hidden_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some("gone") => Some("gone"),
                Some("user") => Some("user"),
                Some(other) => bail!("hidden_reason must be gone or user; got {other:?}"),
            }
        };
        let tools = match m.tools.trim() {
            "" | "unknown" => "unknown",
            "yes" => "yes",
            "no" => "no",
            other => bail!("tools must be yes, no or unknown; got {other:?}"),
        };
        let price_source = match m.price_source.trim() {
            "" => "manual".to_string(),
            other => other.to_ascii_lowercase(),
        };
        let display_name = m.display_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let c = self.c();
        let explicit_device_id = m.device_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let device_id = explicit_device_id.or_else(|| {
            if provider.kind != "harness" {
                return None;
            }
            let via = provider.via_device()?;
            let map = device_ref_map(&c);
            Some(resolve_device_ref(&map, via))
        });
        c.execute(
            "INSERT INTO models (id, provider_id, model, input_price, output_price, cache_read_price,
               cache_write_price, context_window, use_cases, free, roles, local, modalities,
               kind, device_id, source, hidden, hidden_reason, last_seen, display_name, price_source, tools, can_orchestrate)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)
             ON CONFLICT (id) DO UPDATE SET
               provider_id = excluded.provider_id,
               model = excluded.model,
               input_price = excluded.input_price,
               output_price = excluded.output_price,
               cache_read_price = excluded.cache_read_price,
               cache_write_price = excluded.cache_write_price,
               context_window = excluded.context_window,
               use_cases = excluded.use_cases,
               free = excluded.free,
               roles = excluded.roles,
               local = excluded.local,
               modalities = excluded.modalities,
               kind = excluded.kind,
               device_id = excluded.device_id,
               source = excluded.source,
               hidden = excluded.hidden,
               hidden_reason = excluded.hidden_reason,
               missed_syncs = CASE WHEN excluded.hidden = 0 THEN 0 ELSE models.missed_syncs END,
               last_seen = excluded.last_seen,
               display_name = excluded.display_name,
               price_source = excluded.price_source,
               tools = excluded.tools,
               can_orchestrate = excluded.can_orchestrate",
            params![
                m.id,
                m.provider_id,
                m.model,
                m.input_price,
                m.output_price,
                m.cache_read_price,
                m.cache_write_price,
                m.context_window as i64,
                m.use_cases,
                m.free,
                m.roles.join(","),
                m.local,
                m.modalities.join(","),
                kind,
                device_id,
                source,
                m.hidden,
                hidden_reason,
                m.last_seen.map(|v| v as i64),
                display_name,
                price_source,
                tools,
                m.can_orchestrate,
            ],
        )?;
        Ok(())
    }

    pub fn set_model_hidden(&self, id: &str, hidden: bool, reason: Option<&str>) -> Result<()> {
        let reason = if !hidden {
            None
        } else {
            match reason.map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some("gone") => Some("gone"),
                Some("user") => Some("user"),
                Some(other) => bail!("hidden_reason must be gone or user; got {other:?}"),
            }
        };
        let n = self.c().execute(
            "UPDATE models SET hidden = ?1, hidden_reason = ?2,
               missed_syncs = CASE WHEN ?1 = 0 THEN 0 ELSE missed_syncs END
             WHERE id = ?3",
            params![hidden, reason, id],
        )?;
        if n == 0 {
            bail!("no such model");
        }
        Ok(())
    }

    pub fn delete_model(&self, id: &str) -> Result<()> {
        if self.c().execute("DELETE FROM models WHERE id = ?1", [id])? == 0 {
            bail!("no such model");
        }
        Ok(())
    }

    /// Every model row, including hidden rows (so history, usage and outcome stats still resolve them).
    pub fn models(&self) -> Vec<ModelEntry> {
        let c = self.c();
        let device_map = device_ref_map(&c);
        let mut st = c.prepare(&format!("{MODEL_SELECT} ORDER BY m.id")).unwrap();
        st.query_map([], |r| model_row(r, &device_map)).unwrap().filter_map(Result::ok).collect()
    }

    /// Visible models only (excluding hidden rows and models belonging to revoked devices).
    pub fn visible_models(&self) -> Vec<ModelEntry> {
        let revoked: std::collections::HashSet<String> = self
            .devices()
            .into_iter()
            .filter(|d| d.revoked)
            .map(|d| d.id)
            .collect();
        self.models()
            .into_iter()
            .filter(|m| !m.hidden && m.device_id.as_deref().is_none_or(|d| !revoked.contains(d)))
            .collect()
    }

    /// The model to use for a role. Standard chat prefers a free model.
    pub fn default_model(&self, role: &str) -> Option<ModelEntry> {
        self.default_model_available(role, &std::collections::HashSet::new())
    }

    /// The role default excluding providers that cannot currently serve an
    /// automatically selected model (for example, an offline device host).
    pub fn default_model_available(
        &self,
        role: &str,
        unavailable_providers: &std::collections::HashSet<String>,
    ) -> Option<ModelEntry> {
        core_registry::default_model_from(&self.models(), role, unavailable_providers)
    }

    /// A model by registry id, or by the provider's model name.
    pub fn find_model(&self, key: &str) -> Option<ModelEntry> {
        core_registry::find_model_in(&self.models(), key)
    }

    /// When `model` is a free API model, the other visible free API models on the same
    /// provider (same key), to swap in when it is rate limited. Never returns a harness row
    /// as a fallback for an API model, and never treats a harness as a free API model.
    pub fn free_alternates(&self, provider_id: &str, model: &str) -> Vec<String> {
        let models = self.models();
        if !models
            .iter()
            .any(|m| m.provider_id == provider_id && m.model == model && m.free && !m.is_harness())
        {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        for m in models {
            if m.provider_id == provider_id
                && m.free
                && !m.is_harness()
                && !m.hidden
                && m.model != model
                && !out.contains(&m.model)
            {
                out.push(m.model);
            }
        }
        out
    }

    // ---- conversations and history

    pub fn create_conversation(&self, mode: &str, title: &str) -> Result<String> {
        let id = random_hex(8);
        self.c().execute(
            "INSERT INTO conversations (id, mode, title, created) VALUES (?1, ?2, ?3, ?4)",
            params![id, mode, title, ts()],
        )?;
        Ok(id)
    }

    pub fn conversation(&self, id: &str) -> Option<ConversationInfo> {
        self.c()
            .query_row(&format!("SELECT {CONVERSATION_COLS} FROM conversations WHERE id = ?1"), [id], conversation_row)
            .optional()
            .ok()
            .flatten()
    }

    pub fn conversations(&self) -> Vec<ConversationInfo> {
        let c = self.c();
        let mut st = c.prepare(&format!("SELECT {CONVERSATION_COLS} FROM conversations ORDER BY created DESC")).unwrap();
        st.query_map([], conversation_row).unwrap().filter_map(Result::ok).collect()
    }

    /// Registry id this conversation uses instead of the role default, resolved to a model.
    /// `Ok(None)` means it uses the role default. An error means the stored id is no longer
    /// registered or is hidden.
    pub fn conversation_model(&self, conversation_id: &str) -> Result<Option<ModelEntry>> {
        let Some(info) = self.conversation(conversation_id) else { bail!("no such conversation") };
        let Some(key) = info.model else { return Ok(None) };
        let Some(model) = self.find_model(&key) else {
            bail!("conversation {conversation_id} is set to model {key}, which is not in the registry");
        };
        if model.hidden {
            if model.hidden_reason.as_deref() == Some("gone") {
                bail!("conversation {conversation_id} is set to model {key}, which the provider no longer lists");
            }
            bail!("conversation {conversation_id} is set to model {key}, which is hidden");
        }
        Ok(Some(model))
    }

    /// Set or clear the conversation's model. `model` is a registry id (or the provider's model
    /// name); null uses the role default again. The stored value is the registry id.
    /// Project conversations only accept API models or harnesses with `can_orchestrate = true`.
    pub fn set_conversation_model(&self, id: &str, model: Option<&str>) -> Result<ConversationInfo> {
        let Some(conv) = self.conversation(id) else {
            bail!("no such conversation");
        };
        let stored = match model.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(key) => {
                let Some(found) = self.find_model(key) else { bail!("no model {key:?} in the registry") };
                if found.hidden {
                    bail!("model {} is hidden and cannot be selected", found.id);
                }
                if conv.mode == "project" {
                    check_orchestrator_eligible(&found)?;
                }
                Some(found.id)
            }
        };
        let new_harness_provider = stored
            .as_deref()
            .and_then(|id| self.find_model(id))
            .filter(|m| m.is_harness())
            .map(|m| m.provider_id);
        let prev_harness_provider = self.conversation_harness_provider(id);
        let clear_session = match (&prev_harness_provider, &new_harness_provider) {
            (Some(prev), Some(next)) => prev != next,
            (Some(_), None) => true,
            (None, None) => true,
            (None, Some(_)) => false,
        };
        {
            let c = self.c();
            c.execute("UPDATE conversations SET model = ?1 WHERE id = ?2", params![stored, id])?;
            if clear_session {
                let _ = c.execute("UPDATE conversations SET harness_session = NULL WHERE id = ?1", [id]);
                let _ = c.execute(
                    "DELETE FROM hub_meta WHERE key = ?1",
                    [format!("conv_harness_provider:{id}")],
                );
            }
        }
        Ok(self.conversation(id).expect("conversation exists"))
    }

    /// Set or clear the conversation's reasoning/thinking effort level (`minimal`, `low`,
    /// `medium`, `high`, `xhigh`, `max`). `None` or empty clears it back to default.
    pub fn set_conversation_effort(&self, id: &str, effort: Option<&str>) -> Result<ConversationInfo> {
        let Some(conv) = self.conversation(id) else {
            bail!("no such conversation");
        };
        let normalized = match effort.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => {
                let lower = raw.to_ascii_lowercase();
                if !matches!(lower.as_str(), "minimal" | "low" | "medium" | "high" | "xhigh" | "max") {
                    bail!("effort must be minimal, low, medium, high, xhigh, or max");
                }
                Some(lower)
            }
        };
        self.c().execute("UPDATE conversations SET effort = ?1 WHERE id = ?2", params![normalized, id])?;
        Ok(self.conversation(id).unwrap_or(conv))
    }

    /// Set or clear the Claude Code `--ultracode` flag for this conversation.
    pub fn set_conversation_ultracode(&self, id: &str, ultracode: bool) -> Result<ConversationInfo> {
        let Some(conv) = self.conversation(id) else {
            bail!("no such conversation");
        };
        self.c().execute("UPDATE conversations SET ultracode = ?1 WHERE id = ?2", params![ultracode as i64, id])?;
        Ok(self.conversation(id).unwrap_or(conv))
    }

    /// Stored CLI harness session id on `conversations.harness_session`, if any.
    pub fn conversation_harness_session(&self, conversation_id: &str) -> Option<String> {
        self.c()
            .query_row(
                "SELECT harness_session FROM conversations WHERE id = ?1",
                [conversation_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn conversation_harness_provider(&self, conversation_id: &str) -> Option<String> {
        self.c()
            .query_row(
                "SELECT value FROM hub_meta WHERE key = ?1",
                [format!("conv_harness_provider:{conversation_id}")],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// Stored CLI harness session id for `conversation_id` when continuing on `provider_id`.
    /// Returns `None` if the stored session belonged to a different harness provider.
    pub fn conversation_harness_session_for(&self, conversation_id: &str, provider_id: &str) -> Option<String> {
        let session = self.conversation_harness_session(conversation_id)?;
        if let Some(prev_provider) = self.conversation_harness_provider(conversation_id)
            && prev_provider != provider_id
        {
            return None;
        }
        Some(session)
    }

    /// Persist or clear `conversations.harness_session` (and record which harness provider owns it).
    pub fn set_conversation_harness_session(
        &self,
        conversation_id: &str,
        provider_id: &str,
        session_id: Option<&str>,
    ) {
        let clean = session_id.map(str::trim).filter(|s| !s.is_empty());
        let c = self.c();
        let _ = c.execute(
            "UPDATE conversations SET harness_session = ?1 WHERE id = ?2",
            params![clean, conversation_id],
        );
        let meta_key = format!("conv_harness_provider:{conversation_id}");
        if clean.is_some() {
            let _ = c.execute(
                "INSERT OR REPLACE INTO hub_meta (key, value) VALUES (?1, ?2)",
                params![meta_key, provider_id],
            );
        } else {
            let _ = c.execute("DELETE FROM hub_meta WHERE key = ?1", [meta_key]);
        }
    }

    pub fn history(&self, conversation_id: &str) -> Vec<Message> {
        let c = self.c();
        let mut st = c.prepare("SELECT message FROM history WHERE conversation_id = ?1 ORDER BY idx").unwrap();
        st.query_map([conversation_id], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok().and_then(|s| serde_json::from_str(&s).ok()))
            .collect()
    }

    /// Store messages from index `from` on (rewriting only a merged trailing user message).
    pub fn save_history(&self, conversation_id: &str, from: usize, messages: &[Message]) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM history WHERE conversation_id = ?1 AND idx >= ?2", params![conversation_id, from as i64])?;
        for (i, m) in messages.iter().enumerate() {
            tx.execute(
                "INSERT INTO history (conversation_id, idx, message) VALUES (?1, ?2, ?3)",
                params![conversation_id, (from + i) as i64, serde_json::to_string(m)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- threads

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &self,
        conversation_id: &str,
        title: &str,
        device_id: &str,
        model: &str,
        reason: Option<&str>,
        brief: &str,
    ) -> Result<ThreadInfo> {
        let id = format!("t{}", random_hex(4));
        self.c().execute(
            "INSERT INTO threads (id, conversation_id, title, device_id, model, status, reason, brief, created)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8)",
            params![id, conversation_id, title, device_id, model, reason, brief, ts()],
        )?;
        Ok(self.thread(&id).expect("just inserted"))
    }

    pub fn thread(&self, id: &str) -> Option<ThreadInfo> {
        self.c()
            .query_row(&format!("{THREAD_SELECT} WHERE t.id = ?1"), [id], thread_row)
            .optional()
            .ok()
            .flatten()
    }

    pub fn threads(&self, conversation_id: Option<&str>) -> Vec<ThreadInfo> {
        let c = self.c();
        let mut st = c
            .prepare(&format!(
                "{THREAD_SELECT} WHERE ?1 IS NULL OR t.conversation_id = ?1 ORDER BY t.created"
            ))
            .unwrap();
        st.query_map([conversation_id], thread_row).unwrap().filter_map(Result::ok).collect()
    }

    pub fn running_threads_on(&self, device_id: &str) -> Vec<ThreadInfo> {
        self.threads(None).into_iter().filter(|t| t.device_id == device_id && t.status == "running").collect()
    }

    /// Mark a running thread finished. Returns false if it had already finished.
    pub fn finish_thread(&self, id: &str, status: &str, summary: &str) -> bool {
        self.c()
            .execute(
                "UPDATE threads SET status = ?1, summary = ?2, finished = ?3 WHERE id = ?4 AND status = 'running'",
                params![status, summary, ts(), id],
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// Finish a thread from either live state in one conditional update. This is used
    /// by stop paths that can race a device disconnect or hand-over transition.
    pub(crate) fn finish_active_thread(&self, id: &str, status: &str, summary: &str) -> bool {
        let c = self.c();
        let done = c
            .execute(
                "UPDATE threads SET status = ?1, summary = ?2, finished = ?3
                 WHERE id = ?4 AND status IN ('running', 'waiting_device')",
                params![status, summary, ts(), id],
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if done {
            let _ = c.execute("DELETE FROM offline_threads WHERE thread_id = ?1", [id]);
        }
        done
    }

    /// CLI session id for a harness thread, reported by the device that runs it.
    pub fn thread_harness_session(&self, id: &str) -> Option<String> {
        self.c()
            .query_row("SELECT harness_session FROM threads WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn set_thread_harness_session(&self, id: &str, session: &str) {
        let _ = self.c().execute(
            "UPDATE threads SET harness_session = ?1 WHERE id = ?2",
            params![session, id],
        );
    }

    // ---- events and usage

    pub fn add_event(&self, conversation_id: &str, thread_id: Option<&str>, body: EventBody) -> Event {
        let ts = now();
        let c = self.c();
        let _ = c.execute(
            "INSERT INTO events (conversation_id, thread_id, ts, body) VALUES (?1, ?2, ?3, ?4)",
            params![conversation_id, thread_id, ts as i64, serde_json::to_string(&body).unwrap()],
        );
        Event {
            seq: c.last_insert_rowid(),
            conversation_id: conversation_id.into(),
            thread_id: thread_id.map(String::from),
            ts,
            body,
        }
    }

    pub fn events(&self, conversation_id: &str, after: i64, thread_id: Option<&str>) -> Vec<Event> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT seq, conversation_id, thread_id, ts, body FROM events
                 WHERE conversation_id = ?1 AND seq > ?2 AND (?3 IS NULL OR thread_id = ?3) ORDER BY seq",
            )
            .unwrap();
        st.query_map(params![conversation_id, after, thread_id], |r| {
            let body: String = r.get(4)?;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as u64, body))
        })
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|(seq, conversation_id, thread_id, ts, body)| {
            Some(Event { seq, conversation_id, thread_id, ts, body: serde_json::from_str(&body).ok()? })
        })
        .collect()
    }

    pub fn last_event_seq(&self) -> i64 {
        self.c()
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .unwrap_or(0)
    }

    pub fn events_since(&self, after: i64, conversation: Option<&str>) -> Vec<Event> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT seq, conversation_id, thread_id, ts, body FROM events
                 WHERE seq > ?1 AND (?2 IS NULL OR conversation_id = ?2) ORDER BY seq",
            )
            .unwrap();
        st.query_map(params![after, conversation], |r| {
            let body: String = r.get(4)?;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as u64, body))
        })
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|(seq, conversation_id, thread_id, ts, body)| {
            Some(Event { seq, conversation_id, thread_id, ts, body: serde_json::from_str(&body).ok()? })
        })
        .collect()
    }

    /// Record token usage; returns the estimated cost in USD.
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage(
        &self,
        conversation_id: Option<&str>,
        thread_id: Option<&str>,
        provider_id: &str,
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> f64 {
        let price = self.models().into_iter().find(|m| m.provider_id == provider_id && m.model == model);
        let provider_kind = self.provider(provider_id).ok().flatten().map(|p| p.kind);
        let cost = price
            .map(|m| core_registry::cost::estimate_cost(&m, provider_kind.as_deref(), input, output, cache_read, cache_write))
            .unwrap_or(0.0);
        let _ = self.c().execute(
            "INSERT INTO usage (conversation_id, thread_id, provider_id, model, input_tokens, output_tokens,
               cache_read_tokens, cache_write_tokens, cost, ts, billing) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'api')",
            params![conversation_id, thread_id, provider_id, model, input as i64, output as i64, cache_read as i64, cache_write as i64, cost, ts()],
        );
        cost
    }

    /// Record subscription-billed harness token usage at API cost `0.0` (`billing = "subscription"`).
    #[allow(clippy::too_many_arguments)]
    pub fn record_subscription_usage(
        &self,
        conversation_id: Option<&str>,
        thread_id: Option<&str>,
        provider_id: &str,
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) {
        let _ = self.c().execute(
            "INSERT INTO usage (conversation_id, thread_id, provider_id, model, input_tokens, output_tokens,
               cache_read_tokens, cache_write_tokens, cost, ts, billing) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0.0, ?9, 'subscription')",
            params![
                conversation_id,
                thread_id,
                provider_id,
                model,
                input as i64,
                output as i64,
                cache_read as i64,
                cache_write as i64,
                ts(),
            ],
        );
    }

    /// (input tokens, output tokens, cost) for a conversation.
    pub fn usage_total(&self, conversation_id: &str) -> (u64, u64, f64) {
        core_registry::cost::usage_total(&self.c(), conversation_id)
    }
}

