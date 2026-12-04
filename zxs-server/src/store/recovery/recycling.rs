use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    domain::{
        ArchivedContainer, Container, Detail, DiskName, Error, FileName, FolderPath, RecycleId,
        RecycleInfo, Recycled, Result, TxId, Version, invalid,
    },
    store::integrity::finish_copy,
};

use super::{
    Layout, Store, copy_tree, copy_tree_contents,
    moving::{publish_then_retire, retire},
    read_json, require_container,
};
use crate::store::{
    DiskKind,
    fs_ops::{
        container_meta, read_version_files, validate_version, version_numbers, write_staged_json,
    },
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecycleManifest {
    original_name: FileName,
}

impl Store {
    pub fn prepare_archive(&self, tx: &TxId, entry: &Recycled, expected: &Detail) -> Result<()> {
        self.require_disk(DiskKind::Data, &expected.container.folder.disk()?)?;
        let source = self.paths.container(&expected.container);
        let incoming = self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx);
        let container = incoming.join(entry.container.name.as_str());
        let copy = || {
            require_container(&source, &entry.container.id)?;
            copy_tree(&source, &container)?;
            Self::prepare_copy(&container, expected, &entry.container.id)?;
            write_staged_json(
                &Layout::metadata(&incoming),
                &RecycleManifest {
                    original_name: entry.container.name.clone(),
                },
            )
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
        let source_disk = self.paths.data_disk(source)?;
        publish_then_retire(
            &self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx),
            &self.paths.recycled_entry(entry),
            &self.paths.folder(source),
            self.paths.stage(DiskKind::Data, &source_disk, tx),
        )
    }

    pub fn verify_archive(&self, disk: &DiskName, batch: &Path) -> Result<(RecycleId, usize)> {
        let (recycle, _, path) = self.archive_entry(disk, batch)?;
        let (_, count) = Self::verify_versions(&path)?;
        Ok((recycle.recycle_id, count))
    }

    pub fn archive_snapshot(&self, disk: &DiskName, batch: &Path) -> Result<Recycled> {
        let (recycle, name, path) = self.archive_entry(disk, batch)?;
        let versions = read_version_files(&path)?;
        let head = versions.last().ok_or(Error::Recovery)?;
        Ok(Recycled {
            recycle,
            recycle_disk: disk.clone(),
            container: ArchivedContainer::at(name, container_meta(&path)?, head),
        })
    }

    fn archive_entry(
        &self,
        disk: &DiskName,
        batch: &Path,
    ) -> Result<(RecycleInfo, FileName, PathBuf)> {
        let damaged = || Error::IncompleteHistory(batch.into());
        if batch.parent() != Some(self.paths.disk_root(DiskKind::Recycle, disk).as_path())
            || !fs::symlink_metadata(batch)?.is_dir()
        {
            return Err(damaged());
        }
        let (timestamp, id) = batch
            .file_name()
            .and_then(|value| value.to_str())
            .and_then(|name| name.split_once('_'))
            .ok_or_else(damaged)?;
        let recycled_at: u64 = timestamp.parse().map_err(|_| damaged())?;
        if timestamp != recycled_at.to_string() {
            return Err(damaged());
        }
        let recycle_id = RecycleId::parse(id).map_err(|_| damaged())?;
        let manifest: RecycleManifest = read_json(&Layout::metadata(batch))
            .map_err(|error| invalid(format!("{}: {error}", batch.display())))?;
        let path = batch.join(manifest.original_name.as_str());
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(damaged());
        }
        for child in fs::read_dir(batch)? {
            let child = child?;
            if child.file_name() != ".zxs" && child.path() != path {
                return Err(Error::IncompleteHistory(child.path()));
            }
        }
        let recycle = RecycleInfo {
            recycle_id,
            recycled_at,
        };
        Ok((recycle, manifest.original_name, path))
    }

    fn indexed_archive(&self, entry: &Recycled) -> Result<(PathBuf, PathBuf)> {
        self.require_disk(DiskKind::Recycle, &entry.recycle_disk)?;
        let batch = self.paths.recycled_entry(entry);
        let (_, name, path) = self
            .archive_entry(&entry.recycle_disk, &batch)
            .map_err(|_| Error::IncompleteHistory(batch.clone()))?;
        if name != entry.container.name {
            return Err(Error::IncompleteHistory(batch));
        }
        Ok((batch, path))
    }

    pub fn check_batch(&self, entry: &Recycled) -> Result<()> {
        let (batch, path) = self.indexed_archive(entry)?;
        let damaged = |_| Error::IncompleteHistory(batch.clone());
        let number = version_numbers(&path)
            .map_err(damaged)?
            .into_iter()
            .max()
            .ok_or(Error::Recovery)?;
        let head = validate_version(&Layout::version(&path, number), number).map_err(damaged)?;
        require_archive_summary(entry, &batch, &path, &head)
    }

    pub fn prepare_restore(
        &self,
        entry: &Recycled,
        copied: &Path,
        c: &Container,
    ) -> Result<Vec<Version>> {
        let (batch, source) = self.indexed_archive(entry)?;
        let versions =
            read_version_files(&source).map_err(|_| Error::IncompleteHistory(batch.clone()))?;
        let head = versions.last().ok_or(Error::Recovery)?;
        require_archive_summary(entry, &batch, &source, head)?;
        copy_tree_contents(&source, copied)?;
        finish_copy(copied, &entry.container, &versions, |_| Some(c.metadata()))
    }

    pub(super) fn install_restore(
        &self,
        container: &Container,
        entry: &Recycled,
        tx: &TxId,
    ) -> Result<PathBuf> {
        let destination = container.folder.child(&container.name)?;
        let disk = self.paths.data_disk(&destination)?;
        publish_then_retire(
            &self.paths.stage(DiskKind::Data, &disk, tx),
            &self.paths.folder(&destination),
            &self.paths.recycled_entry(entry),
            self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx),
        )
    }

    pub(super) fn detach_archive(&self, entry: &Recycled, tx: &TxId) -> Result<PathBuf> {
        retire(
            &self.paths.recycled_entry(entry),
            self.paths.stage(DiskKind::Recycle, &entry.recycle_disk, tx),
        )
    }
}

fn require_archive_summary(
    entry: &Recycled,
    batch: &Path,
    path: &Path,
    head: &Version,
) -> Result<()> {
    let meta = container_meta(path).map_err(|_| Error::IncompleteHistory(batch.into()))?;
    if ArchivedContainer::at(entry.container.name.clone(), meta, head) != entry.container {
        return Err(Error::IncompleteHistory(batch.into()));
    }
    Ok(())
}
