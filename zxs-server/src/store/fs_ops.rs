use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, ResolveFlags, openat2, renameat_with};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::Layout;
use crate::domain::{
    Container, ContainerMeta, Detail, Error, METADATA_LIMIT, Result, TxId, Version, VersionNum,
    invalid,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub password_hash: String,
}

#[derive(Clone)]
pub struct Store {
    root: Arc<File>,
    pub paths: Layout,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let data = path.canonicalize()?;
        let root = File::open(&data)?;
        Ok(Self {
            root: Arc::new(root),
            paths: Layout { data },
        })
    }

    pub fn sync_filesystem(&self) -> Result<()> {
        rustix::fs::syncfs(&*self.root).map_err(io::Error::from)?;
        Ok(())
    }

    pub fn lock(&self) -> Result<File> {
        self.require_directory(&self.paths.system())?;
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

    pub fn initialize_system(&self) -> Result<()> {
        let system = self.paths.system();
        match fs::create_dir(&system) {
            Ok(()) => sync_parent(&system)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        self.require_directory(&system)
    }

    fn open_beneath(&self, path: &Path, flags: OFlags) -> Result<File> {
        let relative = path
            .strip_prefix(&self.paths.data)
            .map_err(|_| invalid("path outside storage"))?;
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let fd = openat2(
            &*self.root,
            relative,
            flags | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
        )
        .map_err(|error| match error {
            rustix::io::Errno::LOOP => Error::Recovery,
            other => Error::Io(other.into()),
        })?;
        Ok(fd.into())
    }

    fn open_read(&self, path: &Path) -> Result<File> {
        match self.open_beneath(path, OFlags::RDONLY | OFlags::NONBLOCK) {
            // A file lease can block a regular file. Pin the inode before waiting so a
            // replacement FIFO cannot turn the blocking open into an indefinite wait.
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                let inode = self.open_beneath(path, OFlags::PATH)?;
                if !inode.metadata()?.is_file() {
                    return Err(Error::Recovery);
                }
                Ok(File::open(format!("/proc/self/fd/{}", inode.as_raw_fd()))?)
            }
            result => result,
        }
    }

    pub fn require_directory(&self, path: &Path) -> Result<()> {
        self.open_beneath(path, OFlags::PATH | OFlags::DIRECTORY)
            .map(drop)
    }

    pub fn open_payload(&self, path: &Path, size: u64) -> Result<File> {
        let file = self.open_read(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != size {
            return Err(Error::Recovery);
        }
        Ok(file)
    }

    pub fn prepare(&self) -> Result<()> {
        self.require_directory(&self.paths.recycle())?;
        for path in [self.paths.inflight(), self.paths.staging_root()] {
            mkdir(&path)?;
            self.require_directory(&path)?;
        }
        Ok(())
    }

    pub fn config(&self) -> Result<Config> {
        let bytes = self.read_metadata(&self.paths.config())?;
        let text = std::str::from_utf8(&bytes).map_err(|error| Error::Config(error.to_string()))?;
        toml::from_str(text).map_err(|error| Error::Config(error.to_string()))
    }

    pub fn stage_config(&self, config: &Config) -> Result<PathBuf> {
        let temp = self.paths.config().with_extension("tmp");
        let text = toml::to_string(config).map_err(|err| Error::Config(err.to_string()))?;
        write_metadata(&temp, text.as_bytes(), METADATA_LIMIT)?;
        Ok(temp)
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        rename(&self.stage_config(config)?, &self.paths.config())
    }

    pub fn stage(&self, tx: &TxId) -> Result<StageGuard> {
        self.require_directory(&self.paths.staging_root())?;
        StageGuard::create(self.paths.stage(tx))
    }

    pub fn discard_index(&self) -> Result<()> {
        let index = self.paths.index();
        for extension in ["sqlite-wal", "sqlite-shm"] {
            remove_file(&index.with_extension(extension))?;
        }
        remove_file(&index)
    }

    pub(super) fn pointer_temp(&self, tx: &TxId) -> PathBuf {
        self.paths.staging_root().join(format!("{tx}.tmp"))
    }

    pub fn snapshot(&self, path: &Path) -> Result<Detail> {
        let (folder, name) = self.paths.container_location(path)?;
        let meta = self.container_meta(path)?;
        let versions = self.read_versions(path)?;
        let head = versions.last().ok_or(Error::Recovery)?;
        Ok(Detail {
            container: Container::at(folder, name, meta, head),
            versions,
        })
    }

    pub(super) fn container_meta(&self, path: &Path) -> Result<ContainerMeta> {
        self.read_json(&Layout::metadata(path))
    }

    pub(crate) fn version_bounds(&self, path: &Path) -> Result<(VersionNum, VersionNum)> {
        self.require_directory(path)?;
        let mut first = u32::MAX;
        let mut last = 0;
        let mut count = 0_u64;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_name() == ".zxs" {
                continue;
            }
            let dir = entry.path();
            let n = version_dir(&dir)
                .ok_or_else(|| invalid(format!("unexpected entry {}", dir.display())))?
                .get();
            if !entry.file_type()?.is_dir() {
                return Err(Error::IncompleteHistory(dir));
            }
            first = first.min(n);
            last = last.max(n);
            count += 1;
        }
        if count == 0 {
            return Err(Error::DamagedContainer(path.into()));
        }
        // Each canonical numeric name can occur only once in a directory.
        if count != u64::from(last - first) + 1 {
            return Err(Error::IncompleteHistory(path.into()));
        }
        Ok((VersionNum::new(first)?, VersionNum::new(last)?))
    }

    pub(super) fn read_versions(&self, path: &Path) -> Result<Vec<Version>> {
        let (first, last) = self.version_bounds(path)?;
        (first.get()..=last.get())
            .map(|number| {
                let n = VersionNum::new(number)?;
                let dir = Layout::version(path, n);
                self.validate_version(&dir, n)
                    .map_err(|error| invalid(format!("{}: {error}", dir.display())))
            })
            .collect()
    }

    pub(super) fn validate_version(&self, dir: &Path, number: VersionNum) -> Result<Version> {
        let version: Version = self.read_json(&Layout::metadata(dir))?;
        let payload = dir.join(version.name_at_commit.as_str());
        let metadata = self.open_beneath(&payload, OFlags::PATH)?.metadata()?;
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
            let metadata = container.metadata();
            write_staged_json(&Layout::metadata(&self.path), &metadata)?;
        }
        Ok(())
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        discard_stage(&self.path);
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

impl Store {
    pub(super) fn read_json<T: DeserializeOwned>(&self, path: &Path) -> Result<T> {
        let bytes = self.read_metadata(path)?;
        serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("{}: {error}", path.display())))
    }

    fn read_metadata(&self, path: &Path) -> Result<Vec<u8>> {
        let file = self.open_read(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid(format!(
                "expected a regular metadata file: {}",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        file.take(METADATA_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > METADATA_LIMIT {
            return Err(invalid(format!(
                "metadata exceeds {METADATA_LIMIT} bytes: {}",
                path.display()
            )));
        }
        Ok(bytes)
    }
}

pub(crate) fn write_json_file(path: &Path, value: &impl Serialize) -> Result<()> {
    write_metadata(path, &serde_json::to_vec(value)?, METADATA_LIMIT)
}

pub(super) fn write_staged_json(path: &Path, value: &impl Serialize) -> Result<()> {
    // The prepared directory is published as a unit. A temporary name could collide with an original.
    write_json_file(path, value)?;
    sync_parent(path)
}

pub(crate) fn discard_stage(path: &Path) {
    if let Err(error) = remove_tree_if_present(path) {
        tracing::warn!(path = %path.display(), %error, "staging cleanup deferred");
    }
}

pub(crate) fn discard_temp(path: &Path) {
    if let Err(error) = remove_file(path) {
        tracing::warn!(path = %path.display(), %error, "temporary file cleanup deferred");
    }
}

fn private_output() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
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
    match fs::create_dir(path) {
        Ok(()) => sync_parent(path),
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() =>
        {
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn mkdir_new(path: &Path) -> Result<()> {
    fs::create_dir(path).map_err(target_io_error)?;
    sync_parent(path)
}

pub fn sync(path: &Path) -> Result<()> {
    File::open(path)?.sync_all().map_err(Into::into)
}

pub fn sync_parent(path: &Path) -> Result<()> {
    sync(parent(path)?)
}

pub(super) fn rename_into(from: &Path, to: &Path) -> Result<()> {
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
    use rustix::{
        fd::AsFd,
        fs::{AtFlags, Dir, Mode, OFlags, ResolveFlags, openat2, unlinkat},
        io::Errno,
    };
    use std::os::unix::ffi::OsStrExt;

    fn remove_at(parent: &impl AsFd, name: &std::ffi::OsStr) -> rustix::io::Result<()> {
        let directory = match openat2(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
        ) {
            Ok(fd) => fd,
            Err(Errno::NOTDIR | Errno::LOOP) => return unlinkat(parent, name, AtFlags::empty()),
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error),
        };
        for child in Dir::read_from(&directory)? {
            let child = child?;
            let name = child.file_name().to_bytes();
            if name != b"." && name != b".." {
                remove_at(&directory, std::ffi::OsStr::from_bytes(name))?;
            }
        }
        unlinkat(parent, name, AtFlags::REMOVEDIR)
    }

    let name = path
        .file_name()
        .ok_or_else(|| invalid("missing cleanup name"))?;
    remove_at(&File::open(parent(path)?)?, name).map_err(|e| io::Error::from(e).into())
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

#[cfg(test)]
mod tests {
    use super::{Error, Path, Result, Store, fs};
    use crate::test_support::TestDir;
    use std::io::Read;

    #[test]
    fn version_bounds_use_numeric_order_and_require_canonical_contiguous_names() -> Result<()> {
        use crate::domain::VersionNum;
        let root = TestDir::create()?;
        let store = root.store()?;
        let path = store.paths.data.join("history");
        fs::create_dir(&path)?;
        for name in ["v999999", "v1000000"] {
            fs::create_dir(path.join(name))?;
        }
        assert_eq!(
            store.version_bounds(&path)?,
            (VersionNum::new(999_999)?, VersionNum::new(1_000_000)?)
        );
        for invalid in ["v999997", "v0999999"] {
            let entry = path.join(invalid);
            fs::create_dir(&entry)?;
            assert!(store.version_bounds(&path).is_err());
            fs::remove_dir(entry)?;
        }
        Ok(())
    }

    #[test]
    fn payload_open_stays_on_the_original_mount_and_root_directory() -> Result<()> {
        let root = TestDir::create()?;
        let library = root.0.join("library");
        fs::create_dir(&library)?;
        let file = library.join("file");
        fs::write(&file, b"original")?;
        let store = Store::open(&library)?;
        fs::rename(&library, root.0.join("moved"))?;
        fs::create_dir(&library)?;
        fs::write(&file, b"replaced")?;
        let mut content = String::new();
        store.open_payload(&file, 8)?.read_to_string(&mut content)?;
        assert_eq!(content, "original");

        let root_fs = Store::open(Path::new("/"))?;
        let result = root_fs.open_payload(Path::new("/proc/version"), 0);
        assert!(
            matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::CrossesDevices)
        );
        Ok(())
    }
}
