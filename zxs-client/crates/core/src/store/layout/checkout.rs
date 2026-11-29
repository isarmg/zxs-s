use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::domain::{EntryKind, Error, Result, invalid};

use super::{Layout, WORKSPACE_DIR, create_private, kind, parent, random_hex};

const BACKUPS_DIR: &str = "backups";

impl Layout {
    pub fn checkout_storage(&self, directory: &Path) -> Result<PathBuf> {
        for ancestor in directory.ancestors() {
            match kind(ancestor)? {
                Some(EntryKind::Directory) => {}
                Some(EntryKind::File) => {
                    return Err(Error::LocalConflict(format!(
                        "本地目标的上级路径是文件 {}",
                        ancestor.display()
                    )));
                }
                None => continue,
            }
            if same_volume(ancestor, &self.system)? {
                return Ok(self.system.clone());
            }
            let storage = ancestor.join(WORKSPACE_DIR);
            create_private(&storage)?;
            return Ok(storage);
        }
        Err(invalid("cannot find checkout volume"))
    }

    pub fn checkout_backup(&self, directory: &Path, recorded: Option<&Path>) -> Result<PathBuf> {
        let backups = self.checkout_storage(directory)?.join(BACKUPS_DIR);
        create_private(&backups)?;
        if let Some(relative) = recorded {
            let slot = self.root.join(relative);
            if relative.is_absolute() || slot.parent() != Some(&backups) {
                return Err(invalid("上次检出备份不在当前工作区备份目录内"));
            }
            kind(&slot)?;
            return Ok(slot);
        }
        Ok(backups.join(random_hex::<16>()?))
    }

    pub fn remove_empty_checkout_storage(directory: &Path) {
        let storage = directory.join(WORKSPACE_DIR);
        if matches!(kind(&storage), Ok(Some(EntryKind::Directory))) {
            let backups = storage.join(BACKUPS_DIR);
            // Only remove empty placeholders, not saved data or unfamiliar metadata.
            if matches!(kind(&backups), Ok(Some(EntryKind::Directory))) {
                let _ = fs::remove_dir(backups);
            }
            let _ = fs::remove_dir(storage);
        }
    }
}

pub fn mount_boundary(directory: &Path) -> Result<bool> {
    Ok(!same_volume(directory, parent(directory)?)?)
}

#[cfg(target_os = "linux")]
fn same_volume(left: &Path, right: &Path) -> Result<bool> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let mount = |path: &Path| {
        let info =
            statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).map_err(std::io::Error::from)?;
        if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
            return Err(invalid("cannot identify checkout mount"));
        }
        Ok(info.stx_mnt_id)
    };
    Ok(mount(left)? == mount(right)?)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn same_volume(left: &Path, right: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(left.metadata()?.dev() == right.metadata()?.dev())
}

#[cfg(windows)]
pub(super) fn same_volume(left: &Path, right: &Path) -> Result<bool> {
    fn volume(path: &Path) -> Result<String> {
        let path = path
            .to_str()
            .ok_or_else(|| invalid("checkout directory is not UTF-8"))?;
        winsafe::GetVolumePathName(path)
            .map_err(|error| invalid(format!("cannot read checkout volume: {error}")))
    }
    Ok(volume(left)?.eq_ignore_ascii_case(&volume(right)?))
}
