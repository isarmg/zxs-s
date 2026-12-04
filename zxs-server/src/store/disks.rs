use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs::{self, File, TryLockError},
    io,
    io::ErrorKind,
};

use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};

use crate::domain::{DiskId, DiskName, Error, Result, invalid};

use super::{Config, Store, fs_ops::read_toml};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskKind {
    Data,
    Recycle,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredDisk {
    pub name: DiskName,
    pub disk_id: DiskId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    kind: DiskKind,
    disk_id: DiskId,
}

impl Store {
    pub fn bind_online(&mut self, config: &Config) -> Result<()> {
        let mut ids = HashSet::new();
        self.paths.data_disks = self.online_group(DiskKind::Data, &config.data_disks, &mut ids)?;
        self.paths.recycle_disks =
            self.online_group(DiskKind::Recycle, &config.recycle_disks, &mut ids)?;
        Ok(())
    }

    pub fn lock_data_disks(&self) -> Result<Vec<File>> {
        self.paths
            .data_disks
            .iter()
            .map(|disk| {
                // The offline tool locks the same immutable marker on the volume.
                let marker = self.paths.disk_marker(DiskKind::Data, &disk.name);
                let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
                let file =
                    File::from(open(&marker, flags, Mode::empty()).map_err(io::Error::from)?);
                if !file.metadata()?.is_file() {
                    return Err(invalid(format!(
                        "expected a regular disk marker: {}",
                        marker.display()
                    )));
                }
                match file.try_lock() {
                    Ok(()) => Ok(file),
                    Err(TryLockError::WouldBlock) => Err(Error::Conflict(format!(
                        "data disk {} is locked by another process",
                        disk.name,
                    ))),
                    Err(TryLockError::Error(error)) => Err(error.into()),
                }
            })
            .collect()
    }

    fn online_group(
        &self,
        kind: DiskKind,
        disks: &[RegisteredDisk],
        ids: &mut HashSet<DiskId>,
    ) -> Result<Vec<RegisteredDisk>> {
        let mut online = Vec::new();
        let mut names = BTreeSet::new();
        let physical = match fs::read_dir(self.paths.root(kind)) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<HashSet<_>>>()?,
            Err(error) if error.kind() == ErrorKind::NotFound => HashSet::new(),
            Err(error) => return Err(error.into()),
        };
        for disk in disks {
            if !names.insert(disk.name.as_str()) || !ids.insert(disk.disk_id.clone()) {
                return Err(invalid(format!("duplicate disk {}", disk.name)));
            }
            if !physical.contains(OsStr::new(disk.name.as_str())) {
                tracing::warn!(?kind, disk = %disk.name, "disk is offline");
                continue;
            }
            match self.check_disk(kind, disk) {
                Ok(()) => online.push(disk.clone()),
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => {
                    tracing::warn!(?kind, disk = %disk.name, "disk is offline");
                }
                Err(error) => {
                    return Err(Error::Config(format!(
                        "{kind:?} disk {}: {error}",
                        disk.name
                    )));
                }
            }
        }
        Ok(online)
    }

    pub(super) fn check_disk(&self, kind: DiskKind, disk: &RegisteredDisk) -> Result<()> {
        let physical = self.paths.disk_root(kind, &disk.name);
        let marker = self.paths.disk_marker(kind, &disk.name);
        if !fs::symlink_metadata(&physical)?.is_dir() {
            return Err(invalid("expected a physical disk directory"));
        }
        let found: Marker = read_toml(&marker)?;
        if found.disk_id.as_str() != disk.disk_id.as_str() || found.kind != kind {
            return Err(invalid("disk identity does not match its registration"));
        }
        Ok(())
    }

    pub fn require_disk(&self, kind: DiskKind, name: &DiskName) -> Result<()> {
        let disk = self
            .paths
            .online_disk(kind, name)
            .ok_or_else(|| Error::DiskUnavailable(name.clone()))?;
        self.check_online_disk(kind, disk)
    }

    pub(super) fn check_online_disk(&self, kind: DiskKind, disk: &RegisteredDisk) -> Result<()> {
        self.check_disk(kind, disk).map_err(|error| {
            tracing::warn!(?kind, disk = %disk.name, %error, "disk is unavailable");
            Error::DiskUnavailable(disk.name.clone())
        })
    }

    pub fn extend_registrations(&self, config: &mut Config) -> Result<bool> {
        let data = self.register_disks(DiskKind::Data, &config.data_disks)?;
        let recycle = self.register_disks(DiskKind::Recycle, &config.recycle_disks)?;
        if data.is_empty() || recycle.is_empty() {
            return Err(invalid(
                "prepare at least one data disk and one recycle disk with zxs-prepare",
            ));
        }
        if data.len() == config.data_disks.len() && recycle.len() == config.recycle_disks.len() {
            return Ok(false);
        }
        config.data_disks = data;
        config.recycle_disks = recycle;
        Ok(true)
    }

    pub fn register_disks(
        &self,
        kind: DiskKind,
        registered: &[RegisteredDisk],
    ) -> Result<Vec<RegisteredDisk>> {
        let mut disks = registered.to_vec();
        let children = match fs::read_dir(self.paths.root(kind)) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(disks),
            result => result?,
        };
        for child in children {
            let child = child?;
            let path = child.path();
            if path.file_name().is_some_and(|name| name == ".zxs") || !child.file_type()?.is_dir() {
                continue;
            }
            let raw_name = path.file_name().and_then(|name| name.to_str());
            if registered
                .iter()
                .any(|disk| Some(disk.name.as_str()) == raw_name)
            {
                continue;
            }
            let marker = path.join(".zxs/disk.toml");
            let marker = match read_toml::<Marker>(&marker) {
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => continue,
                Err(Error::Invalid(_))
                    if fs::symlink_metadata(path.join(".zxs")).is_ok_and(|meta| meta.is_file()) =>
                {
                    continue;
                }
                result => result?,
            };
            let name =
                DiskName::parse(raw_name.ok_or_else(|| invalid("disk name must be UTF-8"))?)?;
            if marker.kind != kind {
                return Err(invalid(format!(
                    "invalid disk name or purpose for {}",
                    path.display()
                )));
            }
            disks.push(RegisteredDisk {
                disk_id: marker.disk_id,
                name,
            });
        }
        disks.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(disks)
    }

    pub fn recycle_target(&self, bytes: u64) -> Result<DiskName> {
        let mut best = None;
        for disk in &self.paths.recycle_disks {
            if self.check_online_disk(DiskKind::Recycle, disk).is_err() {
                continue;
            }
            let path = self.paths.disk_root(DiskKind::Recycle, &disk.name);
            let stats = rustix::fs::statvfs(&path).map_err(io::Error::from)?;
            let free = stats.f_bavail.saturating_mul(stats.f_frsize);
            if best.is_none_or(|(_, most)| free >= most) {
                best = Some((&disk.name, free));
            }
        }
        let (name, free) = best.ok_or(Error::RecycleOffline)?;
        if free < bytes {
            return Err(Error::RecycleFull);
        }
        Ok(name.clone())
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{TestDir, prepare_disk};

    use super::{DiskKind, Error, File, Result, TryLockError, fs};

    #[test]
    fn data_disk_locks_release_on_contention_and_leave_recycle_disks_unlocked() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
        store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
        let marker = |index: usize| {
            store
                .paths
                .disk_marker(DiskKind::Data, &store.paths.data_disks[index].name)
        };
        let busy = File::open(marker(1))?;
        assert!(busy.try_lock().is_ok());
        assert!(
            matches!(store.lock_data_disks(), Err(Error::Conflict(message))
            if message.contains("data disk disk2 is locked"))
        );
        let first = File::open(marker(0))?;
        assert!(first.try_lock().is_ok());
        drop((busy, first));

        let locks = store.lock_data_disks()?;
        assert_eq!(locks.len(), 2);
        for index in 0..2 {
            assert!(matches!(
                File::open(marker(index))?.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
        }
        let recycle = &store.paths.recycle_disks[0].name;
        assert!(
            File::open(store.paths.disk_marker(DiskKind::Recycle, recycle))?
                .try_lock()
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn recycle_distinguishes_insufficient_space_from_no_online_disk() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        assert_eq!(store.recycle_target(1)?.as_str(), "rec1");
        assert!(matches!(
            store.recycle_target(u64::MAX),
            Err(Error::RecycleFull)
        ));
        fs::rename(&store.paths.recycle, root.0.join("offline"))?;
        assert!(matches!(
            store.recycle_target(0),
            Err(Error::RecycleOffline)
        ));
        Ok(())
    }

    #[test]
    fn missing_recycle_root_does_not_block_registration() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let mut config = TestDir::config(&store);
        fs::rename(&config.recycle_dir, root.0.join("offline"))?;
        prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;

        assert!(store.extend_registrations(&mut config)?);
        assert_eq!(config.data_disks[1].name.as_str(), "disk2");
        assert_eq!(config.recycle_disks, store.paths.recycle_disks);
        Ok(())
    }
}
