use std::{io, sync::atomic::Ordering};

use crate::{
    domain::Error,
    store::{discard_stage, discard_temp, remove_file, rename, sync, write_json_file},
};

use super::{Change, Db, ResourceGuard, Result, State, Store, TxId, db, new_tx_id};

pub(super) fn recover(store: &Store, db: &Db, rebuild: bool, indexed: bool) -> Result<()> {
    let pending = store.pending()?;
    let mut dirty = Vec::new();
    if !pending.is_empty() {
        sync(&store.paths.inflight())?;
        store.sync_filesystem()?;
        for (tx, operation) in pending {
            store.resume_prune(&tx, &operation)?;
            dirty.push(operation);
        }
    }
    if rebuild || !dirty.is_empty() {
        super::maintenance::rebuild(store, db, &store.live_tree()?, indexed, &dirty)?;
    }
    store.clean_stages()
}

impl State {
    /// Only prune and purge detach files. A failed transaction leaves its staging for recovery.
    pub(super) fn retire(&self, guard: ResourceGuard<'_>, change: &Change) -> Result<()> {
        let tx = new_tx_id()?;
        self.transact(&tx, change)?;
        drop(guard);
        discard_stage(&self.store.paths.stage(&tx));
        Ok(())
    }

    pub(super) fn transact(&self, tx_id: &TxId, change: &Change) -> Result<()> {
        let dirty = self.store.dirty_path(tx_id);
        let temp = dirty.with_extension("tmp");
        let enter_recovery = |stage: &str, error: &Error| {
            if !self.needs_recovery.swap(true, Ordering::AcqRel) {
                tracing::error!(%tx_id, stage, %error, "entering recovery mode");
            }
        };
        write_json_file(&temp, &change.pending()?).inspect_err(|error| {
            // No published marker or data change exists yet. A full disk can be retried.
            if !matches!(error, Error::Io(e) if e.kind() == io::ErrorKind::StorageFull) {
                enter_recovery("stage_marker", error);
            }
            discard_temp(&temp);
        })?;
        self.store
            .prepare_publication(tx_id, change)
            .inspect_err(|_| discard_temp(&temp))?;
        rename(&temp, &dirty).inspect_err(|error| enter_recovery("publish_marker", error))?;
        self.store
            .apply(tx_id, change)
            .inspect_err(|error| enter_recovery("apply_files", error))?;
        self.db
            .write(|tx| db::apply_change(tx, change))
            .inspect_err(|error| enter_recovery("update_index", error))?;
        remove_file(&dirty).inspect_err(|error| enter_recovery("clear_marker", error))
    }
}
