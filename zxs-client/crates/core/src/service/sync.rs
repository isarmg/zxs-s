use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use serde::Serialize;

use super::{
    Checkout, CheckoutRequest, Container, Error, FileState, FolderPath, LocalPath, Remote, Result,
    Track, Workspace, browse::has_manifest, checkout::Selection, local_state,
    relocate::require_move_clean, zip_bundle,
};
use crate::{
    domain::{ContainerId, Snapshot},
    store::layout::{preflight_creation, warn_cleanup_failure},
    transport::DownloadVersion,
};

mod move_paths;
mod tree;
pub use tree::TreeReport;

type Pending<T> = BTreeMap<ContainerId, (Container, T)>;

fn require_scope<'a>(
    scope: &FolderPath,
    mut paths: impl Iterator<Item = &'a FolderPath>,
) -> Result<()> {
    if paths.all(|path| path.within(scope)) {
        Ok(())
    } else {
        Err(super::invalid("服务器清单包含所选目录之外的路径"))
    }
}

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
        let update = |container: &Container, track: Track, report: &mut SyncReport| {
            let path = track.path.as_str().into();
            let result =
                self.sync_container(remote, container, Some(track), report.current_verified);
            report.record_sync(&container.container_id, path, result);
        };
        for track in tracks {
            if let Some(container) = containers.remove(&track.container_id) {
                if self.moved_mirror(&track, &container)?.is_some() {
                    pending.insert(track.container_id.clone(), (container, track));
                } else {
                    update(&container, track, &mut report);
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
        self.apply_blockers_first(pending, |entry, track| update(entry, track, &mut report))?;
        if include_bundle_warnings {
            self.sync_warnings(".", BTreeSet::new(), &mut report);
        }
        Ok(report)
    }

    /// Checks out the selected server directory and updates its locally clean copies.
    ///
    /// # Errors
    /// Returns an error if the initial remote listing or the local inventory cannot be read.
    pub fn sync_directory(
        &self,
        remote: &Remote,
        folder: &FolderPath,
        current_verified: bool,
    ) -> Result<SyncReport> {
        let mut report = SyncReport {
            current_verified,
            ..SyncReport::default()
        };
        let children = remote.folders(folder, true)?;
        require_scope(folder, children.iter().map(|child| &child.folder))?;
        let selected = (folder.as_str() != "/").then_some(folder);
        let scope = LocalPath::parse(selected.map_or(".", |folder| &folder.as_str()[1..]))?;
        let tracked = self.db.reserved_paths(&scope)?;
        let mut directories = BTreeSet::new();
        let mut blocked = BTreeMap::new();
        let descendants = children.iter().map(|child| &child.folder);
        for folder in selected.into_iter().chain(descendants) {
            let local = LocalPath::parse(folder.as_str().trim_start_matches('/'))?;
            if self.sync_folder(&local, Some(&tracked)).is_err() {
                blocked.insert(folder, local);
            } else {
                directories.insert(local);
            }
        }
        let mut absent = self
            .db
            .reconciliation_candidates(&scope, remote.endpoint())?;
        let deferred = self.sync_inventory(remote, folder, &directories, &mut report)?;
        absent.retain(|id, _| !report.outcomes.contains_key(id) && !deferred.contains_key(id));
        if !report.inventory_incomplete
            && let Err(error) = self.reconcile_absent(remote, absent, &mut report)
        {
            report.inventory_incomplete = true;
            report.issue(folder.as_str().into(), &error);
        }
        let mut retry_folder = |local: LocalPath, report: &mut SyncReport| {
            if let Err(error) = self.sync_folder(&local, None) {
                report.issue(local.into(), &error);
                return false;
            }
            directories.insert(local);
            true
        };
        let mut failed = BTreeSet::new();
        self.apply_blockers_first(deferred, |entry, ()| {
            if let Some(local) = blocked.remove(&entry.folder)
                && !retry_folder(local, &mut report)
            {
                failed.insert(entry.folder.clone());
            }
            self.sync_entry(remote, entry, failed.contains(&entry.folder), &mut report);
        })?;
        for local in blocked.into_values() {
            retry_folder(local, &mut report);
        }
        self.sync_warnings(folder.as_str(), directories, &mut report);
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

    fn reconcile_absent(
        &self,
        remote: &Remote,
        absent: BTreeMap<ContainerId, (LocalPath, bool)>,
        report: &mut SyncReport,
    ) -> Result<()> {
        // Items absent from this subtree may still be live under a different parent.
        let existing = remote.lookup_containers(absent.keys())?;
        for (id, (path, was_missing)) in absent {
            let missing = !existing.contains_key(&id);
            if missing != was_missing {
                self.db.remote_missing(&path, missing)?;
            }
            if missing {
                report.remote_missing.push(path);
            }
        }
        report.remote_missing.sort_unstable();
        Ok(())
    }

    fn sync_inventory(
        &self,
        remote: &Remote,
        folder: &FolderPath,
        directories: &BTreeSet<LocalPath>,
        report: &mut SyncReport,
    ) -> Result<Pending<()>> {
        let mut deferred = BTreeMap::new();
        for (index, page) in remote.subtree_pages(folder).enumerate() {
            let listing = page.and_then(|containers| {
                require_scope(folder, containers.iter().map(|entry| &entry.folder))?;
                Ok(containers)
            });
            let page = match listing {
                Err(error) if index > 0 => {
                    report.inventory_incomplete = true;
                    report.issue(folder.as_str().into(), &error);
                    return Ok(deferred);
                }
                result => result?,
            };
            for entry in page {
                let id = &entry.container_id;
                let destination = self.destination(&entry)?;
                // A rename can repeat an ID or introduce a parent not seen in folder preflight.
                if deferred.contains_key(id)
                    || destination
                        .parent()
                        .is_none_or(|parent| !directories.contains(&parent))
                    || self.db.occupant(&destination, id)?.is_some()
                {
                    deferred.insert(id.clone(), (entry, ()));
                } else {
                    self.sync_entry(remote, &entry, false, report);
                }
            }
        }
        Ok(deferred)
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
                let mut blocker = None;
                for path in std::iter::successors(Some(destination), LocalPath::parent) {
                    if let Some(id) = self.db.occupant(&path, &container.container_id)? {
                        blocker = pending.remove(&id);
                        break;
                    }
                }
                let Some(next) = blocker else { break };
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

    fn sync_entry(
        &self,
        remote: &Remote,
        entry: &Container,
        blocked: bool,
        report: &mut SyncReport,
    ) {
        let id = &entry.container_id;
        let tracked = self.db.track_for_container(id);
        let path = match &tracked {
            Ok(Some(track)) => track.path.as_str().into(),
            _ => format!("{}/{}", entry.folder, entry.name),
        };
        let result = tracked.and_then(|track| {
            // A blocked mirror folder still permits syncing to a custom destination.
            if blocked && track.as_ref().is_none_or(|t| t.mirrored) {
                if let Some(t) =
                    track.filter(|t| t.remote_missing && t.endpoint == remote.endpoint())
                {
                    self.db.remote_missing(&t.path, false)?;
                }
                Ok(SyncResult::Skipped)
            } else {
                self.sync_container(remote, entry, track, report.current_verified)
            }
        });
        report.record_sync(id, path, result);
    }

    fn sync_folder(&self, local: &LocalPath, tracked: Option<&BTreeSet<String>>) -> Result<()> {
        let occupied = match tracked {
            Some(tracked) => std::iter::successors(Some(local.clone()), LocalPath::parent)
                .any(|ancestor| tracked.contains(ancestor.as_str())),
            None => self
                .db
                .overlapping_path(local, None)?
                .is_some_and(|path| path.depth() <= local.depth()),
        };
        if occupied {
            return Err(Error::LocalConflict("服务器文件夹与本地追踪项同名".into()));
        }
        self.require_outside_bundle(Some(local))?;
        let path = self.layout.path(local)?;
        preflight_creation(&path)?;
        fs::create_dir_all(path).map_err(Into::into)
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

    fn sync_container(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Option<Track>,
        verify_current: bool,
    ) -> Result<SyncResult> {
        self.check_sync(remote, container, track.as_mut())?;
        if let Some(track) = &mut track {
            let current = track.version == container.latest_version;
            let moved = self.moved_mirror(track, container)?;
            if current && let Some(target) = &moved {
                self.relocate(track, target)?;
                return Ok(SyncResult::Updated);
            }
            let state = local_state(&self.layout, track, current && verify_current)?;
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
