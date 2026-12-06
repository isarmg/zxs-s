use rusqlite::{Connection, Transaction, params};

use super::{Db, FOLDER_OCCUPIED, LONGEST_PATH, rows};
use crate::domain::{Error, FolderPath, MAX_PATH_BYTES, Result};

const MOVE_FOLDERS: &str = "UPDATE folders SET
    path=?2||substr(path,length(?1)+1),
    parent_key=CASE WHEN path=?1 THEN ?5 ELSE ?2||substr(parent_key,length(?1)+1) END
    WHERE path=?1 OR (path>=?3 AND path<?4)";
const MOVE_CONTAINERS: &str = "UPDATE containers SET folder=?2||substr(folder,length(?1)+1)
    WHERE path_key>=?3 AND path_key<?4";

impl Db {
    pub fn require_folder(&self, path: &FolderPath) -> Result<()> {
        require_folder(&*self.lock()?, path)
    }

    pub fn require_parent(&self, parent: &FolderPath) -> Result<()> {
        require_parent(&*self.lock()?, parent)
    }

    pub fn check_container(&self, path: &FolderPath) -> Result<()> {
        container_slot(&*self.lock()?, path)
    }

    pub fn folder_slot(&self, path: &FolderPath) -> Result<bool> {
        folder_slot(&*self.lock()?, path)
    }

    pub fn check_move_folder(&self, from: &FolderPath, to: &FolderPath) -> Result<()> {
        let from_key = from.as_str();
        let to_key = to.as_str();
        let (start, end) = descendants(from_key);
        if to_key.starts_with(&start) {
            return Err(Error::Conflict(
                "a folder cannot move into its own subtree".into(),
            ));
        }
        let conn = self.lock()?;
        require_folder(&conn, from)?;
        if folder_slot(&conn, to)? {
            return Err(conflict("folder already exists as", to));
        }
        let (old_len, new_len) = (from.as_str().len(), to.as_str().len());
        if new_len > old_len {
            let longest: usize = conn
                .prepare_cached(LONGEST_PATH)?
                .query_row(params![from_key, start, end], |row| row.get(0))?;
            if longest + (new_len - old_len) > MAX_PATH_BYTES {
                return Err(Error::Conflict(
                    "moving the folder would exceed 1024 bytes in a descendant path".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn check_delete_folder(&self, folder: &FolderPath) -> Result<()> {
        let conn = self.lock()?;
        require_folder(&conn, folder)?;
        let occupied = conn
            .prepare_cached(FOLDER_OCCUPIED)?
            .query_row([folder.as_str()], |row| row.get::<_, bool>(0))?;
        if occupied {
            return Err(Error::FolderNotEmpty);
        }
        Ok(())
    }
}

pub(super) fn descendants(key: &str) -> (String, String) {
    let trimmed = key.trim_end_matches('/');
    // In SQLite's BINARY order, '0' immediately follows '/'. This excludes sibling prefixes.
    (format!("{trimmed}/"), format!("{trimmed}0"))
}

enum Occupant {
    Folder,
    Container,
}

pub(super) fn container_slot(conn: &Connection, path: &FolderPath) -> Result<()> {
    match occupant(conn, path)? {
        Some(Occupant::Folder) => Err(conflict("the path is occupied by folder", path)),
        Some(Occupant::Container) => Err(conflict("the path is occupied by a container:", path)),
        None => Ok(()),
    }
}

pub(super) fn folder_slot(conn: &Connection, path: &FolderPath) -> Result<bool> {
    match occupant(conn, path)? {
        Some(Occupant::Folder) => Ok(true),
        Some(Occupant::Container) => Err(conflict("the path is occupied by a container:", path)),
        None => Ok(false),
    }
}

fn occupant(conn: &Connection, path: &FolderPath) -> Result<Option<Occupant>> {
    let sql = "SELECT 1 FROM folders WHERE path=?1
               UNION ALL SELECT 0 FROM containers WHERE path_key=?1";
    rows::one(conn, sql, [path.as_str()], |row| {
        Ok(if row.get::<_, bool>(0)? {
            Occupant::Folder
        } else {
            Occupant::Container
        })
    })
}

pub(super) fn require_folder(conn: &Connection, path: &FolderPath) -> Result<()> {
    folder_exists(conn, path)?
        .then_some(())
        .ok_or(Error::Missing("folder not found"))
}

pub fn put_folder(tx: &Transaction<'_>, folder: &FolderPath) -> Result<()> {
    let parent = folder.parent();
    tx.prepare_cached("INSERT INTO folders VALUES(?1,?2) ON CONFLICT(path) DO NOTHING")?
        .execute(params![
            folder.as_str(),
            parent.as_ref().map_or("", FolderPath::as_str)
        ])?;
    Ok(())
}

pub(super) fn move_folder(tx: &Transaction<'_>, from: &FolderPath, to: &FolderPath) -> Result<()> {
    require_folder(tx, from)?;
    let parent = to.parent().ok_or(Error::Recovery)?;
    require_folder(tx, &parent)?;
    let key = from.as_str();
    let (start, end) = descendants(key);
    let parameters = params![key, to.as_str(), start, end, parent.as_str()];
    tx.execute(MOVE_FOLDERS, parameters)?;
    tx.execute(MOVE_CONTAINERS, &parameters[..4])?;
    Ok(())
}

pub(super) fn require_parent(conn: &Connection, parent: &FolderPath) -> Result<()> {
    match occupant(conn, parent)? {
        Some(Occupant::Folder) => Ok(()),
        Some(Occupant::Container) => Err(conflict("the path is occupied by a container:", parent)),
        None => Err(Error::Missing("folder not found")),
    }
}

pub(super) fn folder_exists(conn: &Connection, folder: &FolderPath) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM folders WHERE path=?1)")?
        .query_row([folder.as_str()], |row| row.get(0))?)
}

fn conflict(message: &str, path: &FolderPath) -> Error {
    Error::TargetOccupied(format!("{message} {path}"))
}
