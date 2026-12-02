use std::path::{Path, PathBuf};

use crate::domain::{
    Container, DiskName, FileName, FolderPath, RecycleInfo, Recycled, Result, TxId, Version,
    VersionNum, invalid,
};

use super::{DiskKind, RegisteredDisk};

#[derive(Clone)]
pub struct Layout {
    pub data: PathBuf,
    pub recycle: PathBuf,
    pub data_disks: Vec<RegisteredDisk>,
    pub recycle_disks: Vec<RegisteredDisk>,
}

impl Layout {
    pub fn new(data: PathBuf, recycle: PathBuf) -> Self {
        Self {
            data,
            recycle,
            data_disks: Vec::new(),
            recycle_disks: Vec::new(),
        }
    }
    pub fn disk_root(&self, kind: DiskKind, name: &DiskName) -> PathBuf {
        self.root(kind).join(name.as_str())
    }
    pub fn root(&self, kind: DiskKind) -> &Path {
        match kind {
            DiskKind::Data => &self.data,
            DiskKind::Recycle => &self.recycle,
        }
    }
    pub fn disk_marker(&self, kind: DiskKind, name: &DiskName) -> PathBuf {
        self.disk_root(kind, name).join(".zxs/disk.toml")
    }
    pub fn is_online(&self, kind: DiskKind, name: &DiskName) -> bool {
        self.online_disk(kind, name).is_some()
    }
    pub(super) fn online_disk(&self, kind: DiskKind, name: &DiskName) -> Option<&RegisteredDisk> {
        let disks = match kind {
            DiskKind::Data => &self.data_disks,
            DiskKind::Recycle => &self.recycle_disks,
        };
        disks.iter().find(|disk| &disk.name == name)
    }
    pub fn data_disk(&self, folder: &FolderPath) -> Result<DiskName> {
        let name = folder.disk()?;
        if self.is_online(DiskKind::Data, &name) {
            return Ok(name);
        }
        Err(invalid(format!("unknown data disk: {name}")))
    }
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
    pub fn disks(&self) -> impl Iterator<Item = (DiskKind, &RegisteredDisk)> {
        self.data_disks
            .iter()
            .map(|disk| (DiskKind::Data, disk))
            .chain(
                self.recycle_disks
                    .iter()
                    .map(|disk| (DiskKind::Recycle, disk)),
            )
    }

    pub fn spools(&self) -> Vec<PathBuf> {
        self.disks()
            .flat_map(|(kind, disk)| {
                [
                    self.staging_root(kind, &disk.name),
                    self.purging(kind, &disk.name),
                ]
            })
            .collect()
    }

    pub(super) fn staging_root(&self, kind: DiskKind, disk: &DiskName) -> PathBuf {
        self.disk_root(kind, disk).join(match kind {
            DiskKind::Data => ".zxs/staging",
            DiskKind::Recycle => ".zxs/incoming",
        })
    }
    pub fn stage(&self, kind: DiskKind, disk: &DiskName, tx: &TxId) -> PathBuf {
        self.staging_root(kind, disk).join(tx.as_str())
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
    pub fn incoming_entry(&self, tx: &TxId, entry: &Recycled) -> PathBuf {
        self.stage(DiskKind::Recycle, &entry.recycle_disk, tx)
            .join(entry.recycle.recycle_id.as_str())
    }
    pub fn staged_tree(&self, disk: &DiskName, tx: &TxId) -> PathBuf {
        self.stage(DiskKind::Data, disk, tx).join("tree")
    }
    fn purging(&self, kind: DiskKind, disk: &DiskName) -> PathBuf {
        self.disk_root(kind, disk).join(".zxs/purging")
    }
    pub fn trash(&self, kind: DiskKind, disk: &DiskName, tx: &TxId) -> PathBuf {
        self.purging(kind, disk).join(tx.as_str())
    }
    pub fn recycled_entry(&self, entry: &Recycled) -> PathBuf {
        self.recycle_batch(&entry.recycle_disk, &entry.recycle)
    }
    pub fn recycle_batch(&self, disk: &DiskName, recycle: &RecycleInfo) -> PathBuf {
        let date = recycle_date(recycle.recycled_at);
        self.disk_root(DiskKind::Recycle, disk)
            .join(format!("{date}_{}", recycle.recycle_id))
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

/// UTC calendar date (`YYYY-MM-DD`) of a Unix timestamp, using Howard Hinnant's
/// `civil_from_days` in constant time. Inputs are never before 1970, so unsigned math is safe.
fn recycle_date(unix_seconds: u64) -> String {
    let days = unix_seconds / 86_400 + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::recycle_date;

    #[test]
    fn recycle_dates_match_the_civil_calendar() {
        for (seconds, date) in [
            (0, "1970-01-01"),
            (951_782_400, "2000-02-29"),
            (951_868_800, "2000-03-01"),
            (1_709_164_800, "2024-02-29"),
            (1_735_689_599, "2024-12-31"),
            (4_107_542_400, "2100-03-01"),
        ] {
            assert_eq!(recycle_date(seconds), date);
        }
    }
}
