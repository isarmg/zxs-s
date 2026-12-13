use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use super::{
    Checkout, CheckoutRequest, EntryKind, Error, Install, LocalPath, Result, Revision, Selection,
    Track, VersionNum, Workspace, install::Publication, kind, mount_boundary, occupied_path,
    parent, zip_bundle,
};
use crate::{
    domain::{Blake3Hash, BundlePlan, InterruptedCheckout, Snapshot, TxId},
    store::layout::{IGNORE_FILE, TempDir, WORKSPACE_DIR, exact_entry, move_new, sync_directory},
};

pub(super) fn placement_marker(root: &Path, id: &TxId) -> Result<PathBuf> {
    let storage = root.join(WORKSPACE_DIR);
    let marker = storage.join(id.as_str());
    for path in [root, &storage, &marker] {
        if kind(path)? != Some(EntryKind::Directory) || !exact_entry(path)? {
            return Err(occupied_path(root));
        }
    }
    Ok(marker)
}

pub(super) fn restoration_baseline(
    request: &CheckoutRequest,
    selection: &Selection<'_>,
) -> Result<Option<Revision>> {
    if let Some(entry) = &selection.interrupted {
        if request.version.is_some_and(|v| v != entry.version) {
            return Err(Error::LocalConflict(format!(
                "上次检出中断于 v{}。请先在「工作区」重新检出该版本，再切换版本。",
                entry.version
            )));
        }
        if entry.placement.is_none() && request.choice != Checkout::Backup {
            return Err(Error::CheckoutInterrupted);
        }
        let hash = entry.payload_hash.as_ref().ok_or_else(|| {
            Error::LocalConflict("中断检出记录缺少原件哈希，已保留本地文件与备份".into())
        })?;
        if hash != &selection.version.blake3 {
            return Err(Error::LocalConflict(format!(
                "上次恢复的 v{} 内容已改变，已保留本地数据",
                entry.version
            )));
        }
        return Ok(entry.restored_against.clone());
    }
    let container = selection.container;
    let prior = selection.prior.as_ref();
    Ok((selection.version.number != container.latest_version)
        .then(|| prior.map_or_else(|| Revision::from(container), Track::baseline)))
}

impl Workspace {
    pub(super) fn check_destination_occupancy(
        &self,
        request: &CheckoutRequest,
        target: &Selection<'_>,
        path: &Path,
    ) -> Result<(Option<PathBuf>, bool)> {
        let source = target
            .prior
            .as_ref()
            .map(|track| self.layout.path(&track.path))
            .transpose()?;
        let permit_untracked = request.choice == Checkout::Backup
            && request.version.is_none()
            && request.destination.is_some();
        if kind(path)?.is_some()
            && source.as_deref() != Some(path)
            && target.interrupted.is_none()
            && !permit_untracked
        {
            return Err(occupied_path(path));
        }
        Ok((source, permit_untracked))
    }

    pub(super) fn plan_install(
        &self,
        request: &CheckoutRequest,
        target: Selection<'_>,
        local: LocalPath,
        bundle: bool,
    ) -> Result<Install> {
        let prior = target.prior.as_ref();
        if bundle {
            zip_bundle::require_bundle_suffix(local.name())?;
        } else if target.interrupted.is_none()
            && prior.is_some_and(|track| matches!(track.snapshot, Snapshot::Bundle(_)))
        {
            zip_bundle::require_bundle_suffix(target.container.name.as_str())?;
        }
        let path = self.layout.path(&local)?;
        let (source, accept_untracked) =
            self.check_destination_occupancy(request, &target, &path)?;
        let saved_mirror = target.interrupted.as_ref().and_then(|entry| entry.mirrored);
        let mirrored = match saved_mirror.or(prior.map(|track| track.mirrored)) {
            Some(mirrored) => mirrored,
            None => local == self.destination(target.container)?,
        };
        let mut install = Install {
            path,
            local,
            source,
            mirrored,
            choice: request.choice,
            accept_untracked,
            previous: target.prior,
            kind: EntryKind::from_is_file(!bundle),
            interrupted: target.interrupted,
        };
        if let Some(id) = install.placement() {
            if !bundle || install.previous.is_some() {
                return Err(Error::CheckoutInterrupted);
            }
            if kind(&install.path)?.is_some() {
                placement_marker(&install.path, id)?;
            } else {
                // Stopped before publication. A late arrival must still block installation.
                install.interrupted = None;
                install.accept_untracked = false;
            }
        }
        Ok(install)
    }

    // A durable intent alone is not ownership. The nonce moves with the complete tree.
    pub(super) fn place_bundle(&self, job: &Publication<'_>, stage: &TempDir) -> Result<bool> {
        let path = &job.install.path;
        let expanded = stage.child("expanded");
        let storage = expanded.join(WORKSPACE_DIR);
        fs::create_dir(&storage)?;
        fs::create_dir(storage.join(stage.id().as_str()))?;
        sync_directory(&storage)?;
        sync_directory(&expanded)?;
        self.record_pending_checkout(job, None, Some(stage.id().clone()))?;
        let Err(error) = move_new(&expanded, path) else {
            return Ok(true);
        };
        // A failed parent sync after rename must leave the operation recoverable.
        if kind(&expanded)?.is_none() {
            return Err(error);
        }
        self.db.forget(&job.install.local, Some(&job.id))?;
        match error {
            Error::Io(e) if e.kind() == ErrorKind::CrossesDevices => Ok(false),
            Error::Io(e) if e.kind() == ErrorKind::AlreadyExists => Err(occupied_path(path)),
            error => Err(error),
        }
    }

    pub(super) fn record_pending_checkout(
        &self,
        job: &Publication<'_>,
        retaining: Option<&Path>,
        placement: Option<TxId>,
    ) -> Result<Option<PathBuf>> {
        let backup = retaining
            .map(Path::to_path_buf)
            .or_else(|| job.install.previous_backup(self));
        let relative = backup
            .as_ref()
            .and_then(|path| path.strip_prefix(&self.layout.root).ok())
            .map(Path::to_path_buf);
        let reserved = placement.is_none() && job.install.reserves_target();
        let path = &self.checkout_path(&job.install.local)?;
        if reserved {
            fs::create_dir_all(parent(path)?)?;
            fs::create_dir(path).map_err(|error| match error.kind() {
                ErrorKind::AlreadyExists => occupied_path(path),
                _ => error.into(),
            })?;
        }
        let saved = self.db.start_checkout(&InterruptedCheckout {
            path: job.install.local.clone(),
            container_id: job.id.clone(),
            version: job.version.number,
            endpoint: job.remote.endpoint().into(),
            kind: job.install.kind,
            remote_missing: false,
            mirrored: Some(job.install.mirrored),
            payload_hash: Some(job.version.blake3.clone()),
            restored_against: job.restored_against.clone(),
            backup: relative,
            placement,
        });
        if reserved && saved.is_err() {
            let _ = fs::remove_dir(path);
        }
        saved?;
        Ok(backup)
    }

    pub(super) fn bundle_backup_directory<'a>(&self, install: &'a Install) -> Result<&'a Path> {
        let path = &install.path;
        let root = &self.layout.root;
        let recorded_inside = install
            .recorded_backup()
            .filter(|slot| !slot.is_absolute())
            .is_some_and(|slot| root.join(slot).starts_with(path.join(WORKSPACE_DIR)));
        if kind(path)? == Some(EntryKind::Directory) && (recorded_inside || mount_boundary(path)?) {
            Ok(path)
        } else {
            parent(path)
        }
    }

    pub(super) fn saved_bundle_backup(
        &self,
        install: &Install,
        directory: &Path,
    ) -> Result<Option<PathBuf>> {
        let path = &install.path;
        (install.source_elsewhere().is_none()
            && install.recorded_backup().is_some()
            && kind(path)? == Some(EntryKind::Directory)
            && !exact_entry(&path.join(IGNORE_FILE))?)
        .then(|| self.backup_slot(install, directory))
        .transpose()
    }

    pub(super) fn backup_slot(&self, install: &Install, directory: &Path) -> Result<PathBuf> {
        self.layout
            .checkout_backup(directory, install.recorded_backup())
    }

    pub(super) fn checkout_destination(
        &self,
        request: &CheckoutRequest,
        target: &Selection<'_>,
    ) -> Result<LocalPath> {
        let explicit = request
            .destination
            .as_deref()
            .map(|path| self.layout.local(path))
            .transpose()?;
        if let Some(entry) = &target.interrupted {
            if explicit.as_ref().is_some_and(|path| path != &entry.path) {
                return Err(Error::CheckoutInterrupted);
            }
            return Ok(entry.path.clone());
        }
        if let Some(path) = explicit {
            if let Some(track) = &target.prior
                && track.path != path
            {
                return Err(occupied_path(&self.layout.path(&track.path)?));
            }
            return Ok(path);
        }
        if let Some(track) = &target.prior {
            return Ok(self
                .moved_mirror(track, target.container)?
                .unwrap_or_else(|| track.path.clone()));
        }
        self.destination(target.container)
    }
}

impl Install {
    pub(super) fn placement(&self) -> Option<&TxId> {
        self.interrupted.as_ref()?.placement.as_ref()
    }

    pub(super) fn prior_here(&self) -> Option<&Track> {
        self.previous
            .as_ref()
            .filter(|track| track.path == self.local)
    }

    pub(super) fn owns_target(&self) -> bool {
        self.prior_here().is_some() || self.interrupted.is_some() || self.accept_untracked
    }

    pub(super) fn source_elsewhere(&self) -> Option<&Path> {
        self.source.as_deref().filter(|source| *source != self.path)
    }

    pub(super) fn recorded_backup(&self) -> Option<&Path> {
        self.interrupted.as_ref()?.backup.as_deref()
    }

    pub(super) fn previous_backup(&self, workspace: &Workspace) -> Option<PathBuf> {
        let path = workspace.layout.root.join(self.recorded_backup()?);
        path.exists().then_some(path)
    }

    pub(super) fn prior_file_hash(&self) -> Option<&Blake3Hash> {
        self.prior_here()?.snapshot.file_hash()
    }

    pub(super) fn reserves_target(&self) -> bool {
        self.kind == EntryKind::Directory && !self.owns_target()
    }

    pub(super) fn verify_target_file(&self, current: Option<&Blake3Hash>) -> Result<()> {
        match current {
            None => Ok(()),
            Some(_) if self.choice == Checkout::Backup && self.owns_target() => Ok(()),
            Some(hash) if self.prior_file_hash() == Some(hash) => Ok(()),
            Some(_) if self.prior_here().is_none() => Err(occupied_path(&self.path)),
            Some(_) => Err(Error::CheckoutConflict),
        }
    }

    pub(super) fn verify_target_bundle(
        &self,
        plan: &BundlePlan,
        version: VersionNum,
    ) -> Result<()> {
        let Some(track) = self.prior_here() else {
            return Ok(());
        };
        let members = match &track.snapshot {
            Snapshot::Bundle(members) if self.choice != Checkout::Backup => members,
            _ => return Ok(()),
        };
        // Reopening a restored version also checks its complete member list.
        if track.restored_from == Some(version) {
            let path = &self.path;
            if kind(path)? == Some(EntryKind::Directory) {
                let manifest = path.join(IGNORE_FILE);
                let (local, _) = zip_bundle::collect(path, &manifest, None)?;
                if local.iter().map(|entry| &entry.path).ne(members.keys()) {
                    return Err(Error::CheckoutConflict);
                }
            }
            let incoming = &plan.members;
            if incoming.len() != members.len() {
                return Err(Error::CheckoutConflict);
            }
            for ((path, hash), (old_path, old)) in incoming.iter().zip(members) {
                if path != old_path || hash.as_ref() != old.as_ref().map(|file| &file.blake3) {
                    return Err(Error::CheckoutConflict);
                }
            }
        }
        for (path, hash) in &plan.old_files {
            let old = members.get(path).and_then(Option::as_ref);
            if old.is_none_or(|file| file.blake3 != *hash) {
                return Err(Error::CheckoutConflict);
            }
        }
        Ok(())
    }
}
