mod rebuild;

pub(super) use rebuild::rebuild;

use std::{collections::HashMap, hash::Hash, path::Path};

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
                    retired_versions: current..first,
                };
                Ok(((), self.transact(&new_tx_id()?, &change)?))
            },
        )
    }
}

pub fn verify(store: &Store) -> Result<usize> {
    if !store.dirty_disks()?.is_empty() {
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
        (path.as_path(), result)
    });
    let archives = archives
        .par_iter()
        .map(|(disk, path)| (path.as_path(), store.verify_archive(disk, path)));
    let (live, archives) = rayon::join(|| verify_unique(live), || verify_unique(archives));
    let count = live? + archives?;
    crate::store::db::check_indexed_paths(&store.paths)?;
    Ok(count)
}

fn verify_unique<'a, Id: Eq + Hash + Send>(
    items: impl ParallelIterator<Item = (&'a Path, Result<(Id, usize)>)>,
) -> Result<usize> {
    let records: Vec<_> = items
        .inspect(|(path, result)| {
            if let Err(error) = result {
                tracing::error!(path = %path.display(), %error, "container verification failed");
            }
        })
        .collect();
    let mut paths = HashMap::new();
    let mut total = 0;
    for (path, result) in records {
        let (id, count) = result.map_err(|_| invalid("storage includes damaged containers"))?;
        if let Some(previous) = paths.insert(id, path) {
            return Err(invalid(format!(
                "duplicate storage ID at {} and {}",
                previous.display(),
                path.display()
            )));
        }
        total += count;
    }
    Ok(total)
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
