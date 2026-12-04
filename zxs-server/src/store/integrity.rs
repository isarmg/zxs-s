use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

use crate::domain::{
    ArchivedContainer, BUFFER, ContainerId, ContainerMeta, Detail, Error, Result, Version, invalid,
    update_hash,
};

use super::{
    Layout, Store,
    fs_ops::{container_meta, read_version_files, write_staged_json},
};

impl Store {
    pub fn verify_versions(path: &Path) -> Result<(ContainerId, usize)> {
        let meta = container_meta(path)?;
        let versions = read_version_files(path)?;
        for version in &versions {
            for entry in fs::read_dir(Layout::version(path, version.number))? {
                let entry = entry?;
                let name = entry.file_name();
                if name != ".zxs" && name != version.name_at_commit.as_str() {
                    return Err(invalid(format!(
                        "unexpected entry in version directory: {}",
                        entry.path().display()
                    )));
                }
            }
        }
        verify_payloads(path, &versions)?;
        Ok((meta.id, versions.len()))
    }

    // Rewrite identity only on a verified staged copy; recycle keeps the original ID.
    pub fn prepare_copy(path: &Path, expected: &Detail, target: &ContainerId) -> Result<()> {
        finish_copy(
            path,
            &(&expected.container).into(),
            &expected.versions,
            |mut meta| {
                if &meta.id == target {
                    return None;
                }
                meta.id.clone_from(target);
                Some(meta)
            },
        )
        .map(drop)
    }
}

pub(super) fn finish_copy(
    path: &Path,
    expected: &ArchivedContainer,
    expected_versions: &[Version],
    update: impl FnOnce(ContainerMeta) -> Option<ContainerMeta>,
) -> Result<Vec<Version>> {
    let metadata = container_meta(path)?;
    let versions = read_version_files(path)?;
    let head = versions.last().ok_or(Error::Recovery)?;
    let actual = ArchivedContainer::at(expected.name.clone(), metadata.clone(), head);
    if &actual != expected || versions != expected_versions {
        return Err(Error::IncompleteHistory(path.into()));
    }
    verify_payloads(path, &versions)?;
    if let Some(metadata) = update(metadata) {
        write_staged_json(&Layout::metadata(path), &metadata)?;
    }
    Ok(versions)
}

fn verify_payloads(path: &Path, versions: &[Version]) -> Result<()> {
    let largest = versions
        .iter()
        .map(|version| version.size)
        .max()
        .unwrap_or(0);
    let capacity = usize::try_from(largest)
        .unwrap_or(BUFFER)
        .clamp(8192, BUFFER);
    let mut buffer = vec![0; capacity];
    for version in versions {
        let payload = Layout::payload(path, version);
        let (size, hash) = hash_file(File::open(&payload)?, &mut buffer)?;
        if size != version.size || hash.finalize().to_hex().as_str() != version.blake3.as_str() {
            return Err(Error::CorruptPayload(payload));
        }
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
