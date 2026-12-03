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
            db::put_detail(tx, &store.snapshot(path)?)?;
        }
        for path in &archives {
            let (entry, versions) = store.archive_snapshot(path)?;
            db::put_recycle(tx, &entry)?;
            db::put_versions(tx, &entry.container.id, &versions)?;
        }
        Ok(())
    })
}
