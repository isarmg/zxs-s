use crate::domain::{Error, Folder, FolderMove, FolderPage};

use super::{Change, FolderPath, Resource, Result, State, new_tx_id};

impl State {
    pub fn folders(&self, folder: &FolderPath, recursive: bool) -> Result<FolderPage> {
        self.healthy()?;
        self.db.folders(folder, recursive)
    }

    pub fn create_folder(&self, folder: FolderPath) -> Result<(Folder, bool)> {
        folder.require_child()?;
        let tx_id = new_tx_id()?;
        let created = self.publish((), &[Resource::Path(&folder)], || {
            self.require_parent(&folder.parent().ok_or(Error::Recovery)?)?;
            if self.db.has_folder(&folder)? {
                self.store.require_folder_on_disk(&folder)?;
                return Ok((false, None));
            }
            self.db.check_new_folder(&folder)?;
            self.store.require_vacant_target(&folder)?;
            let change = Change::CreateFolder {
                folder: folder.clone(),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((true, cleanup))
        })?;
        Ok((Folder { folder }, created))
    }

    pub fn move_folder(&self, movement: FolderMove) -> Result<Folder> {
        let FolderMove { from, to } = &movement;
        from.require_child()?;
        to.require_child()?;
        let tx_id = new_tx_id()?;
        self.publish((), &[Resource::Path(from), Resource::Path(to)], || {
            if from == to {
                self.db.require_folder(from)?;
                self.require_parent(&to.parent().ok_or(Error::Recovery)?)?;
                self.store.require_folder_on_disk(from)?;
                return Ok(((), None));
            }
            self.db.check_move_folder(from, to)?;
            self.require_parent(&to.parent().ok_or(Error::Recovery)?)?;
            self.store.require_vacant_target(to)?;
            self.store.require_folder_on_disk(from)?;
            let change = Change::MoveFolder {
                from: from.clone(),
                to: to.clone(),
            };
            Ok(((), self.transact(&tx_id, &change)?))
        })?;
        Ok(Folder {
            folder: movement.to,
        })
    }

    pub fn remove_folder(&self, folder: FolderPath) -> Result<Folder> {
        folder.require_child()?;
        let tx_id = new_tx_id()?;
        self.publish((), &[Resource::Path(&folder)], || {
            self.require_parent(&folder.parent().ok_or(Error::Recovery)?)?;
            self.db.check_delete_folder(&folder)?;
            self.store.check_empty_folder(&folder)?;
            let change = Change::DeleteFolder {
                folder: folder.clone(),
            };
            Ok(((), self.transact(&tx_id, &change)?))
        })?;
        Ok(Folder { folder })
    }
}
