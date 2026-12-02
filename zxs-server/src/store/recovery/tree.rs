use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use rayon::prelude::*;

use super::{Layout, RecycleManifest, Store, entry_exists, read_json};
use crate::domain::{
    ArchivedContainer, Container, ContainerMeta, DiskName, Error, Folder, FolderPath, RecycleId,
    RecycleInfo, Recycled, Result, invalid,
};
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

    pub fn check_subtree(
        &self,
        root: &Path,
        containers: &[Container],
        folders: Option<Vec<Folder>>,
    ) -> Result<()> {
        let mut indexed: BTreeSet<_> = containers
            .iter()
            .map(|container| self.paths.container(container))
            .collect();
        let mut indexed_folders = folders.map(|folders| {
            folders
                .into_iter()
                .map(|item| self.paths.folder(&item.folder))
                .collect::<BTreeSet<_>>()
        });
        walk(root, false, |path, container| {
            if container && !indexed.remove(&path) {
                return Err(Error::Conflict(format!(
                    "container missing from index: {}",
                    path.display()
                )));
            }
            if !container
                && path != root
                && indexed_folders
                    .as_mut()
                    .is_some_and(|folders| !folders.remove(&path))
            {
                return Err(Error::Conflict(format!(
                    "folder missing from index: {}",
                    path.display()
                )));
            }
            Ok(())
        })?;
        if let Some(path) = indexed.into_iter().next() {
            return Err(Error::IncompleteHistory(path));
        }
        if let Some(path) = indexed_folders.into_iter().flatten().next() {
            return Err(Error::Conflict(format!(
                "folder missing from disk: {}",
                path.display()
            )));
        }
        Ok(())
    }

    pub fn live_tree(&self) -> Result<Tree> {
        let mut tree = self
            .paths
            .data_disks
            .par_iter()
            .try_fold(Tree::default, |mut tree, disk| {
                let root = self.paths.disk_root(DiskKind::Data, &disk.name);
                walk(&root, true, |path, container| {
                    if container {
                        tree.containers.push(path);
                    } else {
                        tree.folders.push(self.paths.folder_at(&path)?);
                    }
                    Ok(())
                })?;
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

    pub(in crate::store) fn read_recycled(
        disk: &DiskName,
        path: &Path,
    ) -> Result<(Recycled, ContainerMeta)> {
        let manifest: RecycleManifest = read_json(&Layout::metadata(path))?;
        let directory = path.join(manifest.original_name.as_str());
        for child in fs::read_dir(path)? {
            let child = child?;
            if child.file_name() != ".zxs" && child.path() != directory {
                return Err(Error::IncompleteHistory(child.path()));
            }
        }
        let meta = container_meta(&directory)?;
        let entry = Recycled {
            recycle: RecycleInfo {
                recycle_id: manifest.recycle_id,
                recycled_at: manifest.recycled_at,
            },
            recycle_disk: disk.clone(),
            container: ArchivedContainer::at(manifest.original_name, meta.clone()),
        };
        Ok((entry, meta))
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

fn walk(
    root: &Path,
    disk_root: bool,
    mut visit: impl FnMut(PathBuf, bool) -> Result<()>,
) -> Result<()> {
    let mut parents = vec![root.to_path_buf()];
    while let Some(path) = parents.pop() {
        let entry = (!disk_root || path != root) && entry_exists(&Layout::metadata(&path))?;
        if !entry {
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
        }
        visit(path, entry)?;
    }
    Ok(())
}
