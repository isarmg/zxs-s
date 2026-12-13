use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{Remote, Result, SyncIssue, SyncReport, Workspace};
use crate::domain::{
    ConflictReason, Container, ContainerId, Error, FileName, Folder, FolderPath, PathMove,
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
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub unattempted_moves: BTreeMap<FolderPath, FolderPath>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub rejected_moves: BTreeMap<FolderPath, FolderPath>,
    // Original identities for guarded, individual follow-up. Never include lost receipts.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub remaining_move_ids: BTreeMap<FolderPath, ContainerId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncertain_move: Option<PathMove>,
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

#[derive(Default)]
struct TreeConflicts {
    keep: BTreeSet<FolderPath>,
    issues: Vec<SyncIssue>,
}

impl TreeConflicts {
    // Only a definitive refusal of this item permits independent items to continue.
    fn confirmed<T>(
        &mut self,
        result: Result<T>,
        path: &FolderPath,
        directory: &FolderPath,
        skip_on: &[ConflictReason],
    ) -> Result<Option<T>> {
        let Err(error) = result else {
            return result.map(Some);
        };
        let reason = error.conflict_reason();
        if !reason.is_some_and(|reason| skip_on.contains(&reason)) {
            return Err(error);
        }
        let parents = std::iter::successors(Some(directory.clone()), FolderPath::parent);
        self.keep.extend(parents);
        self.issues.push(SyncIssue {
            path: path.as_str().into(),
            reason: error.to_string(),
        });
        Ok(None)
    }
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
        for page in self.subtree_pages(source) {
            for item in page? {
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
        }
        Ok(Inventory { folders, files })
    }

    // Return the unoccupied target and its missing parents, deepest first.
    pub(in crate::service) fn missing_target(
        &self,
        target: &FolderPath,
    ) -> Result<Vec<FolderPath>> {
        let mut missing = vec![target.clone()];
        while let Some(child) = missing.last() {
            let parent = child.parent().ok_or_else(|| invalid("无效的目标路径"))?;
            match self.folders(&parent, false) {
                Ok(folders) => {
                    let name = FileName::parse(child.basename())?;
                    if folders.iter().any(|item| item.folder == *child)
                        || self.find_name(&parent, &name)?.is_some()
                    {
                        return Err(occupied(child));
                    }
                    break;
                }
                Err(Error::Remote { status: 404, .. }) if parent.is_subfolder() => {
                    missing.push(parent);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(missing)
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
        change: PathMove,
        item: &Container,
        workspace: Option<&Workspace>,
        report: &mut SyncReport,
        tree: &mut TreeReport,
    ) -> Result<FileReceipt> {
        let id = &item.container_id;
        let moved = match self.move_file_existing(id, &change) {
            Ok(container) => container,
            Err(
                error @ (Error::RemoteConflict { .. }
                | Error::PasswordRejected(_)
                | Error::Remote { .. }),
            ) if [400, 401, 403, 404, 409, 413, 422].contains(&error.status()) => {
                tree.remaining_move_ids
                    .insert(change.from.clone(), id.clone());
                tree.rejected_moves.insert(change.from, change.to);
                return Err(error);
            }
            Err(error) => {
                let parent = change
                    .to
                    .parent()
                    .ok_or_else(|| invalid("缺少目标上级目录"))?;
                let source = self.observed_id(&item.folder, &item.name);
                let target = self.observed_id(&parent, &item.name);
                let message = format!(
                    "{error}。移动回执未确认（原 ID {id}）。只读复核：{}：{source}，{}：{target}。请核对后再操作。",
                    change.from, change.to
                );
                tree.uncertain_move = Some(change);
                return Err(invalid(message));
            }
        };
        if let Some(workspace) = workspace {
            match workspace.db.track_for_container(id) {
                Ok(Some(track)) => {
                    workspace.follow_track(self, &moved, track, report);
                }
                Ok(None) => {}
                Err(error) => report.issue(change.from.to_string(), &error),
            }
        }
        Ok(FileReceipt::NewContainerId(moved.container_id))
    }

    fn observed_id(&self, folder: &FolderPath, name: &FileName) -> String {
        match self.find_name(folder, name) {
            Ok(Some(entry)) => entry.container_id.to_string(),
            Ok(None) => "未查到文件".into(),
            Err(error) => format!("查询失败：{error}"),
        }
    }

    fn recycle_listed(&self, path: &FolderPath, item: &Container) -> Result<FileReceipt> {
        let entry = self.recycle_file(&item.container_id, Some(item.latest_version), Some(path))?;
        if entry.container.latest_blake3 != item.latest_blake3 {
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
        use ConflictReason::{FolderNotEmpty, PathChanged, TargetOccupied, VersionChanged};

        let inventory = self.tree_inventory(source)?;
        let mut report = SyncReport::default();
        let mut conflicts = TreeConflicts::default();
        let mut tree = TreeReport {
            remaining_files: inventory.files.len(),
            remaining_folders: inventory.folders.len(),
            ..TreeReport::default()
        };
        let mut create_folders = Vec::new();
        if let Some(target) = target {
            // The destination root itself is created alongside its descendants.
            create_folders.extend(self.missing_target(target)?.into_iter().skip(1).rev());
            for path in &inventory.folders {
                create_folders.push(rebase(path, source, target)?);
            }
            for path in inventory.files.keys() {
                tree.unattempted_moves
                    .insert(path.clone(), rebase(path, source, target)?);
            }
        }
        let mut files = inventory.files.into_iter();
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
            for (path, item) in files.by_ref() {
                active.clone_from(&path);
                let receipt = if target.is_some() {
                    let to = tree
                        .unattempted_moves
                        .remove(&path)
                        .ok_or_else(|| invalid("移动清单缺少目标路径"))?;
                    let change = PathMove {
                        from: path.clone(),
                        to,
                    };
                    self.move_listed(change, &item, workspace, &mut report, &mut tree)
                } else {
                    self.recycle_listed(&path, &item)
                };
                let skip_on = [PathChanged, VersionChanged, TargetOccupied];
                if let Some(receipt) =
                    conflicts.confirmed(receipt, &path, &item.folder, &skip_on)?
                {
                    tree.files.push(TreeFile {
                        path,
                        container_id: item.container_id,
                        receipt,
                    });
                    tree.remaining_files -= 1;
                }
            }
            for path in inventory.folders.into_iter().rev() {
                if conflicts.keep.contains(&path) {
                    continue;
                }
                active.clone_from(&path);
                let result = self.delete_empty(&path);
                if let Some(removed) =
                    conflicts.confirmed(result, &path, &path, &[FolderNotEmpty])?
                {
                    tree.removed_folders.push(removed.folder);
                    tree.remaining_folders -= 1;
                }
            }
            Ok(())
        })();
        if target.is_some() {
            tree.remaining_move_ids
                .extend(files.map(|(path, item)| (path, item.container_id)));
        }
        let mut issues = conflicts.issues.into_iter();
        tree.failure = match result {
            Ok(()) => issues.next(),
            Err(error) => Some(report.register_failure(active.to_string(), &error)),
        };
        report.issues.extend(issues);
        report.tree = Some(tree);
        let folder = target.unwrap_or(source).clone();
        Ok((Folder { folder }, report))
    }
}
