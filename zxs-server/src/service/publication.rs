use std::{fs::File, io, path::PathBuf};

use crate::store::DiskKind;

use super::{
    Change, Db, Detail, Error, Pending, Recycled, Result, StageGuard, State, Store, TxId, db,
};

#[derive(Clone, Copy)]
pub(super) enum Prepared<'a> {
    None,
    Restore(&'a Detail),
    Archives(&'a [Recycled]),
}

pub(super) fn recover(store: &Store, db: &Db, rebuild: bool, indexed: bool) -> Result<()> {
    let pending = store.pending_changes()?;
    // The journal may be on a separate filesystem from the data and recycle disks.
    if !pending.is_empty() {
        File::open(store.paths.inflight())?.sync_all()?;
        // Make directories and renames left by the interrupted process durable before replay.
        for (kind, disks) in [
            (DiskKind::Data, &store.paths.data_disks),
            (DiskKind::Recycle, &store.paths.recycle_disks),
        ] {
            for disk in disks {
                let root = store.paths.disk_root(kind, &disk.name);
                rustix::fs::syncfs(File::open(root)?).map_err(io::Error::from)?;
            }
        }
    }
    for transaction in &pending {
        if let Err(error) = store.apply(transaction, None) {
            tracing::error!(tx_id = %transaction.tx_id, %error, "could not finish journaled transaction");
            return Err(error);
        }
    }
    if rebuild || !pending.is_empty() {
        super::maintenance::rebuild(store, db, indexed && pending.is_empty())?;
    }
    for transaction in &pending {
        store.end(transaction)?;
    }
    store.clean_stages()
}

impl State {
    pub(super) fn publish<T>(
        &self,
        permits: impl Sized,
        operation: impl FnOnce() -> Result<(T, Vec<PathBuf>)>,
    ) -> Result<T> {
        let result = (|| {
            let _lock = self.publication.write().map_err(|_| Error::Recovery)?;
            self.healthy()?;
            operation()
        })();
        // Clean staging only after releasing publication and path locks.
        drop(permits);
        let (value, cleanup) = result?;
        Store::finish(cleanup);
        Ok(value)
    }

    pub(super) fn transact(
        &self,
        tx_id: TxId,
        change: Change,
        stages: &mut [StageGuard],
        prepared: Prepared<'_>,
    ) -> Result<Vec<PathBuf>> {
        let pending = &Pending { tx_id, change };
        let (archives, restored) = match prepared {
            Prepared::None => (None, None),
            Prepared::Restore(detail) => (None, Some(detail)),
            Prepared::Archives(archives) => (Some(archives), None),
        };
        let mut metadata = self.store.prepare_metadata(pending, restored)?;
        let recorded = self.store.start(pending);
        if recorded.is_ok() || !matches!(self.store.journal(pending).try_exists(), Ok(false)) {
            for stage in stages.iter_mut().chain(metadata.iter_mut()) {
                stage.mark_journaled();
            }
            self.mark_on_error(recorded)?;
        } else {
            recorded?;
        }
        self.mark_on_error((|| {
            let mut cleanup = self.store.apply(pending, archives)?;
            self.db.write(|tx| {
                db::apply_change(tx, pending, restored, archives.unwrap_or_default())
            })?;
            self.store.end(pending)?;
            cleanup.extend(
                stages
                    .iter()
                    .chain(metadata.iter())
                    .map(|stage| stage.path.clone()),
            );
            Ok(cleanup)
        })())
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs, net::SocketAddr, path::Path};

    use crate::{store::Config, test_support::TestDir};

    use super::{Error, Result, State};

    struct ReleaseCheck<'a> {
        state: &'a State,
        staging: &'a Path,
        released: &'a Cell<bool>,
    }

    impl Drop for ReleaseCheck<'_> {
        fn drop(&mut self) {
            assert!(self.state.publication.try_write().is_ok());
            assert!(self.staging.is_dir());
            self.released.set(true);
        }
    }

    #[test]
    fn publication_releases_guards_before_removing_staging() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let config = Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            recycle_dir: store.paths.recycle.clone(),
            password_hash: String::new(),
            data_disks: store.paths.data_disks.clone(),
            recycle_disks: store.paths.recycle_disks.clone(),
        };
        let lock = store.lock()?;
        let state = State::open(store, config, lock, true)?;
        for ready in [true, false] {
            let staging = root.0.join(format!("staging-{ready}"));
            fs::create_dir(&staging)?;
            let released = Cell::new(false);
            let permit = ReleaseCheck {
                state: &state,
                staging: &staging,
                released: &released,
            };
            let result = state.publish(permit, || {
                assert!(state.publication.try_read().is_err());
                assert!(!released.get());
                if ready {
                    Ok((8, vec![staging.clone()]))
                } else {
                    Err(Error::Conflict("prepared change was rejected".into()))
                }
            });
            assert!(released.get());
            assert_eq!(staging.exists(), !ready);
            if ready {
                assert_eq!(result?, 8);
            } else {
                assert!(matches!(result, Err(Error::Conflict(_))));
            }
        }
        Ok(())
    }
}
