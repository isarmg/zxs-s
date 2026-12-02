mod paths;
mod queries;
mod rebuild;
mod rows;
pub use paths::put_folder;
pub(crate) use rebuild::check_indexed_paths;
#[cfg(test)]
mod tests;

use std::{
    path::Path,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
};

use rusqlite::{Connection, Params, Transaction, params};

use crate::domain::{
    Change, Commit, Container, ContainerId, Detail, Error, Filter, FolderPath, Recycled, Result,
    Version, VersionNum, invalid,
};
use rows::json;

const REBUILD_SCHEMA: &str = "
DROP TABLE IF EXISTS main.versions; DROP TABLE IF EXISTS main.tags; DROP TABLE IF EXISTS main.containers;
DROP TABLE IF EXISTS main.folders; DROP TABLE IF EXISTS main.recycle_bin;
CREATE TABLE folders(path TEXT PRIMARY KEY, parent_key TEXT NOT NULL) STRICT;
CREATE INDEX folder_parent ON folders(parent_key,path);
CREATE TABLE containers(
    id TEXT PRIMARY KEY, folder TEXT NOT NULL, name TEXT NOT NULL,
    path_key TEXT GENERATED ALWAYS AS (folder||'/'||name) VIRTUAL NOT NULL UNIQUE,
    latest_blake3 TEXT NOT NULL, data TEXT NOT NULL
) STRICT;
CREATE INDEX by_folder ON containers(folder,name,id);
CREATE TABLE versions(
    id TEXT NOT NULL REFERENCES containers(id) ON UPDATE CASCADE ON DELETE CASCADE,
    version INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(id,version)
) STRICT;
CREATE TABLE tags(
    id TEXT NOT NULL REFERENCES containers(id) ON UPDATE CASCADE ON DELETE CASCADE,
    tag TEXT NOT NULL, PRIMARY KEY(id,tag)
) STRICT, WITHOUT ROWID;
CREATE INDEX by_tag ON tags(tag,id);
CREATE TABLE recycle_bin(id TEXT PRIMARY KEY, recycled_at INTEGER NOT NULL, recycle_disk TEXT NOT NULL, data TEXT NOT NULL) STRICT;
CREATE INDEX recycle_time ON recycle_bin(recycled_at DESC,id DESC);";

const FIND_CONTAINER: &str = "SELECT folder,name,latest_blake3,data,id FROM containers WHERE id=?1";
const FIND_PAYLOAD: &str = "SELECT c.folder,c.name,v.data FROM containers c LEFT JOIN versions v
    ON v.id=c.id AND v.version=?2 WHERE c.id=?1";
const FIND_VERSIONS: &str = "SELECT data FROM versions WHERE id=?1 ORDER BY version";
const FIND_RECYCLED: &str = "SELECT id,recycled_at,recycle_disk,data FROM recycle_bin WHERE id=?1";
const LIST_RECYCLED: &str = "SELECT id,recycled_at,recycle_disk,data FROM recycle_bin
    WHERE (recycled_at,id)<(?1,?2) ORDER BY recycled_at DESC,id DESC LIMIT ?3";
macro_rules! container_listing_sql {
    ($from:literal, $tag:literal) => {
        concat!(
            "WITH hits AS NOT MATERIALIZED (SELECT c.folder,c.name,c.latest_blake3,c.data,c.id FROM ",
            $from, " WHERE ", $tag, " AND (?6 IS NULL OR instr(c.name,?6)>0))",
            " SELECT * FROM hits WHERE folder=?4 AND ?1=?4 AND (name,id)>(?2,?3)",
            " UNION ALL SELECT * FROM hits WHERE (folder,name,id)>(max(?1,?8),?2,?3)",
            " AND folder<?9 AND folder<>?4 ORDER BY folder,name,id LIMIT ?7"
        )
    };
}
// Seek independently to the direct folder and to its descendants, skipping adjacent siblings.
const LIST_CONTAINERS: &str = container_listing_sql!(
    "containers AS c",
    "(?5 IS NULL OR EXISTS(SELECT 1 FROM tags WHERE id=c.id AND tag=?5))"
);
// Keep sparse tag matches in the outer loop even for a directory with many unrelated files.
const LIST_TAGGED_CONTAINERS: &str = container_listing_sql!(
    "tags AS t CROSS JOIN containers AS c ON c.id=t.id",
    "t.tag=?5"
);
const LIST_FOLDERS: &str = "SELECT path FROM folders WHERE parent_key=?1 ORDER BY path";
const LIST_DESCENDANTS: &str =
    "SELECT path FROM folders WHERE path>?1 AND path>=?2 AND path<?3 ORDER BY path";
const LOOKUP_CONTAINERS: &str = "
    SELECT folder,name,latest_blake3,data,id FROM containers
    WHERE id IN (SELECT value FROM json_each(?1))";
const SUBTREE_CONTAINERS: &str = "SELECT folder,name,latest_blake3,data,id FROM containers WHERE folder=?1
    UNION ALL SELECT folder,name,latest_blake3,data,id FROM containers WHERE folder>=?2 AND folder<?3
    ORDER BY folder,name,id";
const FOLDER_OCCUPIED: &str = "SELECT EXISTS(SELECT 1 FROM containers WHERE folder=?1)
    OR EXISTS(SELECT 1 FROM folders WHERE parent_key=?1)";
const LONGEST_PATH: &str = "SELECT max(n) FROM (
    SELECT max(length(CAST(path AS BLOB))) AS n FROM folders WHERE path=?1 OR (path>=?2 AND path<?3)
    UNION ALL SELECT max(length(CAST(path_key AS BLOB))) FROM containers
        WHERE path_key>=?2 AND path_key<?3)";

fn container_listing(read: &Connection, filter: &Filter, limit: usize) -> Result<&'static str> {
    // Let global tag searches sort a full page of hits, but keep the probe bounded.
    let max_candidates = filter.folder.as_ref().map_or(limit.clamp(64, 100), |_| 64);
    if let Some(tag) = &filter.tag
        && !read
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM tags WHERE tag=?1 LIMIT 1 OFFSET ?2)")?
            .query_row(params![tag.as_str(), max_candidates], |row| {
                row.get::<_, bool>(0)
            })?
    {
        return Ok(LIST_TAGGED_CONTAINERS);
    }
    Ok(LIST_CONTAINERS)
}

pub struct Db {
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    cursor: AtomicUsize,
}

impl Db {
    pub fn open(path: &Path) -> Result<(Self, bool)> {
        let setup = "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;";
        let writer = rows::open(path, setup)?;
        let empty = rows::index_empty(&writer)?;
        writer.execute_batch(
            "CREATE TABLE IF NOT EXISTS online_disks(snapshot TEXT PRIMARY KEY) STRICT;",
        )?;
        let readers = (0..8)
            .map(|_| rows::open(path, "PRAGMA query_only=ON;").map(Mutex::new))
            .collect::<Result<_>>()?;
        Ok((
            Self {
                writer: Mutex::new(writer),
                readers,
                cursor: AtomicUsize::new(0),
            },
            empty,
        ))
    }

    pub fn online_matches(&self, online: &str) -> Result<bool> {
        let db = self.read()?;
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_disks WHERE snapshot=?1)",
            [online],
            |r| r.get(0),
        )?)
    }

    pub fn write(&self, change: impl FnOnce(&Transaction<'_>) -> Result<()>) -> Result<()> {
        let writer = self.writer.lock().map_err(|_| Error::Recovery)?;
        write_index(&writer, change)
    }

    fn read(&self) -> Result<MutexGuard<'_, Connection>> {
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers
            .iter()
            .cycle()
            .skip(start)
            .take(self.readers.len())
            .find_map(|reader| reader.try_lock().ok())
            .map_or_else(
                || self.readers[start].lock().map_err(|_| Error::Recovery),
                Ok,
            )
    }
}

fn write_index(
    writer: &Connection,
    change: impl FnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<()> {
    let tx = writer.unchecked_transaction()?;
    change(&tx)?;
    tx.commit().map_err(Into::into)
}

fn execute(tx: &Transaction<'_>, sql: &str, parameters: impl Params) -> Result<()> {
    tx.prepare_cached(sql)?.execute(parameters)?;
    Ok(())
}

fn add_container(tx: &Transaction<'_>, c: &Container) -> Result<()> {
    paths::require_folder(tx, &c.folder)?;
    paths::container_slot(tx, &c.folder.child(&c.name)?, None)?;
    let sql = "INSERT INTO containers(id,folder,name,latest_blake3,data) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(id) DO NOTHING";
    let hash = c.latest_blake3.as_ref().ok_or(Error::Recovery)?;
    let parameters = params![
        c.id.as_str(),
        c.folder.as_str(),
        c.name.as_str(),
        hash.as_str(),
        rows::container_data(c)?
    ];
    let changed = tx.prepare_cached(sql)?.execute(parameters)?;
    if changed == 0 {
        return Err(invalid(format!("duplicate container ID {}", c.id)));
    }
    put_tags(tx, c)
}

fn put_tags(tx: &Transaction<'_>, c: &Container) -> Result<()> {
    let mut insert = tx.prepare_cached("INSERT INTO tags VALUES(?1,?2)")?;
    for tag in &c.tags {
        insert.execute([c.id.as_str(), tag.as_str()])?;
    }
    Ok(())
}

pub fn put_detail(tx: &Transaction<'_>, detail: &Detail) -> Result<()> {
    add_container(tx, &detail.container)?;
    put_versions(tx, detail)
}

fn put_versions(tx: &Transaction<'_>, detail: &Detail) -> Result<()> {
    detail
        .versions
        .iter()
        .try_for_each(|v| put_version(tx, &detail.container.id, v))
}

fn put_version(tx: &Transaction<'_>, id: &ContainerId, version: &Version) -> Result<()> {
    execute(
        tx,
        "INSERT INTO versions VALUES(?1,?2,?3) ON CONFLICT(id,version) DO UPDATE SET data=excluded.data",
        params![id.as_str(), version.number.get(), json(version)?],
    )
}

pub fn put_recycle(tx: &Transaction<'_>, entry: &Recycled) -> Result<()> {
    let sql = "INSERT INTO recycle_bin VALUES(?1,?2,?3,?4)";
    let parameters = params![
        entry.recycle.recycle_id.as_str(),
        entry.recycle.recycled_at,
        entry.recycle_disk.as_str(),
        json(&entry.container)?
    ];
    execute(tx, sql, parameters)
}

fn put_commit(tx: &Transaction<'_>, commit: &Commit) -> Result<()> {
    let c = &commit.container;
    if commit.version.number == VersionNum::FIRST {
        add_container(tx, c)?;
    } else {
        tx.prepare_cached("UPDATE containers SET latest_blake3=?1,data=?2 WHERE id=?3")?
            .execute(params![
                c.latest_blake3.as_ref().ok_or(Error::Recovery)?.as_str(),
                rows::container_data(c)?,
                c.id.as_str()
            ])?;
    }
    put_version(tx, &c.id, &commit.version)
}

fn remove_recycle(tx: &Transaction<'_>, entry: &Recycled) -> Result<()> {
    let sql = "DELETE FROM recycle_bin WHERE id=?1";
    execute(tx, sql, [entry.recycle.recycle_id.as_str()])
}

fn reidentify(tx: &Transaction<'_>, old: &ContainerId, new: &ContainerId) -> Result<()> {
    let ids = [new.as_str(), old.as_str()];
    update_container(tx, "UPDATE containers SET id=?1 WHERE id=?2", ids)
}

fn update_container(tx: &Transaction<'_>, sql: &str, parameters: impl Params) -> Result<()> {
    match tx.prepare_cached(sql)?.execute(parameters)? {
        1 => Ok(()),
        _ => Err(Error::Recovery),
    }
}

fn patch_container(
    tx: &Transaction<'_>,
    previous: &Container,
    container: &Container,
) -> Result<()> {
    let id = previous.id.as_str();
    if previous.tags != container.tags {
        update_container(
            tx,
            "UPDATE containers SET data=?1 WHERE id=?2",
            params![rows::container_data(container)?, id],
        )?;
        execute(tx, "DELETE FROM tags WHERE id=?1", [id])?;
        return put_tags(tx, container);
    }
    if previous.folder != container.folder {
        paths::require_folder(tx, &container.folder)?;
    }
    let sql = "UPDATE containers SET id=?1,folder=?2,name=?3 WHERE id=?4";
    update_container(
        tx,
        sql,
        [
            container.id.as_str(),
            container.folder.as_str(),
            container.name.as_str(),
            id,
        ],
    )
}

pub fn apply_change(tx: &Transaction<'_>, change: &Change) -> Result<()> {
    match change {
        Change::Publish { commit } => put_commit(tx, commit),
        Change::Patch {
            previous,
            container,
            ..
        } => patch_container(tx, previous, container),
        Change::Recycle { source, entries } => {
            remove_subtree(tx, source)?;
            entries.iter().try_for_each(|entry| put_recycle(tx, entry))
        }
        Change::Restore { entry, detail } => {
            remove_recycle(tx, entry)?;
            put_detail(tx, detail)
        }
        Change::Prune {
            container,
            first_retained_version,
        } => execute(
            tx,
            "DELETE FROM versions WHERE id=?1 AND version<?2",
            params![container.id.as_str(), first_retained_version.get()],
        ),
        Change::CreateFolder { folder } => {
            let parent = folder.parent().ok_or(Error::Recovery)?;
            paths::require_folder(tx, &parent)?;
            put_folder(tx, folder)
        }
        Change::MoveFolder {
            from,
            to,
            replacements,
        } => {
            paths::move_folder(tx, from, to)?;
            for (old, new) in replacements.iter().flatten() {
                reidentify(tx, old, new)?;
            }
            Ok(())
        }
        Change::Purge(entry) => remove_recycle(tx, entry),
        Change::DeleteFolder { folder } => {
            execute(tx, "DELETE FROM folders WHERE path=?1", [folder.as_str()])
        }
    }
}

fn remove_subtree(tx: &Transaction<'_>, source: &FolderPath) -> Result<()> {
    let key = source.as_str();
    let (start, end) = paths::descendants(key);
    let parameters = params![key, start, end];
    let items = "DELETE FROM containers WHERE path_key=?1 OR (path_key>=?2 AND path_key<?3)";
    let folders = "DELETE FROM folders WHERE path=?1 OR (path>=?2 AND path<?3)";
    execute(tx, items, parameters)?;
    execute(tx, folders, parameters)
}
