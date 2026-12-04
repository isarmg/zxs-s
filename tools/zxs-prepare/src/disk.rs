mod publication;
#[cfg(all(test, feature = "full"))]
mod tests;

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[cfg(feature = "full")]
use crate::build;
use crate::{
    Result, identifier, invalid,
    paths::{self, EntryKind, SYSTEM},
};

use publication::Pending;

const MARKER: &str = "disk.toml";
const WORK: &str = "prepare";
const PENDING: &str = "pending.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum DiskKind {
    Data,
    Recycle,
}

impl DiskKind {
    fn label(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Recycle => "recycle",
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Empty,
    Data,
    Pending,
    Prepared,
}

#[derive(Serialize)]
pub struct Scan {
    root: PathBuf,
    mount_name: Option<String>,
    status: Status,
    entries: Vec<Listed>,
}

#[derive(Serialize)]
struct Listed {
    path: String,
    name: String,
    kind: EntryKind,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle_error: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    root: PathBuf,
    kind: DiskKind,
    disk_id: String,
    containers: usize,
    originals: Option<PathBuf>,
}

pub fn scan(path: &Path, within: &str) -> Result<Scan> {
    let disk = Disk::read(path)?;
    let status = disk.state()?;
    let entries = match status {
        Status::Empty | Status::Data => browse(&disk.root, within)?,
        Status::Pending | Status::Prepared => Vec::new(),
    };
    Ok(Scan {
        mount_name: default_mount_name(&disk.root)
            .filter(|name| zxs_fs::names::validate_component(name).is_ok())
            .map(str::to_owned),
        root: disk.root,
        status,
        entries,
    })
}

fn browse(root: &Path, within: &str) -> Result<Vec<Listed>> {
    let within = if within == "." { "" } else { within };
    let within = paths::relative_path(within);
    let within = paths::without_trailing_separator(&within);
    let directory = paths::within(root, within)?;
    let entries = paths::entries(&directory, within.is_empty())?;
    entries
        .iter()
        .map(|entry| {
            let name = entry.utf8_name()?;
            Ok(Listed {
                path: paths::child(within, name),
                name: name.to_owned(),
                kind: entry.kind,
                bytes: entry.bytes,
                bundle_error: entry
                    .kind
                    .bundle_name(name)
                    .err()
                    .map(|error| error.to_string()),
            })
        })
        .collect()
}

pub fn init(path: &Path, kind: DiskKind) -> Result<Report> {
    let disk = Disk::read(path)?;
    let _lock = disk.begin(Status::Empty)?;
    disk.commit(Pending {
        kind,
        disk_id: identifier(None)?,
        originals: Vec::new(),
        published: Vec::new(),
        containers: 0,
    })
}

#[cfg(feature = "full")]
pub fn prepare(path: &Path, mount_name: Option<&str>, bundle: &[String]) -> Result<Report> {
    let disk = Disk::read(path)?;
    let mount = mount_name
        .or_else(|| default_mount_name(&disk.root))
        .ok_or_else(|| invalid("请指定服务端的一级挂载目录名"))
        .and_then(paths::name)
        .or_else(|error| {
            disk.require(Status::Data)?;
            Err(error)
        })?;
    let _lock = disk.begin(Status::Data)?;
    let stage = disk.stage();
    fs::create_dir(&stage)?;
    let tree = match build::stage(&disk.root, &stage, mount, bundle).and_then(|tree| {
        if tree.originals.is_empty() {
            return Err(disk.empty_prepare_error());
        }
        check_root(&disk.root, tree.originals.iter(), std::iter::empty())?;
        Ok(tree)
    }) {
        Ok(tree) => tree,
        Err(error) => {
            if let Err(cleanup) = clean_stage(&stage) {
                eprintln!("准备暂存未能清理 {} · {cleanup}", stage.display());
            }
            return Err(error);
        }
    };
    disk.commit(Pending {
        kind: DiskKind::Data,
        disk_id: identifier(None)?,
        originals: tree.originals,
        published: tree.published,
        containers: tree.containers,
    })
}

fn default_mount_name(root: &Path) -> Option<&str> {
    root.file_name()?.to_str()
}

pub fn resume(path: &Path) -> Result<Report> {
    let disk = Disk::read(path)?;
    if !paths::exists(&disk.pending())? {
        return Err(invalid("此盘没有待完成的准备"));
    }
    let _lock = disk.lock()?;
    let pending = serde_json::from_reader(File::open(disk.pending())?)?;
    disk.finish(pending)
}

pub(super) struct Disk {
    pub(super) root: PathBuf,
    pub(super) system: PathBuf,
    work: PathBuf,
}

impl Disk {
    pub(super) fn read(path: &Path) -> Result<Self> {
        let root = paths::root(path)?;
        for parent in root.ancestors().skip(1) {
            let system = parent.join(SYSTEM);
            let metadata = match fs::symlink_metadata(&system) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if paths::kind(&metadata) != EntryKind::Directory {
                continue;
            }
            let state = if paths::exists(&system.join(MARKER))? {
                "已准备"
            } else if system.join(WORK).join(PENDING).is_file() {
                "待完成准备的"
            } else {
                continue;
            };
            return Err(invalid(format!(
                "所选目录位于{state}磁盘内 {}",
                parent.display()
            )));
        }
        let system = root.join(SYSTEM);
        let work = system.join(WORK);
        for directory in [&system, &work] {
            if paths::exists(directory)? {
                let name = directory
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| invalid("系统目录名称无效"))?;
                let parent = directory
                    .parent()
                    .ok_or_else(|| invalid("系统目录缺少父目录"))?;
                paths::exact_child(parent, name, name)?;
                if paths::kind(&fs::symlink_metadata(directory)?) != EntryKind::Directory {
                    return Err(invalid(format!("这里应是普通目录 {}", directory.display())));
                }
            }
        }
        Ok(Self { root, system, work })
    }

    fn has_data(&self) -> std::io::Result<bool> {
        let read_error = |error| paths::path_error(&self.root, &error);
        for entry in fs::read_dir(&self.root).map_err(read_error)? {
            if entry.map_err(read_error)?.file_name() != SYSTEM {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn empty_prepare_error(&self) -> crate::Error {
        invalid(format!(
            "所选目录为空 {} · 请确认磁盘已挂载；准备空盘请使用 init",
            self.root.display()
        ))
    }

    pub(super) fn pending(&self) -> PathBuf {
        self.work.join(PENDING)
    }

    pub(super) fn marker(&self) -> PathBuf {
        self.system.join(MARKER)
    }

    fn stage(&self) -> PathBuf {
        self.work.join("tree")
    }

    fn check_system(&self) -> Result<()> {
        if paths::exists(&self.system)?
            && paths::entries(&self.system, false)?
                .iter()
                .any(|entry| entry.name != WORK)
        {
            return Err(invalid(format!(
                "已有其他 .zxs 数据 {}",
                self.system.display()
            )));
        }
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        paths::mkdir(&self.system)?;
        paths::mkdir(&self.work)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.work.join(".lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(invalid("另一个进程正在准备此盘")),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn state(&self) -> Result<Status> {
        if paths::exists(&self.pending())? {
            return Ok(Status::Pending);
        }
        if paths::exists(&self.marker())? {
            return Ok(Status::Prepared);
        }
        self.check_system()?;
        Ok(if self.has_data()? {
            Status::Data
        } else {
            Status::Empty
        })
    }

    fn require(&self, expected: Status) -> Result<()> {
        match self.state()? {
            state if state == expected => Ok(()),
            Status::Pending => Err(invalid("此盘已有准备记录，请使用 resume")),
            Status::Prepared => Err(invalid("此盘已准备")),
            Status::Empty => Err(self.empty_prepare_error()),
            Status::Data => Err(invalid("初始化空盘要求所选目录为空")),
        }
    }

    fn begin(&self, expected: Status) -> Result<File> {
        self.require(expected)?;
        let lock = self.lock()?;
        self.require(expected)?;
        clean_stage(&self.stage())?;
        Ok(lock)
    }
}

fn check_root<'a>(
    root: &Path,
    originals: impl Iterator<Item = &'a String>,
    published: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let mut expected: BTreeMap<_, _> = originals
        .map(|name| (name.as_str(), false))
        .chain(published.map(|name| (name.as_str(), true)))
        .collect();
    for entry in paths::entries(root, true)? {
        let name = entry.utf8_name()?;
        match expected.remove(name) {
            Some(true) if entry.kind == EntryKind::Directory => {}
            Some(false) if entry.kind != EntryKind::Unsupported => {}
            _ => {
                return Err(invalid(format!(
                    "准备期间根目录出现计划外项目 {}",
                    entry.path.display()
                )));
            }
        }
    }
    if let Some((name, _)) = expected.first_key_value() {
        return Err(invalid(format!(
            "准备期间根目录项目缺失或拼写已改变 {name}"
        )));
    }
    Ok(())
}

fn clean_stage(stage: &Path) -> Result<()> {
    if paths::exists(stage)? {
        if paths::kind(&fs::symlink_metadata(stage)?) != EntryKind::Directory {
            return Err(invalid(format!("无效的准备暂存 {}", stage.display())));
        }
        #[cfg(windows)]
        remove_readonly(stage)?;
        fs::remove_dir_all(stage)?;
    }
    Ok(())
}

#[cfg(windows)]
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "clears only the Windows read-only attribute on staged files"
)]
fn remove_readonly(path: &Path) -> Result<()> {
    for entry in paths::entries(path, false)? {
        if entry.kind == EntryKind::Directory {
            remove_readonly(&entry.path)?;
        } else if entry.kind == EntryKind::File {
            let mut permissions = fs::metadata(&entry.path)?.permissions();
            if permissions.readonly() {
                permissions.set_readonly(false);
                fs::set_permissions(entry.path, permissions)?;
            }
        }
    }
    Ok(())
}
