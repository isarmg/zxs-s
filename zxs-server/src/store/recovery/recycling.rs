use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{Container, Detail, Error, FolderPath, Recycled, Result, TxId, Version},
    store::integrity::verified_versions,
};

use super::{
    Layout, RecycleManifest, Store, copy_tree, copy_tree_contents, mkdir, parent,
    remove_tree_if_present, rename, require_container, sync,
};
use crate::store::{DiskKind, fs_ops::write_staged_json};

impl Store {
    pub fn prepare_archive(&self, tx: &TxId, entry: &Recycled, expected: &Detail) -> Result<()> {
        let source = self.paths.container(&expected.container);
        let incoming = self.paths.incoming_entry(tx, entry);
        let container = incoming.join(entry.container.name.as_str());
        let copy = || {
            require_container(&source, &entry.container.id)?;
            mkdir(&incoming)?;
            copy_tree_contents(&source, &container)?;
            write_staged_json(
                &Layout::metadata(&incoming),
                &RecycleManifest {
                    recycle_id: entry.recycle.recycle_id.clone(),
                    recycled_at: entry.recycle.recycled_at,
                    original_name: entry.container.name.clone(),
                },
            )?;
            Self::check_history(&container, expected)
        };
        match copy() {
            Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => Err(Error::Conflict(
                "container changed during recycle preparation".into(),
            )),
            Err(Error::Io(error)) if error.kind() == ErrorKind::StorageFull => {
                Err(Error::RecycleFull)
            }
            result => result,
        }
    }

    pub(super) fn apply_archives(
        &self,
        source: &FolderPath,
        tx: &TxId,
        entries: &[Recycled],
    ) -> Result<PathBuf> {
        let mut disks = BTreeSet::new();
        for entry in entries {
            let target = self.paths.recycled_entry(entry);
            fs::rename(self.paths.incoming_entry(tx, entry), target)?;
            disks.insert(&entry.recycle_disk);
        }
        for disk in disks {
            sync(&self.paths.disk_root(DiskKind::Recycle, disk))?;
            sync(&self.paths.stage(DiskKind::Recycle, disk, tx))?;
        }
        self.detach_source(source, tx)
    }

    pub(super) fn detach_source(&self, source: &FolderPath, tx: &TxId) -> Result<PathBuf> {
        let disk = self.paths.data_disk(source)?;
        let detached = self.paths.trash(DiskKind::Data, &disk, tx);
        rename(&self.paths.folder(source), &detached)?;
        Ok(detached)
    }

    pub fn finish(paths: Vec<PathBuf>) {
        use rayon::prelude::*;
        paths.into_par_iter().for_each(|path| {
            if let Err(error) = remove_tree_if_present(&path) {
                tracing::warn!(path = %path.display(), %error, "temporary storage cleanup deferred");
            }
        });
    }

    pub fn prepare_restore(
        &self,
        entry: &Recycled,
        copied: &Path,
        c: &Container,
    ) -> Result<Vec<Version>> {
        let batch = self.paths.recycled_entry(entry);
        let source = batch.join(entry.container.name.as_str());
        copy_tree(&source, copied)?;
        let metadata = require_container(copied, &entry.container.id)?;
        if metadata.latest_version != entry.container.latest_version {
            return Err(Error::IncompleteHistory(source));
        }
        let versions = verified_versions(copied, &metadata)?;
        write_staged_json(
            &Layout::metadata(copied),
            &c.metadata(metadata.first_retained_version),
        )?;
        Ok(versions)
    }

    pub(super) fn install_restore(
        &self,
        container: &Container,
        entry: &Recycled,
        tx: &TxId,
    ) -> Result<Option<PathBuf>> {
        let disk = self.paths.data_disk(&container.folder)?;
        let source = self.paths.staged_tree(&disk, tx);
        let target = self.paths.container(container);
        mkdir(parent(&target)?)?;
        rename(&source, &target)?;
        self.trash_entry(entry, tx).map(Some)
    }

    pub(super) fn detach_all(&self, op: &TxId, entries: &[Recycled]) -> Result<Vec<PathBuf>> {
        let mut disks = BTreeSet::new();
        for entry in entries {
            if disks.insert(&entry.recycle_disk) {
                mkdir(&self.paths.trash(DiskKind::Recycle, &entry.recycle_disk, op))?;
            }
            let source = self.paths.recycled_entry(entry);
            fs::rename(source, self.paths.trash_entry(op, entry))?;
        }
        let mut cleanup = Vec::with_capacity(disks.len());
        for disk in disks {
            let trash = self.paths.trash(DiskKind::Recycle, disk, op);
            sync(&trash)?;
            sync(&self.paths.disk_root(DiskKind::Recycle, disk))?;
            cleanup.push(trash);
        }
        Ok(cleanup)
    }

    pub(super) fn trash_entry(&self, entry: &Recycled, op: &TxId) -> Result<PathBuf> {
        self.paths.require_recycle_disk(&entry.recycle_disk)?;
        let destination = self.paths.trash_entry(op, entry);
        mkdir(parent(&destination)?)?;
        rename(&self.paths.recycled_entry(entry), &destination)?;
        Ok(self.paths.trash(DiskKind::Recycle, &entry.recycle_disk, op))
    }
}
