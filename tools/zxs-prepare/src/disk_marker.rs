use std::fs::{File, TryLockError};

use serde::Deserialize;

use crate::{
    Result,
    disk::{Disk, DiskKind},
    invalid,
    metadata::is_hex,
    paths,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    pub kind: DiskKind,
    pub disk_id: String,
}

pub fn open(disk: &Disk) -> Result<(File, Marker)> {
    let marker_path = disk.marker();
    let lock = paths::open_plain(&marker_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(invalid("请先停止服务端或等待其他离线操作结束"));
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    if !zxs_fs::same_volume(&disk.root, &marker_path)? {
        return Err(invalid("磁盘身份标记必须位于所选磁盘上"));
    }
    // Windows also blocks reads through other handles while this byte range is locked.
    let marker: Marker = toml::from_str(&paths::read_open_text(&lock, &marker_path)?)?;
    if !is_hex(&marker.disk_id, 32) {
        return Err(invalid("所选磁盘的身份标记无效"));
    }
    Ok((lock, marker))
}
