use std::{fs, io, path::PathBuf};

use super::{Layout, Store, entry_exists};
use crate::domain::{Error, FolderPath, Result, invalid};

#[derive(Default)]
pub struct Tree {
    pub folders: Vec<FolderPath>,
    pub containers: Vec<PathBuf>,
}

impl Store {
    pub fn require_folder_on_disk(&self, folder: &FolderPath) -> Result<()> {
        let path = self.paths.folder(folder);
        let root = folder.as_str() == "/";
        match fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.is_dir() && (root || !entry_exists(&Layout::metadata(&path))?) =>
            {
                self.require_directory(&path)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(Error::Missing("folder not found on disk"))
            }
            Err(error) if error.kind() != io::ErrorKind::NotADirectory => Err(error.into()),
            _ => Err(Error::TargetOccupied(format!(
                "path is not a folder on disk: {folder}"
            ))),
        }
    }

    pub fn check_empty_folder(&self, folder: &FolderPath) -> Result<()> {
        match self.require_folder_on_disk(folder) {
            Err(Error::Missing(_)) => return Ok(()),
            result => result?,
        }
        let path = self.paths.folder(folder);
        match fs::read_dir(path).and_then(|mut entries| entries.next().transpose()) {
            Ok(Some(_)) => Err(Error::FolderNotEmpty),
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    pub fn live_tree(&self) -> Result<Tree> {
        let mut tree = Tree::default();
        let root = &self.paths.data;
        let mut parents = vec![root.clone()];
        while let Some(path) = parents.pop() {
            self.require_directory(&path)?;
            if &path != root && entry_exists(&Layout::metadata(&path))? {
                tree.containers.push(path);
                continue;
            }
            for child in fs::read_dir(&path)? {
                let child = child?;
                if &path == root && child.file_name() == ".zxs" {
                    continue;
                }
                let physical = child.path();
                if !child.file_type()?.is_dir() {
                    return Err(invalid(format!(
                        "unexpected entry in storage {}",
                        physical.display()
                    )));
                }
                parents.push(physical);
            }
            tree.folders.push(self.paths.folder_at(&path)?);
        }
        Ok(tree)
    }

    pub fn require_vacant_target(&self, to: &FolderPath) -> Result<()> {
        if entry_exists(&self.paths.folder(to))? {
            return Err(Error::TargetOccupied(
                "target already exists on disk".into(),
            ));
        }
        Ok(())
    }
}
