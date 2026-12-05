//! Scoped folders: named roots on a device's own disk that the user lets threads reach
//! beyond their workspace, each read-only or read-write (Proposal v3, "per-device
//! permissions: scoped folders").
//!
//! - **Configured on the device** (`grouper connect --folder name=path[:ro|rw]`, or
//!   `<config dir>/grouper/folders.json`); the hub only learns names and modes.
//! - **Path syntax:** `@<name>/<path>` in the file tools (`@projects/app/README.md`),
//!   `@<name>` for the folder itself, in `run_shell`'s `cwd`, and in a CLI agent's
//!   `working_directory`. Paths are confined exactly like the workspace: no `..`, no
//!   absolute or drive paths, and whatever already exists must resolve (through
//!   symlinks, junctions and other reparse points) inside the folder; on Windows the
//!   prefix check ignores case.
//! - **Gating** is separate from the workspace ([`gate`]): with the tool on Auto, reads
//!   run and writes ask ("writes to @docs on Laptop"), a shell there asks; Manual asks;
//!   Bypass runs. Writes into a `read` folder are refused by the tool at every level.

use std::path::{Component, Path, PathBuf};

use core_protocol::{FolderInfo, FolderMode, Permission, valid_folder_name};
use serde_json::Value;

use crate::permission::shell_risk;
use crate::tools::Workspace;

/// A folder as configured on the device.
#[derive(Clone, Debug, PartialEq)]
pub struct FolderSpec {
    pub name: String,
    pub path: PathBuf,
    pub mode: FolderMode,
}

impl FolderSpec {
    /// `name=path[:ro|rw]` (also `:read` / `:read_write`). Without a mode the folder is read-only.
    pub fn parse_arg(arg: &str) -> Result<Self, String> {
        let (name, rest) = arg.split_once('=').ok_or_else(|| format!("{arg:?}: expected name=path[:ro|rw]"))?;
        let (path, mode) = match rest.rsplit_once(':') {
            Some((p, m)) if !p.is_empty() => match FolderMode::parse(m) {
                Some(mode) => (p, mode),
                None => (rest, FolderMode::Read),
            },
            _ => (rest, FolderMode::Read),
        };
        Self::new(name, path, mode)
    }

    fn new(name: &str, path: &str, mode: FolderMode) -> Result<Self, String> {
        let name = name.trim();
        if !valid_folder_name(name) {
            return Err(format!("folder name {name:?} must be 1-32 letters, digits, `_` or `-`"));
        }
        let path = path.trim();
        if path.is_empty() {
            return Err(format!("folder {name} has no path"));
        }
        Ok(Self { name: name.into(), path: expand_home(path), mode })
    }
}

/// `~/x` (or `~\x`) under the user's home folder.
fn expand_home(path: &str) -> PathBuf {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => home().map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    }
}

/// Read a device's folder config: `{"folders": {"<name>": {"path": "...", "mode": "read" | "read_write"}}}`.
/// A string value is shorthand for `path[:ro|rw]`. `mode` defaults to `read`.
pub fn parse_config(text: &str) -> Result<Vec<FolderSpec>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let Some(folders) = v.get("folders") else { return Ok(Vec::new()) };
    let folders = folders.as_object().ok_or("`folders` must be an object of name: {path, mode}")?;
    let mut out = Vec::new();
    for (name, entry) in folders {
        if name.contains('=') {
            return Err(format!("folder name {name:?} must not contain `=`"));
        }
        if out.iter().any(|spec: &FolderSpec| spec.name.eq_ignore_ascii_case(name)) {
            return Err(format!("folder name {name:?} differs only by case from another folder"));
        }
        let spec = match entry {
            Value::String(s) => {
                let (path, mode) = match s.rsplit_once(':') {
                    Some((p, m)) if !p.is_empty() => match FolderMode::parse(m) {
                        Some(mode) => (p, mode),
                        None => (s.as_str(), FolderMode::Read),
                    },
                    _ => (s.as_str(), FolderMode::Read),
                };
                FolderSpec::new(name, path, mode)?
            }
            Value::Object(o) => {
                let path = o.get("path").and_then(Value::as_str).ok_or_else(|| format!("folder {name} has no path"))?;
                let mode = match o.get("mode").and_then(Value::as_str) {
                    None => FolderMode::Read,
                    Some(m) => FolderMode::parse(m).ok_or_else(|| format!("folder {name}: mode must be read or read_write"))?,
                };
                FolderSpec::new(name, path, mode)?
            }
            _ => return Err(format!("folder {name}: expected {{\"path\": …, \"mode\": …}}")),
        };
        out.push(spec);
    }
    Ok(out)
}

/// A folder threads can reach: its canonical root and mode.
#[derive(Clone, Debug)]
pub struct ScopedFolder {
    pub name: String,
    pub root: PathBuf,
    pub mode: FolderMode,
}

/// A device's scoped folders, checked once when the device starts.
#[derive(Clone, Debug, Default)]
pub struct Folders {
    list: Vec<ScopedFolder>,
}

impl Folders {
    /// Keep the folders that exist; the strings say what was left out and why.
    pub fn open(specs: &[FolderSpec]) -> (Self, Vec<String>) {
        let mut list: Vec<ScopedFolder> = Vec::new();
        let mut warnings = Vec::new();
        for spec in specs {
            if list.iter().any(|f| f.name.eq_ignore_ascii_case(&spec.name)) {
                warnings.push(format!("folder {} is listed twice; keeping the first", spec.name));
                continue;
            }
            match spec.path.canonicalize() {
                Ok(root) if root.is_dir() => list.push(ScopedFolder { name: spec.name.clone(), root, mode: spec.mode }),
                Ok(_) => warnings.push(format!("folder {}: {} is not a folder", spec.name, spec.path.display())),
                Err(e) => warnings.push(format!("folder {}: {}: {e}", spec.name, spec.path.display())),
            }
        }
        (Self { list }, warnings)
    }

    pub fn get(&self, name: &str) -> Option<&ScopedFolder> {
        self.list.iter().find(|f| f.name.eq_ignore_ascii_case(name))
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ScopedFolder> {
        self.list.iter()
    }

    /// What the device reports to the hub: names and modes, never paths.
    pub fn infos(&self) -> Vec<FolderInfo> {
        self.list.iter().map(|f| FolderInfo { name: f.name.clone(), mode: f.mode }).collect()
    }

    fn unknown(&self, name: &str) -> String {
        if self.list.is_empty() {
            format!("@{name}: this device has no scoped folders")
        } else {
            let names: Vec<String> = self.list.iter().map(|f| format!("@{} ({})", f.name, f.mode.as_str())).collect();
            format!("@{name}: no such scoped folder here; there are {}", names.join(", "))
        }
    }
}

/// `@name/rest` (or `@name\rest`, or just `@name`) → `(name, rest)`.
pub fn split_scoped(path: &str) -> Option<(&str, &str)> {
    let p = path.trim().strip_prefix('@')?;
    Some(match p.find(['/', '\\']) {
        Some(i) => (&p[..i], &p[i + 1..]),
        None => (p, ""),
    })
}

/// Whether `path` is inside `root` (both canonical). Windows paths compare without case.
pub fn within(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let parts = |p: &Path| p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect::<Vec<_>>();
        let (p, r) = (parts(path), parts(root));
        p.len() >= r.len() && p[..r.len()] == r[..]
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

/// `rel` under the canonical `root`, refusing absolute and drive paths, `..`, and
/// anything whose existing part resolves outside `root` (symlinks, junctions and other
/// reparse points are followed to check; a dangling link is refused, not skipped).
/// `what` names the root in errors.
pub fn confine(root: &Path, rel: &str, what: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    let p = Path::new(if rel.is_empty() { "." } else { rel });
    if p.is_absolute()
        || p.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir))
    {
        return Err(format!("{rel:?} is outside {what}; use a relative path without `..`"));
    }
    #[cfg(windows)]
    for component in p.components() {
        if let Component::Normal(name) = component {
            let name = name.to_string_lossy();
            if name.contains(':') {
                return Err(format!("{rel:?} is unsafe on Windows; path components must not contain `:`"));
            }
            if name.ends_with(['.', ' ']) {
                return Err(format!("{rel:?} is unsafe on Windows; path components must not end in a dot or space"));
            }
        }
    }
    let full = root.join(p);
    let mut existing = full.clone();
    while std::fs::symlink_metadata(&existing).is_err() {
        if existing == root || !existing.pop() {
            return Err(format!("{what} is missing"));
        }
    }
    let real = existing.canonicalize().map_err(|e| format!("{rel}: {e}"))?;
    if !within(&real, root) {
        return Err(format!("{rel:?} leads outside {what}"));
    }
    Ok(full)
}

/// A path the way a person or another program should see it (no `\\?\` prefix).
pub fn display_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Where a tool's path landed.
pub struct Located<'a> {
    /// `None` for the thread's own workspace.
    pub folder: Option<&'a ScopedFolder>,
    pub full: PathBuf,
    /// The workspace root or the folder's root.
    pub root: &'a Path,
}

impl Workspace {
    /// A workspace-relative path, or `@<folder>/<path>` in one of the device's scoped folders.
    pub fn locate(&self, path: &str) -> Result<Located<'_>, String> {
        match split_scoped(path) {
            None => Ok(Located { folder: None, full: self.resolve(path)?, root: self.root() }),
            Some((name, rest)) => {
                let folder = self.folders().get(name).ok_or_else(|| self.folders().unknown(name))?;
                let full = confine(&folder.root, rest, &format!("@{}", folder.name))?;
                Ok(Located { folder: Some(folder), full, root: &folder.root })
            }
        }
    }
}

/// A file or shell call that reaches a scoped folder.
pub struct FolderUse<'a> {
    pub folder: &'a ScopedFolder,
    pub write: bool,
    pub shell: bool,
}

/// Which scoped folder (if any, and known) a thread tool call reaches.
pub fn folder_use<'a>(tool: &str, input: &Value, workspace: &'a Workspace) -> Option<FolderUse<'a>> {
    let (arg, write, shell) = match tool {
        "read_file" | "list_files" => ("path", false, false),
        "write_file" => ("path", true, false),
        "run_shell" => ("cwd", false, true),
        _ => return None,
    };
    let (name, _) = split_scoped(input.get(arg)?.as_str()?)?;
    let folder = workspace.folders().get(name)?;
    Some(FolderUse { folder, write, shell })
}

/// The approval decision for a call into a scoped folder, gated apart from the
/// workspace: `None` when the call doesn't reach one (the usual rules apply), else
/// `Some(reason to ask, or None to run)`. On Auto reads run, writes ask and a shell
/// there asks; Manual asks; Bypass runs. A write into a `read` folder isn't asked
/// about: the tool refuses it.
pub fn gate(level: Permission, tool: &str, input: &Value, workspace: &Workspace) -> Option<Option<String>> {
    let u = folder_use(tool, input, workspace)?;
    if u.write && u.folder.mode == FolderMode::Read {
        return Some(None);
    }
    let place = format!("@{} on {}", u.folder.name, workspace.device_label());
    Some(match level {
        Permission::Bypass => None,
        Permission::Manual => Some(format!("{tool} is set to Manual")),
        Permission::Auto if u.shell => {
            let cmd = input.get("command").and_then(Value::as_str).unwrap_or_default();
            Some(match shell_risk(cmd) {
                Some(r) => format!("run_shell runs in {place}, and the command {r}"),
                None => format!("run_shell runs in {place}"),
            })
        }
        Permission::Auto if u.write => Some(format!("writes to {place}")),
        Permission::Auto => None,
    })
}

