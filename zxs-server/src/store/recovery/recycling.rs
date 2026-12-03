use super::entry_exists;
use crate::domain::{
    ArchivedContainer, ContainerId, Error, FileName, RecycleId, RecycleInfo, Recycled, Result,
    Version,
};
use crate::store::{
    Layout, Store,
    fs_ops::{entries, remove_empty_folder},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn archive_info(batch: &Path) -> Result<RecycleInfo> {
    let invalid = || Error::IncompleteHistory(batch.into());
    let (stamp, id) = batch
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.split_once('_'))
        .ok_or_else(invalid)?;
    let recycled_at = stamp.parse::<u64>().map_err(|_| invalid())?;
    if stamp != recycled_at.to_string() {
        return Err(invalid());
    }
    Ok(RecycleInfo {
        recycled_at,
        recycle_id: RecycleId::parse(id)?,
    })
}

impl Store {
    pub fn recycle_paths(&self, pending: &[crate::domain::Pending]) -> Result<Vec<PathBuf>> {
        self.require_directory(&self.paths.recycle())?;
        let mut archives = Vec::new();
        for batch in entries(&self.paths.recycle())? {
            self.require_directory(&batch)?;
            let info = archive_info(&batch)?;
            // A crash before recycle's rename or after restore's rename leaves only an empty wrapper.
            if pending.iter().any(|p| p.covers_archive(&info.recycle_id))
                && fs::read_dir(&batch)?.next().is_none()
            {
                remove_empty_folder(&batch)?;
            } else {
                archives.push(batch);
            }
        }
        Ok(archives)
    }

    fn archive_name(&self, batch: &Path) -> Result<FileName> {
        self.require_directory(batch)?;
        let children = entries(batch)?;
        let [path] = children.as_slice() else {
            return Err(Error::IncompleteHistory(batch.into()));
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::IncompleteHistory(path.clone()))?;
        FileName::parse(name)
    }

    pub fn verify_archive(&self, batch: &Path) -> Result<(ContainerId, Option<RecycleId>, usize)> {
        let recycle = archive_info(batch)?;
        let name = self.archive_name(batch)?;
        let (id, count) = self.verify_versions(&batch.join(name.as_str()))?;
        Ok((id, Some(recycle.recycle_id), count))
    }

    pub fn archive_snapshot(&self, batch: &Path) -> Result<(Recycled, Vec<Version>)> {
        let recycle = archive_info(batch)?;
        let name = self.archive_name(batch)?;
        let path = batch.join(name.as_str());
        let meta = self.container_meta(&path)?;
        let versions = self.read_versions(&path)?;
        let head = versions.last().ok_or(Error::Recovery)?;
        let container = ArchivedContainer::at(name, meta, head);
        Ok((Recycled { recycle, container }, versions))
    }

    pub fn checked_archive(&self, entry: &Recycled) -> Result<PathBuf> {
        let batch = self.paths.recycled_entry(entry);
        if self.archive_name(&batch)? != entry.container.name {
            return Err(Error::IncompleteHistory(batch));
        }
        let path = batch.join(entry.container.name.as_str());
        self.check_summary(&path, &entry.container)?;
        Ok(path)
    }

    pub fn check_summary(&self, path: &Path, expected: &ArchivedContainer) -> Result<()> {
        let meta = self.container_meta(path)?;
        let head = Layout::version(path, expected.latest_version);
        let version: Version = self
            .read_json(&Layout::metadata(&head))
            .map_err(|_| Error::IncompleteHistory(head))?;
        let newer = match expected.latest_version.next() {
            Ok(next) => entry_exists(&Layout::version(path, next))?,
            Err(_) => false,
        };
        if newer || ArchivedContainer::at(expected.name.clone(), meta, &version) != *expected {
            return Err(Error::IncompleteHistory(path.into()));
        }
        Ok(())
    }
}
