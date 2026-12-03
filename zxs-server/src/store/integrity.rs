use std::{io::Read, path::Path};

use crate::domain::{
    BUFFER, ContainerId, ContainerMeta, Detail, Error, Result, Version, update_hash,
};

use super::{Layout, Store};

impl Store {
    pub fn verify_versions(&self, path: &Path) -> Result<(ContainerId, usize)> {
        let meta = self.container_meta(path)?;
        let count = self.verified_versions(path, &meta, None)?.len();
        Ok((meta.id, count))
    }

    pub fn verify_live(&self, expected: &Detail) -> Result<()> {
        let path = self.paths.container(&expected.container);
        let meta = self.container_meta(&path)?;
        if meta != expected.container.metadata(meta.first_retained_version) {
            return Err(Error::IncompleteHistory(path));
        }
        self.verified_versions(&path, &meta, Some(&expected.versions))?;
        Ok(())
    }

    pub(super) fn read_versions(&self, path: &Path, meta: &ContainerMeta) -> Result<Vec<Version>> {
        let versions = self.read_version_files(path, None)?;
        check_range(
            path,
            &versions,
            meta.first_retained_version,
            meta.latest_version,
        )?;
        Ok(versions)
    }

    pub(super) fn verified_versions(
        &self,
        path: &Path,
        meta: &ContainerMeta,
        expected: Option<&[Version]>,
    ) -> Result<Vec<Version>> {
        let versions = self.read_versions(path, meta)?;
        if expected.is_some_and(|expected| versions.as_slice() != expected) {
            return Err(Error::IncompleteHistory(path.into()));
        }
        let largest = versions
            .iter()
            .map(|version| version.size)
            .max()
            .unwrap_or(0);
        let capacity = usize::try_from(largest)
            .unwrap_or(BUFFER)
            .clamp(8192, BUFFER);
        let mut buffer = vec![0; capacity];
        for version in &versions {
            let payload = Layout::payload(path, version);
            let (size, hash) = hash_file(self.open_payload(&payload, version.size)?, &mut buffer)?;
            if size != version.size || hash.finalize().to_hex().as_str() != version.blake3.as_str()
            {
                return Err(Error::CorruptPayload(payload));
            }
        }
        Ok(versions)
    }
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

fn hash_file(mut input: impl Read, buffer: &mut [u8]) -> Result<(u64, blake3::Hasher)> {
    let mut total = 0;
    let mut hasher = blake3::Hasher::new();
    loop {
        let n = input.read(buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        update_hash(&mut hasher, &buffer[..n]);
    }
    Ok((total, hasher))
}

#[cfg(test)]
mod tests {
    use super::{Result, hash_file};

    #[test]
    fn reused_buffer_hashes_each_payload_through_eof() -> Result<()> {
        let mut buffer = [0; 4];
        for bytes in [b"first payload".as_slice(), b"x", b""] {
            let (size, hasher) = hash_file(bytes, &mut buffer)?;
            assert_eq!(size, bytes.len() as u64);
            assert_eq!(hasher.finalize(), blake3::hash(bytes));
        }
        Ok(())
    }
}
