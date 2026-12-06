mod moving;
mod recycling;
#[cfg(test)]
mod tests;
mod tree;

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::{
    DiskKind, Layout, Store,
    fs_ops::{
        container_meta, discard_temp, entries, mkdir_new, read_json, remove_empty_folder,
        remove_file, remove_tree_if_present, rename, rename_into, sync, validate_version,
        version_numbers, write_staged_json,
    },
};
use crate::domain::{
    Change, Commit, Container, ContainerId, ContainerMeta, DiskName, Error, Result, TxId,
    VersionNum, invalid,
};

impl Store {
    pub fn require_current_container(&self, container: &Container) -> Result<DiskName> {
        let disk = container.folder.disk()?;
        self.require_disk(DiskKind::Data, &disk)?;
        self.require_folder_on_disk(&container.folder)?;
        require_container(&self.paths.container(container), &container.id)?;
        Ok(disk)
    }

    pub fn check_append(&self, c: &Container) -> Result<()> {
        self.require_disk(DiskKind::Data, &c.folder.disk()?)?;
        let path = self.paths.container(c);
        require_container(&path, &c.id)?;
        let latest = version_numbers(&path)
            .map_err(|_| Error::Recovery)?
            .into_iter()
            .max();
        if latest != Some(c.latest_version) {
            return Err(Error::Recovery);
        }
        let head = validate_version(&Layout::version(&path, c.latest_version), c.latest_version)
            .map_err(|_| Error::Recovery)?;
        if c.latest_blake3 != head.blake3 {
            return Err(Error::Recovery);
        }
        Ok(())
    }

    pub fn prepare_publication(&self, tx: &TxId, change: &Change<'_>) -> Result<()> {
        use DiskKind::{Data, Recycle};

        match change {
            Change::Publish { commit } => self.require_disk(Data, &commit.container.folder.disk()?),
            Change::UpdateTags(container) => {
                let disk = self.require_current_container(container)?;
                let temp = self.metadata_temp(&disk, tx);
                write_staged_json(&temp, &container.metadata()).inspect_err(|_| discard_temp(&temp))
            }
            Change::MoveContainer {
                previous,
                container,
                staged,
            } => {
                let source = previous.folder.disk()?;
                let target = container.folder.disk()?;
                self.require_disk(Data, &source)?;
                if source != target {
                    self.require_disk(Data, &target)?;
                }
                if !staged {
                    require_container(&self.paths.container(previous), &previous.id)?;
                }
                Ok(())
            }
            Change::Restore { detail, entry } => {
                self.require_disk(Data, &detail.container.folder.disk()?)?;
                self.require_disk(Recycle, &entry.recycle_disk)
            }
            Change::CreateFolder { folder }
            | Change::DeleteFolder { folder }
            | Change::MoveFolder { from: folder, .. } => self.require_disk(Data, &folder.disk()?),
            Change::Recycle { source, entry } => {
                self.require_disk(Data, &source.disk()?)?;
                self.require_disk(Recycle, &entry.recycle_disk)
            }
            Change::Purge(entry) => self.require_disk(Recycle, &entry.recycle_disk),
        }
    }

    pub fn reset_staging(&self) -> Result<()> {
        use rayon::prelude::*;
        let roots = self.paths.staging_roots();
        roots.into_par_iter().try_for_each(|root| {
            match fs::symlink_metadata(&root) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    return Err(invalid(format!(
                        "not a staging directory: {}",
                        root.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return mkdir_new(&root),
                Err(error) => return Err(error.into()),
            }
            entries(&root)?.iter().try_for_each(|path| {
                if path.extension().is_some_and(|v| v == "tmp") {
                    remove_file(path)
                } else {
                    remove_tree_if_present(path)
                }
            })
        })
    }

    pub fn apply(&self, tx: &TxId, change: &Change<'_>) -> Result<Option<PathBuf>> {
        Ok(match change {
            Change::Publish { commit } => {
                self.publish(commit, tx)?;
                None
            }
            Change::UpdateTags(container) => {
                rename(
                    &self.metadata_temp(&container.folder.disk()?, tx),
                    &Layout::metadata(&self.paths.container(container)),
                )?;
                None
            }
            Change::MoveContainer {
                previous,
                container,
                staged,
            } => self.move_container(previous, container, tx, *staged)?,
            Change::Recycle { source, entry } => Some(self.apply_archive(source, tx, entry)?),
            Change::Restore { detail, entry } => {
                Some(self.install_restore(&detail.container, entry, tx)?)
            }
            Change::Purge(entry) => Some(self.detach_archive(entry, tx)?),
            Change::CreateFolder { folder } => {
                mkdir_new(&self.paths.folder(folder))?;
                None
            }
            Change::MoveFolder { from, to } => {
                rename_into(&self.paths.folder(from), &self.paths.folder(to))?;
                None
            }
            Change::DeleteFolder { folder } => {
                remove_empty_folder(&self.paths.folder(folder))?;
                None
            }
        })
    }

    fn publish(&self, commit: &Commit, tx: &TxId) -> Result<()> {
        let c = &commit.container;
        let disk = self.paths.data_disk(&c.folder)?;
        let path = self.paths.container(c);
        let stage = self.paths.stage(&disk, tx);
        let n = commit.version.number;
        if n == VersionNum::FIRST {
            rename_into(&stage, &path)
        } else {
            rename_into(&Layout::version(&stage, n), &Layout::version(&path, n))
        }
    }

    fn move_container(
        &self,
        previous: &Container,
        container: &Container,
        tx: &TxId,
        staged: bool,
    ) -> Result<Option<PathBuf>> {
        if staged {
            let from = previous.folder.child(&previous.name)?;
            let to = container.folder.child(&container.name)?;
            let source_disk = self.paths.data_disk(&from)?;
            let target_disk = self.paths.data_disk(&to)?;
            return moving::publish_then_retire(
                &self.paths.stage(&target_disk, tx),
                &self.paths.folder(&to),
                &self.paths.folder(&from),
                self.paths.stage(&source_disk, tx),
            )
            .map(Some);
        }
        rename_into(
            &self.paths.container(previous),
            &self.paths.container(container),
        )?;
        Ok(None)
    }
}

fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn require_container(path: &Path, id: &ContainerId) -> Result<ContainerMeta> {
    let container = container_meta(path)?;
    if &container.id != id {
        return Err(Error::Recovery);
    }
    Ok(container)
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir(target)?;
    copy_tree_contents(source, target)
}

// The caller owns the empty target directory. The staging parent is synced when it is published.
fn copy_tree_contents(source: &Path, target: &Path) -> Result<()> {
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
