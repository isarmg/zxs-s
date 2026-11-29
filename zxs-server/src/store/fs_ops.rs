use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufWriter, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Layout, RegisteredDisk};
use crate::domain::{
    Container, ContainerMeta, Detail, DiskName, Error, FileName, METADATA_LIMIT, Recycled, Result,
    TxId, Version, VersionNum, invalid, normalize_tags,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub recycle_dir: PathBuf,
    pub password_hash: String,
    pub data_disks: Vec<RegisteredDisk>,
    pub recycle_disks: Vec<RegisteredDisk>,
}

#[derive(Clone)]
pub struct Store {
    pub paths: Layout,
}

impl Store {
    pub fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.paths.lock())?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(Error::Conflict(
                "storage is locked by another process".into(),
            )),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub fn prepare(&self) -> Result<()> {
        mkdir(&self.paths.system())?;
        mkdir(&self.paths.inflight())?;
        for path in self.paths.spools() {
            mkdir(&path)?;
        }
        Ok(())
    }

    pub fn config(&self) -> Result<Config> {
        read_toml(&self.paths.config())
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        let text = toml::to_string(config).map_err(|err| Error::Config(err.to_string()))?;
        atomic_bytes(&self.paths.config(), text.as_bytes())
    }

    pub fn stage(&self, disk: &DiskName, tx: &TxId) -> Result<StageGuard> {
        StageGuard::create(self.paths.staging(disk, tx))
    }

    pub fn stage_upload(&self, disk: &DiskName, tx: &TxId) -> Result<StageGuard> {
        let stage = self.stage(disk, tx)?;
        fs::create_dir(Layout::staged_version(&stage.path))?;
        Ok(stage)
    }

    pub fn stage_recycle(&self, disk: &DiskName, tx: &TxId) -> Result<StageGuard> {
        StageGuard::create(self.paths.incoming_operation(disk, tx))
    }

    pub fn stage_plan(&self, tx: &TxId, entries: &[Recycled]) -> Result<StageGuard> {
        let stage = StageGuard::create(self.paths.tree_archives(tx))?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.paths.tree_archive_plan(tx))?;
        let mut output = BufWriter::new(file);
        serde_json::to_writer(&mut output, entries)?;
        output.flush()?;
        output.get_ref().sync_all()?;
        sync(&stage.path)?;
        Ok(stage)
    }

    pub fn discard_index(&self) -> Result<()> {
        for suffix in ["wal", "shm"] {
            remove_file(&self.paths.index_sidecar(suffix))?;
        }
        remove_file(&self.paths.index())
    }

    pub fn snapshot(&self, path: &Path) -> Result<Detail> {
        let (folder, name) = self.paths.container_location(path)?;
        let meta = container_meta(path)?;
        let versions = super::integrity::read_versions(path, &meta)?;
        let mut container = Container::at(folder, name, meta);
        container.tags = normalize_tags(container.tags);
        container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
        Ok(Detail {
            container,
            versions,
        })
    }
}

pub(super) fn container_meta(path: &Path) -> Result<ContainerMeta> {
    let metadata = Layout::metadata(path);
    let meta: ContainerMeta = read_json(&metadata)
        .map_err(|error| invalid(format!("{}: {error}", metadata.display())))?;
    if meta.first_retained_version > meta.latest_version {
        return Err(Error::IncompleteHistory(path.into()));
    }
    Ok(meta)
}

pub(super) fn read_version_files(path: &Path) -> Result<Vec<Version>> {
    let metadata = Layout::metadata(path);
    let mut versions = Vec::new();
    for entry in fs::read_dir(path)? {
        let dir = entry?.path();
        if dir == metadata {
            continue;
        }
        let number = version_dir(&dir)
            .ok_or_else(|| invalid(format!("unexpected entry {}", dir.display())))?;
        let version = validate_version(&dir, number)
            .map_err(|error| invalid(format!("{}: {error}", dir.display())))?;
        versions.push(version);
    }
    versions.sort_unstable_by_key(|version| version.number);
    if versions.is_empty() {
        return Err(Error::DamagedContainer(path.into()));
    }
    Ok(versions)
}

fn validate_version(dir: &Path, number: VersionNum) -> Result<Version> {
    let version: Version = read_json(&Layout::metadata(dir))?;
    let payload = Layout::payload_file(dir, &version.name_at_commit);
    let metadata = fs::symlink_metadata(payload)?;
    if version.number != number
        || !metadata.is_file()
        || metadata.len() != version.size
        || metadata.permissions().mode() & 0o777 != 0o444
    {
        return Err(invalid(
            "invalid version metadata, original size or permissions",
        ));
    }
    Ok(version)
}

pub struct StageGuard {
    pub path: PathBuf,
    journaled: bool,
}

impl StageGuard {
    fn create(path: PathBuf) -> Result<Self> {
        fs::create_dir(&path)?;
        let guard = Self {
            path,
            journaled: false,
        };
        sync_parent(&guard.path)?;
        Ok(guard)
    }

    pub fn payload(&self, name: &FileName) -> PathBuf {
        Layout::payload_file(&Layout::staged_version(&self.path), name)
    }
    pub fn save_version(&self, version: &Version) -> Result<()> {
        write_staged_json(
            &Layout::metadata(&Layout::staged_version(&self.path)),
            version,
        )
    }
    pub fn mark_journaled(&mut self) {
        self.journaled = true;
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        if !self.journaled
            && let Err(error) = discard_temporary_dir(&self.path)
        {
            tracing::error!(?error, "staging cleanup failed");
        }
    }
}

pub fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid(format!("no parent for {}", path.display())))
}

pub fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(path)?.map(|entry| Ok(entry?.path())).collect()
}

pub fn version_dir(path: &Path) -> Option<VersionNum> {
    let value = path.file_name()?.to_str()?.strip_prefix('v')?;
    let version = VersionNum::new(value.parse().ok()?).ok()?;
    (value == format!("{:06}", version.get())).then_some(version)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    read_json_limited(path, METADATA_LIMIT)
}

pub(super) fn read_json_limited<T: DeserializeOwned>(path: &Path, limit: usize) -> Result<T> {
    let bytes = read_limited(path, limit)?;
    serde_json::from_slice(&bytes).map_err(|error| invalid(format!("{}: {error}", path.display())))
}

pub(super) fn read_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = read_limited(path, METADATA_LIMIT)?;
    let text = std::str::from_utf8(&bytes).map_err(|error| Error::Config(error.to_string()))?;
    toml::from_str(text).map_err(|error| Error::Config(error.to_string()))
}

fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>> {
    if !fs::symlink_metadata(parent(path)?)?.is_dir() || !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid(format!(
            "expected a regular metadata file: {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid(format!(
            "metadata exceeds {limit} bytes: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

pub fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    atomic_bytes(path, &serde_json::to_vec(value)?)
}

pub(super) fn write_staged_json(path: &Path, value: &impl Serialize) -> Result<()> {
    // The prepared directory is published as a unit. A temporary name could collide with an original.
    write_metadata(path, &serde_json::to_vec(value)?, METADATA_LIMIT)?;
    sync_parent(path)
}

pub(super) fn atomic_bytes(path: &Path, value: &[u8]) -> Result<()> {
    atomic_bytes_limited(path, value, METADATA_LIMIT)
}

pub(super) fn atomic_bytes_limited(path: &Path, value: &[u8], limit: usize) -> Result<()> {
    let temp = Layout::temporary(path);
    write_metadata(&temp, value, limit)?;
    rename(&temp, path)
}

fn write_metadata(path: &Path, value: &[u8], limit: usize) -> Result<()> {
    if value.len() > limit {
        return Err(invalid(format!("metadata exceeds {limit} bytes")));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(value)?;
    file.sync_all()?;
    Ok(())
}

pub fn mkdir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = parent(path)?;
    mkdir(parent)?;
    match fs::create_dir(path) {
        Ok(()) => sync(parent),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub fn sync(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub fn sync_parent(path: &Path) -> Result<()> {
    sync(parent(path)?)
}

pub fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    sync_parent(to)?;
    if from.parent() != to.parent() {
        sync_parent(from)?;
    }
    Ok(())
}

pub fn discard_temporary_dir(path: &Path) -> Result<()> {
    // Startup also cleans any temporary directories that reappear after a crash.
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(Into::into),
    }
}

pub fn remove_file(path: &Path) -> Result<()> {
    sync_removal(path, fs::remove_file(path))
}

pub(super) fn remove_empty_folder(path: &Path) -> Result<()> {
    sync_removal(path, fs::remove_dir(path))
}

fn sync_removal(path: &Path, removal: io::Result<()>) -> Result<()> {
    match removal {
        Ok(()) => sync_parent(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}
