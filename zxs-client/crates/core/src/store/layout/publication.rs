use std::{
    fs,
    io::{self, ErrorKind},
    mem::DropGuard,
    path::Path,
};

use crate::{
    domain::{BUFFER, Blake3Hash, EntryKind, Error, Result, TxId},
    store::digest,
};

use super::{Layout, kind, parent};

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
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("could not remove {}: {error}", path.display());
        }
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
        move_new(backup, source)?;
    }
    verified
}

#[cfg(unix)]
pub(crate) fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, target, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
pub(crate) fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    fn windows_path(path: &Path) -> io::Result<&str> {
        path.to_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid checkout path"))
    }
    let source_parent = source.parent().ok_or(ErrorKind::InvalidInput)?;
    let target_parent = target.parent().ok_or(ErrorKind::InvalidInput)?;
    if !super::checkout::same_volume(source_parent, target_parent).map_err(io::Error::other)? {
        return Err(ErrorKind::CrossesDevices.into());
    }
    winsafe::MoveFile(windows_path(source)?, windows_path(target)?).map_err(|code| {
        let raw: u32 = code.into();
        io::Error::from_raw_os_error(i32::from_ne_bytes(raw.to_ne_bytes()))
    })
}

pub fn sync_parent(path: &Path) -> Result<()> {
    sync_directory(parent(path)?)
}

pub fn sync_directory(directory: &Path) -> Result<()> {
    if cfg!(unix) {
        fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}
