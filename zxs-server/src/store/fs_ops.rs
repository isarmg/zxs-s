use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{DiskKind, Layout, RegisteredDisk};
use crate::domain::{
    Container, ContainerMeta, Detail, DiskName, Error, METADATA_LIMIT, Result, TxId, Version,
    VersionNum, invalid, sort_tags,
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
        let file = private_output()
            .read(true)
            .create(true)
            .truncate(false)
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
        atomic_bytes_limited(&self.paths.config(), text.as_bytes(), METADATA_LIMIT)
    }

    pub fn stage(&self, disk: &DiskName, tx: &TxId) -> Result<StageGuard> {
        StageGuard::create(self.paths.stage(DiskKind::Data, disk, tx))
    }

    pub fn stage_recycle(&self, disk: &DiskName, tx: &TxId) -> Result<StageGuard> {
        StageGuard::create(self.paths.stage(DiskKind::Recycle, disk, tx))
    }

    pub fn discard_index(&self) -> Result<()> {
        let index = self.paths.index();
        for extension in ["sqlite-wal", "sqlite-shm"] {
            remove_file(&index.with_extension(extension))?;
        }
        remove_file(&index)
    }

    pub(super) fn pointer_temp(&self, disk: &DiskName, tx: &TxId) -> PathBuf {
        self.paths
            .staging_root(DiskKind::Data, disk)
            .join(format!("{tx}.tmp"))
    }

    pub fn snapshot(&self, path: &Path, repair: bool) -> Result<Detail> {
        let (folder, name) = self.paths.container_location(path)?;
        let mut meta = container_meta(path)?;
        let versions = if repair {
            let disk = folder.disk()?;
            // Duplicate IDs must still be inspected independently before the index rejects them.
            let key = blake3::hash(path.as_os_str().as_encoded_bytes());
            let spool = self
                .paths
                .staging_root(DiskKind::Data, &disk)
                .join(format!("repair-{key}"));
            let versions = read_version_files(path, Some((meta.first_retained_version, &spool)))?;
            let head = versions.last().ok_or(Error::Recovery)?;
            super::integrity::check_range(
                path,
                &versions,
                meta.first_retained_version,
                head.number,
            )?;
            if head.number < meta.latest_version {
                return Err(Error::IncompleteHistory(path.into()));
            }
            if head.number > meta.latest_version {
                meta.latest_version = head.number;
                meta.updated_at = meta.updated_at.max(head.created_at);
                let temp = spool.with_extension("tmp");
                write_staged_json(&temp, &meta)?;
                rename(&temp, &Layout::metadata(path))?;
            }
            versions
        } else {
            super::integrity::read_versions(path, &meta)?
        };
        let mut container = Container::at(folder, name, meta);
        container.tags = sort_tags(container.tags);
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

pub(super) fn read_version_files(
    path: &Path,
    retire: Option<(VersionNum, &Path)>,
) -> Result<Vec<Version>> {
    let metadata = Layout::metadata(path);
    let mut versions = Vec::new();
    for dir in entries(path)? {
        if dir == metadata {
            continue;
        }
        let number = version_dir(&dir)
            .ok_or_else(|| invalid(format!("unexpected entry {}", dir.display())))?;
        if let Some((first, spool)) = retire
            && number < first
        {
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Err(Error::IncompleteHistory(dir));
            }
            mkdir(spool)?;
            rename_into(&dir, &Layout::version(spool, number))?;
            continue;
        }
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
    let payload = dir.join(version.name_at_commit.as_str());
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
}

impl StageGuard {
    fn create(path: PathBuf) -> Result<Self> {
        fs::create_dir(&path)?;
        let guard = Self { path };
        sync_parent(&guard.path)?;
        Ok(guard)
    }

    pub fn create_version_dir(&self, number: VersionNum) -> Result<()> {
        Ok(fs::create_dir(Layout::version(&self.path, number))?)
    }

    pub fn prepare_upload(&self, version: &Version, container: &Container) -> Result<()> {
        let directory = Layout::version(&self.path, version.number);
        write_staged_json(&Layout::metadata(&directory), version)?;
        if version.number == VersionNum::FIRST {
            let metadata = container.metadata(version.number);
            write_staged_json(&Layout::metadata(&self.path), &metadata)?;
        }
        Ok(())
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        if let Err(error) = remove_tree_if_present(&self.path) {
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
    atomic_bytes_limited(path, &serde_json::to_vec(value)?, METADATA_LIMIT)
}

pub(super) fn write_staged_json(path: &Path, value: &impl Serialize) -> Result<()> {
    // The prepared directory is published as a unit. A temporary name could collide with an original.
    write_metadata(path, &serde_json::to_vec(value)?, METADATA_LIMIT)?;
    sync_parent(path)
}

pub(super) fn atomic_bytes_limited(path: &Path, value: &[u8], limit: usize) -> Result<()> {
    let temp = path.with_extension("tmp");
    write_metadata(&temp, value, limit)?;
    rename(&temp, path)
}

fn private_output() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).mode(0o600);
    options
}

fn write_metadata(path: &Path, value: &[u8], limit: usize) -> Result<()> {
    if value.len() > limit {
        return Err(invalid(format!("metadata exceeds {limit} bytes")));
    }
    let mut file = private_output().create(true).truncate(true).open(path)?;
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

pub(super) fn mkdir_new(path: &Path) -> Result<()> {
    let parent = parent(path)?;
    mkdir(parent)?;
    fs::create_dir(path).map_err(target_io_error)?;
    sync(parent)
}

pub fn sync(path: &Path) -> Result<()> {
    File::open(path)?.sync_all().map_err(Into::into)
}

pub fn sync_parent(path: &Path) -> Result<()> {
    sync(parent(path)?)
}

// Make missing destination ancestors durable before publishing the renamed entry.
pub(super) fn rename_into(from: &Path, to: &Path) -> Result<()> {
    mkdir(parent(to)?)?;
    rename_noreplace(from, to)?;
    sync_renamed(from, to)
}

pub(super) fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .map_err(|error| target_io_error(error.into()))
}

fn target_io_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::AlreadyExists {
        Error::Conflict("target already exists on disk".into())
    } else {
        error.into()
    }
}

pub fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    sync_renamed(from, to)
}

fn sync_renamed(from: &Path, to: &Path) -> Result<()> {
    sync_parent(to)?;
    if from.parent() != to.parent() {
        sync_parent(from)?;
    }
    Ok(())
}

pub fn remove_tree_if_present(path: &Path) -> Result<()> {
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
