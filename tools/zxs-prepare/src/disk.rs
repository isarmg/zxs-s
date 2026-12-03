mod publication;
#[cfg(all(test, feature = "full"))]
mod tests;

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use serde::Serialize;

#[cfg(feature = "full")]
use crate::build;
use crate::{
    Result, invalid,
    paths::{self, EntryKind, SYSTEM},
};

#[cfg(feature = "full")]
use publication::Pending;

const BACKUP: &str = "originals";
const WORK: &str = "prepare";
const PENDING: &str = "pending.json";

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
    containers: usize,
    originals: PathBuf,
}

pub fn scan(path: &Path, within: &str) -> Result<Scan> {
    let disk = Disk::read(path)?;
    let status = disk.state()?;
    let entries = match status {
        Status::Empty | Status::Data => browse(&disk.root, within)?,
        Status::Pending | Status::Prepared => Vec::new(),
    };
    Ok(Scan {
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

#[cfg(feature = "full")]
pub fn prepare(path: &Path, bundle: &[String]) -> Result<Report> {
    let disk = Disk::read(path)?;
    disk.require_input()?;
    let _lock = disk.lock()?;
    disk.require_input()?;
    paths::mkdir(&disk.work)?;
    clean_stage(&disk.stage())?;
    let stage = disk.stage();
    fs::create_dir(&stage)?;
    let tree = match build::stage(&disk.root, &stage, bundle).and_then(|tree| {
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
    disk.commit(&Pending {
        originals: tree.originals,
        published: tree.published,
        containers: tree.containers,
    })
}

pub fn resume(path: &Path) -> Result<Report> {
    let disk = Disk::read(path)?;
    if !paths::exists(&disk.pending())? {
        return Err(invalid("此盘没有待完成的准备"));
    }
    let _lock = disk.lock()?;
    if paths::exists(&disk.system.join("config.toml"))? {
        return Err(invalid("此目录已初始化为服务端文件库"));
    }
    let pending = serde_json::from_reader(File::open(disk.pending())?)?;
    disk.finish(&pending)
}

struct Disk {
    root: PathBuf,
    system: PathBuf,
    work: PathBuf,
}

fn configured_or_converted(system: &Path) -> Result<bool> {
    Ok(paths::exists(&system.join("config.toml"))?
        || paths::exists(&system.join("config.tmp"))?
        || paths::exists(&system.join(BACKUP))?)
}

impl Disk {
    fn read(path: &Path) -> Result<Self> {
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
            if configured_or_converted(&system)? || paths::exists(&system.join(WORK))? {
                return Err(invalid(format!(
                    "所选目录位于已有文件库内 {}",
                    parent.display()
                )));
            }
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
                if paths::inspect(directory)?.0 != EntryKind::Directory {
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

    #[cfg(feature = "full")]
    fn empty_prepare_error(&self) -> crate::Error {
        invalid(format!(
            "所选目录为空 {} · 请确认磁盘已挂载；空库请用服务端 zxs init 初始化",
            self.root.display()
        ))
    }

    fn pending(&self) -> PathBuf {
        self.work.join(PENDING)
    }

    fn stage(&self) -> PathBuf {
        self.work.join("tree")
    }

    fn check_system(&self) -> Result<()> {
        if paths::exists(&self.system)?
            && paths::entries(&self.system, false)?
                .iter()
                .any(|entry| entry.name != WORK && entry.name != ".lock")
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
        let path = self.system.join(".lock");
        if paths::exists(&path)? && paths::inspect(&path)?.0 != EntryKind::File {
            return Err(invalid(format!("无效的文件库锁 {}", path.display())));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(invalid("另一个进程正在使用此文件库")),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn state(&self) -> Result<Status> {
        if paths::exists(&self.pending())? {
            return Ok(Status::Pending);
        }
        if configured_or_converted(&self.system)? {
            return Ok(Status::Prepared);
        }
        self.check_system()?;
        Ok(if self.has_data()? {
            Status::Data
        } else {
            Status::Empty
        })
    }

    #[cfg(feature = "full")]
    fn require_input(&self) -> Result<()> {
        match self.state()? {
            Status::Data => Ok(()),
            Status::Pending => Err(invalid("此盘已有准备记录，请使用 resume")),
            Status::Prepared => Err(invalid("此文件库已准备")),
            Status::Empty => Err(self.empty_prepare_error()),
        }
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

#[cfg(feature = "full")]
#[cfg_attr(
    windows,
    allow(
        clippy::permissions_set_readonly_false,
        reason = "clears the read-only attribute on a staged Windows file"
    )
)]
fn clean_stage(stage: &Path) -> Result<()> {
    if !paths::exists(stage)? {
        return Ok(());
    }
    if paths::inspect(stage)?.0 != EntryKind::Directory {
        return Err(invalid(format!("无效的准备暂存 {}", stage.display())));
    }
    for entry in paths::entries(stage, false)? {
        match entry.kind {
            EntryKind::Directory => clean_stage(&entry.path)?,
            EntryKind::File => {
                #[cfg(windows)]
                {
                    let mut permissions = fs::metadata(&entry.path)?.permissions();
                    permissions.set_readonly(false);
                    fs::set_permissions(&entry.path, permissions)?;
                }
                fs::remove_file(entry.path)?;
            }
            EntryKind::Unsupported => {
                return Err(invalid(format!("无效的暂存项目 {}", entry.path.display())));
            }
        }
    }
    fs::remove_dir(stage)?;
    Ok(())
}
