use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    domain::{Blake3Hash, BundlePlan, ContentHashes, FileState, Snapshot, invalid},
    service::inspect,
    store::{
        digest,
        layout::{
            IGNORE_FILE, TempDir, WORKSPACE_DIR, check_unique_name, kind, mount_boundary,
            move_checked_file, move_new, parent, publish_staged_file, stamp,
        },
    },
    transport::DownloadVersion,
    zip_bundle::{self, Bundle, Checkout},
};

use super::{
    CheckoutResult, ContainerId, EntryKind, Error, Install, InterruptedCheckout, Remote, Result,
    Revision, Track, Workspace, preflight::occupied_path,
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
            && job.install.prior_here().is_some_and(|track| {
                matches!(&track.hashes, ContentHashes::File(hash) if hash == &job.version.blake3)
            })
            && kind(path)? == Some(EntryKind::File)
        {
            let stamp = stamp(path)?;
            let hash = digest::file(path)?;
            job.install.verify_file(Some(&hash))?;
            if job.version.size.is_some_and(|size| size != stamp.size) {
                return Err(invalid("local file length does not match the selected version"));
            }
            return self.record_checkout(job, (Snapshot::File(stamp), ContentHashes::File(hash)), None);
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
            && job.install.prior_here().is_some_and(
                |track| matches!(&track.hashes, ContentHashes::File(old) if old != hash),
            );
        let current = if !verify_after_move && kind(path)? == Some(EntryKind::File) {
            Some(digest::file(path)?)
        } else {
            None
        };
        job.install.verify_file(current.as_ref())?;
        let backup = if current.as_ref() == Some(hash) && job.install.source_elsewhere().is_none() {
            job.install.previous_backup(self)
        } else {
            let retirement = self.prepare_retirement(&job.install)?;
            let backup = self.start_publication(
                &job,
                retirement.as_ref().map(|entry| entry.backup.as_path()),
            )?;
            self.retire_for_install(&job, retirement, backup.as_deref())?;
            fs::create_dir_all(parent(path)?)?;
            let result = publish_staged_file(&stage.child("payload"), path, &stage.id()?, hash);
            report_publication(result, backup.as_deref())?;
            backup
        };
        let snapshot = Snapshot::File(stamp(path)?);
        let hashes = ContentHashes::File(hash.clone());
        self.record_checkout(job, (snapshot, hashes), backup)
    }

    pub(super) fn publish_bundle(
        &self,
        job: Publication<'_>,
        stage: &TempDir,
        mut archive: Bundle,
    ) -> Result<CheckoutResult> {
        let path = &job.install.path;
        let expanded = stage.child("expanded");
        let prior = job.install.prior_here();
        let backup_directory = self.bundle_backup_directory(&job.install)?;
        let saved_backup = self.saved_bundle_backup(&job.install, backup_directory)?;
        let plan = zip_bundle::plan_bundle(
            path,
            &expanded,
            &mut archive,
            prior.map(|track| &track.snapshot),
            job.install.choice == Checkout::Backup && job.install.owns_target(),
            saved_backup.as_deref(),
        )?;
        if job.install.previous.is_none() && !job.install.owns_target() {
            let contents = zip_bundle::finish_bundle(&expanded, &plan, None)?;
            if self.layout.checkout_path(&job.install.local, true)? != *path {
                return Err(occupied_path(path));
            }
            match move_new(&expanded, path) {
                Ok(()) => return self.record_checkout(job, contents, None),
                Err(Error::Io(error)) if error.kind() == ErrorKind::CrossesDevices => {}
                Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                    return Err(occupied_path(path));
                }
                Err(error) => return Err(error),
            }
        }
        if job.install.choice != Checkout::Backup
            && let Some(ContentHashes::Bundle(hashes)) = prior.map(|track| &track.hashes)
            && plan
                .files
                .iter()
                .any(|(member, file)| file.old.is_some() && hashes.get(member) != file.old.as_ref())
        {
            return Err(Error::CheckoutConflict);
        }
        let retirement = self.prepare_retirement(&job.install)?;
        let replacing_members = plan
            .files
            .values()
            .any(|file| file.old.is_some() && file.old != file.new)
            || (plan.backup_directories && !plan.remove_directories.is_empty());
        if replacing_members && retirement.is_some() {
            return Err(occupied_path(path));
        }
        let bundle_backup = replacing_members
            .then(|| {
                saved_backup.map_or_else(|| self.backup_slot(&job.install, backup_directory), Ok)
            })
            .transpose()?;
        let backup = self.start_publication(
            &job,
            bundle_backup
                .as_deref()
                .or(retirement.as_ref().map(|entry| entry.backup.as_path())),
        )?;
        self.retire_for_install(&job, retirement, backup.as_deref())?;
        let result =
            zip_bundle::finish_bundle(path, &plan, Some((stage, bundle_backup.as_deref())));
        let contents = report_publication(result, backup.as_deref())?;
        self.record_checkout(job, contents, backup)
    }

    fn prepare_retirement(&self, install: &Install) -> Result<Option<Retirement>> {
        let elsewhere = install
            .source_elsewhere()
            .map(|path| kind(path).map(|entry| (path, entry)))
            .transpose()?;
        let (source, entry) = if let Some((source, Some(entry))) = elsewhere {
            check_unique_name(source)?;
            if kind(&install.path)?
                .is_some_and(|target| target == EntryKind::File || install.kind == EntryKind::File)
            {
                return Err(occupied_path(&install.path));
            }
            (source, entry)
        } else {
            let Some(entry) = kind(&install.path)? else {
                if install.choice == Checkout::Sync && install.previous.is_some() {
                    return Err(Error::CheckoutConflict);
                }
                return Ok(None);
            };
            if entry == EntryKind::Directory && install.kind == EntryKind::Directory {
                return match install.prior_here().map(|track| &track.snapshot) {
                    Some(Snapshot::File(_)) if install.choice != Checkout::Backup => {
                        Err(Error::CheckoutConflict)
                    }
                    _ => Ok(None),
                };
            }
            if !install.owns_target() {
                return Err(occupied_path(&install.path));
            }
            (&*install.path, entry)
        };
        let previous = install.previous.as_ref().filter(|_| {
            install.choice != Checkout::Backup && (source != install.path || entry != install.kind)
        });
        let expected_file = install.previous.as_ref().and_then(|track| {
            match (install.choice, entry, &track.hashes) {
                (
                    Checkout::IfClean | Checkout::Sync,
                    EntryKind::File,
                    ContentHashes::File(hash),
                ) => Some(hash.clone()),
                _ => None,
            }
        });
        if let Some(track) = previous {
            let state = if expected_file.is_some() {
                inspect::local_state(&self.layout, track)?
            } else {
                inspect::verified_state(&self.layout, track)?
            };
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
        let saved_backup = if entry == EntryKind::Directory {
            self.saved_bundle_backup(install, directory)?
        } else {
            None
        };
        let bundle = (entry == EntryKind::Directory)
            .then(|| {
                zip_bundle::plan_retirement(
                    source,
                    previous.map(|track| &track.hashes),
                    install.choice == Checkout::Backup,
                    saved_backup.as_deref(),
                )
            })
            .transpose()?;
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
            && !report_publication(retirement.apply(), backup)?
        {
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

    fn bundle_backup_directory<'a>(&self, install: &'a Install) -> Result<&'a Path> {
        let path = &install.path;
        let recorded_inside = install
            .interrupted
            .as_ref()
            .and_then(|entry| entry.backup.as_deref())
            .is_some_and(|slot| {
                !slot.is_absolute()
                    && self
                        .layout
                        .root
                        .join(slot)
                        .starts_with(path.join(WORKSPACE_DIR))
            });
        if kind(path)? == Some(EntryKind::Directory) && (recorded_inside || mount_boundary(path)?) {
            Ok(path)
        } else {
            parent(path)
        }
    }

    fn saved_bundle_backup(&self, install: &Install, directory: &Path) -> Result<Option<PathBuf>> {
        let path = &install.path;
        (install.source_elsewhere().is_none()
            && install
                .interrupted
                .as_ref()
                .is_some_and(|entry| entry.backup.is_some())
            && kind(path)? == Some(EntryKind::Directory)
            && kind(&path.join(IGNORE_FILE))?.is_none())
        .then(|| self.backup_slot(install, directory))
        .transpose()
    }

    fn backup_slot(&self, install: &Install, directory: &Path) -> Result<PathBuf> {
        let recorded = install
            .interrupted
            .as_ref()
            .and_then(|entry| entry.backup.as_deref());
        self.layout.checkout_backup(directory, recorded)
    }

    fn start_publication(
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
        let path = &job.install.path;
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

    fn record_checkout(
        &self,
        job: Publication<'_>,
        (snapshot, hashes): (Snapshot, ContentHashes),
        backup: Option<PathBuf>,
    ) -> Result<CheckoutResult> {
        let bundle = matches!(snapshot, Snapshot::Bundle(_));
        let restored_from = job.restored_against.as_ref().map(|_| job.version.number);
        let (version, blake3) = match job.restored_against {
            Some(base) => (base.version, base.blake3),
            None => (
                job.version.number,
                bundle.then(|| job.version.blake3.clone()),
            ),
        };
        self.db.save_track(
            &Track {
                path: job.install.local.clone(),
                endpoint: job.remote.endpoint().into(),
                container_id: job.id,
                version,
                remote_blake3: blake3,
                restored_from,
                snapshot,
                hashes,
                remote_missing: false,
                mirrored: job.install.mirrored,
            },
            job.install.previous.as_ref().map(|entry| &entry.path),
        )?;
        Ok(CheckoutResult {
            path: job.install.path,
            local: job.install.local,
            version: job.version.number,
            backup,
            bundle,
            restored_from,
        })
    }
}

impl Install {
    fn reserves_target(&self) -> bool {
        self.kind == EntryKind::Directory && !self.owns_target()
    }

    fn verify_file(&self, current: Option<&Blake3Hash>) -> Result<()> {
        let Some(current) = current else {
            return Ok(());
        };
        if self.choice == Checkout::Backup && self.owns_target() {
            return Ok(());
        }
        match self.prior_here().map(|track| &track.hashes) {
            Some(ContentHashes::File(hash)) if hash == current => Ok(()),
            Some(_) => Err(Error::CheckoutConflict),
            None => Err(occupied_path(&self.path)),
        }
    }
}

fn report_publication<T>(result: Result<T>, backup: Option<&Path>) -> Result<T> {
    result.map_err(|error| match backup {
        Some(path) if path.exists() => {
            Error::LocalConflict(format!("{error}。原件保留于 {}", path.display()))
        }
        _ => error,
    })
}

impl Retirement {
    fn apply(self) -> Result<bool> {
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
