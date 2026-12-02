use std::{fs::File, io, path::PathBuf};

use crate::{
    domain::invalid,
    store::{remove_file, sync},
};

use super::{Change, Db, Resource, Result, State, Store, TxId, db};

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
    let online = serde_json::to_string(&(
        "raw-names-v1",
        &store.paths.data_disks,
        &store.paths.recycle_disks,
    ))?;
    if rebuild || dirty.is_some() || !db.online_matches(&online)? {
        super::maintenance::rebuild(
            store,
            db,
            indexed && dirty.is_none(),
            dirty.as_deref(),
            &online,
        )?;
    }
    store.clean_stages()
}

impl State {
    pub(super) fn publish<T>(
        &self,
        permits: impl Sized,
        resources: &[Resource<'_>],
        operation: impl FnOnce() -> Result<(T, Vec<PathBuf>)>,
    ) -> Result<T> {
        let result = (|| {
            let _lock = self.lock_resources(resources)?;
            operation()
        })();
        // Clean staging only after releasing publication and path locks.
        drop(permits);
        let (value, cleanup) = result?;
        Store::finish(cleanup);
        Ok(value)
    }

    pub(super) fn transact(&self, tx_id: &TxId, change: &Change) -> Result<Vec<PathBuf>> {
        self.store.prepare_publication(tx_id, change)?;
        self.mark_on_error(self.store.start(tx_id, change))?;
        self.mark_on_error((|| {
            let cleanup = self.store.apply(tx_id, change)?;
            self.db.write(|tx| db::apply_change(tx, change))?;
            remove_file(&self.store.dirty_path(tx_id))?;
            Ok(cleanup)
        })())
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs, net::SocketAddr, path::Path};

    use crate::{
        domain::{Error, FolderPath},
        store::Config,
        test_support::TestDir,
    };

    use super::{Resource, Result, State};

    struct ReleaseCheck<'a> {
        state: &'a State,
        resource: Resource<'a>,
        staging: &'a Path,
        released: &'a Cell<bool>,
    }

    impl Drop for ReleaseCheck<'_> {
        fn drop(&mut self) {
            assert!(!self.state.writes.held(self.resource));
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
        let folder = FolderPath::parse("/disk1/working")?;
        let resource = Resource::Path(&folder);
        for ready in [true, false] {
            let staging = root.0.join(format!("staging-{ready}"));
            fs::create_dir(&staging)?;
            let released = Cell::new(false);
            let permit = ReleaseCheck {
                state: &state,
                resource,
                staging: &staging,
                released: &released,
            };
            let result = state.publish(permit, &[resource], || {
                assert!(state.writes.held(resource));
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
