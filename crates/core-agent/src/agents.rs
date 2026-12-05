//! CLI agents behind MCP (the subagent-chat servers: Codex, Claude Code, Antigravity,
//! Cursor, pi, opencode, Hermes, Grok). They never stop to ask for approval, so
//! Grouper sets their safety arguments itself before a call runs, and applies its
//! own risk rules on Auto.
//!
//! | Agent | Manual / Auto | Bypass |
//! |---|---|---|
//! | codex | `sandbox: workspace-write` (or `read-only` if asked) | `sandbox: danger-full-access` unless the model asked for less |
//! | claude-code | `permission_mode: acceptEdits` (or `plan`/`default` if asked) | `bypassPermissions` unless the model asked for less |
//! | antigravity | `mode: accept-edits` (or `plan`), `allow_all_tools: false` | `allow_all_tools: true`, no `mode` (unless `plan`) |
//! | cursor | `sandbox: enabled` | `sandbox: disabled` unless the model asked for it on |
//! | pi | as the model asked (`all` at most); Auto asks unless `read-only`/`none` | `tools: all` unless the model asked for less |
//! | opencode | left as is (`auto_approve` defaults to true); Auto always asks | same |
//! | hermes, grok | no safety option exists (unconfined); Auto always asks | same |
//!
//! Every `*_chat` call also gets `working_directory` (the thread's workspace when the
//! model gave none) and `timeout_seconds` (Grouper's default when the model gave none,
//! so the agent and Grouper agree on when the call ends).
//!
//! `working_directory` may name one of the device's scoped folders (`@projects/app`):
//! Grouper puts the folder's real path there. On Auto such a call asks once ("works in
//! @projects on Laptop"); on Bypass it runs. In a `read` folder the agents that have a
//! read-only mode get it at every level (codex `read-only`, claude-code `plan`,
//! antigravity `plan`, pi `read-only`, cursor's sandbox stays on).

use std::path::{Component, Path};

use core_protocol::{
    AGENT_MCP_SERVERS, FolderMode, MCP_DEFAULT_TIMEOUT_SECS, MCP_MAX_TIMEOUT_SECS, Permission, mcp_server_of,
};
use serde_json::{Value, json};

use crate::folders::{display_path, split_scoped, within};
use crate::tools::Workspace;

/// `(server, tool)` when `name` is a tool of one of the CLI-agent servers.
pub fn agent_tool(name: &str) -> Option<(&str, &str)> {
    let server = mcp_server_of(name)?;
    AGENT_MCP_SERVERS.contains(&server).then(|| (server, &name[server.len() + core_protocol::MCP_SEPARATOR.len()..]))
}

fn is_chat_tool(server: &str, own: &str) -> bool {
    matches!(
        (server, own),
        ("codex", "codex_chat")
            | ("claude-code", "claude_code_chat")
            | ("antigravity", "antigravity_chat")
            | ("cursor", "cursor_chat")
            | ("pi", "pi_chat")
            | ("opencode", "opencode_chat")
            | ("hermes", "hermes_chat")
            | ("grok", "grok_chat")
    )
}

/// What clamping did to a call's arguments.
#[derive(Debug, Default, PartialEq)]
pub struct Clamped {
    /// Human-readable changes, e.g. `sandbox: danger-full-access → workspace-write`.
    pub changes: Vec<String>,
    /// The model asked for a mode with no safety limits itself (on Manual/Auto).
    pub asked_for_bypass: Option<String>,
    /// The scoped folder the agent works in (`@projects on Laptop`), when it named one.
    pub folder: Option<String>,
    /// The scoped folder is read-only.
    pub read_only_folder: bool,
}

fn s<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

fn set(input: &mut Value, key: &str, value: Value, out: &mut Clamped) {
    let old = input.get(key).cloned();
    if old.as_ref() == Some(&value) {
        return;
    }
    let shown = |v: &Value| v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
    out.changes.push(match &old {
        Some(o) => format!("{key}: {} → {}", shown(o), shown(&value)),
        None => format!("{key}: {}", shown(&value)),
    });
    input[key] = value;
}

fn remove(input: &mut Value, key: &str, out: &mut Clamped) {
    if let Some(old) = input.as_object_mut().and_then(|o| o.remove(key)) {
        out.changes.push(format!("{key}: {} removed", old.as_str().map(String::from).unwrap_or_else(|| old.to_string())));
    }
}

/// Set a CLI agent's safety arguments for `level`. Does nothing for other tools and
/// for the agents' `list_*` tools.
pub fn clamp(level: Permission, tool: &str, input: &mut Value, workspace: &Workspace) -> Clamped {
    let mut out = Clamped::default();
    let Some((server, own)) = agent_tool(tool) else { return out };
    if !is_chat_tool(server, own) {
        return out;
    }
    if !input.is_object() {
        *input = json!({});
    }
    let bypass = level == Permission::Bypass;

    // Remember what the model requested before read-only folder clamping changes it.
    if !bypass {
        out.asked_for_bypass = match server {
            "codex" if s(input, "sandbox") == Some("danger-full-access") => Some("sandbox: danger-full-access".into()),
            "claude-code" if s(input, "permission_mode") == Some("bypassPermissions") => {
                Some("permission_mode: bypassPermissions".into())
            }
            "antigravity" if input.get("allow_all_tools").and_then(Value::as_bool) == Some(true) => {
                Some("allow_all_tools: true".into())
            }
            "cursor" if s(input, "sandbox") == Some("disabled") => Some("sandbox: disabled".into()),
            _ => None,
        };
    }

    // Shared: where it runs, and how long it may take.
    if s(input, "working_directory").is_none_or(|d| d.trim().is_empty()) {
        set(input, "working_directory", json!(display_root(workspace)), &mut out);
    }
    // `@folder/path`: one of the device's scoped folders. An unknown one stays as given
    // (and counts as outside the workspace).
    let mut read_only = false;
    if let Some(dir) = s(input, "working_directory").filter(|d| split_scoped(d).is_some()).map(String::from)
        && let Ok(located) = workspace.locate(&dir)
        && let Some(folder) = located.folder
    {
        read_only = folder.mode == FolderMode::Read;
        out.read_only_folder = read_only;
        out.folder = Some(format!("@{} on {}", folder.name, workspace.device_label()));
        set(input, "working_directory", json!(display_path(&located.full)), &mut out);
    }
    // Relative paths are interpreted by the local MCP server, whose cwd is unrelated
    // to the thread. Resolve confined paths here and give the server an absolute path.
    if let Some(dir) = s(input, "working_directory").map(String::from) {
        let path = Path::new(&dir);
        if split_scoped(&dir).is_none()
            && !path.is_absolute()
            && !dir.starts_with('/')
            && !dir.starts_with('\\')
            && let Ok(full) = workspace.resolve(&dir)
        {
            set(input, "working_directory", json!(display_path(&full)), &mut out);
        }
    }
    if read_only {
        // Asking for less is always kept below, so these hold at every level.
        match server {
            "codex" => set(input, "sandbox", json!("read-only"), &mut out),
            "claude-code" if s(input, "permission_mode") != Some("default") => {
                set(input, "permission_mode", json!("plan"), &mut out)
            }
            "antigravity" => set(input, "mode", json!("plan"), &mut out),
            "pi" if s(input, "tools") != Some("none") => set(input, "tools", json!("read-only"), &mut out),
            "cursor" => set(input, "sandbox", json!("enabled"), &mut out),
            _ => {}
        }
    }
    match input.get("timeout_seconds").and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64))) {
        None => set(input, "timeout_seconds", json!(MCP_DEFAULT_TIMEOUT_SECS), &mut out),
        Some(t) if !(10..=MCP_MAX_TIMEOUT_SECS).contains(&t) => {
            set(input, "timeout_seconds", json!(t.clamp(10, MCP_MAX_TIMEOUT_SECS)), &mut out)
        }
        Some(_) => {}
    }

    match server {
        "codex" => match (bypass, s(input, "sandbox")) {
            // Asking for less is always fine.
            (_, Some("read-only")) => {}
            (true, _) => set(input, "sandbox", json!("danger-full-access"), &mut out),
            (false, _) => {
                set(input, "sandbox", json!("workspace-write"), &mut out);
            }
        },
        "claude-code" => match (bypass, s(input, "permission_mode")) {
            (_, Some("plan" | "default")) => {}
            (true, Some("acceptEdits")) => {}
            (true, _) => set(input, "permission_mode", json!("bypassPermissions"), &mut out),
            (false, _) => {
                set(input, "permission_mode", json!("acceptEdits"), &mut out);
            }
        },
        "antigravity" => {
            let plan = s(input, "mode") == Some("plan");
            if bypass {
                set(input, "allow_all_tools", json!(!read_only), &mut out);
                if !plan {
                    remove(input, "mode", &mut out);
                }
            } else {
                set(input, "allow_all_tools", json!(false), &mut out);
                if !plan {
                    set(input, "mode", json!("accept-edits"), &mut out);
                }
            }
        }
        "cursor" => match (bypass, s(input, "sandbox")) {
            (true, Some("enabled")) => {}
            (true, _) => set(input, "sandbox", json!("disabled"), &mut out),
            (false, _) => {
                set(input, "sandbox", json!("enabled"), &mut out);
            }
        },
        "pi" => match s(input, "tools") {
            Some("all" | "read-only" | "none") => {}
            Some(_) => {
                remove(input, "tools", &mut out);
                if bypass {
                    set(input, "tools", json!("all"), &mut out);
                }
            }
            None if bypass => set(input, "tools", json!("all"), &mut out),
            None => {}
        },
        // opencode: auto_approve stays as asked (true by default; it can't ask).
        // hermes, grok: no safety option exists.
        _ => {}
    }
    out
}

/// Reason used on Auto when a CLI agent cannot be confined to its workspace.
pub const UNCONFINED_REASON: &str = "this agent can't be confined to its workspace";

/// Whether a `*_chat` call on Auto runs without workspace confinement.
fn is_unconfined(server: &str, input: &Value) -> bool {
    match server {
        "hermes" | "grok" | "opencode" => true,
        "pi" => !matches!(s(input, "tools"), Some("read-only" | "none")),
        _ => false,
    }
}

/// Why an agent call on Auto needs the user's approval, if it does.
///
/// `list_*` tools never ask. `*_chat` asks when its working directory leaves the
/// workspace, when the model asked for a bypass mode itself, when the agent cannot
/// be confined to its workspace (`hermes`, `grok`, `opencode`, and `pi` unless
/// `tools` is `read-only` or `none`), or when the message holds clearly destructive
/// or outward-facing instructions.
pub fn auto_risk(tool: &str, input: &Value, workspace: Option<&Workspace>, clamped: &Clamped) -> Option<String> {
    let (server, own) = agent_tool(tool)?;
    if own.starts_with("list_") {
        return None;
    }
    if !is_chat_tool(server, own) {
        return Some(format!("{tool} is an unknown non-list agent tool"));
    }
    let mut reasons = Vec::new();
    // A scoped folder is allowed space, but the user is asked once per call.
    if let Some(folder) = &clamped.folder {
        reasons.push(format!("{tool} works in {folder}"));
    }
    if clamped.folder.is_none()
        && let (Some(dir), Some(ws)) = (s(input, "working_directory"), workspace)
        && !inside(ws, dir)
    {
        reasons.push(format!("{tool} would work in {dir}, outside the thread's workspace"));
    }
    if let Some(asked) = &clamped.asked_for_bypass {
        reasons.push(format!("the model asked {tool} for {asked}"));
    }
    if is_unconfined(server, input) {
        reasons.push(UNCONFINED_REASON.into());
    }
    let message = s(input, "message").unwrap_or_default();
    if let Some(why) = message_risk(message) {
        reasons.push(format!("{tool}'s message {why}"));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Instructions in an agent's message that need a person to look first.
const MESSAGE_RISKS: &[(&str, &str)] = &[
    ("git push", "publishes to a remote"),
    ("push --force", "force-pushes"),
    ("rm -rf", "deletes recursively"),
    ("rm -fr", "deletes recursively"),
    ("remove-item -recurse", "deletes recursively"),
    ("rd /s", "deletes recursively"),
    ("git reset --hard", "discards work"),
    ("git clean", "deletes files"),
    ("npm publish", "publishes a package"),
    ("cargo publish", "publishes a package"),
    ("twine upload", "publishes a package"),
    ("| sh", "pipes into a shell"),
    ("| bash", "pipes into a shell"),
    ("| iex", "pipes into a shell"),
    ("~/.ssh", "touches SSH keys"),
    (".ssh/", "touches SSH keys"),
    (".ssh\\", "touches SSH keys"),
    ("id_rsa", "touches SSH keys"),
    ("id_ed25519", "touches SSH keys"),
    ("grouper_", "mentions Grouper's secrets"),
    (".aws/credentials", "touches cloud credentials"),
    ("drop table", "drops a database table"),
];

pub fn message_risk(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    MESSAGE_RISKS.iter().find(|(p, _)| lower.contains(p)).map(|(p, why)| format!("{why} (`{p}`)"))
}

/// The workspace folder as an agent should see it (no `\\?\` prefix on Windows).
pub fn display_root(workspace: &Workspace) -> String {
    display_path(workspace.root())
}

/// Whether `dir` (relative to the workspace, or absolute) stays inside it.
pub fn inside(workspace: &Workspace, dir: &str) -> bool {
    let dir = dir.trim();
    // `@folder` names a scoped folder, never the workspace.
    if dir.starts_with('@') {
        return false;
    }
    let path = Path::new(dir);
    if !path.is_absolute() && !dir.starts_with('/') && !dir.starts_with('\\') {
        return workspace.resolve(dir).is_ok();
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    // Canonicalize the deepest existing ancestor so a non-existent child below a
    // symlink or junction cannot be judged lexically as inside the workspace.
    let mut existing = path.to_path_buf();
    while std::fs::symlink_metadata(&existing).is_err() {
        if !existing.pop() {
            return false;
        }
    }
    existing.canonicalize().is_ok_and(|real| within(&real, workspace.root()))
}

