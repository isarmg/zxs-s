mod rebuild;

pub(super) use rebuild::rebuild;

use std::{collections::HashMap, hash::Hash, path::Path};

use rayon::prelude::*;

use super::{Result, Store, invalid};

pub fn verify(store: &Store) -> Result<usize> {
    let _data_disk_locks = store.lock_data_disks()?;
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

    use crate::{store::DiskKind, test_support::TestDir};

    use super::{Result, verify};

    #[test]
    fn verify_checks_only_published_data_and_leaves_staging_intact() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let disk = &store.paths.data_disks[0].name;
        let tx = crate::service::new_tx_id()?;
        let stage = store.paths.stage(DiskKind::Data, disk, &tx);
        fs::create_dir(&stage)?;
        let partial = stage.join("partial");
        fs::write(&partial, b"unfinished upload")?;
        assert_eq!(verify(&store)?, 0);
        assert_eq!(fs::read(partial)?, b"unfinished upload");
        Ok(())
    }
}
