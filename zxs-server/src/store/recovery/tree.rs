use std::{
    fs, io,
    path::{Path, PathBuf},
};

use rayon::prelude::*;

use super::{Layout, RecycleManifest, Store, entry_exists, read_json};
use crate::domain::{ContainerMeta, DiskName, Error, FolderPath, RecycleId, Result, invalid};
use crate::store::{DiskKind, fs_ops::container_meta};

#[derive(Default)]
pub struct Tree {
    pub folders: Vec<FolderPath>,
    pub containers: Vec<PathBuf>,
}

impl Store {
    pub fn require_folder_on_disk(&self, folder: &FolderPath) -> Result<()> {
        let path = self.paths.folder(folder);
        let disk_root = folder.parent().is_some_and(|parent| parent.as_str() == "/");
        match fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.is_dir() && (disk_root || !entry_exists(&Layout::metadata(&path))?) =>
            {
                Ok(())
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
        let mut tree = self
            .paths
            .data_disks
            .par_iter()
            .try_fold(Tree::default, |mut tree, disk| {
                let root = self.paths.disk_root(DiskKind::Data, &disk.name);
                self.scan_data_tree(&root, &mut tree)?;
                Ok::<_, Error>(tree)
            })
            .try_reduce(Tree::default, |mut left, right| {
                left.folders.extend(right.folders);
                left.containers.extend(right.containers);
                Ok(left)
            })?;
        tree.folders.insert(0, FolderPath::root());
        Ok(tree)
    }

    fn scan_data_tree(&self, root: &Path, tree: &mut Tree) -> Result<()> {
        let mut parents = vec![root.to_path_buf()];
        while let Some(path) = parents.pop() {
            if path != root && entry_exists(&Layout::metadata(&path))? {
                tree.containers.push(path);
                continue;
            }
            for child in fs::read_dir(&path)? {
                let child = child?;
                if child.file_name() == ".zxs" {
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
        Ok(())
    }

    pub fn recycle_paths(&self) -> Result<Vec<(DiskName, PathBuf)>> {
        let batches = self
            .paths
            .recycle_disks
            .par_iter()
            .map(|disk| self.recycle_batches(&disk.name))
            .collect::<Result<Vec<_>>>()?;
        Ok(batches.into_iter().flatten().collect())
    }

    fn recycle_batches(&self, disk: &DiskName) -> Result<Vec<(DiskName, PathBuf)>> {
        self.require_disk(DiskKind::Recycle, disk)?;
        let mut items = Vec::new();
        for entry in fs::read_dir(self.paths.disk_root(DiskKind::Recycle, disk))? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir()
                && (recycle_batch_name(&path) || entry_exists(&Layout::metadata(&path))?)
            {
                items.push((disk.clone(), path));
            }
        }
        Ok(items)
    }

    pub(super) fn read_recycled(path: &Path) -> Result<(RecycleManifest, ContainerMeta)> {
        let manifest: RecycleManifest = read_json(&Layout::metadata(path))?;
        let directory = path.join(manifest.original_name.as_str());
        for child in fs::read_dir(path)? {
            let child = child?;
            if child.file_name() != ".zxs" && child.path() != directory {
                return Err(Error::IncompleteHistory(child.path()));
            }
        }
        let meta = container_meta(&directory)?;
        Ok((manifest, meta))
    }
}

fn recycle_batch_name(path: &Path) -> bool {
    let Some((date, id)) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once('_'))
    else {
        return false;
    };
    date.len() == 10
        && date.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
        && RecycleId::parse(id).is_ok()
}
