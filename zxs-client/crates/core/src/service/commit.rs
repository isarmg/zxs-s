use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{
    domain::{
        Blake3Hash, CommitTarget, ConflictReason, ContainerId, ContentHashes, InterruptedCheckout,
        MemberHashes, NewVersion, Stamp, Status,
    },
    store::layout::{TempDir, stamp},
    transport::{KnownFolders, UploadFile},
};

use super::{
    Commit, Container, EntryKind, Error, FileName, FolderPath, LocalPath, NewContainer, Remote,
    Result, Snapshot, Track, Workspace, invalid, kind, zip_bundle,
};

mod conflict;
mod directory;

#[derive(Clone, Copy)]
pub enum ConflictChoice {
    Stop,
    Append,
    New,
    Pull,
}

pub struct CommitRequest {
    pub path: PathBuf,
    pub expected_container: Option<CommitTarget>,
    pub folder: Option<FolderPath>,
    pub name: Option<FileName>,
    pub tags: Vec<String>,
    pub on_conflict: ConflictChoice,
}

#[derive(Serialize)]
#[serde(tag = "outcome", content = "data", rename_all = "snake_case")]
pub enum CommitOutcome {
    Committed {
        #[serde(flatten)]
        commit: Box<Commit>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        symlink_warnings: Vec<String>,
    },
    Pulled(super::CheckoutResult),
}

enum Target<'a> {
    Existing(&'a Container),
    New(NewContainer),
}

struct Contents {
    path: PathBuf,
    snapshot: Snapshot,
    members: MemberHashes,
    symlink_warnings: Vec<String>,
    _stage: Option<TempDir>,
}

impl Contents {
    fn upload(&self, checked: Option<(Stamp, Blake3Hash)>) -> Result<UploadFile> {
        let mut file = UploadFile::open(&self.path)?;
        if let (Some((verified, hash)), Snapshot::File(snapshot)) = (checked, &self.snapshot)
            && verified == *snapshot
        {
            file.hash = Some(hash);
        }
        Ok(file)
    }
}

struct CommitJob<'a> {
    remote: &'a Remote,
    checkouts: &'a [InterruptedCheckout],
    contents: &'a Contents,
    local: &'a LocalPath,
    prior: Option<&'a Track>,
    file: UploadFile,
}

impl CommitJob<'_> {
    fn check_source(&self) -> Result<()> {
        if let Snapshot::File(previous) = &self.contents.snapshot
            && (self.file.size != previous.size || stamp(&self.contents.path)? != *previous)
        {
            return Err(Error::LocalConflict(
                "local file changed while preparing upload".into(),
            ));
        }
        Ok(())
    }
}

impl Workspace {
    /// # Errors
    /// Returns an error if preparation, upload, tracking, or the selected conflict resolution fails.
    pub fn commit(&self, remote: &Remote, request: &CommitRequest) -> Result<CommitOutcome> {
        self.commit_entry(
            remote,
            request,
            None,
            &self.db.all_checkouts()?,
            &mut KnownFolders::default(),
            |track| remote.summary(&track.container_id),
        )
    }

    fn commit_entry(
        &self,
        remote: &Remote,
        request: &CommitRequest,
        scanned: Option<&Status>,
        checkouts: &[InterruptedCheckout],
        folders: &mut KnownFolders,
        summary: impl FnOnce(&Track) -> Result<Container>,
    ) -> Result<CommitOutcome> {
        let local = scanned.map_or_else(
            || self.layout.local(&request.path),
            |entry| Ok(entry.path.clone()),
        )?;
        let path = self.layout.path(&local)?;
        self.require_outside_bundle(local.parent().as_ref())?;
        let expected = request.expected_container.as_ref();
        let tracked = self.commit_track(remote, &local, expected, checkouts, summary)?;
        let choice = request.on_conflict;
        let save_as = matches!(choice, ConflictChoice::New);
        if save_as && request.name.is_none() && request.folder.is_none() {
            return Err(invalid("saving as new requires --name or --folder"));
        }
        let existing = tracked.as_ref().filter(|_| !save_as);
        let conflict = if let Some((track, container)) = existing {
            let path = container.folder.child(&container.name)?;
            if let Some(CommitTarget::At { path: expected, .. }) = &request.expected_container
                && matches!(choice, ConflictChoice::Append)
                && &path != expected
            {
                return Err(conflict::moved_error(track, path));
            }
            let moved = track.mirrored && track.path.as_str() != &path.as_str()[1..];
            let error = moved
                .then(|| conflict::moved_error(track, path))
                .or_else(|| conflict::revision_error(track, container));
            match (choice, error) {
                (ConflictChoice::Stop, Some(error)) if moved => return Err(error),
                (ConflictChoice::Pull, Some(_)) => {
                    return self.pull(remote, track.container_id.clone(), None);
                }
                (ConflictChoice::Pull, None) if request.expected_container.is_some() => {
                    return Err(invalid("此文件已恢复同步，请刷新工作区后重试"));
                }
                (_, error) => error,
            }
        } else {
            None
        };
        let prior = tracked.as_ref().map(|(track, _)| track);
        let contents = self.prepare(&path, &local, scanned.is_none().then_some(remote), prior)?;
        let mut job = CommitJob {
            remote,
            checkouts,
            contents: &contents,
            local: &local,
            prior,
            file: contents.upload(scanned.and_then(|entry| entry.file_digest.clone()))?,
        };
        let target = match existing {
            Some((_, container)) => Target::Existing(container),
            _ => Target::New(new_container(
                request,
                &local,
                &contents.snapshot,
                tracked.as_ref().map(|(_, container)| container),
            )?),
        };
        if let Some(error) = conflict {
            return self.handle_conflict(&mut job, request, &target, Some(error), true);
        }
        if !save_as
            && matches!(
                request.expected_container,
                Some(CommitTarget::SameName { .. })
            )
        {
            return self.handle_conflict(&mut job, request, &target, None, false);
        }
        if let Target::New(new) = &target {
            crate::domain::validate_tags(&new.tags)?;
            new.folder.child(&new.name)?;
            if let Some((_, original)) = &tracked {
                folders.remember(original.folder.clone());
            }
            folders.ensure(remote, &new.folder)?;
        }
        match self.send(&mut job, &target) {
            Err(error)
                if matches!(
                    (&target, error.conflict_reason()),
                    (Target::New(_), Some(ConflictReason::TargetOccupied))
                        | (
                            Target::Existing(_),
                            Some(ConflictReason::PathChanged | ConflictReason::VersionChanged)
                        )
                ) =>
            {
                self.handle_conflict(&mut job, request, &target, Some(error), false)
            }
            result => result,
        }
    }

    fn pull(&self, remote: &Remote, id: ContainerId, to: Option<PathBuf>) -> Result<CommitOutcome> {
        let request = super::CheckoutRequest {
            id,
            version: None,
            destination: to,
            choice: super::Checkout::Backup,
        };
        self.checkout(remote, request).map(CommitOutcome::Pulled)
    }

    fn commit_track(
        &self,
        remote: &Remote,
        local: &LocalPath,
        expected: Option<&CommitTarget>,
        checkouts: &[InterruptedCheckout],
        summary: impl FnOnce(&Track) -> Result<Container>,
    ) -> Result<Option<(Track, Container)>> {
        let expected_id = match expected {
            Some(CommitTarget::Tracked(id) | CommitTarget::At { tracked: id, .. }) => Some(id),
            _ => None,
        };
        let track = self.track_at(local, expected_id)?;
        if matches!(expected, Some(CommitTarget::SameName { .. })) && track.is_some() {
            return Err(invalid("本地追踪对象已更换，请刷新工作区后重试"));
        }
        if checkouts.iter().any(|entry| {
            *local == entry.path
                || local.below(&entry.path)
                || entry.path.below(local)
                || track
                    .as_ref()
                    .is_some_and(|track| track.container_id == entry.container_id)
        }) {
            return Err(Error::CheckoutInterrupted);
        }
        let Some(mut track) = track else {
            return Ok(None);
        };
        let summary = summary(&track);
        match self.bind_tracked_summary(remote, &mut track, summary) {
            Err(Error::Remote { status: 404, .. }) => Err(self.mark_missing(local)?),
            result => Ok(Some((track, result?))),
        }
    }

    fn prepare(
        &self,
        path: &Path,
        local: &LocalPath,
        disk_check: Option<&Remote>,
        track: Option<&Track>,
    ) -> Result<Contents> {
        match kind(path)? {
            Some(EntryKind::File) => {
                self.check_local_target(local, track.map(|track| &track.container_id))?;
                if track.is_some_and(|track| matches!(track.snapshot, Snapshot::Bundle(_))) {
                    return Err(Error::LocalConflict(
                        "本地路径原为目录包，请检出后再提交目录".into(),
                    ));
                }
                Ok(Contents {
                    path: path.into(),
                    snapshot: Snapshot::File(stamp(path)?),
                    members: MemberHashes::new(),
                    symlink_warnings: Vec::new(),
                    _stage: None,
                })
            }
            Some(EntryKind::Directory) => {
                zip_bundle::require_bundle_suffix(local.name())?;
                if track.is_none() {
                    super::bundle_workspace::bundle_parent(local, disk_check)?;
                }
                self.check_bundle_directory(local, track)?;
                let manifest = zip_bundle::manifest_path(path)?
                    .ok_or_else(|| invalid("a bundle requires a root .zxsignore file"))?;
                let scanned = zip_bundle::collect_for_commit(path, &manifest)?;
                let stage = self.layout.staged()?;
                let archive = stage.child("bundle.zip");
                let hashes = zip_bundle::pack(&scanned.members, &archive, scanned.manifest_hash)?;
                let members = scanned
                    .members
                    .into_iter()
                    .map(|(member, _)| member)
                    .collect();
                Ok(Contents {
                    path: archive,
                    snapshot: Snapshot::Bundle(members),
                    members: hashes,
                    symlink_warnings: self.display_paths(&scanned.links),
                    _stage: Some(stage),
                })
            }
            None => Err(invalid(format!("missing local path {}", path.display()))),
        }
    }

    fn send(&self, job: &mut CommitJob<'_>, target: &Target<'_>) -> Result<CommitOutcome> {
        if let Target::Existing(container) = target
            && matches!(job.contents.snapshot, Snapshot::Bundle(_))
            && zip_bundle::zip_stem(container.name.as_str()).is_none()
        {
            return Err(invalid("目录包名称须以 .zip 结尾"));
        }
        if matches!(job.contents.snapshot, Snapshot::File(_)) {
            job.file.ensure_digest()?;
            job.check_source()?;
        }
        let commit = match target {
            Target::Existing(container) => {
                let id = &container.container_id;
                let result = job.remote.append(
                    id,
                    &NewVersion {
                        expected_version: container.latest_version,
                        expected_path: container.folder.child(&container.name)?,
                    },
                    &mut job.file,
                );
                self.record_unavailable(job, id, result)?
            }
            Target::New(new) => job.remote.create(new, &mut job.file)?,
        };
        self.record_commit(job, commit)
    }

    fn record_unavailable<T>(
        &self,
        job: &CommitJob<'_>,
        id: &ContainerId,
        result: Result<T>,
    ) -> Result<T> {
        match (job.prior, result) {
            (Some(track), Err(Error::Remote { status: 404, .. }))
                if &track.container_id == id && track.endpoint == job.remote.endpoint() =>
            {
                Err(self.mark_missing(&track.path)?)
            }
            (_, result) => result,
        }
    }

    fn record_commit(&self, job: &CommitJob<'_>, commit: Commit) -> Result<CommitOutcome> {
        let bundle = matches!(job.contents.snapshot, Snapshot::Bundle(_));
        let mirror = self.destination(&commit.container)?;
        let mirrored = job
            .prior
            .filter(|track| track.container_id == commit.container.container_id)
            .map_or(mirror == *job.local, |track| track.mirrored);
        let track = Track {
            path: job.local.clone(),
            container_id: commit.container.container_id.clone(),
            version: commit.version.version,
            endpoint: job.remote.endpoint().into(),
            remote_missing: false,
            mirrored,
            remote_blake3: bundle.then(|| commit.version.blake3.clone()),
            restored_from: None,
            snapshot: job.contents.snapshot.clone(),
            hashes: if bundle {
                ContentHashes::Bundle(job.contents.members.clone())
            } else {
                ContentHashes::File(commit.version.blake3.clone())
            },
        };
        self.db.save_track(&track, None)?;
        Ok(CommitOutcome::Committed {
            commit: Box::new(commit),
            symlink_warnings: job.contents.symlink_warnings.clone(),
        })
    }
}

fn new_container(
    request: &CommitRequest,
    local: &LocalPath,
    snapshot: &Snapshot,
    original: Option<&Container>,
) -> Result<NewContainer> {
    let folder = match request
        .folder
        .as_ref()
        .or_else(|| original.map(|container| &container.folder))
    {
        Some(folder) => folder.clone(),
        None => local.parent().as_ref().unwrap_or(local).remote_folder()?,
    };
    let name = match (&request.name, original) {
        (Some(name), _) => name.clone(),
        (None, Some(container)) => container.name.clone(),
        (None, None) => FileName::parse(local.name())?,
    };
    if matches!(snapshot, Snapshot::Bundle(_)) {
        zip_bundle::require_bundle_suffix(name.as_str())?;
    }
    let tags = original
        .filter(|_| request.tags.is_empty())
        .map_or_else(|| request.tags.clone(), |entry| entry.tags.clone());
    Ok(NewContainer { folder, name, tags })
}
