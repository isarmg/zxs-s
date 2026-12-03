use std::collections::HashSet;

use crate::{
    domain::{Pending, Result, invalid},
    store::{
        Store,
        db::{self, Db},
    },
};

pub(in crate::service) fn build_index(store: &Store, pending: &[Pending]) -> Result<Db> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths(pending)?;
    let db = Db::new()?;
    db.write(|tx| {
        let mut ids = HashSet::new();
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            let detail = store.snapshot(path)?;
            if !ids.insert(detail.container.id.clone()) {
                return Err(invalid(format!(
                    "duplicate container ID at {}",
                    path.display()
                )));
            }
            db::put_detail(tx, &detail)?;
        }
        for path in &archives {
            let (entry, versions) = store.archive_snapshot(path)?;
            if !ids.insert(entry.container.id.clone()) {
                return Err(invalid(format!(
                    "duplicate container ID at {}",
                    path.display()
                )));
            }
            db::put_recycle(tx, &entry)?;
            db::put_versions(tx, &entry.container.id, &versions)?;
        }
        Ok(())
    })?;
    Ok(db)
}
