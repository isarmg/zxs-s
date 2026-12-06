mod paths;
mod queries;
mod rows;
pub use paths::put_folder;
#[cfg(test)]
mod tests;

use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, Params, Transaction, params};

use crate::domain::{
    Change, Commit, Container, ContainerId, Detail, Error, Filter, Recycled, Result, Version,
    VersionNum, invalid,
};
use rows::json;

const SCHEMA: &str = "
CREATE TABLE folders(path TEXT PRIMARY KEY, parent_key TEXT NOT NULL) STRICT;
CREATE INDEX folder_parent ON folders(parent_key,path);
CREATE TABLE containers(
    id TEXT PRIMARY KEY, folder TEXT NOT NULL, name TEXT NOT NULL,
    path_key TEXT GENERATED ALWAYS AS (folder||'/'||name) VIRTUAL NOT NULL UNIQUE,
    data TEXT NOT NULL
) STRICT;
CREATE INDEX by_folder ON containers(folder,name);
CREATE TABLE versions(
    id TEXT NOT NULL REFERENCES containers(id) ON UPDATE CASCADE ON DELETE CASCADE,
    version INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(id,version)
) STRICT, WITHOUT ROWID;
CREATE TABLE tags(
    id TEXT NOT NULL REFERENCES containers(id) ON UPDATE CASCADE ON DELETE CASCADE,
    tag TEXT NOT NULL, PRIMARY KEY(id,tag)
) STRICT, WITHOUT ROWID;
CREATE INDEX by_tag ON tags(tag,id);
CREATE TABLE recycle_bin(id TEXT PRIMARY KEY, recycled_at INTEGER NOT NULL, recycle_disk TEXT NOT NULL, data TEXT NOT NULL) STRICT;
CREATE INDEX recycle_time ON recycle_bin(recycled_at DESC,id DESC);";

const FIND_CONTAINER: &str = "SELECT folder,name,data,id FROM containers WHERE id=?1";
const FIND_PAYLOAD: &str =
    "SELECT c.folder,c.name,v.version,v.data FROM containers c LEFT JOIN versions v
    ON v.id=c.id AND v.version=?2 WHERE c.id=?1";
const FIND_VERSIONS: &str = "SELECT version,data FROM versions WHERE id=?1 ORDER BY version";
const FIND_RECYCLED: &str = "SELECT id,recycled_at,recycle_disk,data FROM recycle_bin WHERE id=?1";
const LIST_RECYCLED: &str = "SELECT id,recycled_at,recycle_disk,data FROM recycle_bin
    WHERE (recycled_at,id)<(?1,?2) ORDER BY recycled_at DESC,id DESC LIMIT ?3";
macro_rules! container_listing_sql {
    ($from:literal, $tag:literal) => {
        (
            container_listing_sql!($from, $tag, "c.folder=?1 AND c.name>?2", "c.name"),
            container_listing_sql!($from, $tag, "c.path_key>?1 AND c.path_key<?2", "c.path_key"),
        )
    };
    ($from:literal, $tag:literal, $scope:literal, $order:literal) => {
        concat!(
            "SELECT c.folder,c.name,c.data,c.id FROM ",
            $from,
            " WHERE ",
            $scope,
            " AND ",
            $tag,
            " AND (?4 IS NULL OR instr(c.name,?4)>0)",
            " ORDER BY ",
            $order,
            " LIMIT ?5"
        )
    };
}
// Each scope seeks directly into its own index, even if a direct folder has many descendants.
const LIST_CONTAINERS: (&str, &str) = container_listing_sql!(
    "containers AS c",
    "(?3 IS NULL OR EXISTS(SELECT 1 FROM tags WHERE id=c.id AND tag=?3))"
);
// Keep sparse tag matches in the outer loop even for a directory with many unrelated files.
const LIST_TAGGED_CONTAINERS: (&str, &str) = container_listing_sql!(
    "tags AS t CROSS JOIN containers AS c ON c.id=t.id",
    "t.tag=?3"
);
const LIST_FOLDERS: &str = "SELECT path FROM folders WHERE parent_key=?1 ORDER BY path";
const LIST_DESCENDANTS: &str = "SELECT path FROM folders WHERE path>?1 AND path<?2 ORDER BY path";
const LOOKUP_CONTAINERS: &str = "
    SELECT folder,name,data,id FROM containers
    WHERE id IN (SELECT value FROM json_each(?1))";
const FOLDER_OCCUPIED: &str = "SELECT EXISTS(SELECT 1 FROM containers WHERE folder=?1)
    OR EXISTS(SELECT 1 FROM folders WHERE parent_key=?1)";
const LONGEST_PATH: &str = "SELECT max(n) FROM (
    SELECT max(length(CAST(path AS BLOB))) AS n FROM folders WHERE path=?1 OR (path>=?2 AND path<?3)
    UNION ALL SELECT max(length(CAST(path_key AS BLOB))) FROM containers
        WHERE path_key>=?2 AND path_key<?3)";

fn container_listing(
    read: &Connection,
    filter: &Filter,
    limit: usize,
    direct: bool,
) -> Result<&'static str> {
    // Let global tag searches sort a full page of hits, but keep the probe bounded.
    let max_candidates = filter.folder.as_ref().map_or(limit.clamp(64, 100), |_| 64);
    let (folder, subtree) = if let Some(tag) = &filter.tag
        && !read
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM tags WHERE tag=?1 LIMIT 1 OFFSET ?2)")?
            .query_row(params![tag.as_str(), max_candidates], |row| {
                row.get::<_, bool>(0)
            })? {
        LIST_TAGGED_CONTAINERS
    } else {
        LIST_CONTAINERS
    };
    Ok(if direct { folder } else { subtree })
}

pub struct Db {
    connection: Mutex<Connection>,
}

impl Db {
    pub fn new() -> Result<Self> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    pub fn write(&self, change: impl FnOnce(&Transaction<'_>) -> Result<()>) -> Result<()> {
        let mut connection = self.lock()?;
        write_index(&mut connection, change)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(|_| Error::Recovery)
    }
}

fn write_index(
    connection: &mut Connection,
    change: impl FnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<()> {
    let tx = connection.transaction()?;
    change(&tx)?;
    tx.commit().map_err(Into::into)
}

fn execute(tx: &Transaction<'_>, sql: &str, parameters: impl Params) -> Result<()> {
    tx.prepare_cached(sql)?.execute(parameters)?;
    Ok(())
}

fn add_container(tx: &Transaction<'_>, c: &Container) -> Result<()> {
    paths::require_folder(tx, &c.folder)?;
    paths::container_slot(tx, &c.folder.child(&c.name)?)?;
    let sql = "INSERT INTO containers(id,folder,name,data) VALUES(?1,?2,?3,?4)
        ON CONFLICT(id) DO NOTHING";
    let parameters = params![
        c.id.as_str(),
        c.folder.as_str(),
        c.name.as_str(),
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
        "INSERT INTO versions VALUES(?1,?2,?3)",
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
        update_summary(tx, c)?;
    }
    put_version(tx, &c.id, &commit.version)
}

fn remove_recycle(tx: &Transaction<'_>, entry: &Recycled) -> Result<()> {
    let sql = "DELETE FROM recycle_bin WHERE id=?1";
    execute(tx, sql, [entry.recycle.recycle_id.as_str()])
}

fn change_container_row(tx: &Transaction<'_>, sql: &str, parameters: impl Params) -> Result<()> {
    match tx.prepare_cached(sql)?.execute(parameters)? {
        1 => Ok(()),
        _ => Err(Error::Recovery),
    }
}

fn update_summary(tx: &Transaction<'_>, container: &Container) -> Result<()> {
    change_container_row(
        tx,
        "UPDATE containers SET data=?1 WHERE id=?2",
        params![rows::container_data(container)?, container.id.as_str()],
    )
}

fn update_tags(tx: &Transaction<'_>, container: &Container) -> Result<()> {
    update_summary(tx, container)?;
    execute(tx, "DELETE FROM tags WHERE id=?1", [container.id.as_str()])?;
    put_tags(tx, container)
}

fn move_container(tx: &Transaction<'_>, previous: &Container, container: &Container) -> Result<()> {
    if previous.folder != container.folder {
        paths::require_folder(tx, &container.folder)?;
    }
    let sql = "UPDATE containers SET id=?1,folder=?2,name=?3 WHERE id=?4";
    change_container_row(
        tx,
        sql,
        [
            container.id.as_str(),
            container.folder.as_str(),
            container.name.as_str(),
            previous.id.as_str(),
        ],
    )
}

pub fn apply_change(tx: &Transaction<'_>, change: &Change<'_>) -> Result<()> {
    match change {
        Change::Publish { commit } => put_commit(tx, commit),
        Change::UpdateTags(container) => update_tags(tx, container),
        Change::MoveContainer {
            previous,
            container,
        } => move_container(tx, previous, container),
        Change::Recycle { source, entry } => {
            change_container_row(
                tx,
                "DELETE FROM containers WHERE id=?1 AND path_key=?2",
                [entry.container.id.as_str(), source.as_str()],
            )?;
            put_recycle(tx, entry)
        }
        Change::Restore { entry, detail } => {
            remove_recycle(tx, entry)?;
            put_detail(tx, detail)
        }
        Change::CreateFolder { folder } => {
            let parent = folder.parent().ok_or(Error::Recovery)?;
            paths::require_folder(tx, &parent)?;
            put_folder(tx, folder)
        }
        Change::MoveFolder { from, to } => paths::move_folder(tx, from, to),
        Change::Purge(entry) => remove_recycle(tx, entry),
        Change::DeleteFolder { folder } => {
            execute(tx, "DELETE FROM folders WHERE path=?1", [folder.as_str()])
        }
    }
}
