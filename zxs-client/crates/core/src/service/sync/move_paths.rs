use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use crate::{
    domain::{
        ContainerId, Filter, Folder, FolderMove, LocalPath, Patch, RecycleId, Restore, Snapshot,
    },
    store::{db::Db, layout::Layout},
    zip_bundle::{bundle_name, remove_empty, zip_stem},
};

use super::{Container, Remote, Result, SyncReport, SyncResult, Track, Workspace};

impl Workspace {
    /// Updates the remote file and follows the resulting path for its tracked copy.
    ///
    /// # Errors
    /// Returns an error if the server rejects the update. Local issues are returned in the report.
    pub fn patch_file(
        root: &Path,
        remote: &Remote,
        id: &ContainerId,
        patch: &Patch,
    ) -> Result<(Container, SyncReport)> {
        let mut patch = patch.clone();
        if let Some(name) = &mut patch.name
            && zip_stem(name.as_str()).is_none()
            && let Some(index) = Db::read_only(&Layout::index_at(root))?
            && let Some(track) = index.track_for_container(id)?
            && matches!(track.snapshot, Snapshot::Bundle(_))
        {
            *name = bundle_name(name)?;
        }
        let container = remote.patch(id, &patch)?;
        let report = if patch.folder.is_some() || patch.name.is_some() {
            follow_file(root, remote, &container)
        } else {
            SyncReport::default()
        };
        Ok((container, report))
    }

    /// Restores a remote file and follows the resulting path for its tracked copy.
    ///
    /// # Errors
    /// Returns an error if the server rejects the restore. Local issues are returned in the report.
    pub fn restore_file(
        root: &Path,
        remote: &Remote,
        id: &RecycleId,
        restore: &Restore,
    ) -> Result<(Container, SyncReport)> {
        let container = remote.restore(id, restore)?;
        let report = follow_file(root, remote, &container);
        Ok((container, report))
    }

    /// Moves a server folder and follows the new paths of its clean tracked files.
    ///
    /// # Errors
    /// Returns an error if the workspace or server move cannot be prepared or accepted.
    /// Local synchronization issues after an accepted move are returned in the report.
    pub fn move_folder(
        root: &Path,
        remote: &Remote,
        change: &FolderMove,
    ) -> Result<(Folder, SyncReport)> {
        change.from.require_child()?;
        change.to.require_child()?;
        let workspace = open_existing(root)?;
        let moved = remote.move_folder(change)?;
        let mut report = SyncReport::default();
        let followed = workspace.map_or(Ok(()), |workspace| {
            let mut filter = Filter {
                recursive: true,
                folder: Some(moved.folder.clone()),
                ..Filter::default()
            };
            let prefix = format!("{}/", moved.folder);
            let mut pending = Vec::new();
            let mut tracks = BTreeMap::new();
            let listing = (|| loop {
                let page = remote.list(&filter)?;
                for container in page.containers {
                    if (container.folder == moved.folder
                        || container.folder.as_str().starts_with(&prefix))
                        && let Some(track) =
                            workspace.db.track_for_container(&container.container_id)?
                    {
                        if tracks.contains_key(&container.container_id)
                            || workspace.moved_mirror(&track, &container)?.is_some()
                        {
                            tracks.insert(container.container_id.clone(), track);
                            pending.push(container);
                        } else {
                            workspace.follow_track(remote, &container, track, &mut report);
                        }
                    }
                }
                filter.cursor = page.next_cursor;
                if filter.cursor.is_none() {
                    return Ok(());
                }
            })();
            let old_folder = LocalPath::parse(&change.from.as_str()[1..])?;
            let mut emptied = BTreeSet::new();
            workspace.sync_pending(pending, |entry| {
                if let Some(track) = tracks.remove(&entry.container_id) {
                    let old = track.path.clone();
                    if workspace.follow_track(remote, entry, track, &mut report) {
                        emptied.extend(
                            std::iter::successors(old.parent(), LocalPath::parent).take_while(
                                |directory| {
                                    directory == &old_folder || directory.below(&old_folder)
                                },
                            ),
                        );
                    }
                }
            })?;
            // Remove only directories emptied by this move, children before their parents.
            for path in emptied.into_iter().rev() {
                if let Err(error) = workspace.layout.path(&path).and_then(|dir| {
                    Layout::remove_empty_checkout_storage(&dir);
                    remove_empty(&dir)
                }) {
                    report.record_sync(path.into(), Err(error));
                }
            }
            listing
        });
        if let Err(error) = followed {
            report.record_sync(moved.folder.as_str().into(), Err(error));
        }
        Ok((moved, report))
    }

    fn follow_track(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Track,
        report: &mut SyncReport,
    ) -> bool {
        let result = (|| {
            self.check_sync(remote, container, Some(&mut track))?;
            let Some(target) = self.moved_mirror(&track, container)? else {
                return Ok(SyncResult::Current);
            };
            self.relocate(&mut track, &target)?;
            Ok(SyncResult::Updated)
        })();
        let relocated = matches!(result, Ok(SyncResult::Updated));
        report.record_sync(track.path.into(), result);
        relocated
    }
}

fn follow_file(root: &Path, remote: &Remote, container: &Container) -> SyncReport {
    let mut report = SyncReport::default();
    let followed = open_existing(root).and_then(|workspace| {
        if let Some(workspace) = workspace
            && let Some(track) = workspace.db.track_for_container(&container.container_id)?
        {
            workspace.follow_track(remote, container, track, &mut report);
        }
        Ok(())
    });
    if let Err(error) = followed {
        let path = format!("{}/{}", container.folder.as_str(), container.name);
        report.record_sync(path, Err(error));
    }
    report
}

fn open_existing(root: &Path) -> Result<Option<Workspace>> {
    Layout::index_at(root)
        .try_exists()?
        .then(|| Workspace::open(root))
        .transpose()
}
