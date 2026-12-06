use std::{collections::BTreeSet, fs, io::ErrorKind, path::Path};

use crate::{
    domain::{
        Blake3Hash, BundlePlan, BundleSnapshot, EntryKind, Error, FileSnapshot, LocalPath, Result,
        Snapshot,
    },
    store::{
        digest,
        layout::{
            ExactPaths, IGNORE_FILE, TempDir, kind, move_checked_file, parent, publish_staged_file,
            stamp, sync_directory, sync_parent,
        },
    },
};

pub fn finish_bundle(
    root: &Path,
    plan: &BundlePlan,
    install: Option<(&TempDir, Option<&Path>)>,
) -> Result<Snapshot> {
    let source = if let Some((stage, backup)) = install {
        retain_members(root, plan, backup)?;
        fs::create_dir_all(root)?;
        sync_parent(root)?;
        Some((stage.child("expanded"), stage.id()?))
    } else {
        // The fresh checkout is still in its private expansion directory.
        sync_directory(root)?;
        None
    };
    let mut members = BundleSnapshot::new();
    let mut paths = ExactPaths::default();
    let mut directories = BTreeSet::new();
    for (member, entry) in &plan.members {
        let target = if source.is_some() {
            paths.join(root, member)?
        } else {
            root.join(member.as_str())
        };
        let file = match entry {
            None => {
                if source.is_some() {
                    fs::create_dir_all(&target)?;
                    paths.remember(&target);
                    // A retry may already see this directory after an earlier sync failed.
                    directories.insert(parent(Path::new(member.as_str()))?);
                } else {
                    sync_directory(&target)?;
                }
                None
            }
            Some(next) => {
                if let Some((staged, slot)) = &source {
                    match kind(&target)? {
                        None => {
                            let file = staged.join(member.as_str());
                            publish_staged_file(&file, &target, slot, next)?;
                            paths.remember(&target);
                        }
                        Some(EntryKind::File) if digest::file(&target)? == *next => {}
                        Some(_) => return Err(edited(&target)),
                    }
                }
                Some(FileSnapshot {
                    stamp: stamp(&target)?,
                    blake3: next.clone(),
                })
            }
        };
        members.insert(member.clone(), file);
    }
    for directory in directories {
        sync_directory(&root.join(directory))?;
    }
    Ok(Snapshot::Bundle(members))
}

pub fn retain_members(root: &Path, plan: &BundlePlan, backup: Option<&Path>) -> Result<()> {
    if let Some(backup) = backup {
        let files = plan.retiring_files().map(|(path, _)| path);
        let directories = plan.backup_directories.then_some(&plan.remove_directories);
        super::apply::check_target_names(backup, files.chain(directories.into_iter().flatten()))?;
    }
    let mut paths = ExactPaths::default();
    let retire = |paths: &mut ExactPaths, member: &LocalPath, expected: &Blake3Hash| {
        let target = paths.join(root, member)?;
        let backup = backup.ok_or_else(|| edited(&target))?;
        let saved = paths.join(backup, member)?;
        if kind(&target)? != Some(EntryKind::File) || !move_checked_file(&target, &saved, expected)?
        {
            return Err(edited(&target));
        }
        paths.remember(&saved);
        Ok(())
    };
    let mut manifest = None;
    for (member, hash) in plan.retiring_files() {
        if member.as_str() == IGNORE_FILE {
            manifest = Some((member, hash));
        } else {
            retire(&mut paths, member, hash)?;
        }
    }
    for member in &plan.remove_directories {
        let target = paths.join(root, member)?;
        if plan.backup_directories {
            let backup = backup.ok_or_else(|| edited(&target))?;
            let saved = paths.join(backup, member)?;
            fs::create_dir_all(&saved)?;
            sync_parent(&saved)?;
            paths.remember(&saved);
        }
        remove_empty(&target)?;
    }
    // An interrupted retirement still needs the local ignore rules to resume.
    if let Some((member, hash)) = manifest {
        retire(&mut paths, member, hash)?;
    }
    Ok(())
}

pub fn remove_empty(directory: &Path) -> Result<()> {
    if kind(directory)? == Some(EntryKind::Directory) {
        match fs::remove_dir(directory) {
            Ok(()) => sync_parent(directory)?,
            Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn edited(path: &Path) -> Error {
    Error::LocalConflict(format!("检出期间内容已改变，已保留：{}", path.display()))
}
