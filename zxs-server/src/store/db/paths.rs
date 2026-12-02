use rusqlite::{Connection, Transaction, params};

use super::{Db, FOLDER_OCCUPIED, LONGEST_PATH, rows};
use crate::domain::{ContainerId, Error, FileName, FolderPath, MAX_PATH_BYTES, Result};

const MOVE_FOLDERS: &str = "UPDATE folders SET
    path=?2||substr(path,length(?1)+1),
    parent_key=CASE WHEN path=?1 THEN ?5 ELSE ?2||substr(parent_key,length(?1)+1) END
    WHERE path=?1 OR (path>=?3 AND path<?4)";
const MOVE_CONTAINERS: &str = "UPDATE containers SET
    folder=?2||substr(folder,length(?1)+1),
    path_key=?2||substr(path_key,length(?1)+1)
    WHERE path_key>=?3 AND path_key<?4";

impl Db {
    pub fn missing_parent(&self, target: &FolderPath) -> Result<Option<FolderPath>> {
        match ancestors(&*self.read()?, target.parent()) {
            // The regular target check reports occupied paths after checking request preconditions.
            Err(Error::TargetOccupied(_)) => Ok(None),
            result => result,
        }
    }

    pub fn require_folder(&self, path: &FolderPath) -> Result<()> {
        require_folder(&*self.read()?, path)
    }

    pub fn check_container(
        &self,
        (folder, name): (&FolderPath, &FileName),
        except: Option<&ContainerId>,
        existing_folder: bool,
    ) -> Result<Option<FolderPath>> {
        let read = self.read()?;
        let tx = read.unchecked_transaction()?;
        let path = folder.child(name.as_str())?;
        let missing = if existing_folder {
            require_folder(&tx, folder)?;
            None
        } else {
            ancestors(&tx, Some(folder.clone()))?
        };
        container_slot(&tx, &path, except)?;
        Ok(missing)
    }

    pub fn check_move_folder(
        &self,
        from: &FolderPath,
        to: &FolderPath,
    ) -> Result<Option<FolderPath>> {
        let from_key = from.as_str();
        let to_key = to.as_str();
        let (start, end) = descendants(from_key);
        if to_key.starts_with(&start) {
            return Err(Error::Conflict(
                "a folder cannot move into its own subtree".into(),
            ));
        }
        let conn = self.read()?;
        require_folder(&conn, from)?;
        let missing = folder_target(&conn, to, Some(from))?;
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
        Ok(missing)
    }

    pub fn check_delete_folder(&self, folder: &FolderPath) -> Result<()> {
        let conn = self.read()?;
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
    (format!("{trimmed}/"), format!("{trimmed}0"))
}

pub(super) fn container_slot(
    conn: &Connection,
    path: &FolderPath,
    except: Option<&ContainerId>,
) -> Result<()> {
    match occupant(conn, path, (None, except))? {
        Some(true) => Err(conflict("the path is occupied by folder", path)),
        Some(false) => Err(conflict("the path is occupied by a container:", path)),
        None => Ok(()),
    }
}

pub(super) fn folder_target(
    conn: &Connection,
    path: &FolderPath,
    except: Option<&FolderPath>,
) -> Result<Option<FolderPath>> {
    let missing = ancestors(conn, path.parent())?;
    match occupant(conn, path, (except, None))? {
        Some(true) => Err(conflict("folder already exists as", path)),
        Some(false) => Err(conflict("the path is occupied by a container:", path)),
        None => Ok(missing),
    }
}

fn occupant(
    conn: &Connection,
    path: &FolderPath,
    (folder, container): (Option<&FolderPath>, Option<&ContainerId>),
) -> Result<Option<bool>> {
    let sql = "SELECT 1 FROM folders WHERE path=?1 AND path IS NOT ?2
               UNION ALL SELECT 0 FROM containers WHERE path_key=?1 AND id IS NOT ?3";
    let parameters = params![
        path.as_str(),
        folder.map(FolderPath::as_str),
        container.map(ContainerId::as_str)
    ];
    rows::one(conn, sql, parameters, |row| Ok(row.get(0)?))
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

pub(super) fn put_ancestors(tx: &Transaction<'_>, folder: &FolderPath) -> Result<()> {
    let mut parent = Some(folder.clone());
    while let Some(folder) = parent {
        if folder_exists(tx, &folder)? {
            break;
        }
        put_folder(tx, &folder)?;
        parent = folder.parent();
    }
    Ok(())
}

pub(super) fn move_folder(tx: &Transaction<'_>, from: &FolderPath, to: &FolderPath) -> Result<()> {
    require_folder(tx, from)?;
    let parent = to.parent().ok_or(Error::Recovery)?;
    put_ancestors(tx, &parent)?;
    let key = from.as_str();
    let (start, end) = descendants(key);
    let parameters = params![key, to.as_str(), start, end, parent.as_str()];
    tx.execute(MOVE_FOLDERS, parameters)?;
    tx.execute(MOVE_CONTAINERS, &parameters[..4])?;
    Ok(())
}

fn ancestors(conn: &Connection, mut current: Option<FolderPath>) -> Result<Option<FolderPath>> {
    let mut missing = None;
    while let Some(folder) = current {
        match occupant(conn, &folder, (None, None))? {
            Some(true) => return Ok(missing),
            Some(false) => {
                return Err(conflict("a container occupies ancestor", &folder));
            }
            None => {
                current = folder.parent();
                missing = Some(folder);
            }
        }
    }
    Ok(missing)
}

pub(super) fn folder_exists(conn: &Connection, folder: &FolderPath) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM folders WHERE path=?1)")?
        .query_row([folder.as_str()], |row| row.get(0))?)
}

fn conflict(message: &str, path: &FolderPath) -> Error {
    Error::TargetOccupied(format!("{message} {path}"))
}
