use std::{path::PathBuf, sync::atomic::Ordering};

use crate::{domain::Error, store::remove_tree_if_present};

use super::{Change, Resource, Result, State, TxId, db};

impl State {
    pub(super) fn publish<T>(
        &self,
        resources: &[Resource<'_>],
        operation: impl FnOnce() -> Result<(T, Option<PathBuf>)>,
    ) -> Result<T> {
        let (value, retired) = {
            let _lock = self.lock_resources(resources)?;
            operation()?
        };
        if let Some(path) = retired
            && let Err(error) = remove_tree_if_present(&path)
        {
            tracing::warn!(path = %path.display(), %error, "temporary storage cleanup deferred");
        }
        Ok(value)
    }

    pub(super) fn transact(&self, tx_id: &TxId, change: &Change<'_>) -> Result<Option<PathBuf>> {
        self.store.prepare_publication(tx_id, change)?;
        let enter_recovery = |stage: &str, error: &Error| {
            if !self.needs_recovery.swap(true, Ordering::AcqRel) {
                tracing::error!(%tx_id, stage, %error, "entering recovery mode");
            }
        };
        let retired = self
            .store
            .apply(tx_id, change)
            .inspect_err(|error| enter_recovery("apply_files", error))?;
        self.db
            .write(|tx| db::apply_change(tx, change))
            .inspect_err(|error| enter_recovery("update_index", error))?;
        Ok(retired)
    }
}
