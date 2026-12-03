use std::{fs::File, io, path::PathBuf, sync::atomic::Ordering};

use crate::{
    domain::Error,
    store::{discard_temp, remove_file, remove_tree_if_present, rename, sync, write_json_file},
};

use super::{Change, Db, Resource, Result, State, Store, TxId, db};

pub(super) fn recover(store: &Store, db: &Db, rebuild: bool, indexed: bool) -> Result<()> {
    let dirty = store.pending()?;
    if !dirty.is_empty() {
        sync(&store.paths.inflight())?;
        rustix::fs::syncfs(File::open(&store.paths.data)?).map_err(io::Error::from)?;
    }
    if rebuild || !dirty.is_empty() {
        super::maintenance::rebuild(store, db, indexed, &dirty)?;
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
        let config = TestDir::config();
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
