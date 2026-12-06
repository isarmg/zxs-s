use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use crate::{
    domain::{ContainerId, Error, Folder, LocalPath, PathMove, Snapshot},
    store::{db::Db, layout::Layout},
    zip_bundle::{remove_empty, require_bundle_suffix, zip_stem},
};

use super::{Container, Remote, Result, SyncReport, SyncResult, Track, Workspace};

impl Workspace {
    /// Moves the remote file and follows the resulting path for its tracked copy.
    ///
    /// # Errors
    /// Returns an error if the server rejects the move. Local issues are returned in the report.
    pub fn move_file(
        root: &Path,
        remote: &Remote,
        id: &ContainerId,
        change: &PathMove,
    ) -> Result<(Container, SyncReport)> {
        let name = change.to.basename();
        if change.from.basename() != name
            && zip_stem(name).is_none()
            && let Some(index) = Db::read_only(&Layout::index_at(root))?
            && let Some(track) = index.track_for_container(id)?
            && matches!(track.snapshot, Snapshot::Bundle(_))
        {
            require_bundle_suffix(name)?;
        }
        let container = remote.move_file(id, change)?;
        let mut report = SyncReport::default();
        if let Err(error) = open_existing(root).and_then(|workspace| {
            if let Some(workspace) = workspace
                && let Some(track) = workspace.db.track_for_container(id)?
            {
                workspace.follow_track(remote, &container, track, &mut report);
            }
            Ok(())
        }) {
            let destination = format!("{}/{}", container.folder, container.name);
            report.issue(destination, &error);
        }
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
        change: &PathMove,
    ) -> Result<(Folder, SyncReport)> {
        change.from.require_child()?;
        change.to.require_child()?;
        let workspace = open_existing(root)?;
        if change.from.disk()? != change.to.disk()? {
            return remote.change_tree(&change.from, Some(&change.to), workspace.as_ref());
        }
        let moved = remote.move_folder(change)?;
        let mut report = SyncReport::default();
        let followed = workspace.map_or(Ok(()), |workspace| {
            if !workspace.db.has_tracks()? {
                return Ok(());
            }
            let mut pending = BTreeMap::new();
            let in_scope = |container: &Container| container.folder.within(&moved.folder);
            let listing = remote.subtree_pages(&moved.folder).try_for_each(|page| {
                for container in page?.into_iter().filter(in_scope) {
                    let id = &container.container_id;
                    let Some(track) = workspace.db.track_for_container(id)? else {
                        continue;
                    };
                    if pending.contains_key(id)
                        || workspace.moved_mirror(&track, &container)?.is_some()
                    {
                        pending.insert(id.clone(), (container, track));
                    } else {
                        workspace.follow_track(remote, &container, track, &mut report);
                    }
                }
                Ok(())
            });
            // Follow the entries already received even if a later page could not be read.
            let old_folder = LocalPath::parse(&change.from.as_str()[1..])?;
            let mut emptied = BTreeSet::new();
            workspace.apply_blockers_first(pending, |entry, track| {
                let old = track.path.clone();
                if workspace.follow_track(remote, entry, track, &mut report) {
                    emptied.extend(
                        std::iter::successors(old.parent(), LocalPath::parent).take_while(
                            |directory| directory == &old_folder || directory.below(&old_folder),
                        ),
                    );
                }
            })?;
            // Remove only directories emptied by this move, children before their parents.
            for path in emptied.into_iter().rev() {
                if let Err(error) = workspace.layout.path(&path).and_then(|dir| {
                    Layout::remove_empty_checkout_storage(&dir);
                    remove_empty(&dir)
                }) {
                    report.issue(path.into(), &error);
                }
            }
            listing
        });
        if let Err(error) = followed {
            report.issue(moved.folder.as_str().into(), &error);
        }
        Ok((moved, report))
    }

    pub(super) fn follow_track(
        &self,
        remote: &Remote,
        container: &Container,
        mut track: Track,
        report: &mut SyncReport,
    ) -> bool {
        let result = (|| {
            // A new ID is trusted only from the completed single-file PATCH.
            if track.container_id != container.container_id {
                if track.endpoint != remote.endpoint() {
                    return Err(Error::LocalConflict(
                        "原追踪属于另一服务器；请手动检出新文件。".into(),
                    ));
                }
                for id in [&track.container_id, &container.container_id] {
                    if self.db.interrupted_checkout(id)?.is_some() {
                        return Err(Error::LocalConflict(
                            "原检出未迁移；请手动检出新文件。".into(),
                        ));
                    }
                }
                track.check_revision(container)?;
                track.container_id.clone_from(&container.container_id);
                track.remote_missing = false;
                self.db.relocate(&track.path, &track)?;
            }
            self.check_sync(remote, container, Some(&mut track))?;
            let Some(target) = self.moved_mirror(&track, container)? else {
                return Ok(SyncResult::Current);
            };
            self.relocate(&mut track, &target)?;
            Ok(SyncResult::Updated)
        })();
        let relocated = matches!(result, Ok(SyncResult::Updated));
        report.record_sync(&container.container_id, track.path.into(), result);
        relocated
    }
}

fn open_existing(root: &Path) -> Result<Option<Workspace>> {
    Layout::index_at(root)
        .try_exists()?
        .then(|| Workspace::open(root))
        .transpose()
}
