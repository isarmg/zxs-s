use std::{
    fs::{self, File},
    mem::DropGuard,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    disk::{Disk, DiskKind},
    disk_marker, identifier, invalid,
    metadata::{ContainerMeta, VersionMeta, is_hex},
    paths::{self, EntryKind, SYSTEM},
};

#[cfg(all(test, unix))]
mod tests;

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub container_id: String,
    pub versions: Vec<u32>,
}

#[derive(Clone, Copy)]
pub enum Expected<'a> {
    None,
    Identity(&'a str),
    History(&'a History),
}

#[derive(Serialize)]
pub struct Report {
    removed: Vec<u32>,
    retained: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    renumbered: Vec<Renumbered>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleanup_pending: Option<PathBuf>,
}

#[derive(Serialize)]
struct Renumbered {
    old_version: u32,
    new_version: u32,
}

struct Target {
    _lock: File,
    container: PathBuf,
    staging: PathBuf,
}

pub fn inspect(disk: &Path, relative: &str) -> Result<History> {
    let target = Target::open(disk, relative)?;
    let (container, versions) = target.history()?;
    Ok(History {
        container_id: container.id,
        versions: versions.iter().map(|version| version.number).collect(),
    })
}

pub fn prune(
    disk: &Path,
    relative: &str,
    retain_from: Option<u32>,
    renumber: bool,
    expected: Expected<'_>,
) -> Result<Report> {
    if renumber && retain_from.is_some() && matches!(expected, Expected::None) {
        return Err(invalid(
            "裁剪并重新编号须使用 --expected-id 确认容器，请先执行 --inspect",
        ));
    }
    let target = Target::open(disk, relative)?;
    let (mut container, mut versions) = target.history()?;
    let changed = match expected {
        Expected::None => false,
        Expected::Identity(id) => container.id != id,
        Expected::History(history) => {
            container.id != history.container_id
                || history
                    .versions
                    .iter()
                    .copied()
                    .ne(versions.iter().map(|version| version.number))
        }
    };
    if changed {
        return Err(invalid("版本历史已变化，请重新读取和确认"));
    }
    let cutoff = retain_from.map_or(Ok(0), |number| {
        versions
            .binary_search_by_key(&number, |version| version.number)
            .map_err(|_| invalid("指定的首个保留版本不存在"))
    })?;
    let (older, kept) = versions.split_at_mut(cutoff);
    let mut report = Report {
        removed: older.iter().map(|version| version.number).collect(),
        retained: kept.iter().map(|version| version.number).collect(),
        container_id: None,
        renumbered: Vec::new(),
        cleanup_pending: None,
    };
    let consecutive = 1..=u32::try_from(kept.len())?;
    let renumber = renumber && report.retained.iter().copied().ne(consecutive.clone());
    if renumber || !report.removed.is_empty() {
        target.verify_retained(kept)?;
    }
    if renumber {
        let mappings = consecutive
            .zip(&report.retained)
            .map(|(new_version, &old_version)| Renumbered {
                old_version,
                new_version,
            })
            .collect::<Vec<_>>();
        container.id = identifier(Some(SystemTime::now().duration_since(UNIX_EPOCH)?))?;
        report.cleanup_pending = target.renumber(&container, kept, &mappings, &report.removed)?;
        report.container_id = Some(container.id);
        report.retained = mappings.iter().map(|item| item.new_version).collect();
        report.renumbered = mappings;
    } else if !report.removed.is_empty() {
        report.cleanup_pending = target.retire(&report.removed)?;
    }
    Ok(report)
}

impl Target {
    fn open(disk: &Path, relative: &str) -> Result<Self> {
        #[cfg(windows)]
        let relative = paths::relative_path(relative);
        if relative.is_empty() || relative.starts_with('/') || relative.len() > 1024 {
            return Err(invalid(
                "请输入相对于所选磁盘的容器路径，例如 文档/文件.txt",
            ));
        }
        let mut components = relative.split('/').peekable();
        let disk = Disk::read(disk)?;
        let (lock, marker) = disk_marker::open(&disk)?;
        if !matches!(marker.kind, DiskKind::Data) {
            return Err(invalid("所选目录必须是已准备的数据盘"));
        }
        if paths::exists(&disk.pending())? {
            return Err(invalid("请先完成磁盘准备"));
        }
        let staging = disk.system.join("staging");
        let mut container = disk.root.clone();
        while let Some(component) = components.next() {
            paths::name(component)?;
            container = same_disk_directory(&disk.root, &container, component)?;
            if components.peek().is_some() && paths::exists(&container.join(SYSTEM))? {
                return Err(invalid(format!(
                    "路径经过了已有文件容器 {}",
                    container.display()
                )));
            }
        }
        Ok(Self {
            _lock: lock,
            container,
            staging,
        })
    }

    fn history(&self) -> Result<(ContainerMeta, Vec<VersionMeta>)> {
        let metadata: ContainerMeta =
            serde_json::from_str(&read_text(&self.container.join(SYSTEM))?)?;
        if !is_hex(&metadata.id, 32)
            || metadata
                .tags
                .iter()
                .any(|tag| zxs_fs::names::validate_tag(tag).is_err())
        {
            return Err(invalid("容器元数据无效"));
        }
        let mut versions = Vec::new();
        for entry in paths::entries(&self.container, true)? {
            let name = entry.utf8_name()?;
            let number = name
                .strip_prefix('v')
                .and_then(|value| value.parse::<u32>().ok());
            let Some(number) = number.filter(|&number| number > 0 && name == version_name(number))
            else {
                return Err(invalid(format!(
                    "无法识别版本目录 {}",
                    entry.path.display()
                )));
            };
            if entry.kind != EntryKind::Directory
                || !zxs_fs::same_volume(&self.container, &entry.path)?
            {
                return Err(invalid(format!(
                    "版本必须是数据盘内的普通目录 {}",
                    entry.path.display()
                )));
            }
            versions.push(validate_version(&entry.path, number)?);
        }
        if versions.is_empty() {
            return Err(invalid("未找到可保留的版本"));
        }
        versions.sort_unstable_by_key(|version| version.number);
        Ok((metadata, versions))
    }

    fn verify_retained(&self, versions: &[VersionMeta]) -> Result<()> {
        for version in versions {
            let payload = self
                .container
                .join(version_name(version.number))
                .join(&version.name_at_commit);
            let mut hasher = blake3::Hasher::new();
            hasher
                .update_reader(paths::open_plain(&payload)?)
                .map_err(|error| paths::path_error(&payload, &error))?;
            if hasher.finalize().to_hex().as_str() != version.blake3 {
                return Err(invalid(format!(
                    "保留版本原件 BLAKE3 校验失败 {}",
                    payload.display()
                )));
            }
        }
        Ok(())
    }

    fn retire(&self, numbers: &[u32]) -> Result<Option<PathBuf>> {
        let retired = self.new_stage()?;
        self.move_retired(numbers, &retired)?;
        Ok(self.clean_stage(retired))
    }

    fn move_retired(&self, numbers: &[u32], retired: &Path) -> Result<()> {
        for &number in numbers {
            let name = version_name(number);
            paths::rename_new(&self.container.join(&name), &retired.join(&name))?;
            paths::sync_dir(retired)?;
            paths::sync_dir(&self.container)?;
        }
        Ok(())
    }

    fn renumber(
        &self,
        container: &ContainerMeta,
        versions: &mut [VersionMeta],
        mappings: &[Renumbered],
        removed: &[u32],
    ) -> Result<Option<PathBuf>> {
        let stage = DropGuard::new(self.new_stage()?, |path| drop(self.clean_stage(path)));
        let identity = stage.join(SYSTEM);
        paths::write_json(&identity, container)?;
        let mut pending = Vec::new();
        for (version, item) in versions.iter_mut().zip(mappings) {
            if item.old_version == item.new_version {
                continue;
            }
            version.number = item.new_version;
            let metadata = stage.join(item.new_version.to_string());
            paths::write_json(&metadata, version)?;
            pending.push((item, metadata));
        }

        let stage = DropGuard::dismiss(stage);
        self.move_retired(removed, &stage)?;
        let live_identity = self.container.join(SYSTEM);
        fs::rename(identity, &live_identity)
            .map_err(|error| paths::path_error(&live_identity, &error))?;
        // Each new number is lower than its old number. Earlier moves free any occupied targets.
        for (item, metadata) in pending {
            self.rename_version(item, &metadata)?;
        }
        Ok(self.clean_stage(stage))
    }

    fn rename_version(&self, item: &Renumbered, metadata: &Path) -> Result<()> {
        let from = self.container.join(version_name(item.old_version));
        let to = self.container.join(version_name(item.new_version));
        paths::rename_new(&from, &to)?;
        let live_metadata = to.join(SYSTEM);
        if let Err(error) = fs::rename(metadata, &live_metadata) {
            let error = paths::path_error(&live_metadata, &error);
            paths::rename_new(&to, &from)
                .map_err(|restore| invalid(format!("{error}，恢复原版本目录失败：{restore}")))?;
            return Err(error.into());
        }
        Ok(())
    }

    fn new_stage(&self) -> Result<PathBuf> {
        paths::mkdir(&self.staging)?;
        if !zxs_fs::same_volume(&self.container, &self.staging)? {
            return Err(invalid("暂存目录必须和容器位于同一数据盘"));
        }
        paths::sync_dir(
            self.staging
                .parent()
                .ok_or_else(|| invalid("缺少磁盘系统目录"))?,
        )?;
        let stage = self.staging.join(identifier(None)?);
        fs::create_dir(&stage)?;
        paths::sync_dir(&self.staging)?;
        Ok(stage)
    }

    fn clean_stage(&self, stage: PathBuf) -> Option<PathBuf> {
        if let Err(error) = fs::remove_dir_all(&stage).and_then(|()| paths::sync_dir(&self.staging))
        {
            eprintln!("暂存清理延后 {} · {error}", stage.display());
            return Some(stage);
        }
        None
    }
}

fn validate_version(path: &Path, number: u32) -> Result<VersionMeta> {
    let text = read_text(&path.join(SYSTEM))?;
    let version: VersionMeta = serde_json::from_str(&text)?;
    let name = paths::name(&version.name_at_commit)?;
    let metadata = paths::exact_child(path, name, name)?.metadata()?;
    if version.number != number
        || paths::kind(&metadata) != EntryKind::File
        || metadata.len() != version.size
        || !is_hex(&version.blake3, 64)
    {
        return Err(invalid(format!(
            "版本的元数据或原件无效 {}",
            path.display()
        )));
    }
    for entry in fs::read_dir(path)? {
        let actual = entry?.file_name();
        if actual != SYSTEM && actual != name {
            return Err(invalid(format!("版本目录含有其他内容 {}", path.display())));
        }
    }
    Ok(version)
}

fn same_disk_directory(disk: &Path, parent: &Path, name: &str) -> Result<PathBuf> {
    let child = paths::exact_child(parent, name, name)?;
    let path = child.path();
    if paths::kind(&child.metadata()?) != EntryKind::Directory {
        return Err(invalid(format!("应为普通目录 {}", path.display())));
    }
    if !zxs_fs::same_volume(disk, &path)? {
        return Err(invalid(format!("目录跨越了所选数据盘 {}", path.display())));
    }
    Ok(path)
}

fn read_text(path: &Path) -> Result<String> {
    paths::read_open_text(paths::open_plain(path)?, path)
}

fn version_name(number: u32) -> String {
    format!("v{number:06}")
}
