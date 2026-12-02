use std::{collections::BTreeMap, path::Path};

use serde::Serialize;

use super::{
    CommitOutcome, CommitRequest, ConflictChoice, EntryKind, Error, FolderPath, LocalPath, Remote,
    Result, Workspace, invalid, kind,
};
use crate::domain::{Container, ContainerId, FileState, InterruptedCheckout, Status, Track};
use crate::service::browse::{DirectoryScan, ScanPurpose};
use crate::transport::KnownFolders;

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

#[derive(Default)]
struct SummaryBatch {
    end: usize,
    rows: BTreeMap<ContainerId, Container>,
}

impl SummaryBatch {
    fn summary(
        &mut self,
        remote: &Remote,
        entries: &[Status],
        index: usize,
        track: &Track,
    ) -> Result<Container> {
        let id = &track.container_id;
        if entries[index].container_id.as_ref() == Some(id) {
            if index >= self.end {
                let end = (index + 100).min(entries.len());
                self.rows = remote.lookup_containers(
                    entries[index..end]
                        .iter()
                        .filter_map(|entry| entry.container_id.as_ref()),
                )?;
                self.end = end;
            }
            if let Some(container) = self.rows.remove(id) {
                let path = container.folder.child(&container.name)?;
                if (!track.mirrored || track.path.as_str() == &path.as_str()[1..])
                    && super::conflict::revision_error(track, &container).is_none()
                {
                    return Ok(container);
                }
            }
        }
        // Resolve a missing or conflicting preflight observation at the time this file is handled.
        remote.summary(id)
    }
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
            None => return Ok(DirectoryCommitReport::default()),
            Some(EntryKind::File) => return Err(invalid("请选择目录提交")),
            Some(EntryKind::Directory) => {}
        }
        let DirectoryScan {
            checkouts,
            mut status,
            mut empty_directories,
            invalid_names,
        } = self.scan_directory(&directory, ScanPurpose::Commit)?;
        let mut known = KnownFolders::default();
        if !empty_directories.is_empty() {
            known = directory_snapshot(remote, &folder)?;
            empty_directories.retain(|path| {
                !path
                    .remote_folder()
                    .is_ok_and(|folder| known.existing.contains(&folder))
            });
        }
        status
            .entries
            .retain(|entry| matches!(entry.state, FileState::Modified | FileState::Untracked));
        let count = status.entries.len() + empty_directories.len();
        let entries = &status.entries;
        let uploads = entries.iter().map(|entry| (&entry.path, Some(entry)));
        let folders = empty_directories.iter().map(|path| (path, None));
        let mut result = DirectoryCommitReport {
            issues: invalid_names
                .into_iter()
                .map(|(path, reason)| CommitIssue {
                    path,
                    reason,
                    conflict: None,
                })
                .collect(),
            bundle_warnings: status.bundle_warnings,
            symlink_warnings: status.symlink_warnings,
            ..DirectoryCommitReport::default()
        };
        let mut batch = SummaryBatch::default();
        for (index, (path, entry)) in uploads.chain(folders).enumerate() {
            let outcome = match entry {
                Some(entry) => self
                    .submit_scanned_file(remote, entry, &checkouts, &mut known, |track| {
                        batch.summary(remote, entries, index, track)
                    })
                    .map(|links| {
                        result.committed += 1;
                        result.symlink_warnings.extend(links);
                    }),
                None => self
                    .submit_empty_folder(remote, path, &mut known)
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

    fn submit_scanned_file(
        &self,
        remote: &Remote,
        entry: &Status,
        checkouts: &[InterruptedCheckout],
        known: &mut KnownFolders,
        summary: impl FnOnce(&Track) -> Result<Container>,
    ) -> Result<Vec<String>> {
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
            checkouts,
            known,
            summary,
        )? {
            CommitOutcome::Committed {
                symlink_warnings, ..
            } => Ok(symlink_warnings),
            CommitOutcome::Pulled(_) => Ok(Vec::new()),
        }
    }

    fn submit_empty_folder(
        &self,
        remote: &Remote,
        path: &LocalPath,
        known: &mut KnownFolders,
    ) -> Result<bool> {
        if kind(&self.layout.path(path)?)? != Some(EntryKind::Directory) {
            return Ok(false);
        }
        self.require_outside_bundle(Some(path))?;
        known.ensure(remote, &path.remote_folder()?)
    }
}

fn directory_snapshot(remote: &Remote, scope: &FolderPath) -> Result<KnownFolders> {
    let mut known = KnownFolders::default();
    match remote.folders(scope, true) {
        Ok(folders) => {
            known.remember(scope.clone());
            known
                .existing
                .extend(folders.into_iter().map(|entry| entry.folder));
        }
        Err(Error::Remote { status: 404, .. }) => {}
        Err(error) if error.conflict_reason() == Some(crate::ConflictReason::TargetOccupied) => {}
        Err(error) => return Err(error),
    }
    known.listed = Some(scope.clone());
    Ok(known)
}
