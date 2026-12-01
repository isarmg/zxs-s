use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Result, invalid,
    paths::{self, EntryKind},
};

use super::{Disk, DiskKind, Report};

const BACKUP: &str = "originals";

impl Disk {
    fn backup(&self) -> PathBuf {
        self.system.join(BACKUP)
    }

    pub(super) fn commit(&self, pending: Pending) -> Result<Report> {
        paths::sync_dir(&self.root)?;
        paths::sync_dir(&self.system)?;
        let scratch = self.work.join("pending.tmp");
        if paths::exists(&scratch)? {
            fs::remove_file(&scratch)?;
        }
        paths::write_json(&scratch, &pending)?;
        paths::rename_new(&scratch, &self.pending())?;
        self.finish(pending)
    }

    pub(super) fn finish(&self, pending: Pending) -> Result<Report> {
        pending.validate()?;
        let backup = self.backup();
        let stage = self.stage();
        let marker = self.marker();
        let identity = format!(
            "kind = {:?}\ndisk_id = {:?}\n",
            pending.kind.label(),
            pending.disk_id
        );
        if !paths::exists(&marker)? {
            paths::sync_dir(&self.work)?;
            self.switch_tree(&pending, &backup, &stage)?;
            let scratch = self.work.join("disk.tmp");
            if paths::exists(&scratch)? {
                fs::remove_file(&scratch)?;
            }
            paths::write_bytes(&scratch, identity.as_bytes())?;
            paths::rename_new(&scratch, &marker)?;
        } else if fs::read_to_string(&marker)? != identity {
            return Err(invalid("盘身份与准备记录不一致"));
        }
        paths::sync_dir(&self.system)?;
        if paths::exists(&stage)? {
            fs::remove_dir(&stage)?;
        }
        fs::remove_file(self.pending())?;
        paths::sync_dir(&self.work)?;
        Ok(Report {
            root: self.root.clone(),
            kind: pending.kind,
            disk_id: pending.disk_id,
            containers: pending.containers,
            originals: (!pending.originals.is_empty()).then_some(backup),
        })
    }

    fn switch_tree(&self, pending: &Pending, backup: &Path, stage: &Path) -> Result<()> {
        if !pending.originals.is_empty() {
            paths::mkdir(backup)?;
            let saved_names = paths::spellings(backup)?;
            let source_names = paths::spellings(&self.root)?;
            for name in &pending.originals {
                let saved = backup.join(name);
                if !saved_names.contains(OsStr::new(name)) {
                    if !source_names.contains(OsStr::new(name)) {
                        return Err(invalid(format!("原件缺失或名称拼写已改变 {name}")));
                    }
                    paths::rename_new(&self.root.join(name), &saved)?;
                }
            }
            // Make the backups durable before reusing their original names.
            paths::sync_dir(backup)?;
            paths::sync_dir(&self.system)?;
            paths::sync_dir(&self.root)?;
        }
        let stage_names = if pending.published.is_empty() {
            BTreeSet::new()
        } else {
            paths::spellings(stage)?
        };
        for name in &pending.published {
            let source = stage.join(name);
            let target = self.root.join(name);
            if stage_names.contains(OsStr::new(name)) {
                paths::rename_new(&source, &target)?;
            } else if paths::kind(&fs::symlink_metadata(&target)?) != EntryKind::Directory {
                return Err(invalid(format!("目标容器缺失 {}", target.display())));
            }
        }
        if !pending.published.is_empty() {
            paths::sync_dir(&self.root)?;
            paths::sync_dir(stage)?;
        }
        let mut remaining = pending
            .published
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let changed = || invalid("切换时发现磁盘根目录有变动，请保留原件与暂存");
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| invalid(format!("目录含非 UTF-8 名称 {}", self.root.display())))?;
            if name == paths::SYSTEM {
                continue;
            }
            #[cfg(not(windows))]
            let directory = entry.file_type()?.is_dir();
            #[cfg(windows)]
            let directory = paths::kind(&entry.metadata()?) == EntryKind::Directory;
            if !directory || !remaining.remove(name.as_str()) {
                return Err(changed());
            }
        }
        if !remaining.is_empty() {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub(super) kind: DiskKind,
    pub(super) disk_id: String,
    pub(super) originals: Vec<String>,
    pub(super) published: Vec<String>,
    pub(super) containers: usize,
}

impl Pending {
    fn validate(&self) -> Result<()> {
        if self.disk_id.len() != 32
            || !self
                .disk_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid("准备记录中的盘身份无效"));
        }
        for name in self.originals.iter().chain(&self.published) {
            paths::name(name)?;
        }
        Ok(())
    }
}
