use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::domain::{EntryKind, Error, LocalPath, Result, TxId, invalid};

use super::{Layout, TempDir, WORKSPACE_DIR, kind, parent, publication::rename_new, sync_parent};

const LOCAL_NOTE: &str = "source.json";
const MOUNT_NOTE: &str = "mounted-source.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    source: LocalPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mounted_stage: Option<TxId>,
}

impl Layout {
    pub fn rename_case(&self, source: &Path, target: &Path) -> Result<()> {
        let directory = self.system.join("case-move");
        fs::create_dir(&directory)?;
        let mut journal = TempDir {
            path: directory,
            cleanup: true,
        };
        let storage = self.checkout_storage(parent(source)?)?;
        let mut side = (storage != self.system)
            .then(|| TempDir::create(&storage))
            .transpose()?;
        if let Some(side) = &side {
            // Persist the source-volume directory before the central journal can refer to it.
            sync_parent(&side.path)?;
            sync_parent(&storage)?;
        }
        write_move(
            &journal,
            &Move {
                source: self.local(source)?,
                mounted_stage: side.as_ref().map(TempDir::id).transpose()?,
            },
        )?;

        let payload = side.as_ref().unwrap_or(&journal).child("payload");
        journal.preserve();
        if let Some(side) = &mut side {
            side.preserve();
        }
        let mounted = side.as_ref().map(|side| side.path.as_path());
        if let Err(error) = rename_new(source, &payload) {
            clear_move(&journal.path, mounted)?;
            return Err(error.into());
        }
        sync_parent(&payload)?;
        sync_parent(source)?;
        let result = rename_new(&payload, target);
        if result.is_err() {
            put_back(&payload, source)?;
        } else {
            sync_parent(target)?;
        }
        sync_parent(&payload)?;
        clear_move(&journal.path, mounted)?;
        result.map_err(|error| move_error(error, target, source))
    }

    pub(super) fn recover_case_move(&self) -> Result<()> {
        let directory = self.system.join("case-move");
        match kind(&directory)? {
            None => return Ok(()),
            Some(EntryKind::File) => return Err(invalid("invalid workspace move stage")),
            Some(EntryKind::Directory) => {}
        }
        let local = directory.join("payload");
        let mount_note = directory.join(MOUNT_NOTE);
        let note = if kind(&mount_note)?.is_some() {
            mount_note
        } else if kind(&local)?.is_some() {
            directory.join(LOCAL_NOTE)
        } else {
            return clear_move(&directory, None);
        };
        let planned: Move = serde_json::from_slice(&super::read_small(&note)?)?;
        let original = self.path(&planned.source)?;
        let mounted = if let Some(id) = planned.mounted_stage {
            let stage = parent(&original)?
                .join(WORKSPACE_DIR)
                .join(format!(".zxs-stage-{}", id.as_str()));
            if kind(&stage)? != Some(EntryKind::Directory) {
                return Err(Error::LocalConflict(format!(
                    "上次改名的磁盘暂存不可用，请重新挂载原目录：{}",
                    stage.display()
                )));
            }
            Some(stage)
        } else {
            None
        };
        let payload = mounted
            .as_ref()
            .map_or(local, |stage| stage.join("payload"));
        if kind(&payload)?.is_some() {
            put_back(&payload, &original)?;
            sync_parent(&payload)?;
        }
        clear_move(&directory, mounted.as_deref())
    }
}

fn write_move(directory: &TempDir, movement: &Move) -> Result<()> {
    let scratch = directory.child("source.tmp");
    let mut note = fs::File::create_new(&scratch)?;
    note.write_all(&serde_json::to_vec(movement)?)?;
    note.sync_all()?;
    drop(note);
    let destination = directory.child(if movement.mounted_stage.is_some() {
        MOUNT_NOTE
    } else {
        LOCAL_NOTE
    });
    rename_new(&scratch, &destination)?;
    sync_parent(&destination)?;
    sync_parent(&directory.path)
}

fn clear_move(journal: &Path, mounted: Option<&Path>) -> Result<()> {
    // Retire the journal first so a completed move cannot look like a missing mount.
    fs::remove_dir_all(journal)?;
    sync_parent(journal)?;
    if let Some(mounted) = mounted
        && let Err(error) = fs::remove_dir(mounted)
        && error.kind() != ErrorKind::NotFound
    {
        eprintln!("could not remove {}: {error}", mounted.display());
    }
    Ok(())
}

fn put_back(payload: &Path, destination: &Path) -> Result<()> {
    rename_new(payload, destination).map_err(|error| move_error(error, destination, payload))?;
    sync_parent(destination)
}

fn move_error(error: io::Error, destination: &Path, preserved: &Path) -> Error {
    if error.kind() == ErrorKind::AlreadyExists {
        return Error::LocalConflict(format!(
            "本地目标 {} 已存在，移动的内容保留于 {}",
            destination.display(),
            preserved.display()
        ));
    }
    error.into()
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
