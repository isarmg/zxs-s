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
        discard_temp, entries, mkdir_new, remove_empty_folder, remove_tree_if_present, rename,
        rename_into, rename_noreplace, sync, write_staged_json,
    },
};
use crate::domain::{
    Change, Commit, Container, ContainerMeta, Error, Result, TxId, VersionNum, invalid,
};

impl Store {
    pub fn dirty_path(&self, tx: &TxId) -> PathBuf {
        self.paths.inflight().join(format!("{tx}.dirty"))
    }

    pub fn pending(&self) -> Result<Vec<crate::domain::Pending>> {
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
            if tx.is_none_or(|id| TxId::parse(id).is_err()) {
                return Err(invalid(format!(
                    "unexpected transaction file {} (expected <tx_id>.dirty). Preserve it and use the server version that created it for recovery",
                    path.display()
                )));
            }
            dirty.push(self.read_json(&path)?);
        }
        Ok(dirty)
    }

    fn checked_meta(&self, container: &Container) -> Result<ContainerMeta> {
        let path = self.paths.container(container);
        let meta = self.container_meta(&path)?;
        if meta.id != container.id {
            return Err(Error::Recovery);
        }
        Ok(meta)
    }

    pub fn retained(&self, c: &Container) -> Result<VersionNum> {
        let meta = self.checked_meta(c)?;
        if meta.latest_version != c.latest_version {
            return Err(Error::Recovery);
        }
        Ok(meta.first_retained_version)
    }

    pub fn prepare_publication(&self, tx: &TxId, change: &Change) -> Result<()> {
        let (c, first) = match change {
            Change::Publish { commit } if commit.version.number != VersionNum::FIRST => {
                let c = &commit.container;
                let old = self.checked_meta(c)?;
                if commit.version.number != old.latest_version.next()? {
                    return Err(Error::Recovery);
                }
                (c, old.first_retained_version)
            }
            Change::Patch {
                previous,
                container,
            } => {
                let first = self.checked_meta(previous)?.first_retained_version;
                if previous.tags == container.tags {
                    return Ok(());
                }
                (container, first)
            }
            Change::Prune {
                container,
                retired_versions,
            } => (container, retired_versions.end),
            _ => return Ok(()),
        };
        let pointer = self.pointer_temp(tx);
        write_staged_json(&pointer, &c.metadata(first)).inspect_err(|_| discard_temp(&pointer))
    }

    pub fn clean_stages(&self) -> Result<()> {
        for path in entries(&self.paths.staging_root())? {
            remove_tree_if_present(&path)?;
        }
        // The rebuilt index is durable before its transaction markers are removed.
        let inflight = self.paths.inflight();
        let markers = entries(&inflight)?;
        if !markers.is_empty() {
            for path in markers {
                fs::remove_file(path)?;
            }
            sync(&inflight)?;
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
                    self.install_pointer(&target, tx)
                } else {
                    rename_into(&source, &target)
                }
            }
            Change::Recycle { source, entry } => {
                let archive = self.paths.recycled_entry(entry);
                mkdir_new(&archive)?;
                rename_into(
                    &self.paths.folder(source),
                    &archive.join(entry.container.name.as_str()),
                )
            }
            Change::Restore { detail, entry } => {
                let archive = self.paths.recycled_entry(entry);
                rename_into(
                    &archive.join(entry.container.name.as_str()),
                    &self.paths.container(&detail.container),
                )?;
                remove_empty_folder(&archive)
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
            } => self.apply_prune(container, retired_versions, tx),
        }
    }

    fn install_pointer(&self, path: &Path, tx: &TxId) -> Result<()> {
        rename(&self.pointer_temp(tx), &Layout::metadata(path))
    }

    fn apply_prune(
        &self,
        container: &Container,
        retired_versions: &Range<VersionNum>,
        tx: &TxId,
    ) -> Result<()> {
        let path = self.paths.container(container);
        self.install_pointer(&path, tx)?;
        let retired = self.paths.stage(tx);
        mkdir_new(&retired)?;
        for number in retired_versions.start.get()..retired_versions.end.get() {
            let n = VersionNum::new(number)?;
            rename_noreplace(&Layout::version(&path, n), &Layout::version(&retired, n))?;
        }
        sync(&retired)?;
        sync(&path)
    }

    fn publish(&self, commit: &Commit, tx: &TxId) -> Result<()> {
        let c = &commit.container;
        let path = self.paths.container(c);
        let stage = self.paths.stage(tx);
        let n = commit.version.number;
        if n == VersionNum::FIRST {
            rename_into(&stage, &path)
        } else {
            rename_into(&Layout::version(&stage, n), &Layout::version(&path, n))?;
            self.install_pointer(&path, tx)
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
