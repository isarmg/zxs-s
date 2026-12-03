use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Result, invalid,
    paths::{self, EntryKind},
};

use super::{BACKUP, Disk, Report};

impl Disk {
    fn backup(&self) -> PathBuf {
        self.system.join(BACKUP)
    }

    #[cfg(feature = "full")]
    pub(super) fn commit(&self, pending: &Pending) -> Result<Report> {
        paths::sync_dir(&self.root)?;
        paths::sync_dir(&self.system)?;
        let scratch = self.work.join("pending.tmp");
        if paths::exists(&scratch)? {
            fs::remove_file(&scratch)?;
        }
        paths::write_json(&scratch, pending)?;
        paths::rename_new(&scratch, &self.pending())?;
        self.finish(pending)
    }

    pub(super) fn finish(&self, pending: &Pending) -> Result<Report> {
        pending.validate()?;
        let backup = self.backup();
        let stage = self.stage();
        // The journal remains authoritative until the originals and published tree are durable.
        paths::sync_dir(&self.work)?;
        self.switch_tree(pending, &backup, &stage)?;
        fs::remove_file(self.pending())?;
        paths::sync_dir(&self.work)?;
        Ok(Report {
            root: self.root.clone(),
            containers: pending.containers,
            originals: backup,
        })
    }

    fn switch_tree(&self, pending: &Pending, backup: &Path, stage: &Path) -> Result<()> {
        let saved = recorded_entries(backup, &pending.originals, false)?;
        let staged = recorded_entries(stage, &pending.published, true)?;
        let unsaved = pending
            .originals
            .iter()
            .filter(|name| !saved.contains(*name));
        let installed = pending
            .published
            .iter()
            .filter(|name| !staged.contains(*name));
        if unsaved.clone().next().is_some() && installed.clone().next().is_some() {
            return Err(invalid("原件尚未全部备份，准备暂存缺少结果"));
        }
        super::check_root(&self.root, unsaved.clone(), installed)?;
        paths::mkdir(backup)?;
        for name in unsaved {
            paths::rename_new(&self.root.join(name), &backup.join(name))?;
        }
        // The backup must be durable before an original name is reused.
        paths::sync_dir(backup)?;
        paths::sync_dir(&self.system)?;
        paths::sync_dir(&self.root)?;
        for name in staged {
            paths::rename_new(&stage.join(&name), &self.root.join(name))?;
        }
        paths::sync_dir(&self.root)?;
        if paths::exists(stage)? {
            paths::sync_dir(stage)?;
            fs::remove_dir(stage)?;
            paths::sync_dir(&self.work)?;
        }
        super::check_root(&self.root, std::iter::empty(), pending.published.iter())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub(super) originals: Vec<String>,
    pub(super) published: Vec<String>,
    pub(super) containers: usize,
}

impl Pending {
    fn validate(&self) -> Result<()> {
        if self.originals.is_empty() || self.originals.len() != self.published.len() {
            return Err(invalid("准备记录中的原件与输出项目数量不符"));
        }
        for (original, published) in self.originals.iter().zip(&self.published) {
            if published != original && published.strip_suffix(".zip") != Some(original.as_str()) {
                return Err(invalid(format!("准备记录的输出名称与原件不符 {published}")));
            }
        }
        for names in [&self.originals, &self.published] {
            let mut seen = BTreeSet::new();
            for name in names {
                paths::name(name)?;
                if !seen.insert(name) {
                    return Err(invalid(format!("准备记录含重复名称 {name}")));
                }
            }
        }
        Ok(())
    }
}

fn recorded_entries(
    directory: &Path,
    planned: &[String],
    outputs: bool,
) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    if !paths::exists(directory)? {
        return Ok(names);
    }
    if paths::inspect(directory)?.0 != EntryKind::Directory {
        return Err(invalid(format!(
            "准备路径应为普通目录 {}",
            directory.display()
        )));
    }
    let allowed: BTreeSet<_> = planned.iter().map(String::as_str).collect();
    for entry in paths::entries(directory, false)? {
        let name = entry.utf8_name()?;
        if !allowed.contains(name)
            || entry.kind == EntryKind::Unsupported
            || outputs && entry.kind != EntryKind::Directory
        {
            return Err(invalid(format!(
                "磁盘项目与准备记录不符 {}",
                entry.path.display()
            )));
        }
        names.insert(name.to_owned());
    }
    Ok(names)
}
