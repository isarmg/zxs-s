use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use crate::domain::{Error, LocalPath, Result};

pub fn exact_entry(path: &Path) -> Result<bool> {
    let Some(name) = path.file_name() else {
        return Ok(false);
    };
    for entry in super::if_present(fs::read_dir(super::parent(path)?))?
        .into_iter()
        .flatten()
    {
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn checked_join(root: &Path, relative: &LocalPath) -> Result<PathBuf> {
    join(root, relative, exact_entry)
}

pub fn preflight_creation(path: &Path) -> Result<()> {
    let mut base = path;
    let mut missing = Vec::new();
    while super::kind(base)?.is_none() {
        if let Some(name) = base.file_name() {
            missing.push(name);
        }
        base = super::parent(base)?;
    }
    if missing.is_empty() {
        return Ok(());
    }
    let probe = super::TempDir::create(base)?;
    let mut trial = probe.path.clone();
    for name in missing.into_iter().rev() {
        trial.push(name);
        fs::create_dir(&trial)?;
        if !exact_entry(&trial)? {
            return Err(Error::LocalConflict(format!(
                "目标文件系统会改变请求的名称 {}",
                path.display()
            )));
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct ExactPaths(HashMap<PathBuf, HashSet<OsString>>);

impl ExactPaths {
    pub fn join(&mut self, root: &Path, relative: &LocalPath) -> Result<PathBuf> {
        join(root, relative, |path| self.contains(path))
    }

    pub fn contains(&mut self, path: &Path) -> Result<bool> {
        let directory = super::parent(path)?;
        if !self.0.contains_key(directory) {
            let names = super::if_present(fs::read_dir(directory))?
                .into_iter()
                .flatten()
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<_>>()?;
            self.0.insert(directory.into(), names);
        }
        Ok(path
            .file_name()
            .is_some_and(|name| self.0[directory].contains(name)))
    }

    pub fn remember(&mut self, path: &Path) {
        for ancestor in path.ancestors() {
            if let Some((directory, name)) = ancestor.parent().zip(ancestor.file_name())
                && let Some(names) = self.0.get_mut(directory)
            {
                names.insert(name.to_owned());
            }
        }
    }
}

fn join(
    root: &Path,
    relative: &LocalPath,
    mut matches: impl FnMut(&Path) -> Result<bool>,
) -> Result<PathBuf> {
    let mut path = root.to_owned();
    if relative.is_root() {
        return Ok(path);
    }
    for part in relative.as_str().split('/') {
        path.push(part);
        let Some(metadata) = super::if_present(fs::symlink_metadata(&path))? else {
            continue;
        };
        if !matches(&path)? {
            return Err(Error::LocalConflict(format!(
                "本地目标名称与磁盘上的实际拼写冲突 {}",
                path.display()
            )));
        }
        if metadata.file_type().is_symlink() {
            return Err(Error::SymbolicLink(path));
        }
    }
    Ok(path)
}
