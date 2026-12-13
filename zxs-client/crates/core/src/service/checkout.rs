mod install;
mod preflight;

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::Serialize;

use super::{
    Container, ContainerId, EntryKind, Error, LocalPath, Remote, Result, Track, VersionNum,
    Workspace, local_state, occupied_path,
};
use crate::{
    domain::{FileState, InterruptedCheckout, Revision, Snapshot, Version},
    store::layout::{TempDir, kind, mount_boundary, parent, preflight_creation},
    transport::DownloadVersion,
    zip_bundle::{self, Bundle, Checkout},
};

pub struct CheckoutRequest {
    pub id: ContainerId,
    pub version: Option<VersionNum>,
    pub destination: Option<PathBuf>,
    pub choice: Checkout,
}

#[derive(Serialize)]
pub struct CheckoutResult {
    pub path: PathBuf,
    pub local: LocalPath,
    pub version: VersionNum,
    pub backup: Option<PathBuf>,
    pub bundle: bool,
    pub restored_from: Option<VersionNum>,
}

pub(super) struct Selection<'a> {
    pub container: &'a Container,
    pub version: &'a DownloadVersion,
    pub inspect_zip: bool,
    pub prior: Option<Track>,
    pub interrupted: Option<InterruptedCheckout>,
}

struct Install {
    path: PathBuf,
    local: LocalPath,
    previous: Option<Track>,
    source: Option<PathBuf>,
    kind: EntryKind,
    choice: Checkout,
    accept_untracked: bool,
    interrupted: Option<InterruptedCheckout>,
    mirrored: bool,
}

impl Workspace {
    /// # Errors
    ///
    /// Returns an error on server or integrity failures or if local data cannot be safely replaced.
    pub fn checkout(
        &self,
        remote: &Remote,
        mut request: CheckoutRequest,
    ) -> Result<CheckoutResult> {
        let mut interrupted = self.db.interrupted_checkout(&request.id)?;
        let selected = interrupted
            .as_ref()
            .map(|entry| entry.version)
            .or(request.version);
        let metadata = match selected {
            Some(number) => remote
                .detail(&request.id)
                .map(|detail| (detail.container, Some((detail.versions, number)))),
            None => remote
                .summary(&request.id)
                .map(|container| (container, None)),
        };
        let (container, history) = match metadata {
            Err(error @ Error::Remote { status: 404, .. }) => {
                let track = self.db.track_for_container(&request.id)?;
                if let Some(track) = track.filter(|track| track.endpoint == remote.endpoint()) {
                    return Err(self.mark_missing(&track.path)?);
                }
                self.db
                    .mark_checkout_missing(&request.id, remote.endpoint())?;
                return Err(error);
            }
            result => result?,
        };
        let mut prior = self.db.track_for_container(&request.id)?;
        if interrupted.is_none()
            && selected.is_none_or(|number| number == container.latest_version)
            && let Some(track) = &prior
        {
            track.check_revision(&container)?;
        }
        let tracking = (prior.as_mut(), interrupted.as_mut());
        self.bind_container(remote, &container, tracking)?;
        let historical = history
            .map(|(versions, number)| Version::from_history(versions, number))
            .transpose()?;
        let (version, name) = match &historical {
            Some(version) => (
                DownloadVersion::from(version),
                version.preview_name(&container),
            ),
            None => (DownloadVersion::from(&container), &container.name),
        };
        if interrupted.is_none()
            && request.choice != Checkout::Backup
            && let Some(track) = &mut prior
        {
            let state = self.replacement_state(track)?;
            let repeat = track.restored_from == Some(version.number)
                && track
                    .snapshot
                    .file_hash()
                    .is_none_or(|hash| hash == &version.blake3);
            if matches!(state, FileState::Modified) && !repeat {
                return Err(Error::CheckoutConflict);
            }
            // A missing file can be explicitly restored. Preserve a deletion made during transfer.
            if !matches!(state, FileState::Missing) {
                request.choice = Checkout::ReplaceExisting;
            }
        }
        self.checkout_selected(
            remote,
            request,
            Selection {
                container: &container,
                version: &version,
                inspect_zip: zip_bundle::zip_stem(name.as_str()).is_some(),
                prior,
                interrupted,
            },
        )
    }

    // Matched stamps are still checked at publication. A late deletion is not a restore request.
    pub(super) fn replacement_state(&self, track: &mut Track) -> Result<FileState> {
        let state = local_state(&self.layout, track, false)?;
        if matches!(state, FileState::Modified)
            && matches!(self.sync_state(track, true)?, FileState::Clean)
        {
            return Ok(FileState::Clean);
        }
        Ok(state)
    }

    pub(super) fn checkout_selected(
        &self,
        remote: &Remote,
        request: CheckoutRequest,
        mut selection: Selection<'_>,
    ) -> Result<CheckoutResult> {
        let restored_against = preflight::restoration_baseline(&request, &selection)?;
        let version = selection.version;
        let saved_kind = selection.interrupted.as_ref().map(|entry| entry.kind);
        let inspect_zip =
            saved_kind.map_or(selection.inspect_zip, |kind| kind == EntryKind::Directory);
        let local = self.checkout_destination(&request, &selection)?;
        let path = self.checkout_path(&local)?;
        preflight_creation(&path)?;
        // The workspace lock keeps tracking stable across the payload transfer.
        self.check_local_target(&local, Some(&selection.container.container_id))?;
        let staged = if inspect_zip {
            // Check before downloading, then recheck after identifying the payload type.
            self.check_destination_occupancy(&request, &selection, &path)?;
            if selection.interrupted.is_none()
                && restored_against.is_none()
                && request.choice != Checkout::Backup
                && let Some(track) = selection.prior.as_mut()
                && track.path == local
                && track.version == version.number
                && track.remote_blake3.as_ref() == Some(&version.blake3)
                && matches!(track.snapshot, Snapshot::Bundle(_))
                && matches!(self.sync_state(track, true)?, FileState::Clean)
            {
                zip_bundle::require_bundle_suffix(local.name())?;
                return Ok(CheckoutResult {
                    path,
                    local,
                    version: version.number,
                    backup: None,
                    bundle: true,
                    restored_from: None,
                });
            }
            let stage = self.checkout_stage(&path, true)?;
            let payload = stage.child("payload");
            remote.download_version(&request.id, version, &payload)?;
            Some((stage, Bundle::open(&payload)?))
        } else {
            None
        };
        let bundle = matches!(&staged, Some((_, Some(_))));
        let install = self.plan_install(&request, selection, local, bundle)?;
        let job = install::Publication {
            remote,
            id: request.id,
            install,
            version,
            restored_against,
        };
        match staged {
            Some((stage, Some(archive))) => self.publish_bundle(job, &stage, archive),
            Some((stage, None)) => self.publish_file(job, &stage),
            None => self.checkout_regular_file(job),
        }
    }

    fn checkout_path(&self, local: &LocalPath) -> Result<PathBuf> {
        self.require_outside_bundle(local.parent().as_ref())?;
        self.layout.path(local)
    }

    fn checkout_stage(&self, path: &Path, use_existing_directory: bool) -> Result<TempDir> {
        let stage = |directory| TempDir::create(&self.layout.checkout_storage(directory)?);
        let allow_inside = use_existing_directory && kind(path)? == Some(EntryKind::Directory);
        if allow_inside && mount_boundary(path)? {
            return stage(path);
        }
        match stage(parent(path)?) {
            Err(Error::Io(error))
                if allow_inside
                    && matches!(
                        error.kind(),
                        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                    ) =>
            {
                stage(path)
            }
            result => result,
        }
    }

    pub(super) fn destination(&self, container: &Container) -> Result<LocalPath> {
        let directory = container.folder.as_str().trim_start_matches('/');
        self.layout
            .local(&Path::new(directory).join(container.name.as_str()))
    }
}
