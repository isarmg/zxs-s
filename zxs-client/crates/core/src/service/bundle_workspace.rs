use std::{collections::BTreeSet, fs, path::Path};

use super::{
    Error, FileName, FolderPath, LocalPath, Remote, Result, Snapshot, Workspace, invalid,
    zip_bundle,
};
use crate::{
    domain::Track,
    store::layout::{IGNORE_FILE, exact_entry, if_present, preflight_creation},
};

impl Workspace {
    /// Initializes a directory bundle with a ZIP suffix and an ignore manifest.
    ///
    /// # Errors
    /// Returns an error when the target is occupied or initialization cannot be completed.
    pub fn init_bundle(&self, path: &Path, remote: &Remote) -> Result<LocalPath> {
        let local = self.layout.local(path)?;
        self.require_outside_bundle(local.parent().as_ref())?;
        let parent = bundle_parent(&local, Some(remote))?;
        self.check_bundle_directory(&local, None)?;
        let name = zip_bundle::bundle_name(&FileName::parse(local.name())?)?;
        let target = parent.child(&name)?;
        let occupied = match remote.folders(&parent, false) {
            Ok(folders) => {
                folders.iter().any(|child| child.folder == target)
                    || remote.find_name(&parent, &name)?.is_some()
            }
            Err(Error::Remote { status: 404, .. }) => false,
            Err(error) => return Err(error),
        };
        if occupied {
            return Err(Error::LocalConflict(format!("远端路径 {target} 已被占用")));
        }
        let path = self.layout.path(&local)?;
        let renamed = LocalPath::parse(target.as_str().trim_start_matches('/'))?;
        let destination = self.layout.path(&renamed)?;
        if local != renamed {
            self.check_bundle_directory(&renamed, None)?;
            if destination.try_exists()? {
                return Err(super::occupied_path(&destination));
            }
            preflight_creation(&destination)?;
        }
        zip_bundle::init_bundle(&path, &destination)?;
        Ok(renamed)
    }

    pub(super) fn check_bundle_directory(
        &self,
        directory: &LocalPath,
        track: Option<&Track>,
    ) -> Result<()> {
        if track.is_some_and(|track| !matches!(track.snapshot, Snapshot::Bundle(_))) {
            return Err(bundle_conflict(directory));
        }
        match self.check_local_target(directory, track.map(|track| &track.container_id)) {
            Err(Error::LocalConflict(_)) => Err(bundle_conflict(directory)),
            result => result,
        }
    }

    pub(super) fn manifests_in(
        &self,
        roots: impl Iterator<Item = (LocalPath, bool)>,
    ) -> impl Iterator<Item = (LocalPath, Result<()>)> {
        let directories: BTreeSet<_> = roots
            .flat_map(|(path, include_self)| {
                std::iter::successors(Some(path), LocalPath::parent)
                    .skip(usize::from(!include_self))
            })
            .collect();
        directories.into_iter().filter_map(|directory| {
            let found = self.layout.path(&directory).and_then(|path| {
                let path = path.join(IGNORE_FILE);
                let manifest = if_present(fs::symlink_metadata(&path))?;
                Ok(manifest.is_some_and(|metadata| !metadata.is_dir()) && exact_entry(&path)?)
            });
            match found {
                Ok(false) | Err(Error::SymbolicLink(_) | Error::LocalConflict(_)) => None,
                result => Some((directory, result.map(drop))),
            }
        })
    }
}

pub(super) fn bundle_parent(local: &LocalPath, disk_check: Option<&Remote>) -> Result<FolderPath> {
    let parent = local
        .parent()
        .filter(|path| !path.is_root())
        .ok_or_else(|| invalid("目录包须在已登记的数据盘内创建，已忽略 .zxsignore"))?;
    let folder = parent.remote_folder()?;
    disk_check.map_or(Ok(()), |remote| remote.check_disk(&folder))?;
    Ok(folder)
}

fn bundle_conflict(directory: &LocalPath) -> Error {
    Error::LocalConflict(format!(
        "目录 {} 与已有文件容器重叠，已忽略 .zxsignore",
        directory.as_str()
    ))
}
