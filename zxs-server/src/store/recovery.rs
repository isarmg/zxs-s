mod recycling;
#[cfg(test)]
mod tests;
mod tree;
pub(crate) use tree::Tree;

use std::{
    ffi::OsStr,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
};

use super::{
    Layout, Store,
    fs_ops::{
        discard_temp, entries, mkdir, mkdir_new, remove_empty_folder, remove_tree_if_present,
        rename, rename_into, rename_noreplace, sync, write_staged_json,
    },
};
use crate::domain::{Change, Commit, Container, Error, Pending, Result, TxId, VersionNum, invalid};

impl Store {
    pub fn dirty_path(&self, tx: &TxId) -> PathBuf {
        self.paths.inflight().join(format!("{tx}.dirty"))
    }

    pub fn pending(&self) -> Result<Vec<(TxId, Pending)>> {
        let mut dirty = Vec::new();
        let inflight = self.paths.inflight();
        if !inflight.try_exists()? {
            return Ok(Vec::new());
        }
        for path in entries(&inflight)? {
            if path.extension() == Some(OsStr::new("tmp")) {
                continue;
            }
            let tx = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|name| name.strip_suffix(".dirty"));
            let tx = tx.and_then(|id| TxId::parse(id).ok()).ok_or_else(|| invalid(format!(
                "unexpected transaction file {} (expected <tx_id>.dirty). Preserve it and use the server version that created it for recovery",
                path.display()
            )))?;
            dirty.push((tx, self.read_json(&path)?));
        }
        Ok(dirty)
    }

    fn checked_path(&self, c: &Container) -> Result<PathBuf> {
        let path = self.paths.container(c);
        if self.container_meta(&path)?.id != c.id {
            return Err(Error::Recovery);
        }
        Ok(path)
    }

    pub fn check_append(&self, previous: &Container, next: VersionNum) -> Result<()> {
        let path = self.checked_path(previous)?;
        let dir = Layout::version(&path, previous.latest_version);
        let head = self
            .validate_version(&dir, previous.latest_version)
            .map_err(|_| Error::Recovery)?;
        if previous.latest_blake3.as_ref() != Some(&head.blake3)
            || entry_exists(&Layout::version(&path, next))?
        {
            return Err(Error::Recovery);
        }
        Ok(())
    }

    pub fn retained(&self, c: &Container) -> Result<VersionNum> {
        let path = self.checked_path(c)?;
        let (first, latest) = self.version_bounds(&path)?;
        if latest != c.latest_version {
            return Err(Error::Recovery);
        }
        Ok(first)
    }

    pub fn prepare_publication(&self, tx: &TxId, change: &Change) -> Result<()> {
        if let Change::Patch {
            previous,
            container,
        } = change
        {
            if previous.tags == container.tags {
                return self.require_directory(&self.paths.container(previous));
            }
            self.checked_path(previous)?;
            let temp = self.pointer_temp(tx);
            write_staged_json(&temp, &container.metadata()).inspect_err(|_| discard_temp(&temp))?;
        } else if let Change::Prune {
            container,
            retired_versions,
        } = change
        {
            self.check_kept_version(&self.paths.container(container), retired_versions.end)?;
        }
        Ok(())
    }

    fn check_kept_version(&self, path: &Path, number: VersionNum) -> Result<()> {
        let directory = Layout::version(path, number);
        self.validate_version(&directory, number)
            .map(drop)
            .map_err(|_| Error::IncompleteHistory(directory))
    }

    pub fn resume_prune(&self, tx: &TxId, pending: &Pending) -> Result<()> {
        if let Pending::Prune {
            path,
            container_id,
            retired,
        } = pending
        {
            let path = self.paths.folder(path);
            if self.container_meta(&path)?.id != *container_id || retired.is_empty() {
                return Err(Error::IncompleteHistory(path));
            }
            self.check_kept_version(&path, retired.end)?;
            self.detach_versions(&path, retired, tx)?;
        }
        Ok(())
    }

    pub fn clean_stages(&self) -> Result<()> {
        // Keep detached prune versions until the storage scan succeeds and marker removal is durable.
        let inflight = self.paths.inflight();
        let markers = entries(&inflight)?;
        if !markers.is_empty() {
            for path in markers {
                fs::remove_file(path)?;
            }
            sync(&inflight)?;
        }
        for path in entries(&self.paths.staging_root())? {
            remove_tree_if_present(&path)?;
        }
        Ok(())
    }

    pub fn apply(&self, tx: &TxId, change: &Change) -> Result<()> {
        match change {
            Change::Publish { commit } => self.publish(commit, tx),
            Change::Patch {
                previous,
                container,
            } => {
                let source = self.paths.container(previous);
                let target = self.paths.container(container);
                if source == target {
                    rename(&self.pointer_temp(tx), &Layout::metadata(&target))
                } else {
                    rename_into(&source, &target)
                }
            }
            Change::Recycle { source, entry } => {
                mkdir_new(&self.paths.recycled_entry(entry))?;
                rename_into(
                    &self.paths.folder(source),
                    &self.paths.archived_container(entry),
                )
            }
            Change::Restore { container, entry } => {
                rename_into(
                    &self.paths.archived_container(entry),
                    &self.paths.container(container),
                )?;
                // Only remove an empty parent. Other entries are outside the requested move.
                match remove_empty_folder(&self.paths.recycled_entry(entry)) {
                    Err(Error::Io(e)) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
                    result => result,
                }
            }
            Change::Purge(entry) => {
                rename_into(&self.paths.recycled_entry(entry), &self.paths.stage(tx))
            }
            Change::CreateFolder { folder } => mkdir_new(&self.paths.folder(folder)),
            Change::MoveFolder { from, to } => {
                rename_into(&self.paths.folder(from), &self.paths.folder(to))
            }
            Change::DeleteFolder { folder } => remove_empty_folder(&self.paths.folder(folder)),
            Change::Prune {
                container,
                retired_versions,
            } => self.detach_versions(&self.paths.container(container), retired_versions, tx),
        }
    }

    fn detach_versions(&self, path: &Path, range: &Range<VersionNum>, tx: &TxId) -> Result<()> {
        let retired = self.paths.stage(tx);
        mkdir(&retired)?;
        for number in range.start.get()..range.end.get() {
            let n = VersionNum::new(number)?;
            let source = Layout::version(path, n);
            let target = Layout::version(&retired, n);
            match rename_noreplace(&source, &target) {
                Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    // A replay can find this version already detached by the same transaction.
                    self.require_directory(&target)?;
                }
                result => result?,
            }
        }
        sync(&retired)?;
        sync(path)
    }

    fn publish(&self, commit: &Commit, tx: &TxId) -> Result<()> {
        let c = &commit.container;
        let path = self.paths.container(c);
        let stage = self.paths.stage(tx);
        let n = commit.version.number;
        if n == VersionNum::FIRST {
            rename_into(&stage, &path)
        } else {
            rename_into(&Layout::version(&stage, n), &Layout::version(&path, n))
        }
    }
}

fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
