use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::profile::{directory, load_metadata, save_metadata, writable_directory};
use crate::domain::{Result, invalid};

const SETTINGS: &str = "workspace-location.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    path: PathBuf,
}

/// Reads the selected workspace path.
/// # Errors
/// Returns an error if the setting cannot be read or decoded.
pub fn configured_workspace() -> Result<Option<PathBuf>> {
    Ok(load_metadata::<Location>(&directory()?.join(SETTINGS))?.map(|location| location.path))
}

/// Selects an existing directory for subsequent workspace operations.
/// # Errors
/// Returns an error if the directory or setting cannot be opened.
pub fn select_workspace(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid("请输入工作区目录的绝对路径"));
    }
    let path = path.canonicalize()?;
    if !path.is_dir() {
        return Err(invalid("工作区须是已有文件夹"));
    }
    let location = Location { path };
    save_metadata(&writable_directory()?, SETTINGS, &location)?;
    Ok(location.path)
}
