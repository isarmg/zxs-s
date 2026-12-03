use crate::domain::{Error, Folder, FolderMove, FolderPage};

use super::{Change, FolderPath, Resource, Result, State, new_tx_id};

impl State {
    pub fn folders(&self, folder: &FolderPath, recursive: bool) -> Result<FolderPage> {
        self.healthy()?;
        self.db.folders(folder, recursive)
    }

    pub fn create_folder(&self, folder: FolderPath) -> Result<(Folder, bool)> {
        folder.require_child()?;
        let _guard = self.lock_resources(&[Resource::Path(&folder)])?;
        self.require_parent(&folder.parent().ok_or(Error::Recovery)?)?;
        if self.db.has_folder(&folder)? {
            self.store.require_folder_on_disk(&folder)?;
            return Ok((Folder { folder }, false));
        }
        self.db.check_new_folder(&folder)?;
        self.store.require_vacant_target(&folder)?;
        self.transact(
            &new_tx_id()?,
            &Change::CreateFolder {
                folder: folder.clone(),
            },
        )?;
        Ok((Folder { folder }, true))
    }

    pub fn move_folder(&self, movement: FolderMove) -> Result<Folder> {
        let FolderMove { from, to } = movement;
        from.require_child()?;
        to.require_child()?;
        let _guard = self.lock_resources(&[Resource::Path(&from), Resource::Path(&to)])?;
        self.db.check_move_folder(&from, &to)?;
        self.require_parent(&to.parent().ok_or(Error::Recovery)?)?;
        self.store.require_folder_on_disk(&from)?;
        if from != to {
            self.store.require_vacant_target(&to)?;
            self.transact(
                &new_tx_id()?,
                &Change::MoveFolder {
                    from,
                    to: to.clone(),
                },
            )?;
        }
        Ok(Folder { folder: to })
    }

    pub fn remove_folder(&self, folder: FolderPath) -> Result<Folder> {
        folder.require_child()?;
        let _guard = self.lock_resources(&[Resource::Path(&folder)])?;
        self.require_parent(&folder.parent().ok_or(Error::Recovery)?)?;
        self.db.check_delete_folder(&folder)?;
        self.store.check_empty_folder(&folder)?;
        self.transact(
            &new_tx_id()?,
            &Change::DeleteFolder {
                folder: folder.clone(),
            },
        )?;
        Ok(Folder { folder })
    }
}
