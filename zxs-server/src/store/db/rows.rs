use std::{path::Path, time::Duration};

use rusqlite::{Connection, Params, Row, types::ValueRef};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::FIND_VERSIONS;
use crate::domain::{
    Blake3Hash, Container, ContainerId, Detail, DiskName, Error, FileName, FolderPath, RecycleId,
    RecycleInfo, Recycled, Result, TagName, Version, VersionNum,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexedContainer<Tags> {
    tags: Tags,
    latest_version: VersionNum,
    created_at: u64,
    updated_at: u64,
}

pub(super) fn one<T>(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
    decode: impl FnOnce(&Row<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(parameters)?;
    rows.next()?.map(decode).transpose()
}

pub(super) fn many<T>(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
    limit: usize,
    mut decode: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<(Vec<T>, bool)> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(parameters)?;
    let mut result = Vec::new();
    while result.len() < limit
        && let Some(row) = rows.next()?
    {
        result.push(decode(row)?);
    }
    Ok((result, rows.next()?.is_some()))
}

pub(super) fn all<T>(
    conn: &Connection,
    sql: &str,
    parameters: impl Params,
    decode: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    conn.prepare_cached(sql)?
        .query_and_then(parameters, decode)?
        .collect()
}

pub(super) fn decode_json<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> Result<T> {
    // The owned accessor preserves rusqlite's detailed type and UTF-8 errors.
    match row.get_ref(index)?.as_str() {
        Ok(text) => Ok(serde_json::from_str(text)?),
        Err(_) => Ok(serde_json::from_str(&row.get::<_, String>(index)?)?),
    }
}

pub(super) fn recycled(row: &Row<'_>) -> Result<Recycled> {
    Ok(Recycled {
        recycle: RecycleInfo {
            recycle_id: RecycleId::parse(row.get::<_, String>(0)?)?,
            recycled_at: row.get(1)?,
        },
        recycle_disk: DiskName::parse(row.get::<_, String>(2)?)?,
        container: decode_json(row, 3)?,
    })
}

pub(super) fn json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

pub(super) fn container_data(container: &Container) -> Result<String> {
    json(&IndexedContainer {
        tags: &container.tags,
        latest_version: container.latest_version,
        created_at: container.created_at,
        updated_at: container.updated_at,
    })
}

pub(super) fn container(conn: &Connection, id: &ContainerId) -> Result<Option<Container>> {
    one(conn, super::FIND_CONTAINER, [id.as_str()], container_row)
}

pub(super) fn history(conn: &Connection, container: Container) -> Result<Detail> {
    let versions = all(conn, FIND_VERSIONS, [container.id.as_str()], |row| {
        version(row, 0)
    })?;
    Ok(Detail {
        container,
        versions,
    })
}

pub(super) fn payload(row: &Row<'_>) -> Result<(FolderPath, FileName, Version)> {
    if row.get_ref(2)? == ValueRef::Null {
        return Err(Error::Missing("version not found"));
    }
    let (folder, name) = location(row)?;
    Ok((folder, name, version(row, 2)?))
}

fn version(row: &Row<'_>, key_column: usize) -> Result<Version> {
    let number: u32 = row.get(key_column)?;
    let revision: Version = decode_json(row, key_column + 1)?;
    if revision.number.get() != number {
        return Err(Error::Internal(
            "indexed version number does not match its metadata",
        ));
    }
    Ok(revision)
}

fn location(row: &Row<'_>) -> Result<(FolderPath, FileName)> {
    Ok((
        FolderPath::parse(row.get::<_, String>(0)?)?,
        FileName::parse(row.get::<_, String>(1)?)?,
    ))
}

pub(super) fn container_row(row: &Row<'_>) -> Result<Container> {
    let (folder, name) = location(row)?;
    let hash = Blake3Hash::parse(row.get::<_, String>(2)?)?;
    let metadata: IndexedContainer<Vec<TagName>> = decode_json(row, 3)?;
    Ok(Container {
        id: ContainerId::parse(row.get::<_, String>(4)?)?,
        folder,
        name,
        tags: metadata.tags,
        latest_version: metadata.latest_version,
        latest_blake3: Some(hash),
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
    })
}

pub(super) fn open(path: &Path, setup: &str) -> Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(setup)?;
    Ok(connection)
}

pub(super) fn index_empty(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='containers')",
        [],
        |row| row.get(0),
    )?)
}
