use std::{path::PathBuf, sync::atomic::Ordering};

use crate::{domain::Error, store::remove_tree_if_present};

use super::{Change, Resource, Result, State, TxId, db};

impl State {
    /// Runs publication under the resource locks and attempts cleanup after releasing them.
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

    /// Applies disk and index changes while the caller holds the affected resource locks.
    pub(super) fn apply_and_index(
        &self,
        tx_id: &TxId,
        change: &Change<'_>,
    ) -> Result<Option<PathBuf>> {
        // Preparation only checks storage and writes temporary files. After it succeeds,
        // a file or index error requires a restart to rebuild the index from disk.
        self.store.prepare_publication(tx_id, change)?;
        let enter_recovery = |stage: &str, error: &Error| {
            if !self.needs_recovery.swap(true, Ordering::AcqRel) {
                tracing::error!(%tx_id, stage, %error, "entering recovery mode");
            }
        };
        let elapsed = super::benchmark_clock();
        let retired = self
            .store
            .apply_files(tx_id, change)
            .inspect_err(|error| enter_recovery("apply_files", error))?;
        let rename_ns = elapsed();
        self.db
            .write(|tx| db::apply_change(tx, change))
            .inspect_err(|error| enter_recovery("update_index", error))?;
        if cfg!(feature = "perf-timings") && matches!(change, Change::MoveFolder { .. }) {
            tracing::info!(
                rename_ns,
                update_ns = elapsed() - rename_ns,
                "zxs-folder-move"
            );
        }
        Ok(retired)
    }
}
