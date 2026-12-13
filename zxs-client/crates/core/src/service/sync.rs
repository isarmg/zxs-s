use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use serde::Serialize;

use super::{
    Checkout, CheckoutRequest, Container, Error, FileState, LocalPath, Remote, Result, Track,
    Workspace, browse::has_manifest, checkout::Selection, relocate::require_move_clean, zip_bundle,
};
use crate::{
    domain::{ContainerId, Snapshot},
    store::layout::warn_cleanup_failure,
    transport::DownloadVersion,
};

mod directory;
mod move_paths;
mod tree;
pub use tree::TreeReport;

type Pending<T> = BTreeMap<ContainerId, (Container, T)>;

#[derive(Default, Serialize)]
pub struct SyncReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<TreeReport>,
    #[serde(flatten, serialize_with = "counts")]
    outcomes: BTreeMap<ContainerId, SyncResult>,
    current_verified: bool,
    inventory_incomplete: bool,
    pub password_rejected: bool,
    pub issues: Vec<SyncIssue>,
    bundle_warnings: Vec<LocalPath>,
    remote_missing: Vec<LocalPath>,
}

fn counts<S: serde::Serializer>(
    outcomes: &BTreeMap<ContainerId, SyncResult>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let count = |result| outcomes.values().filter(|&&entry| entry == result).count();
    serializer.collect_map([
        ("current", count(SyncResult::Current)),
        ("local_changes", count(SyncResult::LocalChange)),
        ("updated", count(SyncResult::Updated)),
    ])
}

#[derive(Serialize)]
pub struct SyncIssue {
    pub path: String,
    pub reason: String,
}

// When pages overlap, a completed update takes precedence over a later unchanged observation.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SyncResult {
    #[default]
    Skipped,
    Current,
    LocalChange,
    Updated,
}

impl Workspace {
    /// Updates the files already tracked in the workspace.
    ///
    /// # Errors
    /// Returns an error if tracking records or server metadata cannot be read.
    pub fn refresh(
        &self,
        remote: &Remote,
        include_bundle_warnings: bool,
        current_verified: bool,
    ) -> Result<SyncReport> {
        let mut report = SyncReport {
            current_verified,
            ..SyncReport::default()
        };
        let tracks = self.db.all_tracks()?;
        let mut containers =
            remote.lookup_containers(tracks.iter().map(|track| &track.container_id))?;
        let mut pending = BTreeMap::new();
        for track in tracks {
            if let Some(container) = containers.remove(&track.container_id) {
                if self.moved_mirror(&track, &container)?.is_some() {
                    pending.insert(track.container_id.clone(), (container, track));
                } else {
                    self.apply_entry(remote, &container, Some(track), false, &mut report);
                }
            } else if track.endpoint == remote.endpoint() {
                if !track.remote_missing {
                    self.db.remote_missing(&track.path, true)?;
                }
                report.remote_missing.push(track.path);
            } else {
                report.issues.push(SyncIssue {
                    path: track.path.as_str().into(),
                    reason: "当前服务器上找不到此追踪项，已保留本地文件".into(),
                });
            }
        }
        self.apply_blockers_first(pending, |entry, track| {
            self.apply_entry(remote, entry, Some(track), false, &mut report);
        })?;
        if include_bundle_warnings {
            self.sync_warnings(".", BTreeSet::new(), &mut report);
        }
        Ok(report)
    }

    fn sync_warnings(
        &self,
        scope: &str,
        directories: BTreeSet<LocalPath>,
        report: &mut SyncReport,
    ) {
        let key = scope.strip_prefix('/').unwrap_or_default();
        let ids = match key {
            "" => Vec::new(),
            _ => report.outcomes.keys().collect(),
        };
        let roots = directories.into_iter().map(|dir| (dir, true));
        let paths = self.db.manifest_roots(key, &ids).unwrap_or_else(|error| {
            report.issue(scope.into(), &error);
            Vec::new()
        });
        for (path, result) in self.manifests_in(roots.chain(paths), None) {
            match result {
                Ok(()) => report.bundle_warnings.push(path),
                Err(error) => report.issue(path.into(), &error),
            }
        }
    }

    // A tracked file can block another item's destination or one of its parent directories.
    fn apply_blockers_first<T>(
        &self,
        mut pending: Pending<T>,
        mut apply: impl FnMut(&Container, T),
    ) -> Result<()> {
        while let Some((_, (mut container, mut context))) = pending.pop_first() {
            let mut chain = Vec::new();
            while !pending.is_empty() {
                let destination = self.destination(&container)?;
                let blocker = std::iter::successors(Some(destination), LocalPath::parent)
                    .find_map(|path| self.db.occupant(&path, &container.container_id).transpose())
                    .transpose()?;
                // The nearest occupant blocks this item even when it is not pending.
                let Some(next) = blocker.and_then(|id| pending.remove(&id)) else {
                    break;
                };
                chain.push((container, context));
                (container, context) = next;
            }
            apply(&container, context);
            for (container, tracking) in chain.into_iter().rev() {
                apply(&container, tracking);
            }
        }
        Ok(())
    }

    pub(super) fn require_outside_bundle(&self, path: Option<&LocalPath>) -> Result<()> {
        for ancestor in std::iter::successors(path.cloned(), LocalPath::parent) {
            if zip_bundle::zip_stem(ancestor.name()).is_some()
                && has_manifest(&self.layout.path(&ancestor)?)?
                && self.db.overlapping_path(&ancestor, None)?.is_none()
            {
                return Err(Error::LocalConflict("路径与本地目录包冲突".into()));
            }
        }
        Ok(())
    }

    fn apply_entry(
        &self,
        remote: &Remote,
        entry: &Container,
        known_track: Option<Track>,
        mirror_blocked: bool,
        report: &mut SyncReport,
    ) {
        let id = &entry.container_id;
        let tracked =
            known_track.map_or_else(|| self.db.track_for_container(id), |track| Ok(Some(track)));
        let path = match &tracked {
            Ok(Some(track)) => track.path.as_str().into(),
            _ => format!("{}/{}", entry.folder, entry.name),
        };
        let result = tracked.and_then(|track| {
            // A blocked mirror folder still permits syncing to a custom destination.
            if !mirror_blocked || track.as_ref().is_some_and(|track| !track.mirrored) {
                return self.sync_container(remote, entry, track, report.current_verified);
            }
            if let Some(track) =
                track.filter(|t| t.remote_missing && t.endpoint == remote.endpoint())
            {
                self.db.remote_missing(&track.path, false)?;
            }
            Ok(SyncResult::Skipped)
        });
        report.record_sync(id, path, result);
    }

    fn sync_container(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Option<Track>,
        verify: bool,
    ) -> Result<SyncResult> {
        self.check_sync(remote, container, track.as_mut())?;
        if let Some(track) = &mut track {
            let current = track.version == container.latest_version;
            let moved = self.moved_mirror(track, container)?;
            if current && let Some(target) = &moved {
                self.relocate(track, target)?;
                return Ok(SyncResult::Updated);
            }
            let state = match (current, verify) {
                (false, false) => self.replacement_state(track)?,
                _ => self.sync_state(track, verify)?,
            };
            if moved.is_some() {
                require_move_clean(&state)?;
            } else if !matches!(state, FileState::Clean) {
                return Ok(SyncResult::LocalChange);
            }
            if current {
                return Ok(SyncResult::Current);
            }
        }
        let request = CheckoutRequest {
            id: container.container_id.clone(),
            version: Some(container.latest_version),
            destination: None,
            choice: Checkout::ReplaceExisting,
        };
        let version = DownloadVersion::from(container);
        let installed = self.checkout_selected(
            remote,
            request,
            Selection {
                container,
                version: &version,
                inspect_zip: zip_bundle::zip_stem(container.name.as_str()).is_some(),
                prior: track,
                interrupted: None,
            },
        )?;
        if let Some(backup) = installed.backup {
            let result = if backup.is_dir() {
                fs::remove_dir_all(&backup)
            } else {
                fs::remove_file(&backup)
            };
            warn_cleanup_failure(&backup, result);
        }
        Ok(SyncResult::Updated)
    }

    fn check_sync(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Option<&mut Track>,
    ) -> Result<()> {
        let mut interrupted = self.db.interrupted_checkout(&container.container_id)?;
        self.bind_container(
            remote,
            container,
            (track.as_deref_mut(), interrupted.as_mut()),
        )?;
        match (interrupted, track) {
            (Some(_), _) => Err(Error::CheckoutInterrupted),
            (None, Some(track)) if matches!(track.snapshot, Snapshot::Bundle(_)) => track
                .check_revision(container)
                .and_then(|()| zip_bundle::require_bundle_suffix(container.name.as_str())),
            (None, Some(track)) => track.check_revision(container),
            (None, None) => Ok(()),
        }
    }
}

impl SyncReport {
    fn record_sync(&mut self, id: &ContainerId, path: String, result: Result<SyncResult>) {
        let previous = self.outcomes.entry(id.clone()).or_default();
        match result {
            Ok(SyncResult::Skipped) => {}
            Ok(SyncResult::Current) if *previous == SyncResult::Updated => {}
            Ok(outcome) => *previous = outcome,
            Err(error) => self.issue(path, &error),
        }
    }

    fn issue(&mut self, path: String, error: &Error) {
        let issue = self.register_failure(path, error);
        self.issues.push(issue);
    }

    fn register_failure(&mut self, path: String, error: &Error) -> SyncIssue {
        self.password_rejected |= error.status() == 401;
        SyncIssue {
            path,
            reason: error.to_string(),
        }
    }
}
