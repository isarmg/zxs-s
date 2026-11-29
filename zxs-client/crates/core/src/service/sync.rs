use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde::Serialize;

use super::{
    Checkout, CheckoutRequest, Container, Error, FileState, FolderPath, LocalPath, Remote, Result,
    Track, Workspace, browse::has_manifest, checkout::Selection, local_state,
    relocate::require_move_clean, zip_bundle,
};
use crate::{
    domain::{ContainerId, Filter, Snapshot},
    store::layout::same_existing_path,
    transport::DownloadVersion,
};

mod move_paths;

#[derive(Default, Serialize)]
pub struct SyncReport {
    updated: usize,
    current: usize,
    #[serde(serialize_with = "local_change_count")]
    local_changes: BTreeSet<String>,
    inventory_incomplete: bool,
    pub password_rejected: bool,
    pub issues: Vec<SyncIssue>,
    bundle_warnings: Vec<LocalPath>,
    remote_missing: Vec<LocalPath>,
}

fn local_change_count<S: serde::Serializer>(
    paths: &BTreeSet<String>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    paths.len().serialize(serializer)
}

#[derive(Serialize)]
pub struct SyncIssue {
    pub path: String,
    pub reason: String,
}

enum SyncResult {
    Updated,
    Current,
    LocalChange,
}

impl Workspace {
    /// Updates the files already tracked in the workspace.
    ///
    /// # Errors
    /// Returns an error if tracking records or server metadata cannot be read.
    pub fn refresh(&self, remote: &Remote, include_bundle_warnings: bool) -> Result<SyncReport> {
        let tracks = self.db.all_tracks()?;
        let containers =
            remote.lookup_containers(tracks.iter().map(|track| &track.container_id))?;
        let mut report = SyncReport::default();
        let mut pending = Vec::new();
        for track in tracks {
            if let Some(container) = containers.get(&track.container_id) {
                if self.moved_mirror(&track, container)?.is_some() {
                    pending.push(container.clone());
                    continue;
                }
                report.record_sync(
                    track.path.as_str().into(),
                    self.sync_container(remote, container, Some(track)),
                );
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
        self.sync_pending(pending, |entry| self.sync_entry(remote, entry, &mut report))?;
        if include_bundle_warnings {
            report.set_bundle_warnings(".", self.bundle_warnings());
        }
        Ok(report)
    }

    /// Checks out the selected server directory and updates its locally clean copies.
    ///
    /// # Errors
    /// Returns an error if the initial remote listing or the local inventory cannot be read.
    pub fn sync_directory(&self, remote: &Remote, folder: &FolderPath) -> Result<SyncReport> {
        let mut report = SyncReport::default();
        let children = remote.descendant_folders(folder)?.folders;
        let selected = (folder.as_str() != "/").then_some(folder);
        let tracked = self.db.reserved_paths()?;
        let mut directories = BTreeSet::new();
        let mut blocked = BTreeMap::new();
        for folder in selected
            .into_iter()
            .chain(children.iter().map(|child| &child.folder))
        {
            let local = LocalPath::parse(folder.as_str().trim_start_matches('/'))?;
            if self.sync_folder(&local, Some(&tracked)).is_err() {
                blocked.insert(folder, Some(local));
            } else {
                directories.insert(local);
            }
        }
        let scope = LocalPath::parse(selected.map_or(".", |folder| &folder.as_str()[1..]))?;
        let mut absent = self
            .db
            .reconciliation_candidates(&scope, remote.endpoint())?;
        let deferred = self.sync_inventory(remote, folder, &directories, &mut report, |id| {
            absent.remove(id);
        })?;
        if !report.inventory_incomplete
            && let Err(error) = self.reconcile_absent(remote, absent, &mut report)
        {
            report.inventory_incomplete = true;
            report.record_sync(folder.as_str().into(), Err(error));
        }
        let mut retry_folder = |local: LocalPath, report: &mut SyncReport| {
            if let Err(error) = self.sync_folder(&local, None) {
                report.record_sync(local.into(), Err(error));
                return false;
            }
            directories.insert(local);
            true
        };
        // A blocked folder keeps its path until its first dependent is processed.
        // None caches a failure already reported.
        self.sync_pending(deferred.into_values(), |entry| {
            if let Some(slot) = blocked.get_mut(&entry.folder) {
                if !slot
                    .take()
                    .is_some_and(|path| retry_folder(path, &mut report))
                {
                    // A blocked mirror folder does not block a custom local destination.
                    let tracked = self.db.track_for_container(&entry.container_id);
                    if let Err(error) = tracked.and_then(|track| match track {
                        Some(track) if !track.mirrored => {
                            let path = track.path.as_str().into();
                            report
                                .record_sync(path, self.sync_container(remote, entry, Some(track)));
                            Ok(())
                        }
                        Some(track)
                            if track.remote_missing && track.endpoint == remote.endpoint() =>
                        {
                            self.db.remote_missing(&track.path, false)
                        }
                        _ => Ok(()),
                    }) {
                        report.record_sync(entry.folder.as_str().into(), Err(error));
                    }
                    return;
                }
                blocked.remove(&entry.folder);
            }
            self.sync_entry(remote, entry, &mut report);
        })?;
        for local in blocked.into_values().flatten() {
            retry_folder(local, &mut report);
        }
        let warnings = self.bundle_warnings().and_then(|warnings| {
            let mut warnings: BTreeSet<_> = warnings.into_iter().collect();
            warnings.extend(self.manifests_in(directories)?);
            Ok(warnings.into_iter().collect())
        });
        report.set_bundle_warnings(folder.as_str(), warnings);
        Ok(report)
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
        mut seen: impl FnMut(&ContainerId),
    ) -> Result<BTreeMap<ContainerId, Container>> {
        let mut filter = Filter {
            recursive: true,
            folder: Some(folder.clone()),
            ..Filter::default()
        };
        let mut deferred = BTreeMap::new();
        loop {
            let page = match remote.list(&filter) {
                Err(error) if filter.cursor.is_some() => {
                    report.inventory_incomplete = true;
                    report.record_sync(folder.as_str().into(), Err(error));
                    return Ok(deferred);
                }
                result => result?,
            };
            for entry in page.containers {
                seen(&entry.container_id);
                let destination = self.destination(&entry)?;
                // A rename can repeat an ID or introduce a parent not seen in folder preflight.
                if deferred.contains_key(&entry.container_id)
                    || destination
                        .parent()
                        .is_none_or(|parent| !directories.contains(&parent))
                    || self
                        .db
                        .occupant(&destination, &entry.container_id)?
                        .is_some()
                {
                    deferred.insert(entry.container_id.clone(), entry);
                } else {
                    self.sync_entry(remote, &entry, report);
                }
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(deferred);
            };
            filter.cursor = Some(cursor);
        }
    }

    fn sync_pending(
        &self,
        entries: impl IntoIterator<Item = Container>,
        mut apply: impl FnMut(&Container),
    ) -> Result<()> {
        let mut pending = BTreeMap::new();
        for entry in entries {
            pending.insert(entry.container_id.clone(), entry);
        }
        while let Some((_, entry)) = pending.pop_first() {
            let mut chain = Vec::new();
            let mut next = Some(entry);
            while let Some(entry) = next {
                next = std::iter::successors(Some(self.destination(&entry)?), LocalPath::parent)
                    .find_map(|path| self.db.occupant(&path, &entry.container_id).transpose())
                    .transpose()?
                    .and_then(|id| pending.remove(&id));
                chain.push(entry);
            }
            chain.iter().rev().for_each(&mut apply);
        }
        Ok(())
    }

    fn sync_entry(&self, remote: &Remote, container: &Container, report: &mut SyncReport) {
        let tracked = self.db.track_for_container(&container.container_id);
        let path = match &tracked {
            Ok(Some(track)) => track.path.as_str().into(),
            _ => format!("{}/{}", container.folder.as_str(), container.name),
        };
        report.record_sync(
            path,
            tracked.and_then(|track| self.sync_container(remote, container, track)),
        );
    }

    fn sync_folder(&self, local: &LocalPath, tracked: Option<&BTreeSet<String>>) -> Result<()> {
        let occupied = match tracked {
            Some(tracked) => std::iter::successors(Some(local.clone()), LocalPath::parent)
                .any(|ancestor| tracked.contains(&ancestor.key())),
            None => self
                .db
                .overlapping_path(local, None)?
                .is_some_and(|path| path.depth() <= local.depth()),
        };
        if occupied {
            return Err(Error::LocalConflict("服务器文件夹与本地追踪项同名".into()));
        }
        self.require_outside_bundle(Some(local))?;
        let path = self.layout.checkout_path(local, true)?;
        self.layout.require_directory_spelling(&path)?;
        fs::create_dir_all(path).map_err(Into::into)
    }

    pub(super) fn require_outside_bundle(&self, path: Option<&LocalPath>) -> Result<()> {
        let mut path = path.map_or("", LocalPath::as_str);
        while let Some((parent, name)) = path.rsplit_once('/') {
            if zip_bundle::zip_stem(name).is_some() {
                let local = LocalPath::parse(path)?;
                if has_manifest(&self.layout.path(&local)?)?
                    && self.db.overlapping_path(&local, None)?.is_none()
                {
                    return Err(Error::LocalConflict("路径与本地目录包冲突".into()));
                }
            }
            path = parent;
        }
        Ok(())
    }

    fn sync_container(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Option<Track>,
    ) -> Result<SyncResult> {
        self.check_sync(remote, container, track.as_mut())?;
        let mut case_rename = None;
        if let Some(track) = &mut track {
            let current = track.version == container.latest_version;
            let moved = self.moved_mirror(track, container)?;
            if current && let Some(target) = &moved {
                self.relocate(track, target)?;
                return Ok(SyncResult::Updated);
            }
            let state = local_state(&self.layout, track)?;
            if moved.is_some() {
                require_move_clean(&state)?;
            } else if !matches!(state, FileState::Clean) {
                return Ok(SyncResult::LocalChange);
            }
            if current {
                return Ok(SyncResult::Current);
            }
            case_rename = moved.filter(|target| track.path.eq_ignore_case(target));
            if let Some(target) = &case_rename {
                let path = self.layout.mirror_destination(&track.path, target)?;
                if path.try_exists()? && !same_existing_path(&path, &self.layout.path(&track.path)?)
                {
                    return Err(Error::LocalConflict(format!(
                        "本地目标已被占用 {}",
                        path.display()
                    )));
                }
            }
        }
        let request = CheckoutRequest {
            id: container.container_id.clone(),
            version: Some(container.latest_version),
            destination: None,
            choice: Checkout::Sync,
        };
        let version = DownloadVersion {
            number: container.latest_version,
            blake3: container.latest_blake3.clone(),
            size: None,
        };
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
        if let Some(target) = case_rename
            && let Some(mut track) = self.db.track(&installed.local)?
        {
            self.relocate(&mut track, &target)?;
        }
        if let Some(backup) = installed.backup.as_deref() {
            discard_sync_backup(backup);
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

fn discard_sync_backup(path: &Path) {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(error) = result
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("could not remove {}: {error}", path.display());
    }
}

impl SyncReport {
    fn set_bundle_warnings(&mut self, scope: &str, warnings: Result<Vec<LocalPath>>) {
        match warnings {
            Ok(warnings) => self.bundle_warnings = warnings,
            Err(error) => self.record_sync(scope.into(), Err(error)),
        }
    }

    fn record_sync(&mut self, path: String, result: Result<SyncResult>) {
        match result {
            Ok(SyncResult::Updated) => self.updated += 1,
            Ok(SyncResult::Current) => self.current += 1,
            Ok(SyncResult::LocalChange) => {
                self.local_changes.insert(path);
            }
            Err(error) => {
                self.password_rejected |= error.status() == 401;
                self.issues.push(SyncIssue {
                    path,
                    reason: error.to_string(),
                });
            }
        }
    }
}
