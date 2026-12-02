use std::{collections::BTreeSet, fs, io::ErrorKind, path::Path};

use crate::{
    domain::{
        BundlePlan, CheckoutFile, ContentHashes, EntryKind, Error, LocalPath, Member, MemberHashes,
        Result, Snapshot,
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
) -> Result<(Snapshot, ContentHashes)> {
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
    let mut members = Vec::new();
    let mut hashes = MemberHashes::new();
    let mut paths = ExactPaths::default();
    let mut directories = BTreeSet::new();
    for (member, entry) in &plan.members {
        let target = if source.is_some() {
            paths.join(root, member)?
        } else {
            root.join(member.as_str())
        };
        let stamp = match entry {
            EntryKind::Directory => {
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
            EntryKind::File => {
                let next = plan
                    .files
                    .get(member)
                    .and_then(|change| change.new.as_ref())
                    .ok_or_else(|| edited(&target))?;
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
                hashes.insert(member.clone(), next.clone());
                Some(stamp(&target)?)
            }
        };
        members.push(Member {
            path: member.clone(),
            kind: *entry,
            stamp,
        });
    }
    for directory in directories {
        sync_directory(&root.join(directory))?;
    }
    Ok((Snapshot::Bundle(members), ContentHashes::Bundle(hashes)))
}

pub fn retain_members(root: &Path, plan: &BundlePlan, backup: Option<&Path>) -> Result<()> {
    if let Some(backup) = backup {
        let files = plan.files.iter().filter_map(|(path, file)| {
            (file.old.is_some() && file.old != file.new).then_some(path)
        });
        let directories = plan.backup_directories.then_some(&plan.remove_directories);
        super::apply::check_target_names(backup, files.chain(directories.into_iter().flatten()))?;
    }
    let mut paths = ExactPaths::default();
    let retire = |paths: &mut ExactPaths, member: &LocalPath, change: &CheckoutFile| {
        let Some(expected) = change.old.as_ref().filter(|_| change.old != change.new) else {
            return Ok(());
        };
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
    for (member, change) in &plan.files {
        if member.as_str() == IGNORE_FILE {
            manifest = Some((member, change));
        } else {
            retire(&mut paths, member, change)?;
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
    if let Some((member, change)) = manifest {
        retire(&mut paths, member, change)?;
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
