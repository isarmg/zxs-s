use std::path::PathBuf;

use rusqlite::{Connection, OpenFlags, Row, Transaction};

use super::{Db, REBUILD_SCHEMA, rows, write_index};
use crate::{
    domain::{
        ArchivedContainer, Error, FileName, FolderPath, Pending, Result, Version, VersionNum,
        invalid,
    },
    store::{Layout, Store},
};

impl Db {
    pub fn rebuild(
        &self,
        compare: Option<(&Store, &[Pending])>,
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
            let duplicate: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM version_locations GROUP BY id HAVING count(*) > 1)",
                [],
                |row| row.get(0),
            )?;
            if duplicate {
                return Err(invalid(
                    "duplicate container ID in active storage or recycle bin",
                ));
            }
            compare.map_or(Ok(()), |(store, dirty)| {
                compare_indexed_paths(store, tx, Audit::Rebuild(dirty))
            })
        });
        let detached = compare.map_or(Ok(()), |_| {
            writer.execute_batch("DETACH DATABASE previous;")
        });
        result.and(detached.map_err(Error::from))
    }
}

#[derive(Clone, Copy)]
enum Audit<'a> {
    Present,
    Rebuild(&'a [Pending]),
}

const INDEXED_LIVE: &str = "SELECT folder,name,id FROM containers";
const MISSING_LIVE: &str = "SELECT c.folder,c.name,c.id FROM previous.containers c
    LEFT JOIN main.containers n ON n.id=c.id AND n.folder=c.folder AND n.name=c.name WHERE n.id IS NULL";
const INDEXED_ARCHIVES: &str = "SELECT id,recycled_at,data FROM recycle_bin";
const INDEXED_VERSIONS: &str =
    "SELECT p.dir,v.id,v.version,v.data FROM versions v JOIN version_locations p ON p.id=v.id";
const VERSION_DIFFERENCES: &str = "SELECT p.dir,v.id,v.version,v.data,n.data FROM previous.versions v
    JOIN main.version_locations p ON p.id=v.id LEFT JOIN main.versions n ON n.id=v.id AND n.version=v.version
    WHERE n.version IS NULL OR n.data<>v.data";
const MISSING_ARCHIVES: &str = "SELECT a.id,a.recycled_at,a.data,n.data FROM previous.recycle_bin a
    LEFT JOIN main.recycle_bin n ON n.id=a.id AND n.recycled_at=a.recycled_at
    WHERE n.id IS NULL OR n.data<>a.data";

pub(crate) fn check_indexed_paths(store: &Store) -> Result<()> {
    let path = store.paths.index();
    if path.try_exists()? {
        let index = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !rows::index_empty(&index)? {
            return compare_indexed_paths(store, &index, Audit::Present);
        }
    }
    Ok(())
}

fn compare_indexed_paths(store: &Store, index: &Connection, audit: Audit<'_>) -> Result<()> {
    let (live, versions, archives) = match audit {
        Audit::Present => (INDEXED_LIVE, INDEXED_VERSIONS, INDEXED_ARCHIVES),
        Audit::Rebuild(_) => (MISSING_LIVE, VERSION_DIFFERENCES, MISSING_ARCHIVES),
    };
    index
        .prepare(live)?
        .query_and_then([], |row| {
            let folder = FolderPath::parse(row.get::<_, String>(0)?)?;
            let name = FileName::parse(row.get::<_, String>(1)?)?;
            let path = store.paths.container_at(&folder, &name);
            if let Audit::Rebuild(dirty) = audit {
                let location = folder.child(&name)?;
                return ensure(dirty.iter().any(|p| p.covers(&location)), path);
            }
            let id: String = row.get(2)?;
            ensure(
                store
                    .container_meta(&path)
                    .is_ok_and(|meta| meta.id.as_str() == id),
                path,
            )
        })?
        .collect::<Result<()>>()?;
    index
        .prepare(versions)?
        .query_and_then([], |row| check_version(store, row, audit))?
        .collect::<Result<()>>()?;
    index
        .prepare(archives)?
        .query_and_then([], |row| check_archive(store, row, audit))?
        .collect::<Result<()>>()?;
    // A surviving container can gain a tail, but no operation puts a pruned prefix back.
    let schema = match audit {
        Audit::Present => "main",
        Audit::Rebuild(_) => "previous",
    };
    let floors = format!(
        "SELECT p.dir,(SELECT min(version) FROM {schema}.versions WHERE id=p.id) AS first
        FROM main.version_locations p WHERE first>1"
    );
    index
        .prepare(&floors)?
        .query_and_then([], |row| {
            let dir = store.paths.data.join(row.get::<_, String>(0)?);
            let first: u32 = row.get(1)?;
            let retired = Layout::version(&dir, VersionNum::new(first - 1)?);
            match store.require_directory(&retired) {
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
                Ok(()) => Err(Error::IncompleteHistory(retired)),
            }
        })?
        .collect()
}

fn check_version(store: &Store, row: &Row<'_>, audit: Audit<'_>) -> Result<()> {
    let directory = store.paths.data.join(row.get::<_, String>(0)?);
    let number = VersionNum::new(row.get(2)?)?;
    let path = Layout::version(&directory, number);
    let expected: Version = rows::decode_json(row, 3)?;
    let matched = match audit {
        Audit::Present => store
            .read_json::<Version>(&Layout::metadata(&path))
            .is_ok_and(|v| v == expected),
        Audit::Rebuild(dirty) if row.get_ref(4)? == rusqlite::types::ValueRef::Null => {
            let id: String = row.get(1)?;
            dirty.iter().any(|p| matches!(p, Pending::Prune { container_id, retired, .. } if container_id.as_str() == id && retired.contains(&number)))
        }
        Audit::Rebuild(dirty) => {
            rows::decode_json::<Version>(row, 4)? == expected
                || store
                    .paths
                    .folder_at(&directory)
                    .is_ok_and(|path| dirty.iter().any(|p| p.covers(&path)))
        }
    };
    ensure(matched, path)
}

fn check_archive(store: &Store, row: &Row<'_>, audit: Audit<'_>) -> Result<()> {
    let expected = rows::recycled(row)?;
    if let Audit::Rebuild(dirty) = audit
        && dirty
            .iter()
            .any(|p| p.covers_archive(&expected.recycle.recycle_id))
    {
        return Ok(());
    }
    let batch = store.paths.recycled_entry(&expected);
    if let Audit::Rebuild(_) = audit {
        let matched = row.get_ref(3)? != rusqlite::types::ValueRef::Null
            && rows::decode_json::<ArchivedContainer>(row, 3)? == expected.container;
        return ensure(matched, batch);
    }
    store.checked_archive(&expected).map(|_| ())
}

fn ensure(present: bool, path: PathBuf) -> Result<()> {
    present.then_some(()).ok_or(Error::IncompleteHistory(path))
}
