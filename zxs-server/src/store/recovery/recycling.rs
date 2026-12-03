use crate::domain::{
    ArchivedContainer, ContainerId, ContainerMeta, Error, FileName, RecycleId, RecycleInfo,
    Recycled, Result, Version, sort_tags,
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

    fn archive_container(&self, batch: &Path) -> Result<(FileName, ContainerMeta)> {
        let children = entries(batch)?;
        let [path] = children.as_slice() else {
            return Err(Error::IncompleteHistory(batch.into()));
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::IncompleteHistory(path.clone()))?;
        Ok((FileName::parse(name)?, self.container_meta(path)?))
    }

    pub fn verify_archive(&self, batch: &Path) -> Result<(ContainerId, Option<RecycleId>, usize)> {
        let recycle = archive_info(batch)?;
        let (name, meta) = self.archive_container(batch)?;
        let count = self
            .verified_versions(&batch.join(name.as_str()), &meta, None)?
            .len();
        Ok((meta.id, Some(recycle.recycle_id), count))
    }

    pub fn archive_snapshot(&self, batch: &Path) -> Result<Recycled> {
        let recycle = archive_info(batch)?;
        let (name, meta) = self.archive_container(batch)?;
        let versions = self.read_versions(&batch.join(name.as_str()), &meta)?;
        let mut container = ArchivedContainer::at(name, meta);
        container.tags = sort_tags(container.tags);
        container.latest_blake3 = versions.last().map(|v| v.blake3.clone());
        Ok(Recycled { recycle, container })
    }

    pub fn checked_batch(&self, entry: &Recycled) -> Result<ContainerMeta> {
        let batch = self.paths.recycled_entry(entry);
        self.require_directory(&batch.join(entry.container.name.as_str()))?;
        self.check_archive_summary(entry, &batch)
    }

    pub(in crate::store) fn check_archive_summary(
        &self,
        expected: &Recycled,
        batch: &Path,
    ) -> Result<ContainerMeta> {
        let (name, meta) = self
            .archive_container(batch)
            .map_err(|_| Error::IncompleteHistory(batch.into()))?;
        if name != expected.container.name || !expected.container.matches_pointer(&meta) {
            return Err(Error::IncompleteHistory(batch.into()));
        }
        let head = Layout::version(&batch.join(name.as_str()), meta.latest_version);
        let version: Version = self
            .read_json(&Layout::metadata(&head))
            .map_err(|_| Error::IncompleteHistory(head.clone()))?;
        if version.number != meta.latest_version
            || Some(version.blake3) != expected.container.latest_blake3
        {
            return Err(Error::IncompleteHistory(head));
        }
        Ok(meta)
    }

    pub fn archived_versions(&self, entry: &Recycled) -> Result<Vec<Version>> {
        let meta = self.checked_batch(entry)?;
        let path = self
            .paths
            .recycled_entry(entry)
            .join(entry.container.name.as_str());
        self.verified_versions(&path, &meta, None)
    }
}
