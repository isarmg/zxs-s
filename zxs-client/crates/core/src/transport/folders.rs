use std::collections::BTreeSet;

use super::{
    ConflictReason, Error, Folder, FolderPath, Method, PathMove, Remote, Result, decode,
    folder_url, invalid,
};

/// Directory information observed during one operation. A parent that disappears
/// after being observed must fail the pending write, even during a multi-file commit.
#[derive(Default)]
pub(crate) struct KnownFolders {
    existing: BTreeSet<FolderPath>,
    listed_subtree: Option<FolderPath>,
}

impl KnownFolders {
    pub(crate) fn load_subtree(remote: &Remote, scope: &FolderPath) -> Result<Self> {
        let mut known = Self::default();
        match remote.folders(scope, true) {
            Ok(folders) => {
                known.remember(scope.clone());
                known
                    .existing
                    .extend(folders.into_iter().map(|entry| entry.folder));
            }
            Err(Error::Remote { status: 404, .. }) => {}
            Err(error) if error.conflict_reason() == Some(ConflictReason::TargetOccupied) => {}
            Err(error) => return Err(error),
        }
        known.listed_subtree = Some(scope.clone());
        Ok(known)
    }

    pub(crate) fn contains(&self, folder: &FolderPath) -> bool {
        self.existing.contains(folder)
    }

    pub(crate) fn remember(&mut self, folder: FolderPath) {
        for parent in std::iter::successors(Some(folder), FolderPath::parent) {
            if !self.existing.insert(parent) {
                break;
            }
        }
    }

    /// Returns whether the requested leaf itself was created.
    pub(crate) fn ensure(&mut self, remote: &Remote, folder: &FolderPath) -> Result<bool> {
        folder.disk()?;
        let mut missing = Vec::new();
        for path in std::iter::successors(Some(folder.clone()), FolderPath::parent) {
            if self.contains(&path) || !path.is_subfolder() {
                break;
            }
            let listed = self.listed_subtree.as_ref();
            if !listed.is_some_and(|scope| path.within(scope)) {
                match remote.folders(&path, false) {
                    Ok(_) => {
                        self.remember(path);
                        break;
                    }
                    Err(Error::Remote { status: 404, .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            missing.push(path);
        }
        let mut created = false;
        for path in missing.into_iter().rev() {
            let folder = Folder { folder: path };
            let (received, was_created) = remote.create_one_folder(&folder)?;
            created = was_created;
            self.existing.insert(received.folder);
        }
        Ok(created)
    }
}

fn folder_receipt(folder: Folder, expected: &FolderPath) -> Result<Folder> {
    (folder.folder == *expected)
        .then_some(folder)
        .ok_or_else(|| invalid("服务器返回的目录与操作目标不一致"))
}

impl Remote {
    /// Creates the requested directory and any missing parents within its data disk.
    /// # Errors
    /// Returns an error if a directory cannot be verified or created.
    pub fn create_folder(&self, folder: &Folder) -> Result<(Folder, bool)> {
        folder.folder.require_child()?;
        let result = self.create_one_folder(folder);
        if matches!(result, Err(Error::Remote { status: 404, .. }))
            && let Some(parent) = folder.folder.parent().filter(FolderPath::is_subfolder)
        {
            KnownFolders::default().ensure(self, &parent)?;
            return self.create_one_folder(folder);
        }
        result
    }

    pub(crate) fn create_one_folder(&self, folder: &Folder) -> Result<(Folder, bool)> {
        let response = self.send_change(Method::POST, "/folders", Some(folder))?;
        let created = response.status().as_u16() == 201;
        let confirmed = folder_receipt(decode(response)?, &folder.folder)?;
        Ok((confirmed, created))
    }

    pub(crate) fn move_folder(&self, change: &PathMove) -> Result<Folder> {
        if let Some(parent) = change.to.parent() {
            self.prepare_move_parent(&change.from, &parent)?;
        }
        let response = self.send_change(Method::PATCH, "/folders", Some(change))?;
        folder_receipt(decode(response)?, &change.to)
    }

    pub(crate) fn delete_empty(&self, folder: &FolderPath) -> Result<Folder> {
        let response = self.send_change(Method::DELETE, &folder_url(folder, false), None::<&()>)?;
        folder_receipt(decode(response)?, folder)
    }

    pub(super) fn prepare_move_parent(&self, from: &FolderPath, target: &FolderPath) -> Result<()> {
        // Let the server handle an attempted move inside the source without first creating
        // directories there. The observed source also establishes its existing ancestors.
        if !target.within(from) {
            let mut folders = KnownFolders::default();
            if let Some(parent) = from.parent() {
                folders.remember(parent);
            }
            folders.ensure(self, target)?;
        }
        Ok(())
    }
}
