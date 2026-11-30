use std::{fs::File, io, path::PathBuf};

use crate::{
    domain::invalid,
    store::{remove_file, sync},
};

use super::{Change, Db, Detail, Error, Pending, Recycled, Result, State, Store, TxId, db};

#[derive(Clone, Copy)]
pub(super) enum Prepared<'a> {
    None,
    Restore(&'a Detail),
    Archives(&'a [Recycled]),
}

pub(super) fn recover(store: &Store, db: &Db, rebuild: bool, indexed: bool) -> Result<()> {
    let dirty = store.dirty_disks()?;
    if let Some(required) = &dirty {
        sync(&store.paths.inflight())?;
        for id in required {
            let (kind, disk) = store
                .paths
                .disks()
                .find(|(_, disk)| &disk.disk_id == id)
                .ok_or_else(|| invalid(format!("reconnect disk {id} before recovery")))?;
            let root = store.paths.disk_root(kind, &disk.name);
            rustix::fs::syncfs(File::open(root)?).map_err(io::Error::from)?;
        }
    }
    let online = serde_json::to_string(&(&store.paths.data_disks, &store.paths.recycle_disks))?;
    if rebuild || dirty.is_some() || !db.online_matches(&online)? {
        super::maintenance::rebuild(
            store,
            db,
            indexed && dirty.is_none(),
            dirty.as_deref(),
            &online,
        )?;
    }
    store.clean_stages()?;
    if dirty.is_some() {
        remove_file(&store.dirty_path())?;
    }
    Ok(())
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
        prepared: Prepared<'_>,
    ) -> Result<Vec<PathBuf>> {
        let pending = &Pending { tx_id, change };
        let (archives, restored): (&[Recycled], _) = match prepared {
            Prepared::None => (&[], None),
            Prepared::Restore(detail) => (&[], Some(detail)),
            Prepared::Archives(entries) => (entries, None),
        };
        self.store.prepare_pointer(&pending.change)?;
        self.mark_on_error(self.store.start(&pending.change, archives))?;
        self.mark_on_error((|| {
            let cleanup = self.store.apply(pending, archives)?;
            self.db
                .write(|tx| db::apply_change(tx, pending, restored, archives))?;
            remove_file(&self.store.dirty_path())?;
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
