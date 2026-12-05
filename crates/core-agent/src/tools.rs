//! Tools a thread gets on a device: files in its workspace (and in the device's
//! scoped folders, as `@<folder>/<path>`; see [`crate::folders`]), and the shell.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use core_protocol::{FolderMode, ToolDef};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::folders::{Folders, confine};
use crate::{MAX_TOOL_OUTPUT, Tool, ToolOutput};

/// A thread's own folder. File tools can't reach outside it, except into the
/// device's scoped folders.
pub struct Workspace {
    root: PathBuf,
    folders: Arc<Folders>,
    /// The device's name, for approval reasons.
    device: String,
}

impl Workspace {
    pub fn create(root: PathBuf) -> std::io::Result<Arc<Self>> {
        Self::create_scoped(root, Arc::default(), "")
    }

    /// A workspace whose tools also reach `folders` (`@<name>/<path>`) on device `device`.
    pub fn create_scoped(root: PathBuf, folders: Arc<Folders>, device: &str) -> std::io::Result<Arc<Self>> {
        std::fs::create_dir_all(&root)?;
        Ok(Arc::new(Self { root: root.canonicalize()?, folders, device: device.into() }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn folders(&self) -> &Folders {
        &self.folders
    }

    /// The device's name, or "this device".
    pub fn device_label(&self) -> &str {
        if self.device.is_empty() { "this device" } else { &self.device }
    }

    /// Resolve a workspace-relative path, refusing anything that escapes it.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        confine(&self.root, rel, "the workspace")
    }
}

const PATH_DESCRIPTION: &str =
    "Path relative to the workspace, or `@<folder>/<path>` in one of this device's scoped folders";

fn s(input: &Value, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(String::from)
}

struct ReadFile(Arc<Workspace>);
#[async_trait]
impl Tool for ReadFile {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "read_file".into(),
            description: "Read a text file from your workspace, or from one of this device's scoped folders as \
                          `@<folder>/<path>` (e.g. `@projects/app/README.md`)."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "path": {"type": "string", "description": PATH_DESCRIPTION}
            }, "required": ["path"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(rel) = s(&input, "path") else { return ToolOutput::err("missing path") };
        match self.0.locate(&rel) {
            Err(e) => ToolOutput::err(e),
            Ok(l) => {
                let file = match tokio::fs::File::open(&l.full).await {
                    Ok(file) => file,
                    Err(e) => return ToolOutput::err(format!("{rel}: {e}")),
                };
                match file.metadata().await {
                    Ok(meta) if meta.is_file() => {}
                    Ok(_) => return ToolOutput::err(format!("{rel} is not a file")),
                    Err(e) => return ToolOutput::err(format!("{rel}: {e}")),
                }
                let mut bytes = Vec::new();
                if let Err(e) = file.take(MAX_TOOL_OUTPUT as u64 + 1).read_to_end(&mut bytes).await {
                    return ToolOutput::err(format!("{rel}: {e}"));
                }
                let truncated = bytes.len() > MAX_TOOL_OUTPUT;
                if truncated {
                    bytes.truncate(MAX_TOOL_OUTPUT);
                }
                let mut text = match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(e) if truncated && e.utf8_error().error_len().is_none() => {
                        let valid = e.utf8_error().valid_up_to();
                        String::from_utf8(e.into_bytes()[..valid].to_vec()).expect("valid UTF-8 prefix")
                    }
                    Err(e) => return ToolOutput::err(format!("{rel}: file is not UTF-8 text: {}", e.utf8_error())),
                };
                if truncated {
                    let note = format!("\nâ€¦ [truncated at the {MAX_TOOL_OUTPUT}-byte tool output limit]");
                    let keep = MAX_TOOL_OUTPUT.saturating_sub(note.len());
                    while text.len() > keep {
                        text.pop();
                    }
                    text.push_str(&note);
                }
                ToolOutput::ok(text)
            }
        }
    }
}

struct WriteFile(Arc<Workspace>);
#[async_trait]
impl Tool for WriteFile {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write_file".into(),
            description: "Create or overwrite a text file in your workspace (folders are created), or in a \
                          read_write scoped folder of this device as `@<folder>/<path>`."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "path": {"type": "string", "description": PATH_DESCRIPTION},
                "content": {"type": "string"}
            }, "required": ["path", "content"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let (Some(rel), Some(content)) = (s(&input, "path"), s(&input, "content")) else {
            return ToolOutput::err("missing path or content");
        };
        let p = match self.0.locate(&rel) {
            Ok(l) => match l.folder {
                Some(f) if f.mode == FolderMode::Read => {
                    return ToolOutput::err(format!(
                        "@{} is read-only on {}; write to your workspace instead",
                        f.name,
                        self.0.device_label()
                    ));
                }
                _ => l.full,
            },
            Err(e) => return ToolOutput::err(e),
        };
        if let Some(parent) = p.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return ToolOutput::err(e.to_string());
        }
        match tokio::fs::write(&p, content.as_bytes()).await {
            Ok(()) => ToolOutput::ok(format!("wrote {} bytes to {rel}", content.len())),
            Err(e) => ToolOutput::err(format!("{rel}: {e}")),
        }
    }
}

/// Whether a directory entry is a symlink or (on Windows) a reparse point such as
/// a junction or mount point. Never follows the link.
fn is_link_entry(entry: &std::fs::DirEntry, ft: &std::fs::FileType) -> bool {
    if ft.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if let Ok(meta) = std::fs::symlink_metadata(entry.path())
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return true;
        }
    }
    // Only Windows needs the entry (to read its reparse-point attribute).
    #[cfg(not(windows))]
    let _ = entry;
    false
}

/// What [`walk`] found at one path.
pub(crate) enum Entry {
    File(u64),
    Dir,
    /// A symlink, junction or other reparse point: reported, never followed.
    Link,
}

/// Walk `dir` recursively without following links, stopping after `max` entries.
/// Paths are relative to `root` and always use `/`. The bool is true when it stopped early.
pub(crate) fn walk(dir: PathBuf, root: &Path, max: usize) -> (Vec<(String, Entry)>, bool) {
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            // Always `/`, so models see the same paths on every OS.
            let shown = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if out.len() >= max {
                return (out, true);
            }
            if is_link_entry(&e, &ft) {
                out.push((shown, Entry::Link));
            } else if ft.is_dir() {
                out.push((shown, Entry::Dir));
                stack.push(p);
            } else {
                out.push((shown, Entry::File(e.metadata().map(|m| m.len()).unwrap_or(0))));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, false)
}

struct ListFiles(Arc<Workspace>);
#[async_trait]
impl Tool for ListFiles {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "list_files".into(),
            description: "List files in your workspace, or in one of this device's scoped folders as \
                          `@<folder>` or `@<folder>/<path>` (recursive, up to 500 entries)."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "Folder relative to the workspace (default: root), or `@<folder>/<path>`"}
            }}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let rel = s(&input, "path").unwrap_or_default();
        let (dir, root, prefix) = match self.0.locate(&rel) {
            Ok(l) => (l.full, l.root.to_path_buf(), l.folder.map(|f| format!("@{}/", f.name)).unwrap_or_default()),
            Err(e) => return ToolOutput::err(e),
        };
        let listing = tokio::task::spawn_blocking(move || {
            let (entries, _) = walk(dir, &root, 500);
            entries
                .into_iter()
                .map(|(shown, entry)| match entry {
                    Entry::Link => format!("{prefix}{shown}@"),
                    Entry::Dir => format!("{prefix}{shown}/"),
                    Entry::File(_) => format!("{prefix}{shown}"),
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        ToolOutput::ok(if listing.is_empty() { "(empty)".into() } else { listing.join("\n") })
    }
}

fn shell_description() -> &'static str {
    #[cfg(windows)]
    {
        "Run a shell command in PowerShell on Windows, with your workspace as the working directory \
         (or `cwd`, which may be a scoped folder: `@<folder>/<path>`). \
         Use PowerShell syntax. Returns exit code, stdout and stderr."
    }
    #[cfg(not(windows))]
    {
        "Run a shell command with sh -c and your workspace as the working directory \
         (or `cwd`, which may be a scoped folder: `@<folder>/<path>`). \
         Returns exit code, stdout and stderr."
    }
}

/// `pwsh` when it is on PATH, otherwise Windows PowerShell.
#[cfg(windows)]
fn windows_powershell() -> &'static str {
    let Some(path) = std::env::var_os("PATH") else {
        return "powershell.exe";
    };
    for dir in std::env::split_paths(&path) {
        if dir.join("pwsh.exe").is_file() || dir.join("pwsh.cmd").is_file() {
            return "pwsh";
        }
    }
    "powershell.exe"
}

fn shell_program(cmd: &str) -> tokio::process::Command {
    #[cfg(windows)]
    let mut command = {
        // A redirected pipe is not a console. Windows PowerShell encodes that pipe as
        // UTF-16 unless OutputEncoding is UTF-8 before the user's command runs.
        let wrapped = format!(
            "$OutputEncoding = [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false; {cmd}"
        );
        let mut c = tokio::process::Command::new(windows_powershell());
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &wrapped]);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console window from the GUI app
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    hide_grouper_env(&mut command);
    command
}

/// Threads must not see hub tokens or provider keys.
fn hide_grouper_env(cmd: &mut tokio::process::Command) {
    for (key, _) in std::env::vars() {
        if key.to_ascii_uppercase().starts_with("GROUPER_") {
            cmd.env_remove(key);
        }
    }
}

struct RunShell(Arc<Workspace>);
#[async_trait]
impl Tool for RunShell {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "run_shell".into(),
            description: shell_description().into(),
            input_schema: json!({"type": "object", "properties": {
                "command": {"type": "string"},
                "timeout_secs": {"type": "integer", "description": "Default 120, max 600"},
                "cwd": {"type": "string", "description": "Working directory: a folder in your workspace (default: its root), \
                        or `@<folder>/<path>` in one of this device's scoped folders (asks the user first)"}
            }, "required": ["command"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(cmd) = s(&input, "command") else { return ToolOutput::err("missing command") };
        let secs = input.get("timeout_secs").and_then(Value::as_u64).unwrap_or(120).min(600);
        let dir = match s(&input, "cwd").filter(|c| !c.trim().is_empty()) {
            None => self.0.root().to_path_buf(),
            Some(cwd) => match self.0.locate(&cwd) {
                Ok(l) if l.full.is_dir() => l.full,
                Ok(_) => return ToolOutput::err(format!("cwd {cwd:?} is not a folder")),
                Err(e) => return ToolOutput::err(e),
            },
        };
        let mut c = shell_program(&cmd);
        c.current_dir(&dir).kill_on_drop(true).stdin(std::process::Stdio::null());
        for key in secret_env_keys() {
            c.env_remove(key);
        }
        c.env("GROUPER_THREAD_SHELL", "1");
        match tokio::time::timeout(Duration::from_secs(secs), c.output()).await {
            Err(_) => ToolOutput::err(format!("timed out after {secs}s")),
            Ok(Err(e)) => ToolOutput::err(e.to_string()),
            Ok(Ok(o)) => {
                let code = o.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
                let text = format!(
                    "exit code: {code}\n--- stdout\n{}\n--- stderr\n{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                if o.status.success() { ToolOutput::ok(text) } else { ToolOutput::err(text) }
            }
        }
    }
}

/// Environment variables a thread's shell must not inherit: everything named
/// `GROUPER_*` (the device token, provider keys passed to the CLI, hub settings).
/// A prompt-injected thread could otherwise read the token with `printenv` and use
/// it against the hub.
pub fn secret_env_keys() -> Vec<std::ffi::OsString> {
    std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.to_string_lossy().to_ascii_uppercase().starts_with("GROUPER_"))
        .collect()
}

pub fn file_tools(ws: &Arc<Workspace>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(ReadFile(ws.clone())), Arc::new(WriteFile(ws.clone())), Arc::new(ListFiles(ws.clone()))]
}

pub fn shell_tool(ws: &Arc<Workspace>) -> Arc<dyn Tool> {
    Arc::new(RunShell(ws.clone()))
}

/// Definitions of the built-in thread tools, for a device to advertise.
pub fn builtin_defs(with_shell: bool) -> Vec<ToolDef> {
    let ws = Arc::new(Workspace { root: PathBuf::from("."), folders: Arc::default(), device: String::new() });
    let mut defs: Vec<ToolDef> = file_tools(&ws).iter().map(|t| t.def()).collect();
    if with_shell {
        defs.push(shell_tool(&ws).def());
    }
    defs
}

