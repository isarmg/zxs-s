use crate::{
    domain::{DiskId, Result},
    store::{
        Store,
        db::{self, Db},
    },
};

pub(in crate::service) fn rebuild(
    store: &Store,
    db: &Db,
    indexed: bool,
    dirty: &[DiskId],
    online: &str,
) -> Result<()> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths()?;
    let repair_roots: Vec<_> = store
        .paths
        .data_disks
        .iter()
        .filter(|d| dirty.contains(&d.disk_id))
        .map(|d| store.paths.data.join(d.name.as_str()))
        .collect();
    db.rebuild(indexed.then_some((&store.paths, dirty)), |tx| {
        tx.execute("DELETE FROM online_disks", [])?;
        tx.execute("INSERT INTO online_disks VALUES(?1)", [online])?;
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            let repair = repair_roots.iter().any(|root| path.starts_with(root));
            db::put_detail(tx, &store.snapshot(path, repair)?)?;
        }
        for (disk, path) in &archives {
            db::put_recycle(tx, &store.archive_snapshot(disk, path)?)?;
        }
        Ok(())
    })
}
