use std::{fs::File, io, path::PathBuf, sync::atomic::Ordering};

use crate::{
    domain::{Error, invalid},
    store::{discard_temp, remove_file, remove_tree_if_present, rename, sync, write_json_file},
};

use super::{Change, Db, Resource, Result, StageGuard, State, Store, TxId, db};

// Field order releases writes before recursively removing partial copies.
pub(super) struct Staged<P> {
    _permit: P,
    pub(super) stage: Option<StageGuard>,
}

impl<P> Staged<P> {
    pub(super) fn new(permit: P, stage: Option<StageGuard>) -> Self {
        Self {
            _permit: permit,
            stage,
        }
    }
}

pub(super) fn recover(store: &Store, db: &Db, rebuild: bool, indexed: bool) -> Result<()> {
    let dirty = store.dirty_disks()?;
    if !dirty.is_empty() {
        sync(&store.paths.inflight())?;
        for id in &dirty {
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
    if rebuild || !dirty.is_empty() || !db.online_matches(&online)? {
        super::maintenance::rebuild(store, db, indexed, &dirty, &online)?;
    }
    store.clean_stages()
}

impl State {
    pub(super) fn publish<T>(
        &self,
        permits: impl Sized,
        resources: &[Resource<'_>],
        operation: impl FnOnce() -> Result<(T, Option<PathBuf>)>,
    ) -> Result<T> {
        let result = (|| {
            let _lock = self.lock_resources(resources)?;
            operation()
        })();
        finish_publication(permits, result)
    }

    pub(super) fn transact(&self, tx_id: &TxId, change: &Change) -> Result<Option<PathBuf>> {
        let disks = self.store.publication_disks(change)?;
        let dirty = self.store.dirty_path(tx_id);
        let temp = dirty.with_extension("tmp");
        let enter_recovery = |stage: &str, error: &Error| {
            if !self.needs_recovery.swap(true, Ordering::AcqRel) {
                tracing::error!(%tx_id, stage, %error, "entering recovery mode");
            }
        };
        write_json_file(&temp, &disks).inspect_err(|error| {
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
        let retired = self
            .store
            .apply(tx_id, change)
            .inspect_err(|error| enter_recovery("apply_files", error))?;
        self.db
            .write(|tx| db::apply_change(tx, change))
            .inspect_err(|error| enter_recovery("update_index", error))?;
        remove_file(&dirty).inspect_err(|error| enter_recovery("clear_marker", error))?;
        Ok(retired)
    }
}

pub(super) fn finish_publication<T>(
    guards: impl Sized,
    result: Result<(T, Option<PathBuf>)>,
) -> Result<T> {
    // Release publication and path locks before recursive cleanup.
    drop(guards);
    let (value, retired) = result?;
    if let Some(path) = retired
        && let Err(error) = remove_tree_if_present(&path)
    {
        tracing::warn!(path = %path.display(), %error, "temporary storage cleanup deferred");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs, path::Path};

    use crate::{
        domain::{Error, FolderPath},
        store::DiskKind,
        test_support::TestDir,
    };

    use super::{Resource, Result, Staged, State};

    #[test]
    fn partial_preparation_releases_the_permit_before_its_stage() -> Result<()> {
        struct CheckOnRelease<'a>(&'a Path);
        impl Drop for CheckOnRelease<'_> {
            fn drop(&mut self) {
                assert!(self.0.is_dir());
            }
        }

        let root = TestDir::create()?;
        let store = root.store()?;
        let data = &store.paths.data_disks[0].name;
        let tx = super::super::new_tx_id()?;
        let path = store.paths.stage(DiskKind::Data, data, &tx);
        let writes = std::sync::Arc::new(super::super::writes::Writes::default());
        let id = crate::domain::ContainerId::parse("a".repeat(32))?;
        let prepare = || -> Result<()> {
            let permit = writes.admit(&id)?;
            let mut staged = Staged::new((permit, CheckOnRelease(&path)), None);
            staged.stage = Some(store.stage(DiskKind::Data, data, &tx)?);
            fs::create_dir(&path)?;
            Ok(())
        };
        assert!(
            matches!(prepare(), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert!(!path.exists());
        writes.require_idle(&id)
    }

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
        let config = TestDir::config(&store);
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
                    Ok((8, Some(staging.clone())))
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
