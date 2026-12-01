use std::{collections::BTreeSet, path::Path};

use serde::Serialize;

use super::{
    CommitOutcome, CommitRequest, ConflictChoice, EntryKind, Error, FolderPath, LocalPath, Remote,
    Result, Workspace, invalid, kind,
};
use crate::domain::{FileState, Folder, Status, file_name_key};
use crate::service::browse::{DirectoryScan, ScanPurpose};

#[derive(Default, Serialize)]
pub struct DirectoryCommitReport {
    committed: usize,
    created_folders: usize,
    remaining: usize,
    password_rejected: bool,
    issues: Vec<CommitIssue>,
    bundle_warnings: Vec<LocalPath>,
    symlink_warnings: Vec<String>,
}

#[derive(Serialize)]
struct CommitIssue {
    path: String,
    reason: String,
    conflict: Option<crate::CommitTarget>,
}

impl Workspace {
    /// Submits changes within an ordinary directory using the existing per-file commit rules.
    ///
    /// # Errors
    /// Returns an error if the scope is invalid or cannot be scanned. Individual submission errors
    /// are reported with their paths so previously completed items can be safely retried.
    pub fn commit_directory(
        &self,
        remote: &Remote,
        directory: &Path,
    ) -> Result<DirectoryCommitReport> {
        let directory = self.layout.local(directory)?;
        if directory.is_root() {
            return Err(invalid("请进入数据盘或子目录再提交"));
        }
        let folder = directory.remote_folder()?;
        remote.check_disk(&folder)?;
        let physical = self.layout.path(&directory)?;
        match kind(&physical)? {
            None => {
                self.layout.checkout_path(&directory, true)?;
                return Ok(DirectoryCommitReport::default());
            }
            Some(EntryKind::File) => return Err(invalid("请选择目录提交")),
            Some(EntryKind::Directory) => {}
        }
        self.layout.require_unique_path(&physical)?;
        let DirectoryScan {
            mut status,
            empty_directories,
            name_conflicts,
            invalid_names,
        } = self.scan_directory(&directory, ScanPurpose::Commit)?;
        let empty_directories = missing_folders(remote, &folder, empty_directories)?;
        status.entries.retain(|entry| {
            !entry.spelling_aliases.is_empty()
                || matches!(entry.state, FileState::Modified | FileState::Untracked)
        });
        let count = status.entries.len() + empty_directories.len();
        let entries = &status.entries;
        let uploads = entries.iter().map(|entry| (&entry.path, Some(entry)));
        let folders = empty_directories.iter().map(|path| (path, None));
        let mut result = DirectoryCommitReport {
            issues: invalid_names
                .into_iter()
                .map(|path| CommitIssue {
                    path,
                    reason: "本地名称不支持跨平台同步，请改名后重试".into(),
                    conflict: None,
                })
                .collect(),
            bundle_warnings: status.bundle_warnings,
            symlink_warnings: status.symlink_warnings,
            ..DirectoryCommitReport::default()
        };
        for (index, (path, entry)) in uploads.chain(folders).enumerate() {
            let first = (!name_conflicts.is_empty()).then(|| path.clone());
            let conflict = std::iter::successors(first, LocalPath::parent).find(|path| {
                path.parent().is_some_and(|parent| {
                    name_conflicts.contains(&(parent, file_name_key(path.name())))
                })
            });
            let outcome = match (conflict, entry) {
                (_, Some(entry)) if !entry.spelling_aliases.is_empty() => {
                    let actual = entry
                        .spelling_aliases
                        .iter()
                        .map(LocalPath::as_str)
                        .collect::<Vec<_>>()
                        .join("、");
                    Err(Error::LocalConflict(format!(
                        "本地路径为「{actual}」，请改回追踪路径后再提交"
                    )))
                }
                (Some(path), _) => Err(invalid(format!(
                    "multiple canonical spellings of {}",
                    path.name()
                ))),
                (_, Some(entry)) => self.submit_scanned_file(remote, entry).map(|links| {
                    result.committed += 1;
                    result.symlink_warnings.extend(links);
                }),
                (_, None) => self
                    .submit_empty_folder(remote, path)
                    .map(|created| result.created_folders += usize::from(created)),
            };
            if let Err(error) = outcome {
                let status = error.status();
                result.password_rejected = status == 401;
                result.issues.push(CommitIssue {
                    path: path.as_str().into(),
                    reason: error.to_string(),
                    conflict: match &error {
                        Error::CommitConflict(_, target) => Some(target.clone()),
                        _ => None,
                    },
                });
                if matches!(error, Error::Http(_)) || matches!(status, 401 | 403) {
                    result.remaining = count - index - 1;
                    break;
                }
            }
        }
        Ok(result)
    }

    fn submit_scanned_file(&self, remote: &Remote, entry: &Status) -> Result<Vec<String>> {
        match self.commit_entry(
            remote,
            &CommitRequest {
                path: Path::new(entry.path.as_str()).into(),
                expected_container: None,
                folder: None,
                name: None,
                tags: Vec::new(),
                on_conflict: ConflictChoice::Stop,
            },
            Some(entry),
        )? {
            CommitOutcome::Committed {
                symlink_warnings, ..
            } => Ok(symlink_warnings),
            CommitOutcome::Pulled(_) => Ok(Vec::new()),
        }
    }

    fn submit_empty_folder(&self, remote: &Remote, path: &LocalPath) -> Result<bool> {
        if kind(&self.layout.path(path)?)? != Some(EntryKind::Directory) {
            return Ok(false);
        }
        self.require_outside_bundle(Some(path))?;
        let (_, created) = remote.create_folder(&Folder {
            folder: path.remote_folder()?,
        })?;
        Ok(created)
    }
}

fn missing_folders(
    remote: &Remote,
    scope: &FolderPath,
    mut paths: Vec<LocalPath>,
) -> Result<Vec<LocalPath>> {
    if !paths.is_empty() {
        match remote.folders(scope, true) {
            Ok(folders) => {
                let existing: BTreeSet<_> = std::iter::once(scope)
                    .chain(folders.iter().map(|entry| &entry.folder))
                    .map(|folder| folder.as_str().trim_start_matches('/'))
                    .collect();
                paths.retain(|path| !existing.contains(path.as_str()));
            }
            Err(Error::Remote { status, .. }) if [404, 409].contains(&status) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(paths)
}
