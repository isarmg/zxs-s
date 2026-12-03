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
    live: &crate::store::Tree,
    indexed: bool,
    dirty: &[crate::domain::Pending],
) -> Result<()> {
    let archives = store.recycle_paths(dirty)?;
    db.rebuild(indexed.then_some((store, dirty)), |tx| {
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            let logical = store.paths.folder_at(path)?;
            let repair = dirty.iter().any(|record| record.covers(&logical));
            db::put_detail(tx, &store.snapshot(path, repair)?)?;
        }
        for path in &archives {
            db::put_recycle(tx, &store.archive_snapshot(path)?)?;
        }
        Ok(())
    })
}
