use std::{collections::HashSet, fs, path::PathBuf};

use rusqlite::{Connection, OpenFlags, Row, Transaction};

use super::{Db, SCHEMA, rows, write_index};
use crate::{
    domain::{
        DiskName, Error, FileName, FolderPath, RecycleId, RecycleInfo, Recycled, Result, VersionNum,
    },
    store::{Layout, fs_ops::container_meta},
};

impl Db {
    pub fn rebuild(
        &self,
        compare: Option<&Layout>,
        build: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let writer = self.writer.lock().map_err(|_| Error::Recovery)?;
        if compare.is_some() {
            // The separate WAL reader sees the previous commit during the rebuild.
            writer.execute_batch(
                "ATTACH DATABASE (SELECT file FROM pragma_database_list WHERE name='main') AS previous;",
            )?;
        }
        let result = write_index(&writer, |tx| {
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(
                "DELETE FROM versions; DELETE FROM tags; DELETE FROM containers;
                 DELETE FROM folders; DELETE FROM recycle_bin;",
            )?;
            build(tx)?;
            compare.map_or(Ok(()), |paths| compare_indexed_paths(paths, tx, true))
        });
        let detached = compare.map_or(Ok(()), |_| {
            writer.execute_batch("DETACH DATABASE previous;")
        });
        result.and(detached.map_err(Error::from))
    }

    pub fn check_purge(&self, paths: &Layout, entries: &[Recycled]) -> Result<()> {
        let batches = entries.iter().map(|entry| paths.recycled_entry(entry));
        let planned: HashSet<_> = batches.collect();
        check_archives(paths, &*self.read()?, INDEXED_ARCHIVES, |batch| {
            let present = planned.contains(&batch);
            present.then_some(()).ok_or(Error::IncompleteHistory(batch))
        })
    }
}

// Check each container's identity once, then check each indexed version directory.
const INDEXED_VERSIONS: &str = "SELECT folder,name,NULL,id FROM containers
    UNION ALL SELECT c.folder,c.name,v.version,NULL FROM versions v JOIN containers c ON c.id=v.id";
const INDEXED_ARCHIVES: &str = "SELECT id,recycled_at,recycle_disk FROM recycle_bin";
const MISSING_VERSIONS: &str = "SELECT c.folder,c.name,v.version,NULL
    FROM previous.versions v JOIN previous.containers c ON c.id=v.id
    LEFT JOIN main.containers n ON n.id=c.id AND n.path_key=c.path_key AND n.folder=c.folder AND n.name=c.name
    LEFT JOIN main.versions nv ON nv.id=n.id AND nv.version=v.version WHERE nv.version IS NULL";
const MISSING_ARCHIVES: &str = "SELECT a.id,a.recycled_at,a.recycle_disk FROM previous.recycle_bin a
    LEFT JOIN main.recycle_bin n ON n.id=a.id AND n.recycled_at=a.recycled_at AND n.recycle_disk=a.recycle_disk
    WHERE n.id IS NULL";

pub(crate) fn check_indexed_paths(paths: &Layout) -> Result<()> {
    let path = paths.index();
    if path.try_exists()? {
        let index = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !rows::index_empty(&index)? {
            return compare_indexed_paths(paths, &index, false);
        }
    }
    Ok(())
}

fn compare_indexed_paths(paths: &Layout, index: &Connection, rebuilding: bool) -> Result<()> {
    let (versions, archives) = if rebuilding {
        (MISSING_VERSIONS, MISSING_ARCHIVES)
    } else {
        (INDEXED_VERSIONS, INDEXED_ARCHIVES)
    };
    let mut versions = index.prepare(versions)?;
    let rows = versions.query_and_then([], |row| check_version(paths, row, rebuilding))?;
    rows.collect::<Result<()>>()?;
    check_archives(paths, index, archives, |batch| {
        check_path(Layout::metadata(&batch), rebuilding, fs::Metadata::is_file)
    })
}

fn check_version(paths: &Layout, row: &Row<'_>, rebuilding: bool) -> Result<()> {
    let folder = FolderPath::parse(row.get::<_, String>(0)?)?;
    let disk = folder.disk()?;
    if !paths.data_disks.iter().any(|online| online.name == disk) {
        return Ok(());
    }
    let name = FileName::parse(row.get::<_, String>(1)?)?;
    let path = paths.container_at(&folder, &name);
    if let Some(id) = row.get::<_, Option<String>>(3)? {
        let present = container_meta(&path).is_ok_and(|meta| meta.id.as_str() == id);
        return present.then_some(()).ok_or(Error::IncompleteHistory(path));
    }
    let version = Layout::version(&path, VersionNum::new(row.get(2)?)?);
    check_path(version, rebuilding, fs::Metadata::is_dir)
}

fn check_archives(
    paths: &Layout,
    index: &Connection,
    sql: &str,
    check: impl Fn(PathBuf) -> Result<()>,
) -> Result<()> {
    let mut query = index.prepare(sql)?;
    let rows = query.query_and_then([], |row| {
        let disk = DiskName::parse(row.get::<_, String>(2)?)?;
        if !paths.recycle_disks.iter().any(|online| online.name == disk) {
            return Ok(());
        }
        let recycle = RecycleInfo {
            recycle_id: RecycleId::parse(row.get::<_, String>(0)?)?,
            recycled_at: row.get(1)?,
        };
        check(paths.recycle_batch(&disk, &recycle))
    })?;
    rows.collect()
}

fn check_path(path: PathBuf, rebuilding: bool, matches: fn(&fs::Metadata) -> bool) -> Result<()> {
    let present = !rebuilding && fs::symlink_metadata(&path).as_ref().is_ok_and(matches);
    present.then_some(()).ok_or(Error::IncompleteHistory(path))
}
