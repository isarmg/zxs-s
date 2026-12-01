mod moving;
mod recycling;
#[cfg(test)]
mod tests;
mod tree;

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    DiskKind, Layout, Store,
    fs_ops::{
        atomic_json, entries, mkdir, mkdir_new, read_json, remove_empty_folder, remove_file,
        remove_tree_if_present, rename, rename_into, sync, write_staged_json,
    },
};
use crate::domain::{
    Change, Commit, Container, ContainerId, ContainerMeta, DiskId, DiskName, Error, FileName,
    FolderPath, RecycleId, Result, TxId, VersionNum, invalid,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecycleManifest {
    recycle_id: RecycleId,
    recycled_at: u64,
    original_name: FileName,
}

impl Store {
    pub fn dirty_path(&self) -> PathBuf {
        self.paths.inflight().join("dirty")
    }

    pub fn dirty_disks(&self) -> Result<Option<Vec<DiskId>>> {
        let mut dirty = None;
        let inflight = self.paths.inflight();
        if !inflight.try_exists()? {
            return Ok(None);
        }
        for path in entries(&inflight)? {
            if path == self.dirty_path() {
                dirty = Some(read_json(&path)?);
            } else {
                match path.extension().and_then(OsStr::to_str) {
                    Some("tmp") => {}
                    Some("json" | "items") => {
                        return Err(invalid(
                            "unfinished legacy transaction: run the previous server's rebuild-index before upgrading",
                        ));
                    }
                    _ => {
                        return Err(invalid(format!(
                            "unexpected transaction file {}",
                            path.display()
                        )));
                    }
                }
            }
        }
        Ok(dirty)
    }

    pub fn retained(&self, c: &Container) -> Result<VersionNum> {
        Ok(require_container(&self.paths.container(c), &c.id)?.first_retained_version)
    }

    pub fn prepare_publication(&self, change: &Change) -> Result<()> {
        let (c, first) = match change {
            Change::Publish { commit } if commit.version.number == VersionNum::FIRST => {
                (&commit.container, VersionNum::FIRST)
            }
            Change::Publish { commit } => {
                let c = &commit.container;
                let previous = require_container(&self.paths.container(c), &c.id)?;
                if commit.version.number != previous.latest_version.next()? {
                    return Err(Error::Recovery);
                }
                (c, previous.first_retained_version)
            }
            Change::Patch {
                previous,
                container,
                staged: false,
            } => {
                let first = self.retained(previous)?;
                if previous.tags == container.tags {
                    return Ok(());
                }
                (container, first)
            }
            Change::Prune {
                container,
                first_retained_version,
            } => (container, *first_retained_version),
            _ => return Ok(()),
        };
        let disk = c.folder.disk()?;
        write_staged_json(&self.pointer_temp(&disk, &c.id), &c.metadata(first))
    }

    pub fn start(&self, change: &Change) -> Result<()> {
        let mut disks = std::collections::BTreeSet::new();
        let mut add = |kind, name: &DiskName| {
            let group = match kind {
                DiskKind::Data => &self.paths.data_disks,
                DiskKind::Recycle => &self.paths.recycle_disks,
            };
            let disk = group
                .iter()
                .find(|d| &d.name == name)
                .ok_or(Error::Recovery)?;
            if disks.insert(disk.disk_id.clone()) {
                self.check_disk(kind, disk)?;
            }
            Ok::<_, Error>(())
        };
        let data = DiskKind::Data;
        let recycle = DiskKind::Recycle;
        match change {
            Change::Publish { commit } => add(data, &commit.container.folder.disk()?)?,
            Change::Patch {
                previous,
                container,
                ..
            } => {
                add(data, &previous.folder.disk()?)?;
                add(data, &container.folder.disk()?)?;
            }
            Change::Restore { detail, entry } => {
                add(data, &detail.container.folder.disk()?)?;
                add(recycle, &entry.recycle_disk)?;
            }
            Change::Recycle { source, entry } => {
                add(data, &source.disk()?)?;
                add(recycle, &entry.recycle_disk)?;
            }
            Change::CreateFolder { folder } | Change::DeleteFolder { folder } => {
                add(data, &folder.disk()?)?;
            }
            Change::RecycleTree { folder, entries } => {
                add(data, &folder.disk()?)?;
                for entry in entries {
                    add(recycle, &entry.recycle_disk)?;
                }
            }
            Change::Prune { container, .. } => add(data, &container.folder.disk()?)?,
            Change::MoveFolder { from, to, .. } => {
                add(data, &from.disk()?)?;
                add(data, &to.disk()?)?;
            }
            Change::Purge { entry } => add(recycle, &entry.recycle_disk)?,
            Change::PurgeAll { entries } => {
                for entry in entries {
                    add(recycle, &entry.recycle_disk)?;
                }
            }
        }
        atomic_json(&self.dirty_path(), &disks)
    }

    pub fn clean_stages(&self) -> Result<()> {
        use rayon::prelude::*;
        let inflight = self.paths.inflight();
        sync(&inflight)?;
        self.paths.spools().into_par_iter().try_for_each(|root| {
            entries(&root)?.iter().try_for_each(|path| {
                if path.extension().is_some_and(|v| v == "tmp") {
                    remove_file(path)
                } else {
                    remove_tree_if_present(path)
                }
            })
        })?;
        for path in entries(&inflight)? {
            if path.extension().is_some_and(|value| value == "tmp") {
                remove_file(&path)?;
            }
        }
        Ok(())
    }

    pub fn apply(&self, tx: &TxId, change: &Change) -> Result<Vec<PathBuf>> {
        let mut cleanup = Vec::new();
        match change {
            Change::Publish { commit } => self.publish(commit, tx)?,
            Change::Patch {
                previous,
                container,
                staged,
            } => cleanup.extend(self.patch(previous, container, tx, *staged)?),
            Change::Recycle { source, entry } => {
                let source = source.child(entry.container.name.as_str())?;
                cleanup.push(self.apply_archives(&source, tx, std::slice::from_ref(entry))?);
            }
            Change::Restore { detail, entry } => {
                return self.install_restore(&detail.container, entry, tx);
            }
            Change::RecycleTree { folder, entries } => {
                cleanup.push(self.apply_archives(folder, tx, entries)?);
            }
            Change::Purge { entry } => {
                return self.move_recycle_batches(tx, std::slice::from_ref(entry), false);
            }
            Change::PurgeAll { entries } => return self.move_recycle_batches(tx, entries, false),
            Change::CreateFolder { folder } => {
                mkdir_new(&self.paths.folder(folder))?;
            }
            Change::MoveFolder {
                from,
                to,
                replacements,
            } => {
                if replacements.is_some() {
                    cleanup.push(self.install_move(from, to, tx)?);
                } else {
                    self.move_folder(from, to)?;
                }
            }
            Change::DeleteFolder { folder } => {
                remove_empty_folder(&self.paths.folder(folder))?;
            }
            Change::Prune {
                container,
                first_retained_version,
            } => cleanup.push(self.apply_prune(container, *first_retained_version, tx)?),
        }
        Ok(cleanup)
    }

    fn install_pointer(&self, path: &Path, c: &Container) -> Result<()> {
        rename(
            &self.pointer_temp(&c.folder.disk()?, &c.id),
            &Layout::metadata(path),
        )
    }

    fn apply_prune(
        &self,
        container: &Container,
        retained: VersionNum,
        tx: &TxId,
    ) -> Result<PathBuf> {
        self.paths.data_disk(&container.folder)?;
        let path = self.paths.container(container);
        let meta = require_container(&path, &container.id)?;
        let first = meta.first_retained_version;
        if first > retained
            || retained > meta.latest_version
            || meta.latest_version != container.latest_version
        {
            return Err(Error::Recovery);
        }
        self.install_pointer(&path, container)?;
        let retired = self
            .paths
            .trash(DiskKind::Data, &container.folder.disk()?, tx);
        mkdir(&retired)?;
        for number in first.get()..retained.get() {
            let n = VersionNum::new(number)?;
            rename_into(&Layout::version(&path, n), &Layout::version(&retired, n))?;
        }
        Ok(retired)
    }

    fn publish(&self, commit: &Commit, tx: &TxId) -> Result<()> {
        let c = &commit.container;
        let disk = self.paths.data_disk(&c.folder)?;
        let path = self.paths.container(c);
        let stage = self.paths.stage(DiskKind::Data, &disk, tx);
        let version = Layout::staged_version(&stage);
        if commit.version.number == VersionNum::FIRST {
            let tree = stage.join("tree");
            mkdir(&tree)?;
            rename_into(&version, &Layout::version(&tree, VersionNum::FIRST))?;
            self.install_pointer(&tree, c)?;
            rename_into(&tree, &path)
        } else {
            rename_into(&version, &Layout::version(&path, commit.version.number))?;
            self.install_pointer(&path, c)
        }
    }

    fn patch(
        &self,
        previous: &Container,
        container: &Container,
        tx: &TxId,
        staged: bool,
    ) -> Result<Option<PathBuf>> {
        if staged {
            let from = previous.folder.child(previous.name.as_str())?;
            let to = container.folder.child(container.name.as_str())?;
            return Ok(Some(self.install_move(&from, &to, tx)?));
        }
        self.paths.data_disk(&container.folder)?;
        let source = self.paths.container(previous);
        let target = self.paths.container(container);
        if source == target {
            self.install_pointer(&target, container)?;
        } else {
            rename_into(&source, &target)?;
        }
        Ok(None)
    }

    fn move_folder(&self, from: &FolderPath, to: &FolderPath) -> Result<()> {
        self.paths.data_disk(to)?;
        rename_into(&self.paths.folder(from), &self.paths.folder(to))
    }
}

fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn require_directory(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_dir() && !Layout::metadata(path).try_exists()? {
        Ok(())
    } else {
        Err(Error::Recovery)
    }
}

fn require_container(path: &Path, id: &ContainerId) -> Result<ContainerMeta> {
    let container: ContainerMeta = read_json(&Layout::metadata(path))?;
    if &container.id != id {
        return Err(Error::Recovery);
    }
    Ok(container)
}

// Flush the copied subtree; the staging parent is synced when the tree is published.
fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let original = entry.path();
        let copy = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&original, &copy)?;
        } else if kind.is_file() {
            fs::copy(&original, &copy)?;
            sync(&copy)?;
        } else {
            return Err(invalid(format!(
                "unsupported entry in storage {}",
                original.display()
            )));
        }
    }
    sync(target)
}
