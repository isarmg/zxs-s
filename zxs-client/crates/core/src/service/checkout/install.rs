use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{Blake3Hash, BundlePlan, FileState, Snapshot, invalid},
    service::inspect,
    store::{
        digest,
        layout::{
            TempDir, kind, mount_boundary, move_checked_file, move_new, parent,
            publish_staged_file, stamp,
        },
    },
    transport::DownloadVersion,
    zip_bundle::{self, Bundle, Checkout},
};

use super::{
    CheckoutResult, ContainerId, EntryKind, Error, Install, InterruptedCheckout, Remote, Result,
    Revision, Track, Workspace, occupied_path,
};

pub(super) struct Publication<'a> {
    pub remote: &'a Remote,
    pub id: ContainerId,
    pub install: Install,
    pub version: &'a DownloadVersion,
    pub restored_against: Option<Revision>,
}

struct Retirement {
    source: PathBuf,
    backup: PathBuf,
    bundle: Option<BundlePlan>,
    expected_file: Option<Blake3Hash>,
}

impl Workspace {
    pub(super) fn checkout_regular_file(&self, job: Publication<'_>) -> Result<CheckoutResult> {
        let path = &job.install.path;
        if job.install.choice != Checkout::Backup
            && job.install.prior_file_hash() == Some(&job.version.blake3)
            && kind(path)? == Some(EntryKind::File)
        {
            let stamp = stamp(path)?;
            let hash = digest::file(path)?;
            job.install.verify_target_file(Some(&hash))?;
            if job.version.size.is_some_and(|size| size != stamp.size) {
                return Err(invalid(
                    "local file length does not match the selected version",
                ));
            }
            return self.finish_checkout(job, Snapshot::file(stamp, hash), None);
        }
        let stage = self.checkout_stage(path, false)?;
        job.remote
            .download_version(&job.id, job.version, &stage.child("payload"))?;
        self.publish_file(job, &stage)
    }

    pub(super) fn publish_file(
        &self,
        job: Publication<'_>,
        stage: &TempDir,
    ) -> Result<CheckoutResult> {
        let path = &job.install.path;
        let hash = &job.version.blake3;
        let verify_after_move = job.install.choice != Checkout::Backup
            && job.install.prior_file_hash().is_some_and(|old| old != hash);
        let current = if !verify_after_move && kind(path)? == Some(EntryKind::File) {
            Some(digest::file(path)?)
        } else {
            None
        };
        job.install.verify_target_file(current.as_ref())?;
        let backup = if current.as_ref() == Some(hash) && job.install.source_elsewhere().is_none() {
            self.checkout_path(&job.install.local)?;
            job.install.previous_backup(self)
        } else {
            let retirement = self.prepare_retirement(&job.install)?;
            let backup = self.record_pending_checkout(
                &job,
                retirement.as_ref().map(|entry| entry.backup.as_path()),
            )?;
            self.retire_for_install(&job, retirement, backup.as_deref())?;
            fs::create_dir_all(parent(path)?)?;
            let result = publish_staged_file(&stage.child("payload"), path, &stage.id()?, hash);
            with_backup_context(result, backup.as_deref())?;
            backup
        };
        let snapshot = Snapshot::file(stamp(path)?, hash.clone());
        self.finish_checkout(job, snapshot, backup)
    }

    pub(super) fn publish_bundle(
        &self,
        job: Publication<'_>,
        stage: &TempDir,
        mut archive: Bundle,
    ) -> Result<CheckoutResult> {
        let install = &job.install;
        let path = &install.path;
        let expanded = stage.child("expanded");
        let prior = install.prior_here();
        let backup_directory = self.bundle_backup_directory(install)?;
        let saved_backup = self.saved_bundle_backup(install, backup_directory)?;
        let plan = zip_bundle::plan_bundle(
            path,
            &expanded,
            &mut archive,
            prior.map(|track| &track.snapshot),
            install.choice == Checkout::Backup && install.owns_target(),
            saved_backup.as_deref(),
        )?;
        if install.previous.is_none() && !install.owns_target() {
            let contents = zip_bundle::finish_bundle(&expanded, &plan, None)?;
            self.checkout_path(&install.local)?;
            match move_new(&expanded, path) {
                Ok(()) => return self.finish_checkout(job, contents, None),
                Err(Error::Io(error)) if error.kind() == ErrorKind::CrossesDevices => {}
                Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                    return Err(occupied_path(path));
                }
                Err(error) => return Err(error),
            }
        }
        install.verify_target_bundle(&plan, job.version.number)?;
        let retirement = self.prepare_retirement(install)?;
        let replacing_members = plan.retiring_files().next().is_some()
            || (plan.backup_directories && !plan.remove_directories.is_empty());
        if replacing_members && retirement.is_some() {
            return Err(occupied_path(path));
        }
        let bundle_backup = if replacing_members {
            Some(saved_backup.map_or_else(|| self.backup_slot(install, backup_directory), Ok)?)
        } else {
            None
        };
        let backup = self.record_pending_checkout(
            &job,
            bundle_backup
                .as_deref()
                .or(retirement.as_ref().map(|entry| entry.backup.as_path())),
        )?;
        self.retire_for_install(&job, retirement, backup.as_deref())?;
        let result =
            zip_bundle::finish_bundle(path, &plan, Some((stage, bundle_backup.as_deref())));
        let contents = with_backup_context(result, backup.as_deref())?;
        self.finish_checkout(job, contents, backup)
    }

    fn prepare_retirement(&self, install: &Install) -> Result<Option<Retirement>> {
        let path = install.path.as_path();
        let (source, entry) = if let Some(source) = install.source_elsewhere()
            && let Some(entry) = kind(source)?
        {
            if kind(path)?
                .is_some_and(|target| target == EntryKind::File || install.kind == EntryKind::File)
            {
                return Err(occupied_path(path));
            }
            (source, entry)
        } else {
            let Some(entry) = kind(path)? else {
                if install.choice == Checkout::ReplaceExisting && install.previous.is_some() {
                    return Err(Error::CheckoutConflict);
                }
                return Ok(None);
            };
            if entry == EntryKind::Directory && install.kind == entry {
                if install.choice != Checkout::Backup && install.prior_file_hash().is_some() {
                    return Err(Error::CheckoutConflict);
                }
                return Ok(None);
            }
            if !install.owns_target() {
                return Err(occupied_path(path));
            }
            (path, entry)
        };
        let protected = install
            .previous
            .as_ref()
            .filter(|_| install.choice != Checkout::Backup);
        let previous = protected.filter(|_| source != path || entry != install.kind);
        let expected_file = protected
            .filter(|_| entry == EntryKind::File)
            .and_then(|track| track.snapshot.file_hash())
            .cloned();
        if let Some(track) = previous {
            let state = inspect::local_state(&self.layout, track, expected_file.is_none())?;
            if !matches!(state, FileState::Clean) {
                return Err(Error::CheckoutConflict);
            }
        }
        if entry == EntryKind::Directory && mount_boundary(source)? {
            return Err(Error::LocalConflict(format!(
                "无法移走或替换本地挂载点：{}",
                source.display()
            )));
        }
        let directory = parent(source)?;
        let (bundle, saved_backup) = if entry == EntryKind::Directory {
            let backup = self.saved_bundle_backup(install, directory)?;
            let plan = zip_bundle::plan_retirement(
                source,
                previous.map(|track| &track.snapshot),
                install.choice == Checkout::Backup,
                backup.as_deref(),
            )?;
            (Some(plan), backup)
        } else {
            (None, None)
        };
        Ok(Some(Retirement {
            source: source.into(),
            backup: saved_backup.map_or_else(|| self.backup_slot(install, directory), Ok)?,
            bundle,
            expected_file,
        }))
    }

    fn retire_for_install(
        &self,
        job: &Publication<'_>,
        retirement: Option<Retirement>,
        backup: Option<&Path>,
    ) -> Result<()> {
        if let Some(retirement) = retirement
            && !with_backup_context(retirement.move_to_backup(), backup)?
        {
            // The file changed during the move and was put back. Clear the pending checkout.
            if job.install.reserves_target() {
                zip_bundle::remove_empty(&job.install.path)?;
            }
            if let Some(previous) = &job.install.previous {
                self.db.save_track(previous, None)?;
            }
            return Err(Error::CheckoutConflict);
        }
        Ok(())
    }

    fn record_pending_checkout(
        &self,
        job: &Publication<'_>,
        retaining: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        let backup = retaining
            .map(Path::to_path_buf)
            .or_else(|| job.install.previous_backup(self));
        let relative = backup
            .as_ref()
            .and_then(|path| path.strip_prefix(&self.layout.root).ok())
            .map(Path::to_path_buf);
        let reserved = job.install.reserves_target();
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
        });
        if reserved && saved.is_err() {
            let _ = fs::remove_dir(path);
        }
        saved?;
        Ok(backup)
    }

    fn finish_checkout(
        &self,
        job: Publication<'_>,
        snapshot: Snapshot,
        backup: Option<PathBuf>,
    ) -> Result<CheckoutResult> {
        let bundle = matches!(snapshot, Snapshot::Bundle(_));
        let version = job.version.number;
        let restored_from = job.restored_against.as_ref().map(|_| version);
        let (baseline, remote_blake3) = match job.restored_against {
            Some(base) => (base.version, base.blake3),
            None => (version, bundle.then(|| job.version.blake3.clone())),
        };
        self.db.save_track(
            &Track {
                path: job.install.local.clone(),
                endpoint: job.remote.endpoint().into(),
                container_id: job.id,
                version: baseline,
                remote_blake3,
                restored_from,
                snapshot,
                remote_missing: false,
                mirrored: job.install.mirrored,
            },
            job.install.previous.as_ref().map(|entry| &entry.path),
        )?;
        Ok(CheckoutResult {
            path: job.install.path,
            local: job.install.local,
            version,
            backup,
            bundle,
            restored_from,
        })
    }
}

fn with_backup_context<T>(result: Result<T>, backup: Option<&Path>) -> Result<T> {
    result.map_err(|error| match backup {
        Some(path) if path.exists() => {
            Error::LocalConflict(format!("{error}。原件保留于 {}", path.display()))
        }
        _ => error,
    })
}

impl Retirement {
    fn move_to_backup(self) -> Result<bool> {
        if let Some(plan) = self.bundle {
            zip_bundle::retain_members(&self.source, &plan, Some(&self.backup))?;
            zip_bundle::remove_empty(&self.source)?;
        } else if let Some(expected) = self.expected_file {
            return move_checked_file(&self.source, &self.backup, &expected);
        } else {
            move_new(&self.source, &self.backup)?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
