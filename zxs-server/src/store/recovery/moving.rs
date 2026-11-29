use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{Error, FolderMove, FolderPath, Result, TxId},
    store::StageGuard,
};

use super::{Store, copy_tree, entry_exists, relocate, require_directory};

impl Store {
    pub fn require_vacant_path(&self, to: &FolderPath) -> Result<()> {
        if entry_exists(&self.paths.folder(to))? {
            return Err(Error::Conflict("target already exists on disk".into()));
        }
        Ok(())
    }

    // Return a partial stage so the caller can release its write permit before cleanup.
    pub fn prepare_move(
        &self,
        FolderMove { from, to }: &FolderMove,
        tx: &TxId,
        verify: impl FnOnce(&Path) -> Result<()>,
    ) -> (Option<StageGuard>, Result<()>) {
        let mut stage = None;
        let prepared = (|| {
            let destination = self.paths.data_disk(to)?;
            if self.paths.data_disk(from)? == destination {
                return Ok(());
            }
            stage = Some(self.stage(&destination, tx)?);
            let source = self.paths.folder(from);
            let target = self.paths.staged_tree(&destination, tx);
            match copy_tree(&source, &target).and_then(|()| verify(&target)) {
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => {
                    Err(Error::Conflict("source changed during copy".into()))
                }
                result => result,
            }
        })();
        (stage, prepared)
    }

    pub(super) fn install_move(
        &self,
        from: &FolderPath,
        to: &FolderPath,
        tx: &TxId,
    ) -> Result<Option<PathBuf>> {
        let staged = self.paths.staged_tree(&self.paths.data_disk(to)?, tx);
        let target = self.paths.folder(to);
        relocate(
            &staged,
            &target,
            |path| require_directory(path, true),
            || self.detach_source(from, tx).map(Some),
        )
    }
}
