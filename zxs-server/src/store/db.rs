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
    Change, Commit, Container, ContainerId, Detail, Error, Filter, FolderPath, Pending, Recycled,
    Result, Version, VersionNum, invalid,
};
use rows::json;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folders(path_key TEXT PRIMARY KEY, parent_key TEXT NOT NULL, path TEXT NOT NULL) STRICT;
CREATE INDEX IF NOT EXISTS folder_parent ON folders(parent_key,path_key);
CREATE TABLE IF NOT EXISTS containers(
    id TEXT PRIMARY KEY, folder TEXT NOT NULL, folder_key TEXT NOT NULL,
    name TEXT NOT NULL, name_key TEXT NOT NULL, path_key TEXT NOT NULL UNIQUE, latest_blake3 TEXT NOT NULL, data TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS by_folder_key ON containers(folder_key,name_key,id);
CREATE TABLE IF NOT EXISTS versions(
    id TEXT NOT NULL REFERENCES containers(id) ON DELETE CASCADE,
    version INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(id,version)
) STRICT;
CREATE TABLE IF NOT EXISTS tags(
    id TEXT NOT NULL REFERENCES containers(id) ON DELETE CASCADE,
    tag TEXT NOT NULL, PRIMARY KEY(id,tag)
) STRICT;
CREATE INDEX IF NOT EXISTS by_tag ON tags(tag,id);
CREATE TABLE IF NOT EXISTS recycle_bin(id TEXT PRIMARY KEY, recycled_at INTEGER NOT NULL, recycle_disk TEXT NOT NULL, data TEXT NOT NULL) STRICT;
CREATE INDEX IF NOT EXISTS recycle_time ON recycle_bin(recycled_at DESC,id DESC);";

const FIND_CONTAINER: &str = "SELECT folder,name,latest_blake3,data FROM containers WHERE id=?1";
const FIND_PAYLOAD: &str = "SELECT c.folder,c.name,v.data FROM containers c LEFT JOIN versions v
    ON v.id=c.id AND v.version=?2 WHERE c.id=?1";
const FIND_VERSIONS: &str = "SELECT data FROM versions WHERE id=?1 ORDER BY version";
const FIND_RECYCLED: &str = "SELECT data FROM recycle_bin WHERE id=?1";
const LIST_RECYCLED: &str = "SELECT data FROM recycle_bin WHERE (recycled_at,id)<(?1,?2) ORDER BY recycled_at DESC,id DESC LIMIT ?3";
macro_rules! container_listing_sql {
    ($from:literal, $tag:literal) => {
        concat!(
            "SELECT folder,name,latest_blake3,data FROM ",
            $from,
            " WHERE (folder_key,name_key,c.id)>(?1,?2,?3) AND folder_key<=?9",
            " AND (folder_key=?4 OR (folder_key>=?8 AND folder_key<?9)) AND ",
            $tag,
            " AND (?6 IS NULL OR instr(name_key,?6)>0) ORDER BY folder_key,name_key,c.id LIMIT ?7"
        )
    };
}
// The cursor supplies the lower index bound, and the separate upper bound ends the scan.
const LIST_CONTAINERS: &str = container_listing_sql!(
    "containers AS c",
    "(?5 IS NULL OR EXISTS(SELECT 1 FROM tags WHERE id=c.id AND tag=?5))"
);
const LIST_TAGGED_CONTAINERS: &str =
    container_listing_sql!("tags AS t JOIN containers AS c ON c.id=t.id", "t.tag=?5");
const LIST_FOLDERS: &str = "SELECT path FROM folders WHERE parent_key=?1 ORDER BY path_key";
const LIST_DESCENDANTS: &str =
    "SELECT path FROM folders WHERE path_key>?1 AND path_key>=?2 AND path_key<?3 ORDER BY path_key";
const LOOKUP_CONTAINERS: &str = "
    SELECT folder,name,latest_blake3,data FROM containers
    WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY folder_key,name_key,id";
const SUBTREE_CONTAINERS: &str = "SELECT folder,name,latest_blake3,data,folder_key,name_key,id FROM containers WHERE folder_key=?1
    UNION ALL SELECT folder,name,latest_blake3,data,folder_key,name_key,id FROM containers WHERE folder_key>=?2 AND folder_key<?3
    ORDER BY folder_key,name_key,id";
const FOLDER_OCCUPIED: &str = "SELECT EXISTS(SELECT 1 FROM containers WHERE folder_key=?1)
    OR EXISTS(SELECT 1 FROM folders WHERE path_key>=?2 AND path_key<?3)";
const LONGEST_PATH: &str = "SELECT max(n) FROM (
    SELECT max(length(CAST(path AS BLOB))) AS n FROM folders WHERE path_key=?1 OR (path_key>=?2 AND path_key<?3)
    UNION ALL SELECT max(length(CAST(folder||'/'||name AS BLOB))) FROM containers
        WHERE folder_key=?1 OR (folder_key>=?2 AND folder_key<?3))";

fn container_listing(read: &Connection, filter: &Filter, limit: usize) -> Result<&'static str> {
    // Let global tag searches sort a full page of hits, but keep the probe bounded.
    let max_candidates = filter.folder.as_ref().map_or(limit.clamp(64, 100), |_| 64);
    if let Some(tag) = &filter.tag
        && !read
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM tags WHERE tag=?1 LIMIT 1 OFFSET ?2)")?
            .query_row(params![tag, max_candidates], |row| row.get::<_, bool>(0))?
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

fn put_container(tx: &Transaction<'_>, c: &Container, update: bool) -> Result<()> {
    let path = c.folder.child(c.name.as_str())?;
    let changed = tx.prepare_cached("INSERT INTO containers VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
        ON CONFLICT(id) DO UPDATE SET folder=excluded.folder,folder_key=excluded.folder_key,
            name=excluded.name,name_key=excluded.name_key,path_key=excluded.path_key,latest_blake3=excluded.latest_blake3,data=excluded.data WHERE ?9")?
        .execute(params![c.id.as_str(), c.folder.as_str(), c.folder.key(), c.name.as_str(), c.name.key(), path.key(), c.latest_blake3.as_ref().ok_or(Error::Recovery)?.as_str(), rows::container_data(c)?, update])?;
    if changed == 0 {
        return Err(invalid(format!("duplicate container ID {}", c.id)));
    }
    Ok(())
}

fn put_tags(tx: &Transaction<'_>, c: &Container) -> Result<()> {
    let mut insert = tx.prepare_cached("INSERT INTO tags VALUES(?1,?2)")?;
    for tag in &c.tags {
        insert.execute([c.id.as_str(), tag])?;
    }
    Ok(())
}

fn add_container(tx: &Transaction<'_>, c: &Container, create_ancestors: bool) -> Result<()> {
    if create_ancestors {
        paths::put_ancestors(tx, &c.folder)?;
    } else {
        // Rebuild has already indexed all directories found on disk.
        paths::container_slot(tx, &c.folder.child(c.name.as_str())?, None)?;
    }
    put_container(tx, c, create_ancestors)?;
    put_tags(tx, c)
}

pub fn put_detail(tx: &Transaction<'_>, detail: &Detail) -> Result<()> {
    add_container(tx, &detail.container, false)?;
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
        json(entry)?
    ];
    execute(tx, sql, parameters)
}

fn put_commit(tx: &Transaction<'_>, commit: &Commit) -> Result<()> {
    let c = &commit.container;
    if commit.version.number == VersionNum::FIRST {
        add_container(tx, c, true)?;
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
    tx.execute_batch("PRAGMA defer_foreign_keys=ON")?;
    let ids = [new.as_str(), old.as_str()];
    execute(
        tx,
        "UPDATE containers SET id=?1,data=json_set(data,'$.container_id',?1) WHERE id=?2",
        ids,
    )?;
    execute(tx, "UPDATE versions SET id=?1 WHERE id=?2", ids)?;
    execute(tx, "UPDATE tags SET id=?1 WHERE id=?2", ids)
}

pub fn apply_change(
    tx: &Transaction<'_>,
    pending: &Pending,
    restored: Option<&Detail>,
    tree_entries: &[Recycled],
) -> Result<()> {
    match &pending.change {
        Change::Publish { commit } => put_commit(tx, commit),
        Change::Patch {
            previous,
            container,
            ..
        } => {
            if previous.id != container.id {
                reidentify(tx, &previous.id, &container.id)?;
            }
            if previous.folder != container.folder {
                paths::put_ancestors(tx, &container.folder)?;
            }
            put_container(tx, container, true)?;
            if previous.tags != container.tags {
                tx.prepare_cached("DELETE FROM tags WHERE id=?1")?
                    .execute([container.id.as_str()])?;
                put_tags(tx, container)?;
            }
            Ok(())
        }
        Change::Recycle { entry, .. } => {
            let sql = "DELETE FROM containers WHERE id=?1";
            execute(tx, sql, [entry.container.id.as_str()])?;
            put_recycle(tx, entry)
        }
        Change::RecycleTree { folder, .. } => {
            remove_subtree(tx, folder)?;
            tree_entries
                .iter()
                .try_for_each(|entry| put_recycle(tx, entry))
        }
        Change::Restore { entry, .. } => {
            let detail = restored.ok_or(Error::Recovery)?;
            remove_recycle(tx, entry)?;
            add_container(tx, &detail.container, true)?;
            put_versions(tx, detail)
        }
        Change::Prune {
            container,
            first_retained_version,
        } => execute(
            tx,
            "DELETE FROM versions WHERE id=?1 AND version<?2",
            params![container.id.as_str(), first_retained_version.get()],
        ),
        Change::CreateFolder { folder } => paths::put_ancestors(tx, folder),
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
        Change::Purge { entry } => remove_recycle(tx, entry),
        Change::PurgeAll => execute(tx, "DELETE FROM recycle_bin", []),
        Change::DeleteFolder { folder } => {
            execute(tx, "DELETE FROM folders WHERE path_key=?1", [folder.key()])
        }
    }
}

fn remove_subtree(tx: &Transaction<'_>, folder: &FolderPath) -> Result<()> {
    let key = folder.key();
    let (start, end) = paths::descendants(&key);
    let parameters = params![key, start, end];
    let items = "DELETE FROM containers WHERE folder_key=?1 OR (folder_key>=?2 AND folder_key<?3)";
    let folders = "DELETE FROM folders WHERE path_key=?1 OR (path_key>=?2 AND path_key<?3)";
    execute(tx, items, parameters)?;
    execute(tx, folders, parameters)
}
