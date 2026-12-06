use std::{
    collections::HashSet,
    fs::{self, File, TryLockError},
    io,
    io::ErrorKind,
};

use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};

use crate::domain::{DiskId, DiskName, Error, Result, invalid};

use super::{Store, fs_ops::read_toml};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskKind {
    Data,
    Recycle,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnlineDisk {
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
    pub fn discover_disks(&mut self) -> Result<()> {
        let mut ids = HashSet::new();
        let mut data = Vec::new();
        let mut recycle = Vec::new();
        for child in fs::read_dir(&self.paths.root)? {
            let child = child?;
            let raw_name = child.file_name();
            if raw_name == ".zxs" || !child.file_type()?.is_dir() {
                continue;
            }
            let path = child.path();
            let marker = path.join(".zxs/disk.toml");
            let identity = match read_toml::<Marker>(&marker) {
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => continue,
                Err(Error::Invalid(_))
                    if fs::symlink_metadata(path.join(".zxs")).is_ok_and(|meta| meta.is_file()) =>
                {
                    continue;
                }
                Ok(identity) => identity,
                Err(error) => return Err(Error::Config(format!("{}: {error}", marker.display()))),
            };
            if !ids.insert(identity.disk_id.clone()) {
                return Err(invalid(format!("duplicate disk ID at {}", path.display())));
            }
            let name = DiskName::parse(
                raw_name
                    .to_str()
                    .ok_or_else(|| invalid("disk name must be UTF-8"))?,
            )?;
            let disks = match identity.kind {
                DiskKind::Data => &mut data,
                DiskKind::Recycle => &mut recycle,
            };
            disks.push(OnlineDisk {
                disk_id: identity.disk_id,
                name,
            });
        }
        data.sort_by(|a, b| a.name.cmp(&b.name));
        recycle.sort_by(|a, b| a.name.cmp(&b.name));
        self.paths.data_disks = data;
        self.paths.recycle_disks = recycle;
        Ok(())
    }

    pub fn lock_data_disks(&self) -> Result<Vec<File>> {
        self.paths
            .data_disks
            .iter()
            .map(|disk| {
                // The offline tool locks the same immutable marker on the volume.
                let marker = self.paths.disk_marker(&disk.name);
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

    fn check_disk(&self, kind: DiskKind, disk: &OnlineDisk) -> Result<()> {
        let physical = self.paths.disk_root(&disk.name);
        let marker = self.paths.disk_marker(&disk.name);
        if !fs::symlink_metadata(&physical)?.is_dir() {
            return Err(invalid("expected a physical disk directory"));
        }
        let found: Marker = read_toml(&marker)?;
        if found.disk_id.as_str() != disk.disk_id.as_str() || found.kind != kind {
            return Err(invalid("disk identity changed since startup"));
        }
        Ok(())
    }

    pub fn require_disk(&self, kind: DiskKind, name: &DiskName) -> Result<()> {
        let disk = self
            .paths
            .discovered_disk(kind, name)
            .ok_or_else(|| Error::DiskUnavailable(name.clone()))?;
        self.check_online_disk(kind, disk)
    }

    pub(super) fn check_online_disk(&self, kind: DiskKind, disk: &OnlineDisk) -> Result<()> {
        self.check_disk(kind, disk).map_err(|error| {
            tracing::warn!(?kind, disk = %disk.name, %error, "disk is unavailable");
            Error::DiskUnavailable(disk.name.clone())
        })
    }

    pub fn recycle_target(&self, bytes: u64) -> Result<DiskName> {
        self.select_recycle_disk(bytes, |disk| {
            let stats = rustix::fs::statvfs(self.paths.disk_root(disk))?;
            Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
        })
    }

    fn select_recycle_disk(
        &self,
        bytes: u64,
        available: impl Fn(&DiskName) -> io::Result<u64>,
    ) -> Result<DiskName> {
        let candidates = self.paths.recycle_disks.iter().filter_map(|disk| {
            self.check_online_disk(DiskKind::Recycle, disk).ok()?;
            let free = available(&disk.name)
                .inspect_err(|error| {
                    tracing::warn!(disk = %disk.name, %error, "cannot query recycle disk space");
                })
                .ok()?;
            Some((&disk.name, free))
        });
        let (name, free) = candidates
            .max_by_key(|&(_, free)| free)
            .ok_or(Error::RecycleOffline)?;
        if free < bytes {
            return Err(Error::RecycleFull);
        }
        Ok(name.clone())
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{TestDir, prepare_disk};

    use super::{DiskName, Error, File, Result, TryLockError, fs, io};

    #[test]
    fn data_disk_locks_release_on_contention_and_leave_recycle_disks_unlocked() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        prepare_disk(&store.paths.root.join("disk2"), "data", 3)?;
        store.discover_disks()?;
        let marker = |index: usize| store.paths.disk_marker(&store.paths.data_disks[index].name);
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
            File::open(store.paths.disk_marker(recycle))?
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
        fs::rename(store.paths.root.join("rec1"), root.0.join("offline"))?;
        assert!(matches!(
            store.recycle_target(0),
            Err(Error::RecycleOffline)
        ));
        Ok(())
    }

    #[test]
    fn recycle_skips_disks_with_unreadable_capacity() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        prepare_disk(&store.paths.root.join("rec2"), "recycle", 3)?;
        store.discover_disks()?;

        for healthy in ["rec1", "rec2"] {
            let available = |disk: &DiskName| {
                if disk.as_str() == healthy {
                    Ok(100)
                } else {
                    Err(io::Error::from(rustix::io::Errno::IO))
                }
            };
            assert_eq!(store.select_recycle_disk(100, available)?.as_str(), healthy);
            assert!(matches!(
                store.select_recycle_disk(101, available),
                Err(Error::RecycleFull)
            ));
        }
        assert!(matches!(
            store.select_recycle_disk(0, |_| Err(io::Error::from(rustix::io::Errno::IO))),
            Err(Error::RecycleOffline)
        ));
        Ok(())
    }

    #[test]
    fn missing_recycle_disk_does_not_block_data_disk_discovery() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        fs::rename(store.paths.root.join("rec1"), root.0.join("offline"))?;
        prepare_disk(&store.paths.root.join("disk2"), "data", 3)?;

        store.discover_disks()?;
        assert_eq!(store.paths.data_disks[1].name.as_str(), "disk2");
        assert_eq!(store.paths.recycle_disks, []);
        Ok(())
    }
}
