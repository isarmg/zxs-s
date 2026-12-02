use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{Remote, Result, SyncIssue, SyncReport, Workspace};
use crate::domain::{
    ConflictReason, Container, ContainerId, Error, FileName, Filter, Folder, FolderPath, Patch,
    RecycleId, invalid,
};

#[derive(Default, Serialize)]
pub struct TreeReport {
    pub created_folders: Vec<FolderPath>,
    pub files: Vec<TreeFile>,
    pub removed_folders: Vec<FolderPath>,
    pub remaining_files: usize,
    pub remaining_folders: usize,
    pub failure: Option<SyncIssue>,
}

#[derive(Serialize)]
pub struct TreeFile {
    pub path: FolderPath,
    pub container_id: ContainerId,
    #[serde(flatten)]
    pub receipt: FileReceipt,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileReceipt {
    NewContainerId(ContainerId),
    RecycleId(RecycleId),
}

struct Inventory {
    folders: BTreeSet<FolderPath>,
    files: BTreeMap<FolderPath, Container>,
}

fn occupied(path: &FolderPath) -> Error {
    Error::RemoteConflict {
        reason: ConflictReason::TargetOccupied,
        message: format!("目标路径 {path} 已存在"),
    }
}

fn rebase(path: &FolderPath, source: &FolderPath, target: &FolderPath) -> Result<FolderPath> {
    let suffix = path
        .as_str()
        .strip_prefix(source.as_str())
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        .ok_or_else(|| invalid("清单中的路径超出源目录"))?;
    FolderPath::parse(format!("{target}{suffix}"))
}

impl Remote {
    fn tree_inventory(&self, source: &FolderPath) -> Result<Inventory> {
        let mut folders = BTreeSet::from([source.clone()]);
        for child in self.folders(source, true)? {
            if !child.folder.within(source) || !folders.insert(child.folder) {
                return Err(invalid("服务器返回的子目录清单不一致"));
            }
        }
        if folders.iter().filter(|path| *path != source).any(|path| {
            path.parent()
                .is_none_or(|parent| !folders.contains(&parent))
        }) {
            return Err(invalid("服务器子目录清单缺少上级目录"));
        }
        let mut files = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut filter = Filter {
            folder: Some(source.clone()),
            recursive: true,
            ..Filter::default()
        };
        loop {
            let page = self.list(&filter)?;
            if page.next_cursor.is_some() && page.containers.is_empty() {
                return Err(invalid("服务器返回了空的中间页"));
            }
            for item in page.containers {
                let path = item.folder.child(&item.name)?;
                if !folders.contains(&item.folder)
                    || folders.contains(&path)
                    || !ids.insert(item.container_id.clone())
                    || files.insert(path, item).is_some()
                {
                    return Err(Error::LocalConflict(
                        "源目录清单已变化，请刷新后重试".into(),
                    ));
                }
            }
            filter.cursor = page.next_cursor;
            if filter.cursor.is_none() {
                return Ok(Inventory { folders, files });
            }
        }
    }

    // Plan missing parents without merging a new tree into an existing destination.
    fn target_folders(
        &self,
        source: &FolderPath,
        target: &FolderPath,
        inventory: &Inventory,
    ) -> Result<Vec<FolderPath>> {
        let mut missing: Vec<FolderPath> = Vec::new();
        for path in std::iter::successors(Some(target.clone()), FolderPath::parent) {
            match self.folders(&path, false) {
                Ok(_) => {
                    let Some(first) = missing.last() else {
                        return Err(occupied(target));
                    };
                    let (_, name) = first
                        .as_str()
                        .rsplit_once('/')
                        .ok_or_else(|| invalid("无效的目标路径"))?;
                    if self.find_name(&path, &FileName::parse(name)?)?.is_some() {
                        return Err(occupied(first));
                    }
                    break;
                }
                Err(Error::Remote { status: 404, .. }) if path.is_subfolder() => missing.push(path),
                Err(error) => return Err(error),
            }
        }
        // The destination root itself is created alongside its descendants.
        let mut folders: Vec<_> = missing.into_iter().skip(1).rev().collect();
        for path in &inventory.folders {
            folders.push(rebase(path, source, target)?);
        }
        for path in inventory.files.keys() {
            rebase(path, source, target)?;
        }
        Ok(folders)
    }

    /// Recycles the inventoried files sequentially, or deletes a single empty directory.
    /// # Errors
    /// Returns an error if the target is invalid or its inventory cannot be read.
    pub fn delete_folder(
        &self,
        source: &FolderPath,
        recursive: bool,
    ) -> Result<(Folder, SyncReport)> {
        source.require_child()?;
        if recursive {
            self.change_tree(source, None, None)
        } else {
            Ok((self.delete_empty(source)?, SyncReport::default()))
        }
    }

    fn move_listed(
        &self,
        path: &FolderPath,
        item: &Container,
        folder: FolderPath,
        workspace: Option<&Workspace>,
        report: &mut SyncReport,
    ) -> Result<FileReceipt> {
        let change = Patch {
            folder: Some(folder),
            name: Some(item.name.clone()),
            expected_path: Some(path.clone()),
            tags: None,
        };
        let id = &item.container_id;
        let moved = self.patch_existing(id, &change)?;
        if moved.container_id == *id {
            return Err(invalid("服务器未返回跨盘移动后的新容器 ID"));
        }
        if let Some(workspace) = workspace {
            match workspace.db.track_for_container(id) {
                Ok(Some(track)) => {
                    workspace.follow_track(self, &moved, track, report);
                }
                Ok(None) => {}
                Err(error) => report.issue(path.as_str().into(), &error),
            }
        }
        Ok(FileReceipt::NewContainerId(moved.container_id))
    }

    fn recycle_listed(&self, path: &FolderPath, item: &Container) -> Result<FileReceipt> {
        let entry = self.recycle_file(&item.container_id, Some(item.latest_version), Some(path))?;
        let archived = entry.container;
        if archived.container_id != item.container_id
            || archived.latest_version != item.latest_version
            || archived.name != item.name
            || archived.latest_blake3 != item.latest_blake3
        {
            return Err(invalid("服务器返回的回收项与所选文件不一致"));
        }
        Ok(FileReceipt::RecycleId(entry.recycle.recycle_id))
    }

    pub(super) fn change_tree(
        &self,
        source: &FolderPath,
        target: Option<&FolderPath>,
        workspace: Option<&Workspace>,
    ) -> Result<(Folder, SyncReport)> {
        let inventory = self.tree_inventory(source)?;
        let create_folders = target
            .map(|target| self.target_folders(source, target, &inventory))
            .transpose()?
            .unwrap_or_default();
        let mut report = SyncReport::default();
        let mut tree = TreeReport {
            remaining_files: inventory.files.len(),
            remaining_folders: inventory.folders.len(),
            ..TreeReport::default()
        };
        let mut active = source.clone();
        let result: Result<()> = (|| {
            for path in create_folders {
                active = path;
                let (folder, created) = self.create_one_folder(&Folder {
                    folder: active.clone(),
                })?;
                if created {
                    tree.created_folders.push(folder.folder);
                } else if target.is_some_and(|root| active.within(root)) {
                    return Err(occupied(&active));
                }
            }
            for (path, item) in inventory.files {
                active.clone_from(&path);
                let receipt = match target {
                    Some(target) => {
                        let folder = rebase(&item.folder, source, target)?;
                        self.move_listed(&path, &item, folder, workspace, &mut report)?
                    }
                    None => self.recycle_listed(&path, &item)?,
                };
                tree.files.push(TreeFile {
                    path,
                    container_id: item.container_id,
                    receipt,
                });
                tree.remaining_files -= 1;
            }
            for path in inventory.folders.into_iter().rev() {
                active.clone_from(&path);
                self.delete_empty(&path)?;
                tree.removed_folders.push(path);
                tree.remaining_folders -= 1;
            }
            Ok(())
        })();
        if let Err(error) = result {
            report.password_rejected |= error.status() == 401;
            tree.failure = Some(SyncIssue {
                path: active.as_str().into(),
                reason: error.to_string(),
            });
        }
        report.tree = Some(tree);
        let folder = target.unwrap_or(source).clone();
        Ok((Folder { folder }, report))
    }
}
