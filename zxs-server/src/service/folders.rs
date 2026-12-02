use std::collections::BTreeSet;

use crate::{
    domain::{DiskName, Error, Folder, FolderMove, FolderPage, Recycled, TxId},
    store::{DiskKind, Store},
};

use super::{
    Change, ContainerId, FolderPath, Resource, Result, StageGuard, State, new_tx_id, now,
    publication::Staged, writes::FolderOperation,
};

impl State {
    pub fn folders(&self, folder: &FolderPath, recursive: bool) -> Result<FolderPage> {
        self.healthy()?;
        self.db.folders(folder, recursive)
    }

    pub fn create_folder(&self, folder: FolderPath) -> Result<(Folder, bool)> {
        self.folder_disk(&folder)?;
        let tx_id = new_tx_id()?;
        let write = self.writes.admit(&tx_id, &[&folder])?;
        let created = self.publish(write, &[Resource::Path(&folder)], || {
            self.require_parent(&folder.parent().ok_or(Error::Recovery)?)?;
            if self.db.has_folder(&folder)? {
                self.store.require_folder_on_disk(&folder)?;
                return Ok((false, None));
            }
            self.db.check_new_folder(&folder)?;
            self.store.require_vacant_target(&folder)?;
            let change = Change::CreateFolder {
                folder: folder.clone(),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((true, cleanup))
        })?;
        Ok((Folder { folder }, created))
    }

    pub fn move_folder(&self, movement: FolderMove) -> Result<Folder> {
        let FolderMove { from, to } = &movement;
        let cross_disk = self.folder_disk(from)? != self.folder_disk(to)?;
        let tx_id = new_tx_id()?;
        let resources = [Resource::Path(from), Resource::Path(to)];
        let (staged, replacements) = if cross_disk {
            // Fail fast before freezing; `copy_folder` re-checks authoritatively under the freeze.
            {
                let _guard = self.lock_resources(&resources)?;
                self.db.require_folder(from)?;
                self.check_folder_target(to, None)?;
            }
            let (write, frozen) = self.writes.freeze_move(&tx_id, from, to)?;
            let mut staged = Staged::new((Some(frozen), write), None);
            let replacements = self.copy_folder(&movement, &tx_id, &mut staged.stages)?;
            (staged, Some(replacements))
        } else {
            (
                Staged::new((None, self.writes.admit(&tx_id, &[from, to])?), None),
                None,
            )
        };
        self.publish(staged, &resources, || {
            if from == to {
                self.db.require_folder(from)?;
                self.require_parent(&to.parent().ok_or(Error::Recovery)?)?;
                self.store.require_folder_on_disk(from)?;
                return Ok(((), None));
            }
            self.check_folder_target(to, (!cross_disk).then_some(from))?;
            if !cross_disk {
                self.store.require_folder_on_disk(from)?;
            }
            let change = Change::MoveFolder {
                from: from.clone(),
                to: to.clone(),
                replacements,
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok(((), cleanup))
        })?;
        Ok(Folder {
            folder: movement.to,
        })
    }

    fn check_folder_target(&self, to: &FolderPath, from: Option<&FolderPath>) -> Result<()> {
        if let Some(source) = from {
            self.db.check_move_folder(source, to)?;
        } else {
            self.db.check_new_folder(to)?;
        }
        self.require_parent(&to.parent().ok_or(Error::Recovery)?)?;
        self.store.require_vacant_target(to)
    }

    fn copy_folder(
        &self,
        movement: &FolderMove,
        tx: &TxId,
        stage: &mut Option<StageGuard>,
    ) -> Result<Vec<(ContainerId, ContainerId)>> {
        let (containers, folders) = {
            let _guard = self
                .lock_resources(&[Resource::Path(&movement.from), Resource::Path(&movement.to)])?;
            self.check_folder_target(&movement.to, Some(&movement.from))?;
            (
                self.db.subtree_containers(&movement.from)?,
                self.db.folders(&movement.from, true)?.folders,
            )
        };
        self.store
            .require_disk(DiskKind::Data, &movement.from.disk()?)?;
        self.store.require_folder_on_disk(&movement.from)?;
        let source = self.store.paths.folder(&movement.from);
        self.store
            .check_subtree(&source, &containers, Some(folders))?;
        let mut replacements = Vec::with_capacity(containers.len());
        self.store.prepare_move(movement, tx, stage, |target| {
            for container in containers {
                let original = self.store.paths.container(&container);
                let relative = original
                    .strip_prefix(&source)
                    .map_err(|_| Error::Recovery)?;
                let copied = target.join(relative);
                let old = container.id.clone();
                let expected = self.db.frozen_history(container)?;
                let new = super::new_container_id()?;
                Store::prepare_copy(&copied, &expected, &new)?;
                replacements.push((old, new));
            }
            Ok(())
        })?;
        Ok(replacements)
    }

    fn prepare_recycle_tree(
        &self,
        folder: &FolderPath,
        tx: &TxId,
        stages: &mut Vec<StageGuard>,
    ) -> Result<Vec<Recycled>> {
        self.healthy()?;
        self.db.require_folder(folder)?;
        let containers = self.db.subtree_containers(folder)?;
        self.store.require_disk(DiskKind::Data, &folder.disk()?)?;
        self.store.require_folder_on_disk(folder)?;
        self.store
            .check_subtree(&self.store.paths.folder(folder), &containers, None)?;
        if containers.is_empty() {
            return Ok(Vec::new());
        }
        let mut selection = self.store.recycle_targets()?;
        let mut disks = BTreeSet::new();
        let mut archives = Vec::with_capacity(containers.len());
        let at = now();
        for container in containers {
            let history = self.db.frozen_history(container)?;
            let disk = selection.select(history.payload_size())?;
            if disks.insert(disk.clone()) {
                stages.push(self.store.stage(DiskKind::Recycle, &disk, tx)?);
            }
            let entry = super::changes::recycle_entry(at, &history.container, disk)?;
            self.store.prepare_archive(tx, &entry, &history)?;
            archives.push(entry);
        }
        Ok(archives)
    }

    fn folder_disk(&self, folder: &FolderPath) -> Result<DiskName> {
        folder.require_child()?;
        self.store.paths.data_disk(folder)
    }

    pub fn remove_folder(&self, folder: FolderPath, recursive: bool) -> Result<Folder> {
        self.folder_disk(&folder)?;
        let tx_id = new_tx_id()?;
        if !recursive {
            let write = self.writes.admit(&tx_id, &[&folder])?;
            self.publish(write, &[Resource::Path(&folder)], || {
                self.db.check_delete_folder(&folder)?;
                self.store.check_empty_folder(&folder)?;
                let change = Change::DeleteFolder {
                    folder: folder.clone(),
                };
                let cleanup = self.transact(&tx_id, &change)?;
                Ok(((), cleanup))
            })?;
            return Ok(Folder { folder });
        }
        // Reject missing folders before freezing so an invalid request cannot wait on active writes.
        self.healthy()?;
        self.db.require_folder(&folder)?;
        let frozen = self.writes.freeze(&folder, FolderOperation::Recycle)?;
        let mut staged = Staged::new(frozen, Vec::new());
        let archives = self.prepare_recycle_tree(&folder, &tx_id, &mut staged.stages)?;
        let change = Change::Recycle {
            source: folder.clone(),
            entries: archives,
        };
        self.publish(staged, &[Resource::Path(&folder)], || {
            let cleanup = self.transact(&tx_id, &change)?;
            Ok(((), cleanup))
        })?;
        Ok(Folder { folder })
    }
}
