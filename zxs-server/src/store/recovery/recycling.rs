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

use super::{Layout, RecycleManifest, Store, copy_tree, rename_into, require_container, sync};
use crate::store::{
    DiskKind,
    fs_ops::{rename_noreplace, write_staged_json},
};

impl Store {
    pub fn prepare_archive(&self, tx: &TxId, entry: &Recycled, expected: &Detail) -> Result<()> {
        self.require_disk(DiskKind::Data, &expected.container.folder.disk()?)?;
        let source = self.paths.container(&expected.container);
        let incoming = self.paths.incoming_entry(tx, entry);
        let container = incoming.join(entry.container.name.as_str());
        let copy = || {
            require_container(&source, &entry.container.id)?;
            // The transaction stage already exists. Publication syncs its entries together.
            fs::create_dir(&incoming)?;
            copy_tree(&source, &container)?;
            write_staged_json(
                &Layout::metadata(&incoming),
                &RecycleManifest {
                    recycle_id: entry.recycle.recycle_id.clone(),
                    recycled_at: entry.recycle.recycled_at,
                    original_name: entry.container.name.clone(),
                },
            )?;
            Self::prepare_copy(&container, expected, &entry.container.id)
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
            rename_noreplace(
                &self.paths.incoming_entry(tx, entry),
                &self.paths.recycled_entry(entry),
            )?;
            disks.insert(&entry.recycle_disk);
        }
        for disk in disks {
            sync(&self.paths.disk_root(DiskKind::Recycle, disk))?;
            sync(&self.paths.stage(DiskKind::Recycle, disk, tx))?;
        }
        self.detach_source(source, tx)
    }

    pub fn checked_batch(&self, entry: &Recycled) -> Result<PathBuf> {
        self.require_disk(DiskKind::Recycle, &entry.recycle_disk)?;
        let batch = self.paths.recycled_entry(entry);
        let manifest: RecycleManifest = super::read_json(&Layout::metadata(&batch))
            .map_err(|_| Error::IncompleteHistory(batch.clone()))?;
        if manifest.recycle_id != entry.recycle.recycle_id
            || manifest.recycled_at != entry.recycle.recycled_at
            || manifest.original_name != entry.container.name
        {
            return Err(Error::IncompleteHistory(batch));
        }
        Ok(batch)
    }

    pub fn prepare_restore(
        &self,
        entry: &Recycled,
        copied: &Path,
        c: &Container,
    ) -> Result<Vec<Version>> {
        let batch = self.checked_batch(entry)?;
        let source = batch.join(entry.container.name.as_str());
        copy_tree(&source, copied)?;
        let metadata = require_container(copied, &entry.container.id)?;
        if metadata.latest_version != entry.container.latest_version {
            return Err(Error::IncompleteHistory(source));
        }
        let versions = verified_versions(copied, &metadata, None)?;
        if entry
            .container
            .latest_blake3
            .as_ref()
            .is_some_and(|expected| {
                versions
                    .last()
                    .is_none_or(|latest| &latest.blake3 != expected)
            })
        {
            return Err(Error::IncompleteHistory(source));
        }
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
    ) -> Result<PathBuf> {
        self.publish_staged_tree(&container.folder.child(&container.name)?, tx)?;
        self.detach_archive(entry, tx)
    }

    pub(super) fn detach_archive(&self, entry: &Recycled, tx: &TxId) -> Result<PathBuf> {
        let trash = self.paths.trash(DiskKind::Recycle, &entry.recycle_disk, tx);
        rename_into(&self.paths.recycled_entry(entry), &trash)?;
        Ok(trash)
    }
}
