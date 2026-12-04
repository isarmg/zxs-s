use crate::{
    domain::Result,
    store::{
        Store,
        db::{self, Db},
    },
};

pub(in crate::service) fn rebuild(store: &Store) -> Result<Db> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths()?;
    let db = Db::new()?;
    db.write(|tx| {
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            db::put_detail(tx, &store.snapshot(path)?)?;
        }
        for (disk, path) in &archives {
            db::put_recycle(tx, &store.archive_snapshot(disk, path)?)?;
        }
        Ok(())
    })?;
    Ok(db)
}
