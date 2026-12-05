//! The hub fetching a thread's output files from this device: the internal MCP tools
//! [`WORKSPACE_LIST_TOOL`] and [`WORKSPACE_READ_TOOL`]. They are never listed in
//! `tools/list` (so they stay out of the tool registry and permissions) and threads
//! never get them; only the hub calls them by name. Both are confined to
//! `<workspace root>/<thread_id>`, which must already exist.
//!
//! Success is JSON: `{"files": [{"path", "size"}], "truncated"}` or
//! `{"path", "size", "content_base64"}`. Failure is JSON too, `{"error", "status"}`
//! with an HTTP-style status (404, 400, 413) the hub passes on.

use std::path::Path;

use base64::Engine;
use core_agent::files::{FileError, list_workspace, read_workspace_file};
use core_protocol::{MAX_WORKSPACE_FILE_BYTES, WORKSPACE_LIST_TOOL, WORKSPACE_READ_TOOL};
use serde_json::{Value, json};

pub(crate) fn is_internal(tool: &str) -> bool {
    tool == WORKSPACE_LIST_TOOL || tool == WORKSPACE_READ_TOOL
}

fn failure(e: FileError) -> (bool, String) {
    (false, json!({"error": e.message(), "status": e.status()}).to_string())
}

/// Run one of the internal workspace tools. Blocking (file system).
pub(crate) fn call(root: Option<&Path>, tool: &str, args: &Value) -> (bool, String) {
    let Some(root) = root else {
        return failure(FileError::NotFound("this device doesn't run threads".into()));
    };
    let thread_id = args.get("thread_id").and_then(Value::as_str).unwrap_or_default();
    if thread_id.is_empty() || thread_id.len() > 64 || !thread_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return failure(FileError::Refused(format!("bad thread id {thread_id:?}")));
    }
    let ws = root.join(thread_id);
    if !ws.is_dir() {
        return failure(FileError::NotFound(format!("no workspace for thread {thread_id} on this device")));
    }
    match tool {
        WORKSPACE_LIST_TOOL => match list_workspace(&ws) {
            Ok((files, truncated)) => (true, json!({"files": files, "truncated": truncated}).to_string()),
            Err(e) => failure(e),
        },
        WORKSPACE_READ_TOOL => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
            match read_workspace_file(&ws, path, MAX_WORKSPACE_FILE_BYTES) {
                Ok(bytes) => (
                    true,
                    json!({
                        "path": path,
                        "size": bytes.len(),
                        "content_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                    })
                    .to_string(),
                ),
                Err(e) => failure(e),
            }
        }
        _ => failure(FileError::NotFound(format!("no tool {tool}"))),
    }
}

