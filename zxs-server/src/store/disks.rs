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
        let data = self.discover_group(DiskKind::Data, &mut ids)?;
        let recycle = self.discover_group(DiskKind::Recycle, &mut ids)?;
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

    fn check_disk(&self, kind: DiskKind, disk: &OnlineDisk) -> Result<()> {
        let physical = self.paths.disk_root(kind, &disk.name);
        let marker = self.paths.disk_marker(kind, &disk.name);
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
            .online_disk(kind, name)
            .ok_or_else(|| Error::DiskUnavailable(name.clone()))?;
        self.check_online_disk(kind, disk)
    }

    pub(super) fn check_online_disk(&self, kind: DiskKind, disk: &OnlineDisk) -> Result<()> {
        self.check_disk(kind, disk).map_err(|error| {
            tracing::warn!(?kind, disk = %disk.name, %error, "disk is unavailable");
            Error::DiskUnavailable(disk.name.clone())
        })
    }

    fn discover_group(&self, kind: DiskKind, ids: &mut HashSet<DiskId>) -> Result<Vec<OnlineDisk>> {
        let mut disks = Vec::new();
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
            let marker = path.join(".zxs/disk.toml");
            let marker = match read_toml::<Marker>(&marker) {
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => continue,
                Err(Error::Invalid(_))
                    if fs::symlink_metadata(path.join(".zxs")).is_ok_and(|meta| meta.is_file()) =>
                {
                    continue;
                }
                Ok(marker) => marker,
                Err(error) => return Err(Error::Config(format!("{}: {error}", marker.display()))),
            };
            if marker.kind != kind {
                return Err(invalid(format!(
                    "invalid disk purpose for {}",
                    path.display()
                )));
            }
            if !ids.insert(marker.disk_id.clone()) {
                return Err(invalid(format!("duplicate disk ID at {}", path.display())));
            }
            let name = DiskName::parse(
                path.file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| invalid("disk name must be UTF-8"))?,
            )?;
            disks.push(OnlineDisk {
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
        store.discover_disks()?;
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
    fn missing_recycle_root_does_not_block_data_disk_discovery() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        fs::rename(&store.paths.recycle, root.0.join("offline"))?;
        prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;

        store.discover_disks()?;
        assert_eq!(store.paths.data_disks[1].name.as_str(), "disk2");
        assert_eq!(store.paths.recycle_disks, []);
        Ok(())
    }
}
