use std::path::Path;

use super::{
    Container, Error, FileState, LocalPath, Result, Track, Workspace, inspect::verified_state,
};
use crate::store::layout::{Layout, kind, move_new, same_existing_path};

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
        let case_only = track.path.eq_ignore_case(target);
        let destination = self.layout.mirror_destination(&track.path, target)?;
        if !case_only && kind(&destination)?.is_some() {
            return Err(Error::LocalConflict(format!(
                "本地目标路径已存在 {}",
                destination.display()
            )));
        }
        require_move_clean(&verified_state(&self.layout, track)?)?;
        let source = self.layout.path(&track.path)?;
        let aliased = case_only
            && source.file_name() == destination.file_name()
            && same_existing_path(&destination, &source);
        if !aliased {
            move_path(&self.layout, &source, &destination, case_only)?;
        }
        let old = std::mem::replace(&mut track.path, target.clone());
        if let Err(error) = self.db.relocate(&old, track) {
            if !aliased {
                move_path(&self.layout, &destination, &source, case_only)?;
            }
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

fn move_path(layout: &Layout, from: &Path, to: &Path, case_only: bool) -> Result<()> {
    if case_only && to.try_exists()? {
        layout.rename_case(from, to)
    } else {
        move_new(from, to)
    }
}
