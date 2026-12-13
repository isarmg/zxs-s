use std::path::Path;

use crate::domain::{ContainerId, FolderPath, Recycled};

use super::{Error, LocalPath, Remote, Result, Track, VersionNum, Workspace, invalid, kind};

impl Workspace {
    pub(super) fn track_at(
        &self,
        path: &LocalPath,
        id: Option<&ContainerId>,
    ) -> Result<Option<Track>> {
        let track = self.db.track(path)?;
        if id.is_some() && track.as_ref().map(|track| &track.container_id) != id {
            return Err(invalid("本地追踪对象已更换，请刷新工作区后重试"));
        }
        Ok(track)
    }

    /// Releases local tracking and keeps the local files.
    /// # Errors
    /// Returns an error if the path is not tracked, the expected container changed, or the index cannot be updated.
    pub fn untrack(&self, path: &Path, expected: Option<&ContainerId>) -> Result<()> {
        let path = self.layout.local(path)?;
        self.db.forget(&path, expected)
    }

    /// Moves a missing tracked entry to the server recycle bin.
    /// # Errors
    /// Returns an error if the entry is present locally or the selected ID, path or version changed.
    pub fn sync_delete(
        &self,
        remote: &Remote,
        path: &Path,
        (expected_id, expected_version): (Option<&ContainerId>, Option<VersionNum>),
        expected_path: Option<FolderPath>,
    ) -> Result<Recycled> {
        let path = self.layout.local(path)?;
        let mut track = self
            .track_at(&path, expected_id)?
            .ok_or_else(|| invalid("the local file is not tracked"))?;
        if self.db.interrupted_checkout(&track.container_id)?.is_some() {
            return Err(Error::CheckoutInterrupted);
        }
        let ensure_missing = || match kind(&self.layout.path(&path)?)? {
            None => Ok(()),
            Some(_) => Err(Error::LocalConflict(
                "同步删除仅适用于本地已缺失的追踪项".into(),
            )),
        };
        ensure_missing()?;
        // Only a mirror's local path records the previously observed remote location.
        let selected = if !track.mirrored && expected_path.is_none() {
            let summary = self.tracked_container(remote, &mut track);
            ensure_missing()?;
            summary.and_then(|file| file.folder.child(&file.name))
        } else {
            if track.endpoint != remote.endpoint() {
                self.tracked_container(remote, &mut track)?;
                ensure_missing()?;
            }
            expected_path.map_or_else(|| path.remote_folder(), Ok)
        };
        let version = expected_version.unwrap_or(track.version);
        match selected
            .and_then(|p| remote.recycle_file(&track.container_id, Some(version), Some(&p)))
        {
            Ok(entry) => self
                .db
                .forget(&path, Some(&track.container_id))
                .map(|()| entry),
            Err(Error::Remote { status: 404, .. }) => Err(self.mark_missing(&path)?),
            Err(error) => Err(error),
        }
    }

    pub(super) fn mark_missing(&self, path: &LocalPath) -> Result<Error> {
        self.db.remote_missing(path, true)?;
        Ok(Error::Remote {
            status: 404,
            message: format!("{} 的远端文件当前不可用", path.as_str()),
        })
    }
}
