use super::{Container, Error, FileState, LocalPath, Result, Track, Workspace, local_state};
use crate::store::layout::{kind, move_checked_file, move_new, preflight_creation};

impl Workspace {
    pub(super) fn moved_mirror(
        &self,
        track: &Track,
        container: &Container,
    ) -> Result<Option<LocalPath>> {
        if !track.mirrored {
            return Ok(None);
        }
        let target = self.destination(container)?;
        Ok((track.path != target).then_some(target))
    }

    pub(super) fn relocate(&self, track: &mut Track, target: &LocalPath) -> Result<()> {
        self.require_outside_bundle(target.parent().as_ref())?;
        self.check_local_target(target, Some(&track.container_id))?;
        let destination = self.layout.path(target)?;
        if kind(&destination)?.is_some() {
            return Err(super::occupied_path(&destination));
        }
        preflight_creation(&destination)?;
        require_move_clean(&local_state(&self.layout, track, true)?)?;
        let source = self.layout.path(&track.path)?;
        if let Some(expected) = track.snapshot.file_hash() {
            if !move_checked_file(&source, &destination, expected)? {
                return require_move_clean(&FileState::Modified);
            }
        } else {
            move_new(&source, &destination)?;
        }
        let old = std::mem::replace(&mut track.path, target.clone());
        if let Err(error) = self.db.relocate(&old, track) {
            move_new(&destination, &source)?;
            track.path = old;
            return Err(error);
        }
        Ok(())
    }
}

pub(super) fn require_move_clean(state: &FileState) -> Result<()> {
    let message = match state {
        FileState::Clean => return Ok(()),
        FileState::Missing => "本地原路径缺失，请恢复原路径或重新检出",
        _ => "内容已改变，请先提交或备份再移动",
    };
    Err(Error::LocalConflict(message.into()))
}
