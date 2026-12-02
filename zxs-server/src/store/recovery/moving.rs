use std::path::PathBuf;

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

    pub fn copy_for_move(
        &self,
        FolderMove { from, to }: &FolderMove,
        tx: &TxId,
        stage: &mut Option<StageGuard>,
    ) -> Result<PathBuf> {
        let destination = self.paths.data_disk(to)?;
        let source_disk = self.paths.data_disk(from)?;
        self.require_disk(DiskKind::Data, &source_disk)?;
        *stage = Some(self.stage(DiskKind::Data, &destination, tx)?);
        let source = self.paths.folder(from);
        let target = self.paths.staged_tree(&destination, tx);
        copy_tree(&source, &target)?;
        Ok(target)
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
