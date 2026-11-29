use std::path::Path;

use crate::domain::{Change, Container, Detail, Error, Pending, Result, TxId, VersionNum};
use crate::store::{
    StageGuard,
    fs_ops::{atomic_json, container_meta},
};

use super::{Layout, Store, rename};

impl Store {
    pub fn prepare_metadata(
        &self,
        pending: &Pending,
        restored: Option<&Detail>,
    ) -> Result<Option<StageGuard>> {
        let retained = |container: &Container| {
            container_meta(&self.paths.container(container)).map(|meta| meta.first_retained_version)
        };
        let (container, first) = match &pending.change {
            Change::Publish { commit } if commit.version.number == VersionNum::FIRST => {
                (&commit.container, VersionNum::FIRST)
            }
            Change::Publish { commit } => (&commit.container, retained(&commit.container)?),
            Change::Patch {
                previous,
                container,
                ..
            } => (container, retained(previous)?),
            Change::Restore { container, .. } => {
                let version = restored
                    .and_then(|detail| detail.versions.first())
                    .ok_or(Error::Recovery)?;
                (container, version.number)
            }
            Change::Prune {
                container,
                first_retained_version,
            } => (container, *first_retained_version),
            _ => return Ok(None),
        };
        let tx = &pending.tx_id;
        let disk = self.paths.data_disk(&container.folder)?;
        let guard = match &pending.change {
            Change::Patch { staged: false, .. } | Change::Prune { .. } => {
                Some(self.stage(&disk, tx)?)
            }
            _ => None,
        };
        let path = match &pending.change {
            Change::Patch { staged: true, .. } | Change::Restore { .. } => {
                Layout::metadata(&self.paths.staged_tree(&disk, tx))
            }
            _ => self.paths.prepared_metadata(&disk, tx),
        };
        atomic_json(&path, &container.metadata(first))?;
        Ok(guard)
    }

    pub(super) fn install_metadata(
        &self,
        destination: &Path,
        container: &Container,
        tx: &TxId,
    ) -> Result<()> {
        let metadata = Layout::metadata(destination);
        let staged = self.paths.prepared_metadata(&container.folder.disk()?, tx);
        if staged.try_exists()? {
            rename(&staged, &metadata)?;
        }
        Self::check_metadata(destination, container)
    }

    pub(super) fn check_metadata(destination: &Path, container: &Container) -> Result<()> {
        let installed = container_meta(destination)?;
        if installed != container.metadata(installed.first_retained_version) {
            return Err(Error::Recovery);
        }
        Ok(())
    }
}
