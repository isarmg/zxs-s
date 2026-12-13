use super::{
    BTreeMap, BTreeSet, Container, ContainerId, Error, LocalPath, Pending, Remote, Result,
    SyncReport, SyncResult, Workspace, fs,
};
use crate::domain::{FolderPath, invalid};
use crate::store::layout::preflight_creation;

fn require_scope<'a>(
    scope: &FolderPath,
    mut paths: impl Iterator<Item = &'a FolderPath>,
) -> Result<()> {
    if paths.all(|path| path.within(scope)) {
        Ok(())
    } else {
        Err(invalid("服务器清单包含所选目录之外的路径"))
    }
}

impl Workspace {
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
                let parent = destination.parent();
                // A rename can repeat an ID or introduce a parent not seen in folder preflight.
                if deferred.contains_key(id)
                    || parent.is_none_or(|dir| !directories.contains(&dir))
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
}
