use std::{collections::BTreeSet, path::PathBuf};

use rayon::prelude::*;

use super::{Workspace, browse};

use crate::{
    domain::{
        Blake3Hash, BundleSnapshot, EntryKind, Error, FileState, InterruptedCheckout, LocalPath,
        Result, Snapshot, Stamp, Status, Track,
    },
    store::{
        digest,
        layout::{Layout, entry_metadata},
    },
    zip_bundle::{self, ScannedMember},
};

pub(super) fn status(
    workspace: &Workspace,
    tracks: &[Track],
    checkouts: &[InterruptedCheckout],
    (directory, verify_contents): (&LocalPath, bool),
) -> Result<(Vec<Status>, Vec<PathBuf>, BTreeSet<LocalPath>)> {
    let tracked_paths = tracks.iter().map(|track| {
        let is_file = matches!(track.snapshot, Snapshot::File(_));
        (track.path.clone(), is_file)
    });
    let pending = checkouts.iter().map(|entry| (entry.path.clone(), false));
    let warnings = workspace
        .manifests_in(tracked_paths.chain(pending), Some(directory))
        .map(|(path, result)| result.map(|()| path))
        .collect::<Result<_>>()?;
    let layout = &workspace.layout;
    let interrupted: BTreeSet<_> = checkouts.iter().map(|entry| &entry.container_id).collect();
    let tracked: Vec<_> = tracks
        .par_iter()
        .filter(|track| !interrupted.contains(&track.container_id))
        .map(|track| {
            let (state, file_digest) = match inspect_track(layout, track, true, verify_contents) {
                Err(Error::Invalid(_)) => (FileState::Modified, None),
                result => result?,
            };
            let bundle = matches!(track.snapshot, Snapshot::Bundle(_));
            Ok(Status {
                container_id: Some(track.container_id.clone()),
                version: Some(track.version),
                state,
                file_digest,
                remote_missing: track.remote_missing,
                restored_from: track.restored_from,
                ..browse::untracked(track.path.clone(), bundle)
            })
        })
        .collect();
    let mut statuses = Vec::new();
    let mut links = Vec::new();
    for item in tracked {
        match item {
            Ok(status) => statuses.push(status),
            Err(Error::SymbolicLink(path)) => links.push(path),
            Err(error) => return Err(error),
        }
    }
    for checkout in checkouts
        .iter()
        .filter(|entry| browse::contains(directory, &entry.path))
    {
        statuses.push(Status {
            container_id: Some(checkout.container_id.clone()),
            version: Some(checkout.version),
            state: FileState::Interrupted,
            remote_missing: checkout.remote_missing,
            backup: checkout
                .backup
                .as_ref()
                .map(|path| layout.root.join(path))
                .filter(|path| path.exists()),
            ..browse::untracked(checkout.path.clone(), checkout.kind == EntryKind::Directory)
        });
    }
    Ok((statuses, links, warnings))
}

pub(super) fn local_state(
    layout: &Layout,
    track: &Track,
    verify_contents: bool,
) -> Result<FileState> {
    inspect_track(layout, track, false, verify_contents).map(|(state, _)| state)
}

fn inspect_track(
    layout: &Layout,
    track: &Track,
    directory_scan: bool,
    verify_contents: bool,
) -> Result<(FileState, Option<(Stamp, Blake3Hash)>)> {
    let target = match layout.path(&track.path) {
        Err(Error::LocalConflict(_)) if directory_scan => {
            return Ok((FileState::Missing, None));
        }
        result => result?,
    };
    // Directory submission compares contents even when an editor only touched the timestamp.
    let content_only = directory_scan && verify_contents;
    match (&track.snapshot, entry_metadata(&target)?) {
        (_, None) => return Ok((FileState::Missing, None)),
        _ if track.restored_from.is_some() => return Ok((FileState::Modified, None)),
        (Snapshot::File(file), Some((EntryKind::File, metadata))) => {
            let stamp = Stamp::from_metadata(&metadata)?;
            if stamp != file.stamp && !(content_only && stamp.size == file.stamp.size) {
                return Ok((FileState::Modified, None));
            }
            if let Some(actual) = verify_contents.then(|| digest::file(&target)).transpose()?
                && actual != file.blake3
            {
                return Ok((FileState::Modified, Some((stamp, actual))));
            }
        }
        (Snapshot::Bundle(previous), Some((EntryKind::Directory, _)))
            if let Some(manifest) = zip_bundle::manifest_path(&target)? =>
        {
            let members = zip_bundle::collect(&target, &manifest)?;
            if !same_bundle_contents(&members, previous, verify_contents, content_only)? {
                return Ok((FileState::Modified, None));
            }
        }
        _ => return Ok((FileState::Modified, None)),
    }
    Ok((FileState::Clean, None))
}

fn same_bundle_contents(
    members: &[ScannedMember],
    previous: &BundleSnapshot,
    verify: bool,
    content_only: bool,
) -> Result<bool> {
    let pairs = members.iter().zip(previous);
    if members.len() != previous.len()
        || !pairs.clone().all(|(member, (path, file))| {
            let seen = member.stamp.as_ref();
            let saved = file.as_ref().map(|file| &file.stamp);
            member.path == *path
                && (seen == saved || content_only && seen.map(|s| s.size) == saved.map(|s| s.size))
        })
    {
        return Ok(false);
    }
    if verify {
        for (member, (path, file)) in pairs {
            let Some(file) = file else { continue };
            zip_bundle::check_source(&member.source, path.depth())?;
            if digest::file(&member.source)? != file.blake3 {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
