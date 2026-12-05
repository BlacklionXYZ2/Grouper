//! Where a device's scoped folders come from: `<OS config dir>/grouper/folders.json`
//! (override: `GROUPER_FOLDERS_CONFIG`), next to `mcp.json`:
//!
//! ```json
//! { "folders": {
//!     "projects": { "path": "C:\\Users\\me\\Documents\\GitHub", "mode": "read_write" },
//!     "notes": { "path": "~/Notes" },
//!     "media": "D:\\Media:ro" } }
//! ```
//!
//! `mode` is `read` (the default) or `read_write`; a string is `path[:ro|rw]`.
//! `grouper connect --folder name=path[:ro|rw]` adds to (or replaces by name) the file's folders.

use std::path::{Path, PathBuf};

use core_agent::folders::{FolderSpec, parse_config};

pub const CONFIG_ENV: &str = "GROUPER_FOLDERS_CONFIG";

/// The folders file to read: `explicit`, else `GROUPER_FOLDERS_CONFIG`, else
/// `<OS config dir>/grouper/folders.json`.
pub fn config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(p) = std::env::var_os(CONFIG_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    dirs::config_dir().map(|d| d.join("grouper").join("folders.json"))
}

/// The file's folders (none when it doesn't exist), then `args` (`name=path[:ro|rw]`),
/// which replace file entries of the same name.
pub fn load(explicit: Option<&Path>, args: &[String]) -> Result<Vec<FolderSpec>, String> {
    let mut specs = match config_path(explicit) {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => parse_config(&text).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        },
        None => Vec::new(),
    };
    for arg in args {
        let spec = FolderSpec::parse_arg(arg)?;
        specs.retain(|s| !s.name.eq_ignore_ascii_case(&spec.name));
        specs.push(spec);
    }
    Ok(specs)
}

