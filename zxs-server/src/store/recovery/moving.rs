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
    pub fn require_vacant_target(&self, to: &FolderPath) -> Result<()> {
        if entry_exists(&self.paths.folder(to))? {
            return Err(Error::TargetOccupied(
                "target already exists on disk".into(),
            ));
        }
        Ok(())
    }

    pub fn prepare_move(
        &self,
        FolderMove { from, to }: &FolderMove,
        tx: &TxId,
        stage: &mut Option<StageGuard>,
        verify: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let destination = self.paths.data_disk(to)?;
        let source_disk = self.paths.data_disk(from)?;
        if source_disk == destination {
            return Ok(());
        }
        self.require_disk(DiskKind::Data, &source_disk)?;
        *stage = Some(self.stage(DiskKind::Data, &destination, tx)?);
        let source = self.paths.folder(from);
        let target = self.paths.staged_tree(&destination, tx);
        match copy_tree(&source, &target).and_then(|()| verify(&target)) {
            Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => {
                Err(Error::Conflict("source changed during copy".into()))
            }
            result => result,
        }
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
