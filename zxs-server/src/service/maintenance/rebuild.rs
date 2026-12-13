use crate::{
    domain::Result,
    store::{
        Store,
        db::{self, Db},
    },
};

pub(in crate::service) fn rebuild(store: &Store) -> Result<Db> {
    let elapsed = super::super::benchmark_clock();
    let live = store.live_tree()?;
    let live_ns = elapsed();
    let archives = store.recycle_paths()?;
    let scanned = elapsed();
    let mut metadata_ns = 0;
    let db = Db::new()?;
    db.write(|tx| {
        for folder in &live.folders {
            db::put_folder(tx, folder)?;
        }
        for path in &live.containers {
            let start = elapsed();
            let detail = store.snapshot(path)?;
            metadata_ns += elapsed() - start;
            db::put_detail(tx, &detail)?;
        }
        for (disk, path) in &archives {
            let start = elapsed();
            let entry = store.archive_snapshot(disk, path)?;
            metadata_ns += elapsed() - start;
            db::put_recycle(tx, &entry)?;
        }
        Ok(())
    })?;
    if cfg!(feature = "perf-timings") {
        let index_ns = elapsed() - scanned - metadata_ns;
        tracing::info!(
            live_ns,
            archives_ns = scanned - live_ns,
            metadata_ns,
            index_ns,
            "zxs-rebuild"
        );
    }
    Ok(db)
}
