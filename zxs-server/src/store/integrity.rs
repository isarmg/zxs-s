use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use crate::domain::{
    BUFFER, ContainerId, ContainerMeta, Detail, DiskName, Error, Recycled, Result, Version,
    invalid, sort_tags, update_hash,
};

use super::{
    Layout, Store,
    fs_ops::{container_meta, read_version_files, write_staged_json},
};

impl Store {
    pub fn verify_versions(path: &Path) -> Result<usize> {
        Ok(verified_versions(path, &container_meta(path)?, None)?.len())
    }

    pub fn verify_archive(&self, disk: &DiskName, batch: &Path) -> Result<usize> {
        let (entry, meta) = self.archive_entry(disk, batch)?;
        let path = batch.join(entry.container.name.as_str());
        Ok(verified_versions(&path, &meta, None)?.len())
    }

    pub fn archive_snapshot(&self, disk: &DiskName, batch: &Path) -> Result<Recycled> {
        let (mut entry, meta) = self.archive_entry(disk, batch)?;
        let path = batch.join(entry.container.name.as_str());
        let versions = read_versions(&path, &meta)?;
        entry.container.tags = sort_tags(entry.container.tags);
        entry.container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
        Ok(entry)
    }

    pub fn prepare_purge(&self) -> Result<HashMap<PathBuf, Recycled>> {
        let mut ids = HashSet::new();
        self.recycle_paths()?
            .into_iter()
            .map(|(disk, path)| match self.archive_entry(&disk, &path) {
                Ok((entry, _)) if ids.insert(entry.recycle.recycle_id.clone()) => Ok((path, entry)),
                _ => Err(Error::IncompleteHistory(path)),
            })
            .collect()
    }

    fn archive_entry(&self, disk: &DiskName, batch: &Path) -> Result<(Recycled, ContainerMeta)> {
        let (entry, meta) = Self::read_recycled(disk, batch)
            .map_err(|error| invalid(format!("{}: {error}", batch.display())))?;
        if self.paths.recycled_entry(&entry) != batch {
            return Err(Error::IncompleteHistory(batch.into()));
        }
        Ok((entry, meta))
    }

    // Rewrite identity only on a verified staged copy; recycle keeps the original ID.
    pub fn prepare_copy(path: &Path, expected: &Detail, target: &ContainerId) -> Result<()> {
        let mut meta = container_meta(path)?;
        if meta != expected.container.metadata(meta.first_retained_version) {
            return Err(Error::IncompleteHistory(path.into()));
        }
        verified_versions(path, &meta, Some(&expected.versions))?;
        if &meta.id != target {
            meta.id = target.clone();
            write_staged_json(&Layout::metadata(path), &meta)?;
        }
        Ok(())
    }
}

pub(super) fn read_versions(path: &Path, meta: &ContainerMeta) -> Result<Vec<Version>> {
    let versions = read_version_files(path, None)?;
    check_range(
        path,
        &versions,
        meta.first_retained_version,
        meta.latest_version,
    )?;
    Ok(versions)
}

pub(super) fn check_range(
    path: &Path,
    versions: &[Version],
    first: crate::domain::VersionNum,
    latest: crate::domain::VersionNum,
) -> Result<()> {
    if versions.first().map(|v| v.number) != Some(first)
        || versions.last().map(|v| v.number) != Some(latest)
        || versions.len() != (latest.get() - first.get() + 1) as usize
    {
        return Err(Error::IncompleteHistory(path.into()));
    }
    Ok(())
}

pub(super) fn verified_versions(
    path: &Path,
    meta: &ContainerMeta,
    expected: Option<&[Version]>,
) -> Result<Vec<Version>> {
    let versions = read_versions(path, meta)?;
    if expected.is_some_and(|expected| versions.as_slice() != expected) {
        return Err(Error::IncompleteHistory(path.into()));
    }
    for version in &versions {
        let payload = Layout::payload(path, version);
        let (size, hash) = hash_file(File::open(&payload)?, version.size)?;
        if size != version.size || hash.finalize().to_hex().as_str() != version.blake3.as_str() {
            return Err(Error::CorruptPayload(payload));
        }
    }
    Ok(versions)
}

fn hash_file(mut input: impl Read, size: u64) -> Result<(u64, blake3::Hasher)> {
    let capacity = usize::try_from(size).unwrap_or(BUFFER).clamp(8192, BUFFER);
    let mut buffer = vec![0; capacity];
    let mut total = 0;
    let mut hasher = blake3::Hasher::new();
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        update_hash(&mut hasher, &buffer[..n]);
    }
    Ok((total, hasher))
}
