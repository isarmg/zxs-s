use std::collections::BTreeSet;

use crate::{
    domain::{DiskName, Error, Folder, FolderMove, FolderPage, Recycled, TxId},
    store::{Store, require_directory},
};

use super::{
    Change, FolderPath, Result, StageGuard, State, invalid, new_tx_id, now, writes::FolderOperation,
};

impl State {
    pub fn folders(&self, folder: &FolderPath, recursive: bool) -> Result<FolderPage> {
        self.healthy()?;
        self.db.folders(folder, recursive)
    }

    pub fn edit_folder(&self, change: &Change) -> Result<(Folder, bool)> {
        let tx_id = new_tx_id()?;
        let (folder, create) = match change {
            Change::CreateFolder { folder } => (folder, true),
            Change::DeleteFolder { folder } => (folder, false),
            _ => return Err(invalid("expected a folder operation")),
        };
        self.folder_disk(folder)?;
        let write = self.writes.admit(&tx_id, &[folder])?;
        let folder = folder.clone();
        let result = Folder { folder };
        self.publish(write, || {
            if create {
                if self.db.has_folder(&result.folder)? {
                    return Ok(((result, false), Vec::new()));
                }
                let missing = self.db.check_new_folder(&result.folder)?;
                self.store
                    .require_vacant_target(&result.folder, missing.as_ref())?;
            } else {
                self.db.check_delete_folder(&result.folder)?;
                self.store.check_empty_folder(&result.folder)?;
            }
            let cleanup = self.transact(&tx_id, change)?;
            Ok(((result, create), cleanup))
        })
    }

    pub fn move_folder(&self, movement: FolderMove) -> Result<Folder> {
        let FolderMove { from, to } = &movement;
        let cross_disk = self.folder_disk(from)? != self.folder_disk(to)?;
        let tx_id = new_tx_id()?;
        // Keep failed staging until the path registrations have dropped.
        let mut _stage = None;
        let mut replacements = Vec::new();
        let (write, frozen) = if cross_disk {
            // Recycling the destination must wait for this move if it has already been admitted.
            let write = self.writes.admit(&tx_id, &[to])?;
            self.read_publication(|| {
                self.db.require_folder(from)?;
                let missing = self.db.check_new_folder(to)?;
                self.store.require_vacant_target(to, missing.as_ref())
            })?;
            let frozen = self.writes.freeze(from, FolderOperation::Move)?;
            let (staging, prepared) = self.copy_folder(&movement, &tx_id, &mut replacements)?;
            _stage = staging;
            prepared?;
            (write, Some(frozen))
        } else {
            (self.writes.admit(&tx_id, &[from, to])?, None)
        };
        let FolderMove { from, to } = movement;
        let result = Folder { folder: to.clone() };
        self.publish((frozen, write), || {
            if from == to {
                self.db.require_folder(&from)?;
                return Ok((result, Vec::new()));
            }
            let missing = if cross_disk {
                self.db.check_new_folder(&to)?
            } else {
                let missing = self.db.check_move_folder(&from, &to)?;
                require_directory(&self.store.paths.folder(&from))?;
                missing
            };
            self.store.require_vacant_target(&to, missing.as_ref())?;
            let change = Change::MoveFolder {
                from,
                to,
                replacements: cross_disk.then_some(replacements),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((result, cleanup))
        })
    }

    fn copy_folder(
        &self,
        movement: &FolderMove,
        tx: &TxId,
        replacements: &mut Vec<(super::ContainerId, super::ContainerId)>,
    ) -> Result<(Option<StageGuard>, Result<()>)> {
        let containers = self.read_publication(|| {
            let missing = self.db.check_move_folder(&movement.from, &movement.to)?;
            self.store
                .require_vacant_target(&movement.to, missing.as_ref())?;
            self.db.subtree_containers(&movement.from)
        })?;
        let source = self.store.paths.folder(&movement.from);
        self.store.check_subtree(&source, &containers)?;
        Ok(self.store.prepare_move(movement, tx, |target| {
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
        }))
    }

    fn prepare_recycle_tree(
        &self,
        folder: &FolderPath,
        tx: &TxId,
        stages: &mut Vec<StageGuard>,
    ) -> Result<Vec<Recycled>> {
        let containers = self.read_publication(|| {
            self.db.require_folder(folder)?;
            self.db.subtree_containers(folder)
        })?;
        self.store
            .check_subtree(&self.store.paths.folder(folder), &containers)?;
        let mut selection = self.store.recycle_targets()?;
        let mut disks = BTreeSet::new();
        let mut archives = Vec::with_capacity(containers.len());
        let at = now();
        for container in containers {
            let history = self.db.frozen_history(container)?;
            let disk = selection.select(history.payload_size())?;
            if disks.insert(disk.clone()) {
                stages.push(self.store.stage_recycle(&disk, tx)?);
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
        if !recursive {
            return Ok(self.edit_folder(&Change::DeleteFolder { folder })?.0);
        }
        self.folder_disk(&folder)?;
        self.read_publication(|| self.db.require_folder(&folder))?;
        // Drop the freeze before cleaning up staging left by a failed copy.
        let mut stages = Vec::new();
        let frozen = self.writes.freeze(&folder, FolderOperation::Recycle)?;
        let tx_id = new_tx_id()?;
        let archives = self.prepare_recycle_tree(&folder, &tx_id, &mut stages)?;
        let change = Change::RecycleTree {
            folder: folder.clone(),
            entries: archives,
        };
        self.publish(frozen, || {
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((Folder { folder }, cleanup))
        })
    }
}
