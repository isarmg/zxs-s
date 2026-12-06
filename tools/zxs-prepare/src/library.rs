use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, IsTerminal, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
use rustix::fs::{Mode, OFlags, open};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::{
    Result,
    disk::{Disk, DiskKind},
    disk_marker, invalid,
    paths::{self, EntryKind, SYSTEM},
};

const METADATA_LIMIT: usize = 1024 * 1024;

#[derive(Serialize)]
struct Config {
    listen: &'static str,
    password_hash: String,
}

pub fn init(root: &Path) -> Result<()> {
    let password_hash = password_hash()?;
    fs::create_dir_all(root)?;
    let root = paths::root(root)?;
    let system = root.join(SYSTEM);
    paths::mkdir(&system)?;
    paths::sync_dir(&root)?;
    let _lock = lock_library(&system)?;
    let target = system.join("config.toml");
    if paths::exists(&target)? {
        return Err(invalid("storage has already been initialized"));
    }
    let _disk_locks = lock_disks(&root)?;
    let config = Config {
        listen: "0.0.0.0:7738",
        password_hash,
    };
    publish(&system, &target, toml::to_string(&config)?.as_bytes())
}

fn lock_disks(root: &Path) -> Result<Vec<File>> {
    let mut ids = BTreeSet::new();
    let mut locks = Vec::new();
    let mut has_data = false;
    let mut has_recycle = false;
    for entry in paths::entries(root, true)? {
        if entry.kind != EntryKind::Directory {
            continue;
        }
        let system = entry.path.join(SYSTEM);
        match fs::symlink_metadata(&system) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() => continue,
            Ok(meta) if !meta.is_dir() => {
                return Err(invalid(format!(
                    "expected a directory: {}",
                    system.display()
                )));
            }
            result => result?,
        };
        if !paths::exists(&system.join("disk.toml"))? {
            continue;
        }
        let disk = Disk::read(&entry.path)?;
        let (lock, marker) = disk_marker::open(&disk)?;
        let name = paths::name(entry.utf8_name()?)?;
        if !ids.insert(marker.disk_id) {
            return Err(invalid(format!("duplicate disk {name}")));
        }
        match marker.kind {
            DiskKind::Data => has_data = true,
            DiskKind::Recycle => has_recycle = true,
        }
        locks.push(lock);
    }
    if !has_data || !has_recycle {
        return Err(invalid(
            "prepare at least one data disk and one recycle disk with zxs-prepare",
        ));
    }
    Ok(locks)
}

fn lock_library(system: &Path) -> Result<File> {
    let flags =
        OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let lock = File::from(open(system.join(".lock"), flags, Mode::RUSR | Mode::WUSR)?);
    if !lock.metadata()?.is_file() {
        return Err(invalid("expected a regular library lock file"));
    }
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(invalid("storage is locked by another process")),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn publish(system: &Path, target: &Path, contents: &[u8]) -> Result<()> {
    let temp = system.join("config.tmp");
    // The library lock excludes other config writers. Only discard an unfinished regular file.
    match fs::symlink_metadata(&temp) {
        Ok(meta) if meta.is_file() => fs::remove_file(&temp)?,
        Ok(_) => {
            return Err(invalid(format!(
                "expected a regular file: {}",
                temp.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        paths::rename_new(&temp, target)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    paths::sync_dir(system)?;
    Ok(())
}

fn password_hash() -> Result<String> {
    let password = if let Ok(password) = std::env::var("ZXS_PASSWORD") {
        Zeroizing::new(password)
    } else {
        if io::stdin().is_terminal() {
            return Err(invalid(
                "provide the password through ZXS_PASSWORD or piped standard input",
            ));
        }
        let mut password = Zeroizing::new(String::new());
        if io::stdin()
            .lock()
            .take(METADATA_LIMIT as u64 + 3)
            .read_line(&mut password)?
            == 0
        {
            return Err(invalid("provide the password on standard input"));
        }
        let line = password.strip_suffix('\n').unwrap_or(&password);
        let length = line.strip_suffix('\r').unwrap_or(line).len();
        password.truncate(length);
        if password.len() > METADATA_LIMIT {
            return Err(invalid("password metadata exceeds 1 MiB"));
        }
        password
    };
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|error| invalid(error.to_string()))?;
    let salt = SaltString::encode_b64(&salt).map_err(|error| invalid(error.to_string()))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| invalid(error.to_string()))
}
