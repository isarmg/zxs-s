use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use rusqlite::{Connection, Params, Row};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{FIND_CONTAINER, FIND_VERSIONS};
use crate::domain::{
    Blake3Hash, Container, ContainerId, Detail, Error, FileName, FolderPath, Result, VersionNum,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexedContainer {
    #[serde(rename = "container_id")]
    id: ContainerId,
    tags: Vec<String>,
    latest_version: VersionNum,
    created_at: u64,
    updated_at: u64,
}

pub(super) fn one<T: DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
) -> Result<Option<T>> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(parameters)?;
    rows.next()?.map(|row| decode_json(row, 0)).transpose()
}

pub(super) fn many<T: DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
    limit: usize,
) -> Result<(Vec<T>, bool)> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(parameters)?;
    let mut result = Vec::new();
    while result.len() < limit
        && let Some(row) = rows.next()?
    {
        result.push(decode_json(row, 0)?);
    }
    Ok((result, rows.next()?.is_some()))
}

fn decode_json<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> Result<T> {
    // The owned accessor preserves rusqlite's detailed type and UTF-8 errors.
    match row.get_ref(index)?.as_str() {
        Ok(text) => Ok(serde_json::from_str(text)?),
        Err(_) => Ok(serde_json::from_str(&row.get::<_, String>(index)?)?),
    }
}

pub(super) fn json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

pub(super) fn container_data(container: &Container) -> Result<String> {
    json(&IndexedContainer {
        id: container.id.clone(),
        tags: container.tags.clone(),
        latest_version: container.latest_version,
        created_at: container.created_at,
        updated_at: container.updated_at,
    })
}

pub(super) fn container(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
) -> Result<Option<Container>> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(parameters)?;
    rows.next()?.map(container_row).transpose()
}

pub(super) fn detail(
    conn: &Connection,
    id: &ContainerId,
    check: impl FnOnce(&Container) -> Result<()>,
) -> Result<Option<Detail>> {
    let tx = conn.unchecked_transaction()?;
    let Some(container) = container(&tx, FIND_CONTAINER, [id.as_str()])? else {
        return Ok(None);
    };
    check(&container)?;
    history(&tx, container).map(Some)
}

pub(super) fn history(conn: &Connection, container: Container) -> Result<Detail> {
    let (versions, _) = many(conn, FIND_VERSIONS, [container.id.as_str()], usize::MAX)?;
    Ok(Detail {
        container,
        versions,
    })
}

pub(super) fn location(row: &rusqlite::Row<'_>) -> Result<(FolderPath, FileName)> {
    Ok((
        FolderPath::parse(row.get::<_, String>(0)?)?,
        FileName::parse(row.get::<_, String>(1)?)?,
    ))
}

pub(super) fn container_row(row: &rusqlite::Row<'_>) -> Result<Container> {
    let (folder, name) = location(row)?;
    let hash = Blake3Hash::parse(row.get::<_, String>(2)?)?;
    let metadata: IndexedContainer = decode_json(row, 3)?;
    Ok(Container {
        id: metadata.id,
        folder,
        name,
        tags: metadata.tags,
        latest_version: metadata.latest_version,
        latest_blake3: Some(hash),
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
    })
}

pub(super) fn open(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

pub(super) fn index_empty(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='containers')",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn available_reader(
    readers: &[Mutex<Connection>],
    start: usize,
) -> Result<MutexGuard<'_, Connection>> {
    if let Some(connection) = readers
        .iter()
        .cycle()
        .skip(start)
        .take(readers.len())
        .find_map(|reader| reader.try_lock().ok())
    {
        return Ok(connection);
    }
    readers[start].lock().map_err(|_| Error::Recovery)
}
