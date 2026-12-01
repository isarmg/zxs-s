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
    domain::{ContentHashes, Detail, FileState, InterruptedCheckout, Revision},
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
        let metadata = if selected.is_some() {
            remote
                .detail(&request.id)
                .map(|detail| (detail.container, Some(detail.versions)))
        } else {
            remote
                .summary(&request.id)
                .map(|container| (container, None))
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
        let tracking = (prior.as_mut(), interrupted.as_mut());
        self.bind_container(remote, &container, tracking)?;
        let (container, version, inspect_zip) = if let Some(versions) = history {
            let (container, version) = Detail {
                container,
                versions,
            }
            .select_version(selected)?;
            let inspect_zip =
                zip_bundle::zip_stem(version.preview_name(&container).as_str()).is_some();
            (container, DownloadVersion::from(&version), inspect_zip)
        } else {
            let version = DownloadVersion::from(&container);
            let inspect_zip = zip_bundle::zip_stem(container.name.as_str()).is_some();
            (container, version, inspect_zip)
        };
        if interrupted.is_none()
            && request.choice != Checkout::Backup
            && let Some(track) = &prior
        {
            let state = local_state(&self.layout, track)?;
            let same_restoration = matches!(&track.hashes, ContentHashes::File(hash)
                if track.restored_from == Some(version.number) && hash == &version.blake3);
            if matches!(state, FileState::Modified) && !same_restoration {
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
                inspect_zip,
                prior,
                interrupted,
            },
        )
    }

    pub(super) fn checkout_selected(
        &self,
        remote: &Remote,
        request: CheckoutRequest,
        selection: Selection<'_>,
    ) -> Result<CheckoutResult> {
        let restored_against = preflight::restoration_baseline(&request, &selection)?;
        let version = selection.version;
        let saved_kind = selection.interrupted.as_ref().map(|entry| entry.kind);
        let inspect_zip =
            saved_kind.map_or(selection.inspect_zip, |kind| kind == EntryKind::Directory);
        let local = self.checkout_destination(&request, &selection)?;
        self.require_outside_bundle(local.parent().as_ref())?;
        let path = self.layout.path(&local)?;
        preflight_creation(&path)?;
        let staged = if inspect_zip {
            let stage = self.checkout_stage(&path, true)?;
            let payload = stage.child("payload");
            remote.download_version(&request.id, version, &payload)?;
            Some((stage, Bundle::open(&payload)?))
        } else {
            None
        };
        let bundle = matches!(&staged, Some((_, Some(_))));
        let install = self.prepare_install(&request, selection, local, bundle)?;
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
