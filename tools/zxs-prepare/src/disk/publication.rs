use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Result, identifier, invalid,
    inventory::Inventory,
    metadata::is_hex,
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
        let record = serde_json::to_vec(&pending)?;
        self.publish_record("pending.tmp", &self.pending(), &record)?;
        self.finish(pending, false)
    }

    pub(super) fn finish(&self, pending: Pending, resuming: bool) -> Result<Report> {
        pending.validate()?;
        let stage = self.stage();
        let marker = self.marker();
        let identity = format!(
            "kind = {:?}\ndisk_id = {:?}\n",
            pending.kind.label(),
            pending.disk_id
        );
        if !paths::exists(&marker)? {
            paths::sync_dir(&self.work)?;
            self.switch_tree(&pending, &stage, resuming)?;
            self.publish_record("disk.tmp", &marker, identity.as_bytes())?;
        } else if paths::read_open_text(paths::open_plain(&marker)?, &marker)? != identity {
            return Err(invalid("盘身份与准备记录不一致"));
        }
        paths::sync_dir(&self.system)?;
        if paths::exists(&stage)? {
            fs::remove_dir(&stage)?;
        }
        fs::remove_file(self.pending())?;
        paths::sync_dir(&self.work).map_err(|error| {
            invalid(format!(
                "磁盘已准备，清理准备记录后的同步失败。请使用 scan 核对磁盘状态 · {} · {error}",
                self.work.display()
            ))
        })?;
        Ok(Report {
            root: self.root.clone(),
            kind: pending.kind,
            disk_id: pending.disk_id,
            containers: pending.containers,
            originals: (!pending.originals.is_empty()).then(|| self.backup()),
        })
    }

    fn publish_record(&self, scratch_name: &str, target: &Path, contents: &[u8]) -> Result<()> {
        let scratch = self.work.join(scratch_name);
        if paths::exists(&scratch)? {
            fs::remove_file(&scratch)?;
        }
        paths::write_bytes(&scratch, contents)?;
        paths::rename_new(&scratch, target)
    }

    fn switch_tree(&self, pending: &Pending, stage: &Path, resuming: bool) -> Result<()> {
        let backup = self.backup();
        let saved = recorded_entries(&backup, &pending.originals, false)?;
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
        // Normal preparation just hashed the results. After an interruption, verify the
        // entire split tree before moving any more originals or publishing the identity.
        if resuming {
            pending.verify(&staged, stage, &self.root)?;
        }
        if !pending.originals.is_empty() {
            paths::mkdir(&backup)?;
            for name in unsaved {
                paths::rename_new(&self.root.join(name), &backup.join(name))?;
            }
            // The backup must be durable before an original name is reused.
            paths::sync_dir(&backup)?;
            paths::sync_dir(&self.system)?;
            paths::sync_dir(&self.root)?;
        }
        for name in staged {
            paths::rename_new(&stage.join(&name), &self.root.join(name))?;
        }
        if !pending.published.is_empty() {
            paths::sync_dir(&self.root)?;
        }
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
    pub(super) kind: DiskKind,
    pub(super) disk_id: String,
    pub(super) originals: Vec<String>,
    pub(super) published: Vec<String>,
    pub(super) containers: usize,
    // A missing inventory is usable only to clean up an already published, matching disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) inventory: Option<String>,
}

impl Pending {
    pub(super) fn empty(kind: DiskKind) -> Result<Self> {
        Ok(Self {
            kind,
            disk_id: identifier(None)?,
            originals: Vec::new(),
            published: Vec::new(),
            containers: 0,
            inventory: Some(Inventory::default().digest()),
        })
    }

    #[cfg(feature = "full")]
    pub(super) fn prepared(tree: crate::build::Tree) -> Result<Self> {
        Ok(Self {
            kind: DiskKind::Data,
            disk_id: identifier(None)?,
            originals: tree.originals,
            published: tree.published,
            containers: tree.inventory.containers,
            inventory: Some(tree.inventory.digest()),
        })
    }

    fn verify(&self, staged: &BTreeSet<String>, stage: &Path, root: &Path) -> Result<()> {
        let expected = self.inventory.as_deref().ok_or_else(|| invalid(
            "旧准备记录没有完整清单，无法安全继续。请先核对原件、备份和暂存结果，确认完整后用原版本完成准备，或从备份恢复原件后重新准备"
        ))?;
        let mut actual = Inventory::default();
        let mut names: Vec<_> = self.published.iter().collect();
        names.sort_unstable();
        for name in names {
            let parent = if staged.contains(name) { stage } else { root };
            actual.inspect(&parent.join(name), name)?;
        }
        if actual.containers != self.containers || actual.digest() != expected {
            return Err(invalid(format!(
                "准备结果与完整清单不符（预期 {} 个容器，实际 {} 个）。请核对暂存和已就位的结果",
                self.containers, actual.containers
            )));
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if !is_hex(&self.disk_id, 32) {
            return Err(invalid("准备记录中的盘身份无效"));
        }
        if self.originals.len() != self.published.len()
            || self.originals.is_empty() && self.containers != 0
            || matches!(self.kind, DiskKind::Recycle) && !self.originals.is_empty()
        {
            return Err(invalid("准备记录与磁盘用途或项目数量不符"));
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
    if paths::kind(&fs::symlink_metadata(directory)?) != EntryKind::Directory {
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
