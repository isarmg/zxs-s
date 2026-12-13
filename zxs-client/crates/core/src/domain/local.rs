use std::{collections::BTreeMap, time::SystemTime};

use serde::{Deserialize, Serialize};

use super::{Blake3Hash, Container, ContainerId, Error, FileName, FolderPath, Result, VersionNum};

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String")]
pub struct LocalPath(String);

impl LocalPath {
    pub(crate) fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value == "." {
            return Ok(Self(value));
        }
        value.split('/').try_for_each(super::types::component)?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub(crate) fn remote_folder(&self) -> Result<FolderPath> {
        let relative = if self.is_root() { "" } else { self.as_str() };
        FolderPath::parse(format!("/{relative}"))
    }
    pub(crate) fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or_default()
    }
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0 == "."
    }
    #[must_use]
    pub fn depth(&self) -> usize {
        self.0.split('/').count()
    }
    #[must_use]
    pub fn below(&self, parent: &LocalPath) -> bool {
        self != parent
            && (parent.is_root()
                || self
                    .0
                    .strip_prefix(&parent.0)
                    .is_some_and(|tail| tail.starts_with('/')))
    }

    pub(crate) fn child(&self, name: &str) -> Result<Self> {
        let name = FileName::parse(name)?;
        Ok(Self(if self.is_root() {
            name.as_str().to_owned()
        } else {
            format!("{}/{name}", self.0)
        }))
    }

    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let parent = self.0.rsplit_once('/').map_or(".", |(parent, _)| parent);
        (!self.is_root()).then(|| Self(parent.into()))
    }
}

impl TryFrom<String> for LocalPath {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::parse(value)
    }
}

impl From<LocalPath> for String {
    fn from(value: LocalPath) -> Self {
        value.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Directory,
}

impl EntryKind {
    pub(crate) fn from_is_file(is_file: bool) -> Self {
        if is_file { Self::File } else { Self::Directory }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    pub size: u64,
    pub mtime_ns: i64,
}

impl Stamp {
    pub(crate) fn from_metadata(metadata: &std::fs::Metadata) -> Result<Self> {
        let time = metadata.modified()?;
        let nanos = match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => nanoseconds(duration),
            Err(error) => -nanoseconds(error.duration()),
        };
        let mtime_ns = i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX });
        Ok(Self {
            size: metadata.len(),
            mtime_ns,
        })
    }
}

fn nanoseconds(duration: std::time::Duration) -> i128 {
    i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSnapshot {
    pub stamp: Stamp,
    pub blake3: Blake3Hash,
}

/// Every included path has one entry. Directories have no file contents.
pub type BundleSnapshot<F = FileSnapshot> = BTreeMap<LocalPath, Option<F>>;

/// A file being prepared for upload has a stamp. A persisted track also carries its verified hash.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "entries",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Snapshot<F = FileSnapshot> {
    File(F),
    Bundle(BundleSnapshot),
}

impl Snapshot {
    pub(crate) fn file(stamp: Stamp, blake3: Blake3Hash) -> Self {
        Self::File(FileSnapshot { stamp, blake3 })
    }

    pub(crate) fn file_hash(&self) -> Option<&Blake3Hash> {
        match self {
            Self::File(file) => Some(&file.blake3),
            Self::Bundle(_) => None,
        }
    }
}

pub struct BundlePlan {
    pub old_files: BTreeMap<LocalPath, Blake3Hash>,
    pub members: BundleSnapshot<Blake3Hash>,
    pub remove_directories: Vec<LocalPath>,
    pub backup_directories: bool,
}

impl BundlePlan {
    pub fn retiring_files(&self) -> impl Iterator<Item = (&LocalPath, &Blake3Hash)> {
        self.old_files
            .iter()
            .filter(|(path, old)| self.members.get(*path).and_then(Option::as_ref) != Some(*old))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptedCheckout {
    pub path: LocalPath,
    pub container_id: ContainerId,
    pub version: VersionNum,
    pub endpoint: String,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_missing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirrored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_hash: Option<Blake3Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_against: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<super::TxId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub version: VersionNum,
    pub blake3: Option<Blake3Hash>,
}

impl From<&Container> for Revision {
    fn from(container: &Container) -> Self {
        Self {
            version: container.latest_version,
            blake3: Some(container.latest_blake3.clone()),
        }
    }
}

pub fn revision_conflict(
    version: VersionNum,
    hash: Option<&Blake3Hash>,
    container: &Container,
) -> bool {
    version == container.latest_version
        && hash.is_some_and(|known| known != &container.latest_blake3)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub path: LocalPath,
    pub container_id: ContainerId,
    pub version: VersionNum,
    pub endpoint: String,
    pub snapshot: Snapshot,
    pub remote_missing: bool,
    pub mirrored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_blake3: Option<Blake3Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<VersionNum>,
}

impl Track {
    pub fn baseline_hash(&self) -> Option<&Blake3Hash> {
        match self.restored_from {
            Some(_) => self.remote_blake3.as_ref(),
            None => self.remote_blake3.as_ref().or(self.snapshot.file_hash()),
        }
    }

    pub fn baseline(&self) -> Revision {
        Revision {
            version: self.version,
            blake3: self.baseline_hash().cloned(),
        }
    }

    pub fn check_revision(&self, container: &Container) -> Result<()> {
        if container.latest_version < self.version {
            return Err(Error::LocalConflict(format!(
                "远端版本已从 v{} 回退到 v{}，已保留本地内容",
                self.version, container.latest_version
            )));
        }
        if revision_conflict(self.version, self.baseline_hash(), container) {
            return Err(Error::LocalConflict(format!(
                "远端 v{} 的内容与已追踪的版本不一致，已保留本地内容",
                self.version
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    Untracked,
    Clean,
    Modified,
    Missing,
    Interrupted,
}

#[derive(Clone, Serialize)]
pub struct Status {
    pub path: LocalPath,
    pub container_id: Option<ContainerId>,
    pub version: Option<VersionNum>,
    pub bundle: bool,
    pub state: FileState,
    #[serde(skip)]
    pub(crate) file_digest: Option<(Stamp, Blake3Hash)>,
    pub remote_missing: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub custom_checkout: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<VersionNum>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<std::path::PathBuf>,
}

#[cfg(test)]
mod tests {
    use crate::domain::Result;

    use super::{FileName, LocalPath};

    #[test]
    fn validates_portable_components_without_changing_the_path() -> Result<()> {
        let path = LocalPath::parse("が/资料(汇总).txt")?;
        assert_eq!(path.as_str(), "が/资料(汇总).txt");
        let name = "文".repeat(85);
        assert_eq!(LocalPath::parse(&name)?.as_str(), name);
        assert!(LocalPath::parse("か\u{3099}/file.txt").is_err());
        Ok(())
    }

    #[test]
    fn portable_paths_cover_windows_names_and_path_crossing() -> Result<()> {
        for name in [
            "CON",
            "con.txt",
            "LPT2.log",
            "COM¹",
            "trailing.",
            "trailing ",
            "a:b",
            ".",
            "..",
        ] {
            assert!(FileName::parse(name).is_err(), "{name}");
        }
        for path in [
            "../secret",
            "x/../secret",
            "/absolute",
            "C:/data",
            "a\\b",
            "a//b",
            "a/欢迎😀",
            "Русский",
            "ＣＡＦＥ",
        ] {
            assert!(LocalPath::parse(path).is_err(), "{path}");
        }
        assert_eq!(FileName::parse("报告 1.PDF")?.as_str(), "报告 1.PDF");
        Ok(())
    }
}
