use std::{
    fs, io,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

use crate::domain::{Error, LocalPath, Result, file_name_key, invalid};

pub fn check_unique_name(path: &Path) -> Result<()> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let key = file_name_key(name);
    find_name(super::parent(path)?, name, |other| {
        file_name_key(other) == key
    })?;
    Ok(())
}

pub fn checked_join(root: &Path, relative: &LocalPath) -> Result<PathBuf> {
    join_spelling(root, relative, relative.as_str(), 0)
}

pub(super) fn require_directory_spelling(root: &Path, directory: &Path) -> Result<()> {
    if cfg!(any(windows, target_os = "macos")) {
        for requested in directory.ancestors().take_while(|path| *path != root) {
            let Some(actual) = super::if_present(requested.canonicalize())? else {
                continue;
            };
            if actual == requested {
                return Ok(());
            }
            let actual_part = actual.strip_prefix(root).ok().and_then(Path::to_str);
            let requested_part = requested.strip_prefix(root).ok().and_then(Path::to_str);
            return match actual_part.zip(requested_part) {
                Some((left, right)) if left.nfc().eq(right.nfc()) => Ok(()),
                _ => Err(case_conflict(&actual, requested)),
            };
        }
    }
    Ok(())
}

pub(super) fn join_spelling(
    root: &Path,
    relative: &LocalPath,
    supplied: &str,
    folder_depth: usize,
) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    if relative.is_root() {
        return Ok(path);
    }
    let parts = relative.as_str().split('/').zip(supplied.split('/'));
    for (depth, (part, raw)) in parts.enumerate() {
        let directory = path.clone();
        let same_spelling = |name: &str| name.nfc().eq(part.chars());
        path.push(part);
        if part != raw {
            if let Some(actual) = find_name(&directory, part, same_spelling)? {
                path = actual;
            } else if depth < folder_depth && path.try_exists()? {
                // An insensitive lookup can succeed under the old directory spelling.
                return Err(case_conflict(&directory.join(raw), &path));
            }
        }
        let file_type = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let key = (depth < folder_depth).then(|| file_name_key(part));
                let Some(actual) = find_name(&directory, part, |name| {
                    key.as_ref()
                        .map_or_else(|| same_spelling(name), |key| file_name_key(name) == *key)
                })?
                else {
                    continue;
                };
                if key.is_some()
                    && actual
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| !same_spelling(name))
                {
                    return Err(case_conflict(&actual, &path));
                }
                path = actual;
                fs::symlink_metadata(&path)?.file_type()
            }
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => continue,
            Err(error) => return Err(error.into()),
        };
        if file_type.is_symlink() {
            return Err(Error::SymbolicLink(path));
        }
    }
    Ok(path)
}

fn case_conflict(actual: &Path, target: &Path) -> Error {
    Error::LocalConflict(format!(
        "本地路径「{}」与目标「{}」的大小写不一致",
        actual.display(),
        target.display()
    ))
}

fn find_name(
    directory: &Path,
    part: &str,
    matches: impl Fn(&str) -> bool,
) -> Result<Option<PathBuf>> {
    let Some(children) = super::if_present(fs::read_dir(directory))? else {
        return Ok(None);
    };
    let mut matching = None;
    for entry in children {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(&matches)
            && matching.replace(entry.path()).is_some()
        {
            return Err(invalid(format!("multiple canonical spellings of {part}")));
        }
    }
    Ok(matching)
}
