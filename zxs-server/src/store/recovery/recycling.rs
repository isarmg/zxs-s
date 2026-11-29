use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufReader, ErrorKind},
    path::{Path, PathBuf},
};

use crate::{
    domain::{Container, Detail, Error, FolderPath, Pending, Recycled, Result, TxId, Version},
    store::integrity::verified_versions,
};

use super::{
    Layout, RecycleManifest, Store, copy_tree, copy_tree_contents, mkdir, parent, relocate,
    remove_tree_if_present, rename, require_container, sync,
};
use crate::store::{DiskKind, fs_ops::write_staged_json};

impl Store {
    pub(super) fn recover_archives(&self, pending: &Pending) -> Result<Vec<Recycled>> {
        let path = self.paths.tree_archive_plan(&pending.tx_id);
        Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
    }

    pub fn prepare_archive(&self, tx: &TxId, entry: &Recycled, expected: &Detail) -> Result<()> {
        let source = self.paths.container(&expected.container);
        let incoming =
            self.paths
                .incoming_entry(&entry.recycle_disk, tx, &entry.recycle.recycle_id);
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
        replay: bool,
    ) -> Result<Option<PathBuf>> {
        let mut staged = Vec::new();
        for entry in entries {
            let disk = &entry.recycle_disk;
            let target = self.paths.recycled_entry(entry);
            let incoming = self
                .paths
                .incoming_entry(disk, tx, &entry.recycle.recycle_id);
            if replay {
                self.paths.require_recycle_disk(disk)?;
                if target.try_exists()? {
                    let (stored, _) = Self::read_recycled(disk, &target)?;
                    if stored.recycle.recycle_id != entry.recycle.recycle_id
                        || stored.container.id != entry.container.id
                    {
                        return Err(Error::Recovery);
                    }
                    continue;
                }
                require_container(
                    &incoming.join(entry.container.name.as_str()),
                    &entry.container.id,
                )?;
            }
            staged.push((disk, incoming, target));
        }
        // The first published archive proves the source was detached.
        let detached = (staged.len() == entries.len())
            .then(|| self.detach_source(source, tx))
            .transpose()?;
        let mut disks = BTreeSet::new();
        for (disk, source, target) in staged {
            fs::rename(source, target)?;
            disks.insert(disk);
        }
        for disk in disks {
            sync(&self.paths.disk_root(DiskKind::Recycle, disk))?;
            sync(&self.paths.stage(DiskKind::Recycle, disk, tx))?;
        }
        Ok(detached)
    }

    pub(super) fn detach_source(&self, source: &FolderPath, tx: &TxId) -> Result<PathBuf> {
        let disk = self.paths.data_disk(source)?;
        let detached = self.paths.trash(DiskKind::Data, &disk, tx);
        if !detached.try_exists()? {
            rename(&self.paths.folder(source), &detached)?;
        }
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

    pub fn prepare_restore(&self, entry: &Recycled, copied: &Path) -> Result<Vec<Version>> {
        let batch = self.paths.recycled_entry(entry);
        let source = batch.join(entry.container.name.as_str());
        copy_tree(&source, copied)?;
        let metadata = require_container(copied, &entry.container.id)?;
        if metadata.latest_version != entry.container.latest_version {
            return Err(Error::IncompleteHistory(source));
        }
        verified_versions(copied, &metadata)
    }

    pub(super) fn install_restore(
        &self,
        container: &Container,
        entry: &Recycled,
        tx: &TxId,
    ) -> Result<Option<PathBuf>> {
        let disk = self.paths.data_disk(&container.folder)?;
        let source = self.paths.staged_tree(&disk, tx);
        relocate(
            &source,
            &self.paths.container(container),
            |path| Self::check_metadata(path, container),
            || self.trash_entry(entry, tx).map(Some),
        )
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
        if !destination.try_exists()? {
            let source = self.paths.recycled_entry(entry);
            mkdir(parent(&destination)?)?;
            rename(&source, &destination)?;
        }
        Ok(self.paths.trash(DiskKind::Recycle, &entry.recycle_disk, op))
    }
}
