use rusqlite::{Connection, Transaction, params};

use super::{Db, FOLDER_OCCUPIED, LONGEST_PATH, rows};
use crate::domain::{ContainerId, Error, FileName, FolderPath, Result};

const MOVE_FOLDERS: &str = "UPDATE folders SET
    path=?3||substr(path,length(?2)+1),path_key=?4||substr(path_key,length(?1)+1),
    parent_key=CASE WHEN path_key=?1 THEN ?7 ELSE ?4||substr(parent_key,length(?1)+1) END
    WHERE path_key=?1 OR (path_key>=?5 AND path_key<?6)";
const MOVE_CONTAINERS: &str = "UPDATE containers SET
    folder=?3||substr(folder,length(?2)+1),folder_key=?4||substr(folder_key,length(?1)+1),
    path_key=?4||substr(path_key,length(?1)+1)
    WHERE folder_key=?1 OR (folder_key>=?5 AND folder_key<?6)";

impl Db {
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
            if longest + (new_len - old_len) > 1024 {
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
        let key = folder.as_str();
        let (start, end) = descendants(key);
        let occupied = conn
            .prepare_cached(FOLDER_OCCUPIED)?
            .query_row(params![key, start, end], |row| row.get::<_, bool>(0))?;
        if occupied {
            return Err(Error::Conflict("the folder is not empty".into()));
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
        Some((true, spelling)) => Err(conflict("the path is occupied by folder", &spelling)),
        Some((false, spelling)) => Err(conflict("the path is occupied by a container:", &spelling)),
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
        Some((true, spelling)) => Err(conflict("folder already exists as", &spelling)),
        Some((false, spelling)) => Err(conflict("the path is occupied by a container:", &spelling)),
        None => Ok(missing),
    }
}

fn occupant(
    conn: &Connection,
    path: &FolderPath,
    (folder, container): (Option<&FolderPath>, Option<&ContainerId>),
) -> Result<Option<(bool, String)>> {
    let sql = "SELECT 1,path FROM folders WHERE path_key=?1 AND path IS NOT ?2
               UNION ALL SELECT 0,folder||'/'||name FROM containers WHERE path_key=?1 AND id IS NOT ?3";
    let parameters = params![
        path.as_str(),
        folder.map(FolderPath::as_str),
        container.map(ContainerId::as_str)
    ];
    rows::one(conn, sql, parameters, |row| Ok((row.get(0)?, row.get(1)?)))
}

pub(super) fn require_folder(conn: &Connection, path: &FolderPath) -> Result<()> {
    folder_exists(conn, path)?
        .then_some(())
        .ok_or(Error::Missing("folder not found"))
}

pub fn put_folder(tx: &Transaction<'_>, folder: &FolderPath) -> Result<()> {
    let parent = folder.parent();
    tx.prepare_cached("INSERT INTO folders VALUES(?1,?2,?1) ON CONFLICT(path_key) DO NOTHING")?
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
    let parameters = params![
        key,
        from.as_str(),
        to.as_str(),
        to.as_str(),
        start,
        end,
        parent.as_str()
    ];
    tx.execute(MOVE_FOLDERS, parameters)?;
    tx.execute(MOVE_CONTAINERS, &parameters[..6])?;
    Ok(())
}

fn ancestors(conn: &Connection, mut current: Option<FolderPath>) -> Result<Option<FolderPath>> {
    let mut missing = None;
    while let Some(folder) = current {
        match occupant(conn, &folder, (None, None))? {
            Some((true, _)) => return Ok(missing),
            Some((false, spelling)) => {
                return Err(conflict("a container occupies ancestor", &spelling));
            }
            None => {
                current = folder.parent();
                missing = Some(folder);
            }
        }
    }
    Ok(missing)
}

fn folder_exists(conn: &Connection, folder: &FolderPath) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM folders WHERE path_key=?1)")?
        .query_row([folder.as_str()], |row| row.get(0))?)
}

fn conflict(message: &str, spelling: &str) -> Error {
    Error::Conflict(format!("{message} {spelling}"))
}
