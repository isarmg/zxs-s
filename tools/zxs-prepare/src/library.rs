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
struct Registration {
    name: String,
    disk_id: String,
}

#[derive(Serialize)]
struct Config<'a> {
    listen: &'static str,
    recycle_dir: &'a Path,
    password_hash: String,
    data_disks: Vec<Registration>,
    recycle_disks: Vec<Registration>,
}

pub fn init(data: &Path, recycle: &Path) -> Result<()> {
    let password_hash = password_hash()?;
    fs::create_dir_all(data)?;
    fs::create_dir_all(recycle)?;
    let data = paths::root(data)?;
    let recycle = paths::root(recycle)?;
    if data.starts_with(&recycle) || recycle.starts_with(&data) {
        return Err(invalid("data and recycle directories must be disjoint"));
    }
    let system = data.join(SYSTEM);
    paths::mkdir(&system)?;
    paths::sync_dir(&data)?;
    let _lock = lock_library(&system)?;
    let target = system.join("config.toml");
    if paths::exists(&target)? {
        return Err(invalid("storage has already been initialized"));
    }
    let mut locks = Vec::new();
    let config = Config {
        listen: "0.0.0.0:7738",
        recycle_dir: &recycle,
        password_hash,
        data_disks: registrations(&data, DiskKind::Data, &mut locks)?,
        recycle_disks: registrations(&recycle, DiskKind::Recycle, &mut locks)?,
    };
    let mut ids = BTreeSet::new();
    for disk in config.data_disks.iter().chain(&config.recycle_disks) {
        if !ids.insert(&disk.disk_id) {
            return Err(invalid(format!("duplicate disk {}", disk.name)));
        }
    }
    let text = toml::to_string(&config)?;
    if text.len() > METADATA_LIMIT {
        return Err(invalid("library configuration exceeds 1 MiB"));
    }
    publish(&system, &target, text.as_bytes())
}

fn registrations(root: &Path, kind: DiskKind, locks: &mut Vec<File>) -> Result<Vec<Registration>> {
    let mut disks = Vec::new();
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
        let name = paths::name(entry.utf8_name()?)?.to_owned();
        if marker.kind != kind {
            return Err(invalid(format!("incorrect disk purpose for {name}")));
        }
        disks.push(Registration {
            name,
            disk_id: marker.disk_id,
        });
        locks.push(lock);
    }
    if disks.is_empty() {
        return Err(invalid(
            "prepare at least one data disk and one recycle disk with zxs-prepare",
        ));
    }
    Ok(disks)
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
