use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{Error, FolderMove, FolderPath, Result, TxId},
    store::StageGuard,
};

use super::{DiskKind, Store, copy_tree, entry_exists, rename_into};

impl Store {
    pub fn require_vacant_target(
        &self,
        to: &FolderPath,
        missing_ancestor: Option<&FolderPath>,
    ) -> Result<()> {
        if let Some(ancestor) = missing_ancestor
            && entry_exists(&self.paths.folder(ancestor))?
        {
            return Err(Error::TargetOccupied(format!(
                "target ancestor already exists on disk: {ancestor}"
            )));
        }
        if entry_exists(&self.paths.folder(to))? {
            return Err(Error::TargetOccupied(
                "target already exists on disk".into(),
            ));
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
    ) -> Result<PathBuf> {
        self.publish_staged_tree(to, tx)?;
        self.detach_source(from, tx)
    }

    pub(super) fn publish_staged_tree(&self, to: &FolderPath, tx: &TxId) -> Result<()> {
        let staged = self.paths.staged_tree(&self.paths.data_disk(to)?, tx);
        rename_into(&staged, &self.paths.folder(to))
    }

    pub(super) fn detach_source(&self, source: &FolderPath, tx: &TxId) -> Result<PathBuf> {
        let disk = self.paths.data_disk(source)?;
        let detached = self.paths.trash(DiskKind::Data, &disk, tx);
        rename_into(&self.paths.folder(source), &detached)?;
        Ok(detached)
    }
}
