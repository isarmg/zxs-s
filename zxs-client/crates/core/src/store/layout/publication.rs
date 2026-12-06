use std::{fs, io::ErrorKind, mem::DropGuard, path::Path};

use zxs_fs::{rename_new, sync_directory};

use crate::{
    domain::{BUFFER, Blake3Hash, EntryKind, Error, Result, TxId},
    store::digest,
};

use super::{Layout, kind, parent, warn_cleanup_failure};

pub fn publish_staged_file(
    source: &Path,
    target: &Path,
    id: &TxId,
    hash: &Blake3Hash,
) -> Result<()> {
    match rename_new(source, target) {
        Ok(()) => return sync_parent(target),
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
        Err(error) => return Err(error.into()),
    }
    let name = Layout::checkout_scratch(target, id);
    let file = fs::File::create_new(&name)?;
    let scratch = DropGuard::new(name, |path| {
        warn_cleanup_failure(&path, fs::remove_file(&path));
    });
    let (_, actual) = digest::copy(fs::File::open(source)?, &file, BUFFER)?;
    if &actual != hash {
        return Err(Error::LocalConflict("检出暂存内容已改变".into()));
    }
    file.sync_all()?;
    drop(file);
    rename_new(scratch.as_path(), target)?;
    drop(DropGuard::dismiss(scratch));
    sync_parent(target)
}

pub fn move_new(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(parent(destination)?)?;
    rename_new(source, destination)?;
    if source.parent() != destination.parent() {
        sync_parent(destination)?;
    }
    sync_parent(source)
}

pub fn move_checked_file(source: &Path, backup: &Path, expected: &Blake3Hash) -> Result<bool> {
    move_new(source, backup)?;
    // An editor may replace the pathname after the earlier check. Verify the object actually moved.
    let verified =
        (|| Ok(kind(backup)? == Some(EntryKind::File) && digest::file(backup)? == *expected))();
    if !matches!(verified, Ok(true)) {
        move_new(backup, source).map_err(|error| {
            Error::LocalConflict(format!(
                "无法将 {} 撤回到 {}：{error}。请核对这两个路径。",
                backup.display(),
                source.display()
            ))
        })?;
    }
    verified
}

pub fn sync_parent(path: &Path) -> Result<()> {
    Ok(sync_directory(parent(path)?)?)
}
