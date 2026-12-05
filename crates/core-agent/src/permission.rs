//! Manual / Auto / Bypass, and the risk rules Auto uses.

use core_protocol::{FILE_TOOLS, Permission};
use serde_json::Value;

use crate::agents;
use crate::tools::Workspace;

/// Tools that are never gated (they only talk to Grouper itself): no permission level,
/// risk rule or folder rule applies to them.
pub const UNGATED: &[&str] = &["ask_orchestrator", crate::plan::UPDATE_PLAN];

/// `Some(reason)` if this call needs the user's approval.
pub fn needs_approval(level: Permission, tool: &str, input: &Value) -> Option<String> {
    if UNGATED.contains(&tool) {
        return None;
    }
    match level {
        Permission::Bypass => None,
        Permission::Manual => Some(format!("{tool} is set to Manual")),
        Permission::Auto => {
            if FILE_TOOLS.contains(&tool) {
                None // confined to the thread's workspace by the tool itself
            } else if tool == "run_shell" {
                let cmd = input.get("command").and_then(Value::as_str).unwrap_or_default();
                shell_risk(cmd).map(|r| format!("run_shell on Auto, but the command {r}"))
            } else if agents::agent_tool(tool).is_some() {
                agents::auto_risk(tool, input, None, &agents::Clamped::default())
            } else {
                None
            }
        }
    }
}

/// The gate for one call in a thread: set a CLI agent's safety arguments for `level`
/// (see [`crate::agents`]), then decide. `Some(reason)` if the call needs the user's
/// approval; the reason mentions what Grouper changed.
pub fn check_call(level: Permission, tool: &str, input: &mut Value, workspace: &Workspace) -> Option<String> {
    if UNGATED.contains(&tool) {
        return None;
    }
    // File and shell calls into the device's scoped folders are gated apart from the workspace.
    if let Some(decision) = crate::folders::gate(level, tool, input, workspace) {
        return decision;
    }
    let clamped = agents::clamp(level, tool, input, workspace);
    let unconfined_read_folder = level == Permission::Bypass
        && clamped.read_only_folder
        && agents::agent_tool(tool).is_some_and(|(server, own)| {
            matches!((server, own), ("hermes", "hermes_chat") | ("grok", "grok_chat") | ("opencode", "opencode_chat"))
        });
    let reason = if unconfined_read_folder {
        Some("this agent can't be held read-only in the selected folder".into())
    } else if level == Permission::Auto && agents::agent_tool(tool).is_some() {
        agents::auto_risk(tool, input, Some(workspace), &clamped)
    } else {
        needs_approval(level, tool, input)
    }?;
    Some(if clamped.changes.is_empty() {
        reason
    } else {
        format!("{reason} (Grouper set {})", clamped.changes.join(", "))
    })
}

/// Whole command tokens, compared case-insensitively. Unix and Windows names share one
/// list: a command string is judged the same wherever the thread happens to run.
const RISKY_WORDS: &[&str] = &[
    // Unix
    "rm", "rmdir", "mv", "dd", "mkfs", "sudo", "su", "doas", "chmod", "chown", "kill", "killall", "pkill",
    "shutdown", "reboot", "launchctl", "systemctl", "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat",
    "osascript", "defaults", "crontab", "brew", "apt", "apt-get", "dnf", "yum", "pacman",
    // Windows delete / move
    "remove-item", "ri", "del", "erase", "rd", "clear-content", "clear-recyclebin",
    "move-item", "mi", "move", "ren", "rename-item",
    // Windows network
    "invoke-webrequest", "iwr", "invoke-restmethod", "irm", "start-bitstransfer", "test-netconnection", "ftp",
    // Windows arbitrary execution
    "invoke-expression", "iex", "start-process", "saps", "start", "powershell", "pwsh", "cmd", "add-type",
    // Windows system changes
    "set-executionpolicy", "reg", "regedit", "set-itemproperty", "new-itemproperty", "remove-itemproperty",
    "sc", "new-service", "set-service", "net", "netsh", "schtasks", "register-scheduledtask",
    "bcdedit", "diskpart", "format", "icacls", "takeown", "cacls", "stop-process", "spps", "taskkill",
    "stop-computer", "restart-computer", "wsl",
    // Windows installs and writes
    "winget", "choco", "scoop", "install-module", "install-package", "msiexec",
    "out-file", "set-content", "add-content", "new-item",
];

const RISKY_PHRASES: &[(&str, &str)] = &[
    ("git push", "publishes to a remote"),
    ("git reset --hard", "discards work"),
    ("git clean", "deletes files"),
    ("npm publish", "publishes a package"),
    ("cargo publish", "publishes a package"),
    ("pip install", "installs software"),
    ("npm install -g", "installs software globally"),
    ("| sh", "pipes into a shell"),
    ("| bash", "pipes into a shell"),
    ("| zsh", "pipes into a shell"),
];

/// Why a shell command is risky, or `None` if it looks contained to the workspace.
///
/// Unix and Windows (PowerShell and cmd) rules both apply to the command string.
/// Names match whole tokens, so `format-table` is not `format`.
pub fn shell_risk(cmd: &str) -> Option<String> {
    let lower = cmd.to_ascii_lowercase();
    for (phrase, why) in RISKY_PHRASES {
        if lower.contains(phrase) {
            return Some(why.to_string());
        }
    }
    for word in command_tokens(cmd) {
        let base = command_basename(word);
        if token_is_risky(base) {
            return Some(format!("uses `{base}`"));
        }
    }
    if lower.contains("net.webclient") {
        return Some("uses `Net.WebClient`".into());
    }
    if lower.contains("hklm:") || lower.contains("hkcu:") {
        return Some("touches the registry".into());
    }
    if call_operator_runs_path(cmd) {
        return Some("runs a path with `&`".into());
    }
    let without_stderr = cmd.replace("2>&1", "").replace("2>/dev/null", "").replace(">/dev/null", "");
    if without_stderr.contains('>') {
        return Some("writes with a redirect".into());
    }
    if leaves_workspace(cmd) {
        return Some("may leave the workspace".into());
    }
    if cmd.split_whitespace().any(|w| w.starts_with('/') && w != "/dev/null") {
        return Some("uses an absolute path".into());
    }
    None
}

fn command_tokens(cmd: &str) -> impl Iterator<Item = &str> {
    cmd.split(|c: char| c.is_whitespace() || ";&|(){}`$<>".contains(c)).filter(|word| !word.is_empty())
}

fn command_basename(word: &str) -> &str {
    let word = strip_wrapping_quotes(word);
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn strip_wrapping_quotes(word: &str) -> &str {
    let bytes = word.as_bytes();
    if bytes.len() >= 2 {
        let (open, close) = (bytes[0], bytes[bytes.len() - 1]);
        if (open == b'"' && close == b'"') || (open == b'\'' && close == b'\'') {
            return &word[1..bytes.len() - 1];
        }
    }
    word
}

fn token_is_risky(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if listed(&lower) {
        return true;
    }
    // `sc.exe`, `cmd.exe`, `format.com`: the bare name is what the rules name.
    match lower.rsplit_once('.') {
        Some((stem, "exe" | "com" | "bat" | "cmd")) => listed(stem),
        _ => false,
    }
}

fn listed(word: &str) -> bool {
    RISKY_WORDS.contains(&word)
}

fn leaves_workspace(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    cmd.contains("..")
        || cmd.contains('~')
        || cmd.contains("$HOME")
        || contains_ident(&lower, "$home")
        || lower.contains("env:userprofile")
        || lower.contains("env:appdata")
        || lower.contains("%userprofile%")
        || lower.contains("%appdata%")
        || has_drive_path(cmd)
        || has_unc_path(cmd)
}

/// `$HOME` / `$home` as its own variable. `$homepage` does not count.
fn contains_ident(hay: &str, needle: &str) -> bool {
    hay.match_indices(needle).any(|(i, _)| {
        let end = i + needle.len();
        end == hay.len() || {
            let b = hay.as_bytes()[end];
            !b.is_ascii_alphanumeric() && b != b'_'
        }
    })
}

/// `C:\` and `D:/`. The letter must start a token, so `https://` is not a drive.
fn has_drive_path(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    if b.len() < 3 {
        return false;
    }
    (0..b.len() - 2).any(|i| {
        b[i].is_ascii_alphabetic()
            && b[i + 1] == b':'
            && (b[i + 2] == b'\\' || b[i + 2] == b'/')
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
    })
}

/// UNC path `\\server`. A trailing `\\` with nothing after it is not one.
fn has_unc_path(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    b.windows(4).any(|w| {
        w[0] == b'\\' && w[1] == b'\\' && w[2].is_ascii_alphanumeric() && w[3].is_ascii_alphanumeric()
    })
}

/// PowerShell call operator (`& .\script.ps1`), not `&&`, `2>&1`, or `>&`.
fn call_operator_runs_path(cmd: &str) -> bool {
    for (i, _) in cmd.match_indices('&') {
        let prev = if i == 0 { None } else { cmd[..i].chars().next_back() };
        let rest = &cmd[i + '&'.len_utf8()..];
        let next = rest.chars().next();
        if prev == Some('>') || next == Some('&') || next == Some('>') {
            continue;
        }
        if starts_with_path(rest.trim_start()) {
            return true;
        }
    }
    false
}

fn starts_with_path(rest: &str) -> bool {
    let rest = rest.trim_start_matches(['"', '\'']);
    if rest.starts_with("./")
        || rest.starts_with(".\\")
        || rest.starts_with("..")
        || rest.starts_with('~')
        || rest.starts_with('\\')
        || rest.starts_with('/')
    {
        return true;
    }
    let b = rest.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

