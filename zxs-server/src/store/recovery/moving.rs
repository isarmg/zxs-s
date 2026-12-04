use std::path::{Path, PathBuf};

use crate::{
    domain::{Error, FolderMove, FolderPath, Result, TxId},
    store::StageGuard,
};

use super::{DiskKind, Store, copy_tree, entry_exists, rename_into};

impl Store {
    pub fn require_vacant_target(&self, to: &FolderPath) -> Result<()> {
        if entry_exists(&self.paths.folder(to))? {
            return Err(Error::TargetOccupied(format!(
                "target already exists on disk: {to}"
            )));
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
}

pub(super) fn publish_then_retire(
    staged: &Path,
    destination: &Path,
    source: &Path,
    retired: PathBuf,
) -> Result<PathBuf> {
    // The source remains in place until the destination and its parent are durable.
    rename_into(staged, destination)?;
    retire(source, retired)
}

pub(super) fn retire(source: &Path, retired: PathBuf) -> Result<PathBuf> {
    rename_into(source, &retired)?;
    Ok(retired)
}
