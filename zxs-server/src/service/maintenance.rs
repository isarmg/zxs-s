mod rebuild;

pub(super) use rebuild::rebuild;

use std::path::Path;

use rayon::prelude::*;

use super::{Change, ContainerId, Error, Resource, Result, State, Store, invalid, new_tx_id};

impl State {
    pub fn prune(&self, id: &ContainerId, request: crate::domain::Prune) -> Result<()> {
        let first = request.retain_from;
        if !(request.expected_first..=request.expected_latest).contains(&first) {
            return Err(invalid("invalid retained version boundary"));
        }
        self.healthy()?;
        let before = self.container(id)?;
        // A writer may already hold the publication lock while syncing its data.
        self.writes.require_idle(id)?;
        let path = before.folder.child(&before.name)?;
        self.publish(
            (),
            &[Resource::Container(id), Resource::Path(&path)],
            || {
                let c = self.container(id)?;
                let changed = "container changed before prune";
                if c.folder != before.folder || c.name != before.name {
                    return Err(Error::PathChanged(changed.into()));
                }
                self.writes.require_idle(id)?;
                if c.latest_version != request.expected_latest {
                    return Err(Error::VersionChanged(changed.into()));
                }
                let current = self.store.retained(&c)?;
                if current == first {
                    return Ok(((), None));
                }
                if current != request.expected_first {
                    return Err(Error::VersionChanged("retained boundary changed".into()));
                }
                let change = Change::Prune {
                    container: c,
                    first_retained_version: first,
                };
                Ok(((), self.transact(&new_tx_id()?, &change)?))
            },
        )
    }
}

pub fn verify(store: &Store) -> Result<usize> {
    if store.dirty_disks()?.is_some() {
        return Err(invalid(
            "run zxs rebuild-index to finish pending transactions before verify",
        ));
    }
    let live = store.live_tree()?;
    let archives = store.recycle_paths()?;
    let live = live.containers.par_iter().map(|path| {
        let result = store
            .paths
            .container_location(path)
            .and_then(|_| Store::verify_versions(path));
        verify_count(path, result)
    });
    let archives = archives
        .par_iter()
        .map(|(disk, path)| verify_count(path, store.verify_archive(disk, path)));
    let count = live
        .chain(archives)
        .reduce(|| Some(0), |left, right| Some(left? + right?))
        .ok_or_else(|| invalid("storage includes damaged containers"))?;
    crate::store::db::check_indexed_paths(&store.paths)?;
    Ok(count)
}

fn verify_count(path: &Path, result: Result<usize>) -> Option<usize> {
    result
        .inspect_err(|error| {
            tracing::error!(path = %path.display(), %error, "container verification failed");
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        domain::{Error, FolderPath},
        test_support::TestDir,
    };

    use super::{Change, Result, verify};

    #[test]
    fn verify_keeps_unfinished_storage_and_reports_pending_transactions() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let temporary = store.paths.inflight().join("unpublished.tmp");
        fs::write(&temporary, b"partial")?;
        assert_eq!(verify(&store)?, 0);

        let change = Change::CreateFolder {
            folder: FolderPath::parse("/disk1/pending")?,
        };
        let tx = super::new_tx_id()?;
        store.mark_dirty(&tx, &store.publication_disks(&change)?)?;
        assert!(
            matches!(verify(&store), Err(Error::Invalid(message)) if message.contains("rebuild-index"))
        );
        assert!(temporary.is_file() && store.dirty_path(&tx).is_file());
        Ok(())
    }
}
