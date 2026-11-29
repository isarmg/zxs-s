use std::{sync::mpsc, thread};

use rayon::prelude::*;

use crate::{
    domain::{Detail, Error, Recycled, Result},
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

pub(in crate::service) fn rebuild(store: &Store, db: &Db, indexed: bool) -> Result<()> {
    let live = store.live_tree()?;
    let archives = store.recycle_paths(None)?;
    let (send, receive) = mpsc::sync_channel(16);
    thread::scope(|scope| {
        let containers = &live.containers;
        let worker = scope.spawn(move || {
            let enqueue = |record| send.send(record).map_err(|_| Error::Recovery);
            let result = containers
                .par_iter()
                .try_for_each(|path| enqueue(Record::Container(store.snapshot(path)?)))
                .and_then(|()| {
                    archives.par_iter().try_for_each(|(disk, path)| {
                        enqueue(Record::Recycled(store.archive_snapshot(disk, path)?))
                    })
                });
            let _ = enqueue(Record::Scanned(result));
        });
        let result = db.rebuild(indexed.then_some(&store.paths), |tx| {
            for folder in &live.folders {
                db::put_folder(tx, folder)?;
            }
            loop {
                match receive.recv().map_err(|_| Error::Recovery)? {
                    Record::Container(detail) => db::put_detail(tx, &detail)?,
                    Record::Recycled(entry) => db::put_recycle(tx, &entry)?,
                    Record::Scanned(result) => return result,
                }
            }
        });
        drop(receive);
        worker.join().map_err(|_| Error::Recovery)?;
        result
    })
}
