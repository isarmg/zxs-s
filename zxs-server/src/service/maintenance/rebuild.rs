use std::{sync::mpsc, thread};

use rayon::prelude::*;

use crate::{
    domain::{Detail, DiskId, Error, Recycled, Result},
    store::{
        Store,
        db::{self, Db},
    },
};

enum Record {
    Container(Detail),
    Recycled(Recycled),
    Scanned(Result<()>),
}

pub(in crate::service) fn rebuild(
    store: &Store,
    db: &Db,
    indexed: bool,
    dirty: Option<&[DiskId]>,
    online: &str,
) -> Result<()> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths()?;
    let repair_roots: Vec<_> = store
        .paths
        .data_disks
        .iter()
        .filter(|d| dirty.unwrap_or_default().contains(&d.disk_id))
        .map(|d| store.paths.data.join(d.name.as_str()))
        .collect();
    let (send, receive) = mpsc::sync_channel(16);
    thread::scope(|scope| {
        let containers = &live.containers;
        let worker = scope.spawn(move || {
            let enqueue = |record| {
                send.send(record)
                    .map_err(|_| Error::Internal("index writer stopped"))
            };
            let result = containers
                .par_iter()
                .try_for_each(|path| {
                    let repair = repair_roots.iter().any(|root| path.starts_with(root));
                    enqueue(Record::Container(store.snapshot(path, repair)?))
                })
                .and_then(|()| {
                    archives.par_iter().try_for_each(|(disk, path)| {
                        enqueue(Record::Recycled(store.archive_snapshot(disk, path)?))
                    })
                });
            let _ = enqueue(Record::Scanned(result));
        });
        let result = db.rebuild(indexed.then_some(&store.paths), |tx| {
            tx.execute("DELETE FROM online_disks", [])?;
            tx.execute("INSERT INTO online_disks VALUES(?1)", [online])?;
            for folder in &live.folders {
                db::put_folder(tx, folder)?;
            }
            for record in &receive {
                match record {
                    Record::Container(detail) => db::put_detail(tx, &detail)?,
                    Record::Recycled(entry) => db::put_recycle(tx, &entry)?,
                    Record::Scanned(result) => return result,
                }
            }
            Err(Error::Internal("index scan ended before completion"))
        });
        drop(receive);
        worker
            .join()
            .map_err(|_| Error::Internal("index scan worker panicked"))?;
        result
    })
}
