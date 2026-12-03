//! Filesystem contracts shared by the workspace client and the offline disk preparation tool.
use std::{fs, io, path::Path};

pub mod names;

/// # Errors
/// Returns an I/O error when the directory cannot be synchronized on Unix.
pub fn sync_directory(path: &Path) -> io::Result<()> {
    if cfg!(unix) {
        fs::File::open(path)?.sync_all()?;
    }
    Ok(())
}

/// # Errors
/// Returns an I/O error if the destination is occupied or the move cannot be atomic.
pub fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, source, CWD, target, RenameFlags::NOREPLACE).map_err(Into::into)
    }
    #[cfg(windows)]
    {
        let source_parent = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let target_parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if !same_volume(source_parent, target_parent)? {
            return Err(io::ErrorKind::CrossesDevices.into());
        }
        winsafe::MoveFile(native_path(source)?, native_path(target)?).map_err(windows_error)
    }
}

/// # Errors
/// Returns an I/O error if either path's mounted volume cannot be identified.
pub fn same_volume(left: &Path, right: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        let mount = |path: &Path| {
            let info = statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID)?;
            if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
                return Err(io::Error::other("cannot identify mount"));
            }
            Ok(info.stx_mnt_id)
        };
        Ok(mount(left)? == mount(right)?)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(left.metadata()?.dev() == right.metadata()?.dev())
    }
    #[cfg(windows)]
    {
        // Win32 preserves the input's drive or verbatim prefix in the returned mount path.
        let volume = |path: &Path| {
            winsafe::GetVolumePathName(native_path(&path.canonicalize()?)?).map_err(windows_error)
        };
        Ok(volume(left)?.eq_ignore_ascii_case(&volume(right)?))
    }
}

#[cfg(windows)]
fn native_path(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path is not UTF-8"))
}

#[cfg(windows)]
fn windows_error(code: winsafe::co::ERROR) -> io::Error {
    io::Error::from_raw_os_error(u32::from(code).cast_signed())
}
