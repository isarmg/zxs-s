use crate::domain::{
    Container, FileName, FolderPath, Recycled, Result, TxId, Version, VersionNum, invalid,
};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Layout {
    pub data: PathBuf,
}

impl Layout {
    pub fn system(&self) -> PathBuf {
        self.data.join(".zxs")
    }
    pub fn config(&self) -> PathBuf {
        self.system().join("config.toml")
    }
    pub fn lock(&self) -> PathBuf {
        self.system().join(".lock")
    }
    pub fn index(&self) -> PathBuf {
        self.system().join("index.sqlite")
    }
    pub fn inflight(&self) -> PathBuf {
        self.system().join("inflight")
    }
    pub fn staging_root(&self) -> PathBuf {
        self.system().join("staging")
    }
    pub fn stage(&self, tx: &TxId) -> PathBuf {
        self.staging_root().join(tx.as_str())
    }
    pub fn purging(&self) -> PathBuf {
        self.system().join("purging")
    }
    pub fn trash(&self, tx: &TxId) -> PathBuf {
        self.purging().join(tx.as_str())
    }
    pub fn recycle(&self) -> PathBuf {
        self.system().join("recycle")
    }
    pub fn recycled_entry(&self, entry: &Recycled) -> PathBuf {
        self.recycle().join(format!(
            "{}_{}",
            entry.recycle.recycled_at, entry.recycle.recycle_id
        ))
    }

    pub fn folder(&self, folder: &FolderPath) -> PathBuf {
        self.data.join(folder.as_str().trim_start_matches('/'))
    }
    pub fn folder_at(&self, path: &Path) -> Result<FolderPath> {
        let relative = path
            .strip_prefix(&self.data)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| invalid(format!("invalid directory path {}", path.display())))?;
        FolderPath::parse(format!("/{relative}"))
    }
    pub fn container_location(&self, path: &Path) -> Result<(FolderPath, FileName)> {
        let location = self.folder_at(path)?;
        let folder = location
            .parent()
            .ok_or_else(|| invalid("storage root is not a container"))?;
        let (_, name) = location
            .as_str()
            .rsplit_once('/')
            .ok_or_else(|| invalid("container has no file name"))?;
        Ok((folder, FileName::parse(name)?))
    }
    pub fn container_at(&self, folder: &FolderPath, name: &FileName) -> PathBuf {
        self.folder(folder).join(name.as_str())
    }
    pub fn container(&self, container: &Container) -> PathBuf {
        self.container_at(&container.folder, &container.name)
    }
    pub fn metadata(directory: &Path) -> PathBuf {
        directory.join(".zxs")
    }
    pub fn version(container: &Path, v: VersionNum) -> PathBuf {
        container.join(format!("v{:06}", v.get()))
    }
    pub fn payload(container: &Path, version: &Version) -> PathBuf {
        Self::version(container, version.number).join(version.name_at_commit.as_str())
    }
}
