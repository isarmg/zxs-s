use std::{io::Read, path::Path};

use crate::domain::{BUFFER, ContainerId, Error, Result, update_hash};

use super::{Layout, Store};

impl Store {
    pub fn verify_versions(&self, path: &Path) -> Result<(ContainerId, usize)> {
        let meta = self.container_meta(path)?;
        let versions = self.read_versions(path)?;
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
        Ok((meta.id, versions.len()))
    }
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
