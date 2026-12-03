use crate::{
    domain::Result,
    store::{
        Store,
        db::{self, Db},
    },
};

pub(in crate::service) fn rebuild(
    store: &Store,
    db: &Db,
    indexed: bool,
    dirty: &[crate::domain::Pending],
) -> Result<()> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths(dirty)?;
    db.rebuild(indexed.then_some((&store.paths, dirty)), |tx| {
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            let logical = store.paths.folder_at(path)?;
            let repair = dirty.iter().any(|record| record.covers(&logical));
            db::put_detail(tx, &store.snapshot(path, repair)?)?;
        }
        for path in &archives {
            db::put_recycle(tx, &Store::archive_snapshot(path)?)?;
        }
        Ok(())
    })
}
