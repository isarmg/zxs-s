mod rebuild;

pub(super) use rebuild::rebuild;

use std::{collections::HashMap, hash::Hash, path::Path};

use rayon::prelude::*;

use super::{
    Change, ContainerId, Error, Result, State, Store, invalid, new_tx_id,
    publication::finish_publication,
};

impl State {
    pub fn prune(&self, id: &ContainerId, request: crate::domain::Prune) -> Result<()> {
        let first = request.retain_from;
        if !(request.expected_first..=request.expected_latest).contains(&first) {
            return Err(invalid("invalid retained version boundary"));
        }
        self.healthy()?;
        // A writer may already hold the publication lock while syncing its data.
        self.writes.require_idle(id)?;
        let (container, guard) = self.locked_container(id)?;
        self.writes.require_idle(id)?;
        if container.latest_version != request.expected_latest {
            return Err(Error::VersionChanged(
                "container changed before prune".into(),
            ));
        }
        let current = self.store.retained(&container)?;
        if current == first {
            return Ok(());
        }
        if current != request.expected_first {
            return Err(Error::VersionChanged("retained boundary changed".into()));
        }
        let change = Change::Prune {
            container,
            retired_versions: current..first,
        };
        let retired = self.transact(&new_tx_id()?, &change)?;
        finish_publication(guard, Ok(((), retired)))
    }
}

pub fn verify(store: &Store) -> Result<usize> {
    if !store.pending()?.is_empty() {
        return Err(invalid(
            "run zxs rebuild-index to finish pending transactions before verify",
        ));
    }
    let live = store.live_tree()?;
    let archives = store.recycle_paths(&[])?;
    let live = live.containers.par_iter().map(|path| {
        let result = store
            .paths
            .container_location(path)
            .and_then(|_| Store::verify_versions(path))
            .map(|(id, count)| (id, None, count));
        (path.as_path(), result)
    });
    let archives = archives
        .par_iter()
        .map(|path| (path.as_path(), Store::verify_archive(path)));
    let records: Vec<_> = live
        .chain(archives)
        .inspect(|(path, result)| {
            if let Err(error) = result {
                tracing::error!(path = %path.display(), %error, "container verification failed");
            }
        })
        .collect();
    let mut containers = HashMap::new();
    let mut recycle_ids = HashMap::new();
    let mut total = 0;
    for (path, result) in records {
        let (id, archive, count) =
            result.map_err(|_| invalid("storage includes damaged containers"))?;
        record_id(&mut containers, id, path)?;
        if let Some(id) = archive {
            record_id(&mut recycle_ids, id, path)?;
        }
        total += count;
    }
    crate::store::db::check_indexed_paths(&store.paths)?;
    Ok(total)
}

fn record_id<'a, Id: Eq + Hash>(
    paths: &mut HashMap<Id, &'a Path>,
    id: Id,
    path: &'a Path,
) -> Result<()> {
    if let Some(previous) = paths.insert(id, path) {
        return Err(invalid(format!(
            "duplicate storage ID at {} and {}",
            previous.display(),
            path.display()
        )));
    }
    Ok(())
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
        fs::write(
            store.dirty_path(&tx),
            serde_json::to_vec(&change.pending()?)?,
        )?;
        assert!(
            matches!(verify(&store), Err(Error::Invalid(message)) if message.contains("rebuild-index"))
        );
        assert!(temporary.is_file() && store.dirty_path(&tx).is_file());
        Ok(())
    }
}
