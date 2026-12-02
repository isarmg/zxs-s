use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{
        ArchivedContainer, Container, ContainerMeta, Detail, DiskName, Error, FolderPath,
        RecycleId, RecycleInfo, Recycled, Result, TxId, Version, invalid, sort_tags,
    },
    store::integrity::{read_versions, verified_versions},
};

use super::{Layout, RecycleManifest, Store, copy_tree, rename_into, require_container};
use crate::store::{
    DiskKind,
    fs_ops::{container_meta, write_staged_json},
};

impl Store {
    pub fn prepare_archive(&self, tx: &TxId, entry: &Recycled, expected: &Detail) -> Result<()> {
        self.require_disk(DiskKind::Data, &expected.container.folder.disk()?)?;
        let source = self.paths.container(&expected.container);
        let incoming = self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx);
        let container = incoming.join(entry.container.name.as_str());
        let copy = || {
            require_container(&source, &entry.container.id)?;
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

    pub(super) fn apply_archive(
        &self,
        source: &FolderPath,
        tx: &TxId,
        entry: &Recycled,
    ) -> Result<PathBuf> {
        rename_into(
            &self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx),
            &self.paths.recycled_entry(entry),
        )?;
        self.detach_source(source, tx)
    }

    pub fn verify_archive(&self, disk: &DiskName, batch: &Path) -> Result<(RecycleId, usize)> {
        let (manifest, meta) = self.archive_entry(disk, batch)?;
        let path = batch.join(manifest.original_name.as_str());
        let count = verified_versions(&path, &meta, None)?.len();
        Ok((manifest.recycle_id, count))
    }

    pub fn archive_snapshot(&self, disk: &DiskName, batch: &Path) -> Result<Recycled> {
        let (manifest, meta) = self.archive_entry(disk, batch)?;
        let path = batch.join(manifest.original_name.as_str());
        let versions = read_versions(&path, &meta)?;
        let mut container = ArchivedContainer::at(manifest.original_name, meta);
        container.tags = sort_tags(container.tags);
        container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
        Ok(Recycled {
            recycle: RecycleInfo {
                recycle_id: manifest.recycle_id,
                recycled_at: manifest.recycled_at,
            },
            recycle_disk: disk.clone(),
            container,
        })
    }

    fn archive_entry(
        &self,
        disk: &DiskName,
        batch: &Path,
    ) -> Result<(RecycleManifest, ContainerMeta)> {
        let (manifest, meta) = Self::read_recycled(batch)
            .map_err(|error| invalid(format!("{}: {error}", batch.display())))?;
        if self
            .paths
            .recycle_batch(disk, &manifest.recycle_id, manifest.recycled_at)
            != batch
        {
            return Err(Error::IncompleteHistory(batch.into()));
        }
        Ok((manifest, meta))
    }

    pub fn checked_batch(&self, entry: &Recycled) -> Result<PathBuf> {
        self.require_disk(DiskKind::Recycle, &entry.recycle_disk)?;
        let batch = self.paths.recycled_entry(entry);
        Self::check_archive_summary(entry, &batch)?;
        Ok(batch)
    }

    pub(in crate::store) fn check_archive_summary(expected: &Recycled, batch: &Path) -> Result<()> {
        let (manifest, meta) =
            Self::read_recycled(batch).map_err(|_| Error::IncompleteHistory(batch.into()))?;
        if manifest.recycle_id != expected.recycle.recycle_id
            || manifest.recycled_at != expected.recycle.recycled_at
            || manifest.original_name != expected.container.name
            || !expected.container.matches_pointer(&meta)
        {
            return Err(Error::IncompleteHistory(batch.into()));
        }
        let head = Layout::version(
            &batch.join(manifest.original_name.as_str()),
            meta.latest_version,
        );
        let version: Version = super::read_json(&Layout::metadata(&head))
            .map_err(|_| Error::IncompleteHistory(head.clone()))?;
        if version.number != meta.latest_version
            || Some(version.blake3) != expected.container.latest_blake3
        {
            return Err(Error::IncompleteHistory(head));
        }
        Ok(())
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
        let metadata = container_meta(copied)?;
        if !entry.container.matches_pointer(&metadata) {
            return Err(Error::IncompleteHistory(source));
        }
        let versions = verified_versions(copied, &metadata, None)?;
        if versions.last().map(|latest| &latest.blake3) != entry.container.latest_blake3.as_ref() {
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
