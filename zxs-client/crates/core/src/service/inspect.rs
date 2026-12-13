use std::collections::BTreeSet;

use rayon::prelude::*;

use super::{
    EntryKind, Error, FileState, InterruptedCheckout, Layout, LocalPath, Path, PathBuf, Result,
    Snapshot, Status, Track, Workspace, browse, zip_bundle,
};
use crate::domain::{Blake3Hash, BundleSnapshot, Stamp};
use crate::store::{
    digest,
    layout::{entry_metadata, stamp},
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
        .map(|track| tracked_status(layout, track, verify_contents))
        .collect();
    let mut statuses = Vec::new();
    let mut links = Vec::new();
    for item in tracked {
        let (status, refreshed) = match item {
            Err(Error::SymbolicLink(path)) => {
                links.push(path);
                continue;
            }
            result => result?,
        };
        if let Some(track) = refreshed {
            workspace.db.relocate(&track.path, &track)?;
        }
        statuses.push(status);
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

fn tracked_status(
    layout: &Layout,
    track: &Track,
    verify: bool,
) -> Result<(Status, Option<Box<Track>>)> {
    let (state, checked) = match inspect_track(layout, track, true, verify) {
        Err(Error::Invalid(_)) => (FileState::Modified, Checked::default()),
        result => result?,
    };
    let bundle = matches!(track.snapshot, Snapshot::Bundle(_));
    let status = Status {
        container_id: Some(track.container_id.clone()),
        version: Some(track.version),
        custom_checkout: !track.mirrored && matches!(state, FileState::Missing),
        state,
        file_digest: checked.digest,
        remote_missing: track.remote_missing,
        restored_from: track.restored_from,
        ..browse::untracked(track.path.clone(), bundle)
    };
    Ok((status, checked.refreshed))
}

pub(super) fn local_state(
    layout: &Layout,
    track: &Track,
    verify_contents: bool,
) -> Result<FileState> {
    inspect_track(layout, track, false, verify_contents).map(|(state, _)| state)
}

#[derive(Default)]
struct Checked {
    digest: Option<(Stamp, Blake3Hash)>,
    refreshed: Option<Box<Track>>,
}

impl Workspace {
    pub(super) fn sync_state(&self, track: &mut Track, verify: bool) -> Result<FileState> {
        let (state, checked) = inspect_track(&self.layout, track, false, verify)?;
        if let Some(current) = checked.refreshed {
            *track = *current;
            self.db.relocate(&track.path, track)?;
        }
        Ok(state)
    }
}

fn stable_digest(path: &Path, before: &Stamp) -> Result<Blake3Hash> {
    let hash = digest::file(path)?;
    if stamp(path)? != *before {
        let path = path.display();
        return Err(Error::LocalConflict(format!("校验期间文件已改变：{path}")));
    }
    Ok(hash)
}

fn inspect_track(
    layout: &Layout,
    track: &Track,
    directory_scan: bool,
    verify: bool,
) -> Result<(FileState, Checked)> {
    let mut checked = Checked::default();
    let target = match layout.path(&track.path) {
        Err(Error::LocalConflict(_)) if directory_scan => return Ok((FileState::Missing, checked)),
        result => result?,
    };
    let dirty = Ok((FileState::Modified, Checked::default()));
    match (&track.snapshot, entry_metadata(&target)?) {
        (_, None) => return Ok((FileState::Missing, checked)),
        _ if track.restored_from.is_some() => return dirty,
        (Snapshot::File(file), Some((EntryKind::File, metadata))) => {
            let seen = Stamp::from_metadata(&metadata)?;
            if seen != file.stamp && !(verify && seen.size == file.stamp.size) {
                return dirty;
            }
            if verify {
                let hash = stable_digest(&target, &seen)?;
                if hash != file.blake3 {
                    checked.digest = Some((seen, hash));
                    return Ok((FileState::Modified, checked));
                }
                if seen != file.stamp {
                    checked.refreshed = Some(Box::new(Track {
                        snapshot: Snapshot::file(seen, hash),
                        ..track.clone()
                    }));
                }
            }
        }
        (Snapshot::Bundle(previous), Some((EntryKind::Directory, _)))
            if let Some(manifest) = zip_bundle::manifest_path(&target)? =>
        {
            let members = zip_bundle::collect(&target, &manifest)?;
            return inspect_bundle(track, previous, &members, verify);
        }
        _ => return dirty,
    }
    Ok((FileState::Clean, checked))
}

fn inspect_bundle(
    track: &Track,
    previous: &BundleSnapshot,
    members: &[zip_bundle::ScannedMember],
    verify: bool,
) -> Result<(FileState, Checked)> {
    let dirty = Ok((FileState::Modified, Checked::default()));
    let pairs = members.iter().zip(previous);
    if members.len() != previous.len()
        || !pairs.clone().all(|(member, (path, file))| {
            let seen = member.stamp.as_ref();
            let saved = file.as_ref().map(|file| &file.stamp);
            member.path == *path
                && (seen == saved || verify && seen.map(|s| s.size) == saved.map(|s| s.size))
        })
    {
        return dirty;
    }
    let mut checked = Checked::default();
    if !verify {
        return Ok((FileState::Clean, checked));
    }
    // Discard all tentative stamp updates if even one included member changed.
    for (member, (path, file)) in pairs {
        let (Some(seen), Some(file)) = (&member.stamp, file) else {
            continue;
        };
        zip_bundle::check_source(&member.source, path.depth())?;
        if stable_digest(&member.source, seen)? != file.blake3 {
            return dirty;
        }
        if seen == &file.stamp {
            continue;
        }
        let current = checked
            .refreshed
            .get_or_insert_with(|| Box::new(track.clone()));
        if let Snapshot::Bundle(saved) = &mut current.snapshot
            && let Some(Some(data)) = saved.get_mut(path)
        {
            data.stamp.clone_from(seen);
        }
    }
    Ok((FileState::Clean, checked))
}
