//! Grouper wire protocol.
//!
//! Every device connects to the hub with an outbound WebSocket at [`CONNECT_PATH`],
//! authenticating with `Authorization: Bearer <device-token>` on the upgrade request.
//! Frames are JSON text messages: devices send [`NodeMessage`], the hub sends [`HubMessage`].
//!
//! Tool calls travel hub → device over the device's own connection, so devices never
//! need to accept inbound connections. Each device is an MCP server and the hub its
//! MCP client: JSON-RPC rides inside [`NodeMessage::Mcp`] and [`HubMessage::Mcp`]
//! (see the `tunnel` feature for the rmcp transport).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(feature = "tunnel")]
pub mod tunnel;

/// Bumped on any breaking change to the frames below.
pub const PROTOCOL_VERSION: u32 = 7;

/// WebSocket endpoint for devices, relative to the hub's base URL.
pub const CONNECT_PATH: &str = "/v1/connect";

/// WebSocket endpoint streaming conversation [`Event`]s to clients.
pub const EVENTS_PATH: &str = "/v1/events";

/// How often a device sends [`NodeMessage::Ping`].
pub const PING_INTERVAL_SECS: u64 = 20;

/// The hub drops a connection that has been silent for this long.
pub const IDLE_TIMEOUT_SECS: u64 = 60;

/// Maximum incoming WebSocket message size accepted by the hub and clients (16 MB).
/// Fits an 8 MB base64-encoded hand-over file plus framing overhead.
pub const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Something a device can do for the orchestrator.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Capability {
    /// Tool name, valid for every provider and for MCP (see [`valid_tool_name`]),
    /// e.g. `mac_info`, `codex__codex_chat`. No dots.
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's arguments (an object schema).
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
}

/// The input schema of a tool that takes no arguments: `{"type":"object","properties":{}}`.
pub fn default_input_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {}})
}

/// Tool names every provider and MCP accept: `^[a-zA-Z0-9_-]{1,64}$`.
pub fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A tool's name and description as carried in [`DeviceInfo`] (presence and
/// `GET /v1/devices`). Input schemas are omitted to keep presence small; fetch
/// `GET /v1/tools` ([`ToolInfo`]) when schemas are needed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolSummary {
    pub name: String,
    pub description: String,
}

/// A device as the hub lists it: one machine, however many credentials (tokens) it holds.
/// `id` is the credential threads run on (its node), and `aliases` are the machine's other
/// credential ids, so any id the hub ever handed out still finds its machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    /// `macos`, `ios`, `windows`, `linux`, …
    pub platform: String,
    pub online: bool,
    /// Capabilities reported on the device's latest connection (names and descriptions only).
    pub capabilities: Vec<ToolSummary>,
    /// Unix seconds when the device was last heard from, if ever.
    pub last_seen: Option<u64>,
    /// Scoped folders the device last reported (names and modes, never paths).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<FolderInfo>,
    /// Whether the device's latest connection advertised opted-in subscription usage
    /// probes. Kept after it disconnects, so an offline device still shows it.
    #[serde(default)]
    pub usage_probes: bool,
    /// The probe providers (`claude`, `codex`, `grok`, `antigravity`) that connection
    /// advertised. Empty when `usage_probes` is false.
    #[serde(default)]
    pub usage_probe_providers: Vec<String>,
    /// Ids of the machine's other credentials (an app's sign-in next to its node). Left out when
    /// the machine has just one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Whether any of the machine's credentials is an admin token.
    #[serde(default)]
    pub admin: bool,
    /// Whether threads can run on the machine (it has a node credential). False for a phone
    /// that only signs in. An older hub doesn't say, so this reads false there.
    #[serde(default)]
    pub runs_threads: bool,
}

/// What threads may do in a device's scoped folder.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FolderMode {
    Read,
    ReadWrite,
}

impl FolderMode {
    /// `read`/`ro`/`r` or `read_write`/`rw`/`read-write`, any case.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" | "ro" | "r" | "read_only" | "read-only" => Some(Self::Read),
            "read_write" | "rw" | "read-write" | "readwrite" => Some(Self::ReadWrite),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadWrite => "read_write",
        }
    }
}

/// A scoped folder as a device reports it to the hub: a named root the user allowed
/// on that device, reached by threads as `@<name>/<path>`. The real path stays on the device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FolderInfo {
    pub name: String,
    pub mode: FolderMode,
}

/// Folder names: `^[A-Za-z0-9_-]{1,32}$`, matched case-insensitively.
pub fn valid_folder_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Key in the device MCP server's `initialize` result `_meta` carrying its
/// [`FolderInfo`] list.
pub const FOLDERS_META_KEY: &str = "grouper/folders";

/// Key in the device MCP server's `initialize` result `_meta` advertising opted-in
/// read-only subscription usage probes (e.g. `["claude", "codex"]`).
pub const USAGE_PROBES_META_KEY: &str = "grouper/usage_probes";

/// Device MCP tools only the hub calls (never listed, never offered to threads):
/// list a thread's workspace (`{thread_id}`), read one file from it (`{thread_id, path}`),
/// and probe local subscription usage (`{providers?: ["claude", "codex"]}`).
pub const WORKSPACE_LIST_TOOL: &str = "grouper_workspace_list";
pub const WORKSPACE_READ_TOOL: &str = "grouper_workspace_read";
pub const USAGE_PROBE_TOOL: &str = "grouper_usage_probe";
/// Largest workspace file the hub fetches from a device.
pub const MAX_WORKSPACE_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// One file in a thread's workspace (`path` uses `/`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceFile {
    pub path: String,
    pub size: u64,
}

/// `GET /v1/threads/{id}/files`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceListing {
    pub thread_id: String,
    /// Where the files are: the thread's device, or `hub`.
    pub device_id: String,
    pub files: Vec<WorkspaceFile>,
    /// More files exist than were listed.
    #[serde(default)]
    pub truncated: bool,
}

/// Host capability metadata reported by a node in [`NodeMessage::Hello`].
/// Tells the hub whether this install can become the hub, its version, disk headroom,
/// and whether `cloudflared` is installed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NodeHostInfo {
    pub can_host: bool,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(default)]
    pub cloudflared: bool,
}

/// Sign-in state of a CLI harness on a device, derived locally from credential file
/// presence and expiry. Tokens and secret values never leave the device.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HarnessSignIn {
    SignedIn,
    Expired,
    NotSignedIn,
}

impl HarnessSignIn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignedIn => "signed_in",
            Self::Expired => "expired",
            Self::NotSignedIn => "not_signed_in",
        }
    }

    pub fn is_signed_in(self) -> bool {
        matches!(self, Self::SignedIn)
    }
}

/// Capabilities of an installed CLI harness on a device.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HarnessCapabilities {
    /// Can act as a project-chat orchestrator via MCP (tool confinement + session resume).
    #[serde(default)]
    pub can_orchestrate: bool,
    /// Supports resuming a continuous session across turns.
    #[serde(default)]
    pub supports_resume: bool,
    /// Supports connecting to external MCP servers.
    #[serde(default)]
    pub supports_mcp: bool,
}

/// One model reported for an installed CLI harness.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// Scan result for one CLI harness detected on a device.
/// Contains CLI identifiers, sign-in state, capabilities and model IDs only — never tokens.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DetectedHarness {
    /// Canonical harness slug (`claude-code`, `codex`, `antigravity`, `grok`, `hermes`, `pi`, `opencode`).
    pub harness: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub sign_in: HarnessSignIn,
    /// Command to run on the device to authenticate when `sign_in != SignedIn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    #[serde(default)]
    pub capabilities: HarnessCapabilities,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<HarnessModel>,
}

/// Token counts reported by a CLI harness for one turn.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HarnessUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl HarnessUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
}

/// Device → hub.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMessage {
    /// Must be the first frame on a new connection. The device's tools are listed
    /// over MCP (`tools/list`) once the hub has welcomed it.
    Hello {
        protocol_version: u32,
        client_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<NodeHostInfo>,
    },
    /// One MCP JSON-RPC message from the device's MCP server to the hub's client.
    Mcp { message: Value },
    /// Ask the hub to relay a model call to the device named by the provider's
    /// `options.via_device`. Used by a thread running on a different device.
    ModelRequest { call_id: String, thread_id: String, provider_id: String, request: Value },
    /// A streamed model delta from this device when it is hosting the provider.
    ModelDelta { call_id: String, delta: Value },
    /// The final model response, or an error, from this provider host.
    ModelResponse {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Cancel a relayed model call previously requested by this device.
    ModelCancel { call_id: String },
    Ping,
    /// Something happened in a thread running on this device.
    ThreadEvent { thread_id: String, event: AgentEvent },
    ThreadFinished { thread_id: String, ok: bool, summary: String },
    /// A thread wants to run a tool that needs the user's approval.
    ApprovalRequest { approval_id: String, thread_id: String, tool: String, input: Value, reason: String },
    /// A thread needs something from the orchestrator (often another device's data).
    AskOrchestrator { thread_id: String, question: String },
    /// A harness thread's CLI session id, so a later message resumes the same session.
    /// Older hubs ignore an unknown frame; the device also keeps the id until the thread ends.
    ThreadHarnessSession { thread_id: String, session_id: String },
    /// Offline hand-over: acknowledgement for one [`HubMessage::WorkspaceFile`].
    WorkspaceFileResult {
        thread_id: String,
        path: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Hub move: progress or acknowledgement from the target node.
    HubMoveStatus {
        move_id: String,
        /// `copying`, `ready`, `switched`, or `failed`.
        stage: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress_pct: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Optional direct URL where the new hub is reachable (for LAN/local confirmation).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_url: Option<String>,
    },
    /// CLI harnesses detected on this device, sent on connect and whenever the scan changes.
    /// Carries CLI names, sign-in states, capabilities and model lists only; never tokens.
    HarnessReport {
        harnesses: Vec<DetectedHarness>,
    },
    /// A standard-chat harness turn completed on this device.
    HarnessFinished {
        conversation_id: String,
        text: String,
        session_id: String,
        #[serde(default)]
        usage: HarnessUsage,
    },
    /// A standard-chat harness turn failed on this device.
    HarnessFailed {
        conversation_id: String,
        error: String,
    },
    /// Ephemeral live context from this device (active workspace, git repo/branch, local models).
    ContextUpdate {
        context: DeviceContext,
    },
}

/// Hub → device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubMessage {
    Welcome {
        device_id: String,
        device_name: String,
        hub_version: String,
        protocol_version: u32,
    },
    /// Full device list, sent on connect and whenever any device comes or goes.
    Presence { devices: Vec<DeviceInfo> },
    /// One MCP JSON-RPC message from the hub's MCP client to the device's server
    /// (`initialize`, `tools/list`, `tools/call`, `notifications/cancelled`, …).
    Mcp { message: Value },
    /// Run a model call on this provider-hosting device. `request` is a serialized
    /// `providers::Request`; the device streams `ModelDelta` then `ModelResponse`.
    ModelRequest { call_id: String, provider_id: String, request: Value },
    /// A streamed delta relayed back to a non-host device thread.
    ModelDelta { call_id: String, delta: Value },
    /// The final response (serialized `providers::Response`) or error relayed back
    /// to a non-host device thread.
    ModelResponse {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Stop work on a model call hosted by this device.
    ModelCancel { call_id: String },
    Pong,
    /// Ask the device to immediately rescan installed CLI harnesses and report back.
    RescanHarnesses,
    Error { message: String },
    /// The account's providers and keys, sent on connect and whenever they change.
    Providers { providers: Vec<ProviderConfig> },
    /// Run a subagent thread on this device.
    StartThread { spec: Box<ThreadSpec> },
    /// A message for a running thread, from the orchestrator or the user.
    ThreadInput { thread_id: String, from: String, text: String },
    StopThread { thread_id: String },
    ApprovalResult {
        approval_id: String,
        approved: bool,
        /// Set when the hub denied the call because nobody answered in time.
        /// Older devices ignore the field and treat it as an ordinary denial.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Offline hand-over: a file the hub prepared for a thread while this device was
    /// away. Write it into that thread's workspace (`path` is workspace-relative, with
    /// `/`) before the thread's `StartThread`, which follows on the same connection.
    WorkspaceFile { thread_id: String, path: String, content_base64: String },
    /// Hub move: offer a one-time ticket to the target node so it can download the
    /// snapshot (`GET /v1/hub/move/{ticket}/snapshot`) and fetch encrypted secrets.
    HubMoveOffer {
        move_id: String,
        ticket: String,
        target_device_id: String,
        current_epoch: u64,
        snapshot_bytes: u64,
        snapshot_sha256: String,
    },
    /// Hub move: tell the target node to commit the switch (`hub_device_id` -> target,
    /// `epoch` -> `new_epoch`) while the old hub stops serving.
    HubMoveCommit {
        move_id: String,
        ticket: String,
        target_device_id: String,
        new_epoch: u64,
    },
    /// Hub move: cancel an in-progress move so the target discards its staging folder.
    HubMoveAbort {
        move_id: String,
        reason: String,
    },
    /// Run one turn of a CLI harness for a standard chat, or for a project chat whose
    /// orchestrator is a confinable harness. `session_id` is `None` on the first harness
    /// turn in a chat and `Some` on subsequent turns so the harness resumes its own
    /// continuous session. `mcp`, `allowed_tools` and `system_prompt` are set only for
    /// an orchestrator turn; older peers ignore them and frames without them still decode.
    HarnessTurn {
        conversation_id: String,
        agent: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        message: String,
        /// Loopback MCP endpoint the harness orchestrator must call. Absent for a standard chat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp: Option<HarnessMcp>,
        /// Tool names the harness may use (`mcp__grouper__*`). Empty for a standard chat.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_tools: Vec<String>,
        /// Appended to the harness's own prompt for an orchestrator turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        /// Optional reasoning/thinking effort level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Claude Code-only `--ultracode` toggle.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ultracode: bool,
    },
}

/// Per-turn attachment that points a harness orchestrator at the hub's loopback MCP server.
/// The bearer token is a secret: debug output redacts it, and callers must not log it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct HarnessMcp {
    pub url: String,
    pub bearer_token: String,
}

impl std::fmt::Debug for HarnessMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessMcp").field("url", &self.url).field("bearer_token", &"[redacted]").finish()
    }
}

/// A tool definition as models see it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// One of the account's model providers. `api_key` is only sent to devices.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProviderConfig {
    /// Account-chosen id, e.g. `anthropic`, `openrouter`.
    pub id: String,
    /// `anthropic`, `openai` (any OpenAI-compatible endpoint) or `scripted` (tests).
    pub kind: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    /// Kind-specific options, e.g. `{"max_tokens_field": "max_completion_tokens"}`,
    /// `{"script": "/path/to/script.json"}`, or `{"via_device": "Gaming PC"}`.
    /// With `via_device`, `base_url` is interpreted on that device and all other
    /// nodes reach it through the device's outbound hub connection.
    #[serde(default)]
    pub options: Value,
}

impl ProviderConfig {
    /// Device id or name that hosts this provider, if configured.
    pub fn via_device(&self) -> Option<&str> {
        self.options.get("via_device").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    }

    /// A copy suitable for constructing the provider on its hosting device.
    pub fn without_via_device(&self) -> Self {
        let mut config = self.clone();
        if let Some(options) = config.options.as_object_mut() {
            options.remove("via_device");
        }
        config
    }
}

/// How a tool call on a device is gated.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Every call waits for the user's approval.
    Manual,
    /// Runs unless the call hits a risk rule, then asks.
    Auto,
    /// Always runs.
    Bypass,
}

impl Permission {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "manual" => Some(Self::Manual),
            "auto" => Some(Self::Auto),
            "bypass" => Some(Self::Bypass),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Bypass => "bypass",
        }
    }
    /// Starting level for a newly seen tool: Auto for workspace file tools and for
    /// the tools of the CLI-agent MCP servers ([`AGENT_MCP_SERVERS`]), Manual for
    /// everything else (other MCP tools included).
    pub fn default_for(tool: &str) -> Self {
        let agent = mcp_server_of(tool).is_some_and(|s| AGENT_MCP_SERVERS.contains(&s));
        if FILE_TOOLS.contains(&tool) || agent { Self::Auto } else { Self::Manual }
    }
}

/// Tools that only touch the thread's own workspace folder.
pub const FILE_TOOLS: &[&str] = &["read_file", "write_file", "list_files"];

/// Separator between an MCP server's name and its tool's: `codex__codex_chat`.
pub const MCP_SEPARATOR: &str = "__";

/// The subagent-chat servers that run CLI agents (and its catalog). Their tools start on Auto.
pub const AGENT_MCP_SERVERS: &[&str] =
    &["hermes", "antigravity", "claude-code", "codex", "pi", "opencode", "cursor", "grok", "catalog"];

/// The server part of an MCP host tool name (`codex` for `codex__codex_chat`).
pub fn mcp_server_of(tool: &str) -> Option<&str> {
    tool.split_once(MCP_SEPARATOR).map(|(server, _)| server).filter(|s| !s.is_empty())
}

/// Default time an MCP host tool may run, unless its `timeout_seconds` argument says otherwise.
pub const MCP_DEFAULT_TIMEOUT_SECS: u64 = 600;
/// Longest time an MCP host tool may run.
pub const MCP_MAX_TIMEOUT_SECS: u64 = 1800;
/// Added on top of a tool's own timeout before the device gives up on it.
pub const MCP_GRACE_SECS: u64 = 30;

/// How long a device waits for one of its MCP servers' tools: the call's
/// `timeout_seconds` argument (default 600 s, at most 1,800 s) plus a grace period.
/// The hub waits [`MCP_GRACE_SECS`] longer still, so the device's answer arrives first.
pub fn mcp_call_timeout(args: &Value) -> std::time::Duration {
    let asked = args.get("timeout_seconds").and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)));
    let secs = asked.unwrap_or(MCP_DEFAULT_TIMEOUT_SECS).clamp(1, MCP_MAX_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs + MCP_GRACE_SECS)
}

/// A thread that runs as a CLI harness session instead of the API agent loop.
///
/// Older hubs omit [`ThreadSpec::harness`]. Devices treat a missing field as an API thread.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessThread {
    /// Canonical harness slug (`claude-code`, `codex`, …).
    pub agent: String,
    /// The harness's own model name, not the registry id.
    pub model: String,
    /// CLI session to resume. Absent on the first start; set when the hub restarts
    /// the thread from the session the device reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// Everything a device needs to run a subagent thread.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ThreadSpec {
    pub thread_id: String,
    pub conversation_id: String,
    pub title: String,
    pub provider_id: String,
    pub model: String,
    pub system: String,
    /// The brief, rendered as the thread's first user message.
    pub brief: String,
    pub permissions: HashMap<String, Permission>,
    pub max_turns: u32,
    /// The device's name as the hub knows it, for approval reasons (`writes to @docs on Laptop`).
    #[serde(default)]
    pub device_name: String,
    /// How long `ask_orchestrator` waits, in seconds. Missing on a spec from an older
    /// hub means [`DEFAULT_ASK_TIMEOUT_SECS`], so those devices keep today's 30 minutes.
    /// `null` waits forever.
    #[serde(default = "default_ask_timeout_secs")]
    pub ask_timeout_secs: Option<u64>,
    /// Other free models on the same provider, tried in order when `model` is rate limited
    /// or unavailable. Empty for paid models. Older hubs don't send it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_models: Vec<String>,
    /// When set, the device runs this CLI harness instead of the API agent loop.
    /// Missing on a spec from an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessThread>,
}

/// How long `ask_orchestrator` waits when the account hasn't changed it.
pub const DEFAULT_ASK_TIMEOUT_SECS: u64 = 30 * 60;

fn default_ask_timeout_secs() -> Option<u64> {
    Some(DEFAULT_ASK_TIMEOUT_SECS)
}

/// What an agent loop did, reported as it happens.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// The model's full text for one turn, once the turn is complete.
    Text { text: String },
    /// A piece of text as the model generates it. The same text arrives again in
    /// the turn's [`AgentEvent::Text`], so a client that missed deltas loses nothing.
    TextDelta { text: String },
    ToolCall { call_id: String, name: String, input: Value },
    ToolResult { call_id: String, name: String, ok: bool, output: String },
    Usage {
        provider_id: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    },
    Notice { text: String },
}

/// One entry in a conversation's event log.
///
/// Streamed text ([`EventBody::AssistantDelta`], and [`EventBody::ThreadActivity`]
/// carrying [`AgentEvent::TextDelta`]) is live-only: it reaches clients on the event
/// stream but is never stored, so it has `seq` 0 and doesn't appear in history.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Event {
    /// Position in the conversation's log; 0 for live-only events.
    pub seq: i64,
    pub conversation_id: String,
    pub thread_id: Option<String>,
    pub ts: u64,
    #[serde(flatten)]
    pub body: EventBody,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventBody {
    UserMessage { text: String },
    AssistantMessage { text: String },
    /// Part of an assistant message as it streams (live only, never stored). The
    /// complete text follows as an [`EventBody::AssistantMessage`].
    AssistantDelta { text: String },
    ThreadStarted { title: String, device_id: String, model: String, reason: Option<String>, brief: String },
    ThreadActivity { event: AgentEvent },
    ThreadInput { from: String, text: String },
    ThreadFinished { status: String, summary: String },
    /// The thread's device is offline (it was when the thread started, or it
    /// disconnected mid-thread). The thread waits for it; meanwhile the hub works
    /// towards a checkpoint in its own workspace.
    ThreadWaiting { device_id: String, reason: String },
    /// The hub's part of a waiting thread reached its checkpoint: `summary` is its
    /// checkpoint report. The thread keeps waiting for `device_id`.
    ThreadCheckpoint { device_id: String, summary: String },
    /// The device is back: the hub copied `files` from its workspace (and left out
    /// `skipped`, with reasons) and the thread continues there with `brief`.
    ThreadHandedOver { device_id: String, files: Vec<String>, skipped: Vec<String>, brief: String },
    ApprovalRequested { approval_id: String, device_id: String, tool: String, input: Value, reason: String },
    ApprovalResolved {
        approval_id: String,
        approved: bool,
        /// Set when resolved without an owner click: `"timeout"`, `"timeout_stop"`, or `"dropped"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The orchestrator finished a turn; it wakes again on the next message or thread result.
    TurnFinished { running_threads: u32 },
    Error { message: String },
    /// Estimated spend crossed the warning fraction of a budget (see [`Limits`]): once per
    /// `scope` (`thread`, `conversation` or `daily`) and period. Amounts are USD.
    BudgetWarning { scope: String, spent: f64, limit: f64 },
    /// A device connected, disconnected, or updated its tool list (live only, seq 0, never stored).
    DevicePresence {
        device_id: String,
        online: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<DeviceInfo>,
    },
    /// Hub move progress (live only, seq 0, never stored).
    HubMoveProgress {
        move_id: String,
        /// `idle`, `preparing`, `copying`, `switching`, `done`, or `rolled_back`.
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_device_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress_pct: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// `POST /v1/chat`
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatRequest {
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// `project` (orchestrator + threads, the default) or `standard` (one model).
    #[serde(default)]
    pub mode: Option<String>,
    pub text: String,
    /// Registry id for this conversation's orchestrator or standard model.
    /// Applied on the conversation's first message. Change it later with
    /// `POST /v1/conversations/{id}/model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning/thinking effort level (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Claude Code-only `--ultracode` toggle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatResponse {
    pub conversation_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConversationInfo {
    pub id: String,
    pub mode: String,
    pub title: String,
    pub created: u64,
    /// Registry id used instead of the role default, when this conversation has one.
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning/thinking effort level (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Claude Code-only `--ultracode` toggle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ThreadInfo {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    pub device_id: String,
    pub model: String,
    /// `running`, `waiting_device` (its device is offline; see
    /// [`EventBody::ThreadWaiting`]), `done`, `failed` or `stopped`.
    pub status: String,
    /// Why it runs where it does, when that isn't its natural device.
    pub reason: Option<String>,
    pub summary: Option<String>,
    pub created: u64,
    pub finished: Option<u64>,
    /// The user's current rating (`1` = up, `-1` = down), when rated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<i64>,
}

/// A pending tool approval waiting for the user (`GET /v1/approvals`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PendingApproval {
    pub approval_id: String,
    pub device_id: String,
    pub thread_id: String,
    pub conversation_id: String,
    pub tool: String,
    pub input: Value,
    pub reason: String,
    /// Unix seconds when the approval was requested.
    pub requested_at: u64,
    /// Approval timeout in seconds, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Unix seconds when the approval times out, if a timeout is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_at: Option<u64>,
    /// What happens when the timeout elapses (`deny` or `stop`), when a timeout is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_action: Option<ApprovalTimeoutAction>,
}

/// One active browser session on the hub (`GET /v1/sessions`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// Opaque session identifier (SHA-256 hash of the session cookie; never the cookie itself).
    pub id: String,
    pub device_id: String,
    pub device_name: String,
    pub admin: bool,
    pub created: u64,
    pub last_used: u64,
    pub expires: u64,
    /// Whether this session authenticates the current request.
    pub current: bool,
}

fn default_true() -> bool {
    true
}

/// A row of the tool registry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolInfo {
    pub device_id: String,
    pub name: String,
    pub description: String,
    pub permission: Permission,
    /// Whether the device offered this tool in its latest `tools/list`.
    #[serde(default = "default_true")]
    pub available: bool,
    /// JSON Schema for the tool's arguments (an object schema).
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
}

fn default_model_kind() -> String {
    "api".into()
}

fn default_model_source() -> String {
    "manual".into()
}

fn default_price_source() -> String {
    "manual".into()
}

fn default_model_tools() -> String {
    "unknown".into()
}

/// A row of the model registry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelEntry {
    /// Account-chosen id, e.g. `opus`, `free-llama`.
    pub id: String,
    pub provider_id: String,
    /// The provider's model name, e.g. `claude-opus-5-5`.
    pub model: String,
    /// USD per million tokens.
    #[serde(default)]
    pub input_price: f64,
    #[serde(default)]
    pub output_price: f64,
    /// USD per million tokens read from the provider's prompt cache.
    #[serde(default)]
    pub cache_read_price: Option<f64>,
    /// USD per million tokens written to the provider's prompt cache.
    #[serde(default)]
    pub cache_write_price: Option<f64>,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub use_cases: String,
    #[serde(default)]
    pub free: bool,
    /// Roles this model is the default for: `orchestrator`, `standard`, `thread`.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Runs on your own hardware, for privacy routing (`require: local` rules). A model
    /// whose provider's base_url is localhost, 127.0.0.1, ::1 or `*.local` counts as
    /// local even without this flag.
    #[serde(default)]
    pub local: bool,
    /// Input modalities from the provider's model card, e.g. `text`, `image`.
    /// Empty until a catalog import sets them.
    #[serde(default)]
    pub modalities: Vec<String>,
    /// Model kind: `"api"` (default) or `"harness"`.
    #[serde(default = "default_model_kind")]
    pub kind: String,
    /// Hosting device id for harness models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// For harness models: whether the harness can orchestrate a project chat via MCP
    /// (requires tool confinement and continuous session resume).
    #[serde(default)]
    pub can_orchestrate: bool,
    /// How this row was registered: `"manual"` (default) or `"auto"`.
    #[serde(default = "default_model_source")]
    pub source: String,
    /// Hidden models are skipped by role defaults, routing and pickers, while staying
    /// in the table so past threads, usage and outcome stats still resolve them.
    #[serde(default)]
    pub hidden: bool,
    /// Why this row is hidden: `"gone"` (dropped from provider listings) or `"user"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_reason: Option<String>,
    /// Unix seconds when a provider sync last saw this model, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    /// Human-readable display name from the provider, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Where prices came from (`"manual"`, `"catalog"`, `"table"`, `"api"`, `"none"`, …).
    #[serde(default = "default_price_source")]
    pub price_source: String,
    /// Tool-calling support: `"yes"`, `"no"`, or `"unknown"`.
    #[serde(default = "default_model_tools")]
    pub tools: String,
}

impl Default for ModelEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider_id: String::new(),
            model: String::new(),
            input_price: 0.0,
            output_price: 0.0,
            cache_read_price: None,
            cache_write_price: None,
            context_window: 0,
            use_cases: String::new(),
            free: false,
            roles: Vec::new(),
            local: false,
            modalities: Vec::new(),
            kind: default_model_kind(),
            device_id: None,
            can_orchestrate: false,
            source: default_model_source(),
            hidden: false,
            hidden_reason: None,
            last_seen: None,
            display_name: None,
            price_source: default_price_source(),
            tools: default_model_tools(),
        }
    }
}

impl ModelEntry {
    /// Whether this row represents a device-hosted CLI harness rather than an API model.
    pub fn is_harness(&self) -> bool {
        self.kind == "harness"
    }
}

/// `POST /v1/models/import`. Pull one model from the provider's catalog.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelImportRequest {
    pub provider: String,
    /// The provider's model name, e.g. `anthropic/claude-sonnet-4`.
    pub model: String,
    /// Registry id. Derived from `model` when omitted.
    #[serde(default)]
    pub id: Option<String>,
    /// Roles this model becomes the default for. Omitted keeps the current roles
    /// (none, on a new row).
    #[serde(default)]
    pub roles: Option<Vec<String>>,
    /// When omitted, a new row is not local and an existing row keeps its flag.
    #[serde(default)]
    pub local: Option<bool>,
    /// Run the built-in probe suite after importing. Off by default (probes spend tokens).
    #[serde(default)]
    pub probe: bool,
}

/// Result of one deterministic probe task (`POST /v1/models/{id}/probe`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProbeResult {
    /// Short probe id, e.g. `code`, `writing`, `research`, `data`, `tool_use`.
    pub id: String,
    /// Registry task type recorded on the outcome row.
    pub task_type: String,
    pub passed: bool,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    /// Deterministic grader summary or provider error.
    pub detail: String,
}

/// Summary of running the built-in probe suite against one model (`POST /v1/models/{id}/probe`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProbeReport {
    pub model_id: String,
    pub passed: usize,
    pub total: usize,
    pub total_latency_ms: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub results: Vec<ProbeResult>,
    /// Pending use-case proposal created or updated from these results, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_text: Option<String>,
    /// Set when the suite stopped early (for example, after hitting the daily budget).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_reason: Option<String>,
}

/// Saved registry row plus the use-case proposal waiting for confirmation, if one was drafted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelImportResult {
    pub model: ModelEntry,
    #[serde(default)]
    pub proposal_id: Option<i64>,
    /// Probe results when `probe: true` was requested on import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeReport>,
    /// Why probing did not complete after the model was imported, if `probe: true` failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
}

/// Aggregated metered usage returned by `GET /v1/usage`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageTotal {
    /// The day, provider, model, conversation or thread represented by this row.
    pub key: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost: f64,
}

impl UsageTotal {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
}

/// A provider-reported usage, spend or balance observation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSnapshot {
    pub account: String,
    pub provider: String,
    pub kind: String,
    pub window: String,
    /// The provider's own name for a window's scope (Antigravity group, Grok product). Max 64 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Opaque fingerprint of the subscription account the reading came from (same account on two
    /// devices -> same value). Hex of the first 16 bytes of SHA-256("grouper-sub-account:" + provider + ":" + stable account id). Never the raw id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default)]
    pub used_pct: Option<f64>,
    #[serde(default)]
    pub used_amount: Option<f64>,
    #[serde(default)]
    pub limit_amount: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub resets_at: Option<u64>,
    pub source: String,
    #[serde(default)]
    pub device_id: Option<String>,
    pub fetched_at: u64,
}

/// One provider's result from the internal device [`USAGE_PROBE_TOOL`] call.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageProbeEntry {
    /// Canonical provider name (`claude`, `codex`).
    pub provider: String,
    /// `ok`, `not_signed_in`, `expired`, or `unavailable`.
    pub status: String,
    /// Human-readable status detail when `status != "ok"` (never contains tokens or secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Normalized snapshots when `status == "ok"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshots: Vec<UsageSnapshot>,
}

/// JSON payload returned by the internal device [`USAGE_PROBE_TOOL`] call.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageProbeResponse {
    pub results: Vec<UsageProbeEntry>,
}

/// What the hub does when [`Limits::approval_timeout_secs`] elapses.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalTimeoutAction {
    /// Resolve the approval as denied. The thread keeps going.
    #[default]
    Deny,
    /// Resolve the approval as denied and stop the thread.
    Stop,
}

impl ApprovalTimeoutAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Stop => "stop",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deny" => Some(Self::Deny),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }
}

/// Account limits (`GET`/`PUT /v1/limits`). `PUT` takes a JSON object with only the
/// keys to change; `null` turns one off.
///
/// Spending caps, running-thread caps and `approval_timeout_secs` are off (`None`)
/// until set. `ask_timeout_secs` defaults to [`DEFAULT_ASK_TIMEOUT_SECS`]; `None`
/// waits forever. `approval_timeout_action` defaults to deny.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Threads running at once across the account (hub parts of threads waiting for
    /// their device count too).
    #[serde(default)]
    pub max_running_threads: Option<u32>,
    /// Threads running at once on any one device (the hub included).
    #[serde(default)]
    pub max_running_threads_per_device: Option<u32>,
    /// Default cap for one thread. `start_thread` may ask for less, never more.
    #[serde(default)]
    pub thread_budget_usd: Option<f64>,
    /// Cap for one conversation: its orchestrator (or standard chat) and its threads.
    #[serde(default)]
    pub conversation_budget_usd: Option<f64>,
    /// Cap for all usage in one UTC day.
    #[serde(default)]
    pub daily_budget_usd: Option<f64>,
    /// Warn when spend reaches this fraction of a budget. `None` means [`DEFAULT_WARN_AT_FRACTION`].
    #[serde(default)]
    pub warn_at_fraction: Option<f64>,
    /// How long a pending approval waits, in seconds. `None` (the default) waits until
    /// the user answers or the thread stops.
    #[serde(default)]
    pub approval_timeout_secs: Option<u64>,
    /// What happens when [`Self::approval_timeout_secs`] elapses. `deny` (the default)
    /// leaves the thread running; `stop` stops it.
    #[serde(default)]
    pub approval_timeout_action: ApprovalTimeoutAction,
    /// How long `ask_orchestrator` waits, in seconds. `None` waits forever. Absent
    /// means [`DEFAULT_ASK_TIMEOUT_SECS`].
    #[serde(default = "default_ask_timeout_secs")]
    pub ask_timeout_secs: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_running_threads: None,
            max_running_threads_per_device: None,
            thread_budget_usd: None,
            conversation_budget_usd: None,
            daily_budget_usd: None,
            warn_at_fraction: None,
            approval_timeout_secs: None,
            approval_timeout_action: ApprovalTimeoutAction::Deny,
            ask_timeout_secs: default_ask_timeout_secs(),
        }
    }
}

pub const DEFAULT_WARN_AT_FRACTION: f64 = 0.8;

/// The keys of [`Limits`], as `PUT /v1/limits` and `grouper limits set` take them.
pub const LIMIT_KEYS: &[&str] = &[
    "max_running_threads",
    "max_running_threads_per_device",
    "thread_budget_usd",
    "conversation_budget_usd",
    "daily_budget_usd",
    "warn_at_fraction",
    "approval_timeout_secs",
    "approval_timeout_action",
    "ask_timeout_secs",
];

/// Response of `GET`/`PUT /v1/limits`: the settings and where things stand.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LimitsReport {
    pub limits: Limits,
    /// The warning fraction in force.
    pub warn_at_fraction: f64,
    /// Estimated spend so far in the current UTC day.
    pub spent_today_usd: f64,
    /// Unix seconds when the daily budget resets (next 00:00 UTC).
    pub day_resets_at: u64,
    /// Threads counted against `max_running_threads` now.
    pub running_threads: u32,
}

/// `GET /v1/hub`: who this hub is. Public; nothing private in it. `hub_id` is random,
/// made once per hub database, so a client cache can tell two hubs apart. `account` is the
/// Google owner's email (or `null` when unclaimed), `hub_device_id` names the device row
/// currently acting as the hub, and `epoch` rises whenever `hub_device_id` changes.
/// `key_sha256` carries the hex SHA-256 of the hub's identity key when one exists; no
/// identity key exists yet (arrives with LAN TLS), so it is omitted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HubInfo {
    pub hub_id: String,
    pub hub_version: String,
    pub protocol_version: u32,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub hub_device_id: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_sha256: Option<String>,
}

/// A provider as listed to clients (keys never leave the hub this way).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProviderInfo {
    pub id: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub has_key: bool,
    /// Device id or name that hosts the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_device: Option<String>,
    /// Kind-specific non-secret options (API keys never leave the hub here).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub options: Value,
    /// Key colour, one of [`KEY_COLORS`]. Stored on the hub, never part of [`ProviderConfig`],
    /// so a full provider `PUT` keeps it. Harness providers have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// The ten key colours, in the order auto-assignment takes them (`docs/usage-tab-spec.md` 4.4).
pub const KEY_COLORS: [&str; 10] =
    ["teal", "purple", "orange", "pink", "blue", "green", "amber", "rose", "indigo", "cyan"];

/// The canonical (lower-case) key colour named by `name`, ignoring case and surrounding space.
pub fn parse_key_color(name: &str) -> Option<&'static str> {
    let name = name.trim();
    KEY_COLORS.iter().copied().find(|color| color.eq_ignore_ascii_case(name))
}

/// Counts and cost for one slice of metered usage: [`UsageTotal`] without its key.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct UsageTotals {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost: f64,
}

/// One model used through a key in `GET /v1/usage/summary`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSummaryModel {
    /// The provider's model string as recorded with the call.
    pub model: String,
    /// Registry display name, else the model string.
    pub name: String,
    pub free: bool,
    pub local: bool,
    /// False when the registry entry has no price and is neither free nor local.
    pub priced: bool,
    pub totals: UsageTotals,
}

/// One API key (provider) in `GET /v1/usage/summary`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSummaryKey {
    pub provider: String,
    /// Provider kind (`anthropic`, `openai`, …), or `unknown` for a removed provider.
    pub kind: String,
    /// Key colour name; `None` (JSON `null`) for a removed provider.
    pub color: Option<String>,
    pub local: bool,
    pub removed: bool,
    pub totals: UsageTotals,
    pub models: Vec<UsageSummaryModel>,
}

/// Subscription-billed usage of one harness provider in `GET /v1/usage/summary`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSummarySubscription {
    /// Harness provider id, `<harness>@<device_id>`.
    pub provider: String,
    /// Probe provider name the readings use (`claude`, `codex`, `grok`, `antigravity`),
    /// or the harness slug when it has no probe.
    pub harness: String,
    pub device_id: Option<String>,
    pub totals: UsageTotals,
}

/// `GET /v1/usage/summary`: one call for the Usage tab's donut and key list.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSummary {
    pub since: u64,
    pub until: u64,
    /// Metered API usage only (`billing = 'api'`).
    pub total: UsageTotals,
    /// API calls in range whose model has no price set.
    pub unpriced_calls: u64,
    pub keys: Vec<UsageSummaryKey>,
    pub subscriptions: Vec<UsageSummarySubscription>,
}

/// Body of `POST /v1/devices/{id}/call`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCallRequest {
    pub tool: String,
    /// Any JSON value; sent to the device JSON-encoded.
    #[serde(default)]
    pub args: serde_json::Value,
}

/// Response of `POST /v1/devices/{id}/call`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCallResponse {
    pub ok: bool,
    pub output: String,
}

/// Turn a hub base URL (`https://hub.example.com`) into its WebSocket URL.
pub fn connect_url(base: &str) -> Result<String, String> {
    let base = base.trim_end_matches('/');
    let rest = if let Some(r) = base.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = base.strip_prefix("http://") {
        format!("ws://{r}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_string()
    } else {
        return Err(format!("hub URL must start with http(s):// or ws(s)://, got {base:?}"));
    };
    Ok(format!("{rest}{CONNECT_PATH}"))
}

/// A device token is `<device-id>.<secret>`.
pub fn split_token(token: &str) -> Option<(&str, &str)> {
    let (id, secret) = token.trim().split_once('.')?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

/// A long-term memory about the user or their projects, shared by every conversation
/// (`GET /v1/memories`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MemoryEntry {
    pub id: i64,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The conversation it was remembered in; `None` when added by the user directly.
    #[serde(default)]
    pub conversation_id: Option<String>,
    pub created: u64,
    pub updated: u64,
    /// When it was last put in front of a model.
    #[serde(default)]
    pub last_used: Option<u64>,
}

/// Body of `POST /v1/memories` and `PUT /v1/memories/{id}`. On update, `tags: None`
/// keeps the current tags.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct MemoryInput {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// Tier-0 always-on core state block (`global` or `room:<conversation_id>`),
/// injected into the system prompt so persistent agents keep continuity across turns.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CoreBlock {
    pub scope: String,
    pub key: String,
    pub content: String,
    pub updated: u64,
    pub version: u64,
}

/// Tier-1 compacted conversation episode (`GET /v1/conversations/{id}/episodes`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Episode {
    pub id: i64,
    pub conversation_id: String,
    pub seq_start: i64,
    pub seq_end: i64,
    pub summary: String,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub open_items: Vec<String>,
    pub created: u64,
}

/// A named role in a room (e.g. `reviewer`, `coordinator`) bound to an agent.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RoomRole {
    pub role: String,
    pub agent_name: String,
    #[serde(default)]
    pub instructions: String,
}

/// Material attached to a room (`@folder`, repo, doc, url) with a note on when to consult it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RoomReference {
    pub id: i64,
    pub conversation_id: String,
    pub kind: String,
    pub target: String,
    #[serde(default)]
    pub note: String,
    pub created: u64,
}

/// Navigation link from one room to another.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RoomLink {
    pub from_conversation_id: String,
    pub to_conversation_id: String,
    #[serde(default)]
    pub label: String,
    pub created: u64,
}

/// Room metadata, standing instructions, roles, attached references, and links.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RoomInfo {
    pub conversation_id: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub roles: Vec<RoomRole>,
    #[serde(default)]
    pub references: Vec<RoomReference>,
    #[serde(default)]
    pub links: Vec<RoomLink>,
    pub updated: u64,
}

/// Local model availability reported by a device (`warm`, `cold`, `loading`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LocalModelStatus {
    pub id: String,
    #[serde(default)]
    pub format: String,
    pub state: String,
}

/// Ephemeral live context pushed by a connected device (`NodeMessage::ContextUpdate`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct DeviceContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_models: Vec<LocalModelStatus>,
    pub updated: u64,
}

/// Durable delivery record for wakes, approvals, and cross-device dispatches.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DeliveryRecord {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub target: String,
    pub payload: Value,
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<u64>,
    pub attempts: u64,
}

// ---- model registry learning: outcomes, stats, proposals, priority rules

fn default_outcome_source() -> String {
    "thread".into()
}

/// How threads or probes did, for one model or device and one task type (`GET /v1/registry/stats`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OutcomeStats {
    /// Model id or device id.
    pub subject: String,
    /// `code`, `research`, …; empty for every task type together.
    pub task_type: String,
    /// Where these outcomes came from: `thread` or `probe`.
    #[serde(default = "default_outcome_source")]
    pub source: String,
    pub done: u64,
    pub failed: u64,
    pub stopped: u64,
    /// Done, not graded 1–2 by the orchestrator and not rated down by you.
    pub successes: u64,
    /// successes / (done + failed); stopped threads don't count. `None` before any.
    pub success_rate: Option<f64>,
    pub median_duration_s: Option<f64>,
    /// USD per thread (or per probe).
    pub mean_cost: Option<f64>,
    /// Mean tokens per outcome, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_tokens: Option<f64>,
    /// The orchestrator's 1–5 grades.
    pub mean_grade: Option<f64>,
    /// Your thumbs up minus thumbs down.
    pub net_rating: i64,
}

impl Default for OutcomeStats {
    fn default() -> Self {
        Self {
            subject: String::new(),
            task_type: String::new(),
            source: default_outcome_source(),
            done: 0,
            failed: 0,
            stopped: 0,
            successes: 0,
            success_rate: None,
            median_duration_s: None,
            mean_cost: None,
            mean_tokens: None,
            mean_grade: None,
            net_rating: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct RegistryStats {
    pub models: Vec<OutcomeStats>,
    pub devices: Vec<OutcomeStats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<OutcomeStats>,
}

/// A change to a model's registry row that waits for your approval, so the table
/// doesn't drift (`GET /v1/registry/proposals`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RegistryProposal {
    pub id: i64,
    pub model_id: String,
    /// Only `use_cases` for now.
    pub field: String,
    /// The proposed new value.
    pub text: String,
    pub reason: String,
    /// `pending`, `accepted` or `rejected`.
    pub status: String,
    /// `stats` (the hub's automatic check), `orchestrator`, `catalog` (drafted from a model card), or `probe`.
    pub source: String,
    pub created: u64,
    pub decided: Option<u64>,
}

/// What a priority rule does. `when_*` say when it applies (all given must match;
/// none means always). `require` / `forbid` filter models by `local`, `remote`,
/// `free` or `paid`; `prefer` (`cheapest`, `local` or `free`) orders what's left.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct RuleSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_task_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forbid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer: Option<String>,
}

/// A rule you set for choosing models, e.g. "Sensitive data: local only"
/// (`GET /v1/registry/rules`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PriorityRule {
    pub id: i64,
    pub text: String,
    pub rule: RuleSpec,
    pub enabled: bool,
    pub created: u64,
}

/// Body of `POST /v1/registry/rules`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RuleInput {
    pub text: String,
    pub rule: RuleSpec,
}

// ---- skills

/// A procedure that worked, saved so similar tasks reuse it instead of re-planning
/// (`GET /v1/skills`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Skill {
    pub id: i64,
    pub name: String,
    pub description: String,
    /// Keywords that should bring it up.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Markdown: the steps, with which device and model handled each.
    pub steps: String,
    #[serde(default)]
    pub tools: Vec<String>,
    /// Models and devices it has worked with.
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub devices: Vec<String>,
    pub success_count: u64,
    #[serde(default)]
    pub last_used: Option<u64>,
    pub created: u64,
    pub updated: u64,
}

/// Body of `PUT /v1/skills/{id}`: fields left out stay as they are; lists replace.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SkillInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<String>>,
}

