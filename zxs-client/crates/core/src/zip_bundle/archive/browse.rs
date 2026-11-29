use std::{collections::BTreeMap, fs::File, io::BufReader, iter::successors, path::Path};

use serde::Serialize;
use zip::read::ZipFile;

use super::{Bundle, extract_member};
use crate::{
    domain::{
        Blake3Hash, ContainerId, EntryKind, Error, FileName, LocalPath, Result, Version,
        VersionNum, invalid,
    },
    store::space,
};

const PAGE_SIZE: usize = 100;

pub struct LocalBundle {
    archive: Bundle,
    children: BTreeMap<LocalPath, Vec<BundleEntry>>,
    id: ContainerId,
    version: Version,
    name: FileName,
}

#[derive(Serialize)]
pub struct BundlePage {
    pub version: VersionNum,
    pub name: FileName,
    pub entries: Vec<BundleEntry>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct BundleEntry {
    pub path: LocalPath,
    pub name: FileName,
    pub kind: EntryKind,
}

pub struct BundleMember<'a> {
    file: ZipFile<'a, BufReader<File>>,
    pub name: FileName,
    pub size: u64,
    pub cache_key: String,
}

impl LocalBundle {
    /// Opens a downloaded ZIP workspace and builds its visible directory tree.
    ///
    /// # Errors
    /// Returns an error if the archive cannot be opened or its workspace structure is invalid.
    pub fn open(
        path: &Path,
        id: ContainerId,
        version: Version,
        name: FileName,
    ) -> Result<Option<Self>> {
        let Some(archive) = Bundle::open(path)? else {
            return Ok(None);
        };
        let mut entries = BTreeMap::new();
        for (path, member) in &archive.members {
            entries.insert(path.clone(), member.kind);
            for path in successors(path.parent(), LocalPath::parent).filter(|p| !p.is_root()) {
                if entries.insert(path, EntryKind::Directory).is_some() {
                    break;
                }
            }
        }
        let mut children = BTreeMap::<_, Vec<_>>::from([(LocalPath::parse(".")?, Vec::new())]);
        for (path, kind) in entries {
            if kind == EntryKind::Directory {
                children.entry(path.clone()).or_default();
            }
            if let Some(parent) = path.parent() {
                let name = FileName::parse(path.name())?;
                children
                    .entry(parent)
                    .or_default()
                    .push(BundleEntry { path, name, kind });
            }
        }
        for siblings in children.values_mut() {
            siblings.sort_by_key(|entry| entry.kind != EntryKind::Directory);
        }
        Ok(Some(Self {
            archive,
            children,
            id,
            version,
            name,
        }))
    }

    /// Lists immediate children, including explicit empty and implicit directories.
    ///
    /// # Errors
    /// Returns an error for an unknown directory or invalid cursor.
    pub fn browse(&self, directory: &LocalPath, cursor: Option<&str>) -> Result<BundlePage> {
        let children = self
            .children
            .get(directory)
            .ok_or_else(|| missing(directory))?;
        let skip = cursor
            .map_or(Ok(0), str::parse::<usize>)
            .map_err(|_| invalid("无效的目录工作区游标"))?;
        if skip > children.len() {
            return Err(invalid("无效的目录工作区游标"));
        }
        let end = skip.saturating_add(PAGE_SIZE).min(children.len());
        Ok(BundlePage {
            version: self.version.version,
            name: self.name.clone(),
            entries: children[skip..end].to_vec(),
            next_cursor: (end < children.len()).then(|| end.to_string()),
        })
    }

    /// Opens a visible file from the local archive.
    ///
    /// # Errors
    /// Returns an error for directories, unknown members, or unreadable ZIP data.
    pub fn member(&mut self, path: &LocalPath) -> Result<BundleMember<'_>> {
        let member = self
            .archive
            .members
            .get(path)
            .filter(|member| member.kind == EntryKind::File)
            .ok_or_else(|| missing(path))?;
        let key = blake3::hash(format!("{}{}", self.version.blake3, path.as_str()).as_bytes());
        let cache_key = format!("{}-{}-{key}", self.id, self.version.version);
        Ok(BundleMember {
            file: self.archive.zip.by_index(member.index)?,
            name: FileName::parse(path.name())?,
            size: member.size,
            cache_key,
        })
    }
}

impl BundleMember<'_> {
    /// Extracts the member to a new file in caller-managed staging and verifies its size and checksum.
    ///
    /// # Errors
    /// Returns an error if the destination exists or extraction fails validation.
    pub fn write_new(self, path: &Path) -> Result<Blake3Hash> {
        space::require(path, self.size)?;
        extract_member(self.file, path, self.size)
    }
}

fn missing(path: &LocalPath) -> Error {
    Error::Remote {
        status: 404,
        message: format!("目录工作区找不到 {}", path.as_str()),
    }
}
