use std::path::PathBuf;

use rusqlite::{Connection, OpenFlags, Row, Transaction};

use super::{Db, REBUILD_SCHEMA, rows, write_index};
use crate::{
    domain::{
        ArchivedContainer, DiskId, DiskName, Error, FileName, FolderPath, Result, Version,
        VersionNum,
    },
    store::{
        DiskKind, Layout, Store,
        fs_ops::{container_meta, read_json},
    },
};

impl Db {
    pub fn rebuild(
        &self,
        compare: Option<(&Layout, &[DiskId])>,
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
            tx.execute_batch(REBUILD_SCHEMA)?;
            build(tx)?;
            compare.map_or(Ok(()), |(paths, dirty)| {
                compare_indexed_paths(paths, tx, Audit::Rebuild(dirty))
            })
        });
        let detached = compare.map_or(Ok(()), |_| {
            writer.execute_batch("DETACH DATABASE previous;")
        });
        result.and(detached.map_err(Error::from))
    }
}

/// How indexed paths are compared with the disks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Audit<'a> {
    /// Every indexed path must exist on an online disk.
    Present,
    /// A pending publication may have changed the formal paths on its recorded disks.
    Rebuild(&'a [DiskId]),
}

impl Audit<'_> {
    fn checks(self, paths: &Layout, kind: DiskKind, name: &DiskName) -> bool {
        paths.online_disk(kind, name).is_some_and(
            |disk| !matches!(self, Self::Rebuild(dirty) if dirty.contains(&disk.disk_id)),
        )
    }
}

// Check each container's identity once, then compare each immutable version record.
const INDEXED_VERSIONS: &str = "SELECT folder,name,NULL,id,NULL FROM containers
    UNION ALL SELECT c.folder,c.name,v.version,NULL,v.data FROM versions v JOIN containers c ON c.id=v.id";
const INDEXED_ARCHIVES: &str = "SELECT id,recycled_at,recycle_disk,data FROM recycle_bin";
const VERSION_DIFFERENCES: &str = "SELECT c.folder,c.name,v.version,NULL,v.data,nv.data
    FROM previous.versions v JOIN previous.containers c ON c.id=v.id
    LEFT JOIN main.containers n ON n.id=c.id AND n.folder=c.folder AND n.name=c.name
    LEFT JOIN main.versions nv ON nv.id=n.id AND nv.version=v.version
    WHERE nv.version IS NULL OR nv.data<>v.data";
const MISSING_ARCHIVES: &str = "SELECT a.id,a.recycled_at,a.recycle_disk,a.data,n.data FROM previous.recycle_bin a
    LEFT JOIN main.recycle_bin n ON n.id=a.id AND n.recycled_at=a.recycled_at AND n.recycle_disk=a.recycle_disk
    WHERE n.id IS NULL OR n.data<>a.data";

pub(crate) fn check_indexed_paths(paths: &Layout) -> Result<()> {
    let path = paths.index();
    if path.try_exists()? {
        let index = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !rows::index_empty(&index)? {
            return compare_indexed_paths(paths, &index, Audit::Present);
        }
    }
    Ok(())
}

fn compare_indexed_paths(paths: &Layout, index: &Connection, audit: Audit<'_>) -> Result<()> {
    let (versions, archives) = match audit {
        Audit::Present => (INDEXED_VERSIONS, INDEXED_ARCHIVES),
        Audit::Rebuild(_) => (VERSION_DIFFERENCES, MISSING_ARCHIVES),
    };
    let mut versions = index.prepare(versions)?;
    let rows = versions.query_and_then([], |row| check_version(paths, row, audit))?;
    rows.collect::<Result<()>>()?;
    let mut archives = index.prepare(archives)?;
    let rows = archives.query_and_then([], |row| check_archive(paths, row, audit))?;
    rows.collect()
}

fn check_version(paths: &Layout, row: &Row<'_>, audit: Audit<'_>) -> Result<()> {
    let folder = FolderPath::parse(row.get::<_, String>(0)?)?;
    if !audit.checks(paths, DiskKind::Data, &folder.disk()?) {
        return Ok(());
    }
    let name = FileName::parse(row.get::<_, String>(1)?)?;
    let path = paths.container_at(&folder, &name);
    if let Some(id) = row.get::<_, Option<String>>(3)? {
        let present = container_meta(&path).is_ok_and(|meta| meta.id.as_str() == id);
        return ensure(present, path);
    }
    let version = Layout::version(&path, VersionNum::new(row.get(2)?)?);
    let expected: Version = rows::decode_json(row, 4)?;
    let matched = match audit {
        Audit::Present => {
            read_json::<Version>(&Layout::metadata(&version)).is_ok_and(|actual| actual == expected)
        }
        Audit::Rebuild(_) => {
            row.get_ref(5)? != rusqlite::types::ValueRef::Null
                && rows::decode_json::<Version>(row, 5)? == expected
        }
    };
    ensure(matched, version)
}

fn check_archive(paths: &Layout, row: &Row<'_>, audit: Audit<'_>) -> Result<()> {
    let disk = DiskName::parse(row.get::<_, String>(2)?)?;
    if !audit.checks(paths, DiskKind::Recycle, &disk) {
        return Ok(());
    }
    let expected = rows::recycled(row)?;
    let batch = paths.recycled_entry(&expected);
    if let Audit::Rebuild(_) = audit {
        let matched = row.get_ref(4)? != rusqlite::types::ValueRef::Null
            && rows::decode_json::<ArchivedContainer>(row, 4)? == expected.container;
        return ensure(matched, batch);
    }
    Store::check_archive_summary(&expected, &batch)
}

fn ensure(present: bool, path: PathBuf) -> Result<()> {
    present.then_some(()).ok_or(Error::IncompleteHistory(path))
}
