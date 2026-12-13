use std::path::Path;

use crate::{
    Result, invalid,
    metadata::{ContainerMeta, VersionMeta},
    paths::{self, Entry, EntryKind, SYSTEM},
};

/// A streaming commitment to the prepared tree, in output-name order. Include empty
/// directories and both metadata records; the version binds the payload size and hash.
#[derive(Default)]
pub struct Inventory {
    hasher: blake3::Hasher,
    pub containers: usize,
}

impl Inventory {
    pub fn record(
        &mut self,
        relative: &str,
        container: Option<(&ContainerMeta, &VersionMeta)>,
    ) -> Result<()> {
        serde_json::to_writer(&mut self.hasher, &(relative, container))?;
        self.containers += usize::from(container.is_some());
        Ok(())
    }

    pub fn digest(&self) -> String {
        self.hasher.finalize().to_hex().to_string()
    }

    pub fn inspect(&mut self, path: &Path, relative: &str) -> Result<()> {
        let entries = paths::entries(path, false)?;
        if entries.iter().any(|entry| entry.name == SYSTEM) {
            let name = relative.rsplit('/').next().unwrap_or(relative);
            let version = paired_entry(&entries, "v000001", EntryKind::Directory, path)?;
            let metadata = read_metadata(path)?;
            let revision = verify_revision(&version.path, name)?;
            return self.record(relative, Some((&metadata, &revision)));
        }
        self.record(relative, None)?;
        for entry in entries {
            let child = paths::child(relative, paths::name(entry.utf8_name()?)?);
            if entry.kind != EntryKind::Directory || child.len() > 1024 {
                return Err(invalid(format!(
                    "准备结果含无效项目 {}",
                    entry.path.display()
                )));
            }
            self.inspect(&entry.path, &child)?;
        }
        Ok(())
    }
}

fn verify_revision(path: &Path, name: &str) -> Result<VersionMeta> {
    let revision: VersionMeta = read_metadata(path)?;
    let members = paths::entries(path, false)?;
    let payload = paired_entry(&members, name, EntryKind::File, path)?;
    if revision.name_at_commit != name || revision.size != payload.bytes {
        return Err(invalid(format!(
            "准备原件名称或长度不符 {}",
            payload.path.display()
        )));
    }
    let mut hash = blake3::Hasher::new();
    hash.update_reader(paths::open_plain(&payload.path)?)
        .map_err(|error| paths::path_error(&payload.path, &error))?;
    if hash.count() != revision.size || hash.finalize().to_hex().as_str() != revision.blake3 {
        return Err(invalid(format!(
            "准备原件 BLAKE3 校验失败 {}",
            payload.path.display()
        )));
    }
    Ok(revision)
}

fn paired_entry<'a>(
    entries: &'a [Entry],
    name: &str,
    kind: EntryKind,
    path: &Path,
) -> Result<&'a Entry> {
    if entries.len() == 2
        && entries
            .iter()
            .any(|item| item.name == SYSTEM && item.kind == EntryKind::File)
        && let Some(item) = entries
            .iter()
            .find(|item| item.name == name && item.kind == kind)
    {
        return Ok(item);
    }
    Err(invalid(format!(
        "准备结果目录与记录不符 {}",
        path.display()
    )))
}

fn read_metadata<T: serde::de::DeserializeOwned>(directory: &Path) -> Result<T> {
    let path = directory.join(SYSTEM);
    let text = paths::read_open_text(paths::open_plain(&path)?, &path)?;
    serde_json::from_str(&text).map_err(|error| invalid(format!("{} · {error}", path.display())))
}
