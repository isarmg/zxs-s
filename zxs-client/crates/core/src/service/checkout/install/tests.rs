use std::fs;

use super::{
    Blake3Hash, Checkout, ContainerId, DownloadVersion, EntryKind, Error, Install, Publication,
    Remote, Result, Snapshot, TempDir, Track, Workspace, digest, parent, stamp,
};
use crate::VersionNum;

fn recorded_file(path: &std::path::Path) -> Result<Snapshot> {
    Ok(Snapshot::file(stamp(path)?, digest::file(path)?))
}

#[test]
fn an_unowned_bundle_destination_is_reserved_before_recording_checkout() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let workspace = Workspace::open(&root)?;
    let local = "disk1/notes.zip".to_owned().try_into()?;
    let path = workspace.layout.path(&local)?;
    let remote = Remote::connect("http://127.0.0.1")?;
    let version = DownloadVersion {
        number: VersionNum::new(1)?,
        blake3: Blake3Hash::parse(blake3::hash(b"archive").to_hex().to_string())?,
        size: None,
    };
    let mut job = Publication {
        remote: &remote,
        id: ContainerId::parse("a".repeat(32))?,
        install: Install {
            path: path.clone(),
            local,
            previous: None,
            source: None,
            kind: EntryKind::Directory,
            choice: Checkout::IfClean,
            accept_untracked: false,
            interrupted: None,
            mirrored: true,
        },
        version: &version,
        restored_against: None,
    };

    fs::create_dir_all(&path)?;
    let unrelated = path.join("unrelated.txt");
    fs::write(&unrelated, b"local contents")?;
    assert!(matches!(
        workspace.record_pending_checkout(&job, None, None),
        Err(Error::LocalConflict(_))
    ));
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_none());
    assert_eq!(fs::read(unrelated)?, b"local contents");

    fs::remove_dir_all(&path)?;
    workspace.record_pending_checkout(&job, None, None)?;
    assert!(path.is_dir());
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_some());

    fs::remove_dir(&path)?;
    job.id = ContainerId::parse("b".repeat(32))?;
    assert!(workspace.record_pending_checkout(&job, None, None).is_err());
    assert!(!path.exists());
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_none());
    Ok(())
}

#[test]
fn a_tracked_zip_file_does_not_own_a_directory_that_appears_during_checkout() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let workspace = Workspace::open(&root)?;
    let local = "disk1/notes.zip".to_owned().try_into()?;
    let path = workspace.layout.path(&local)?;
    fs::create_dir_all(parent(&path)?)?;
    fs::write(&path, b"ordinary zip")?;
    let track = Track {
        path: local.clone(),
        endpoint: "http://127.0.0.1".into(),
        container_id: ContainerId::parse("a".repeat(32))?,
        version: VersionNum::new(1)?,
        snapshot: recorded_file(&path)?,
        remote_missing: false,
        mirrored: true,
        remote_blake3: None,
        restored_from: None,
    };
    let mut install = Install {
        path: path.clone(),
        local,
        previous: Some(track),
        source: Some(path.clone()),
        kind: EntryKind::Directory,
        choice: Checkout::ReplaceExisting,
        accept_untracked: false,
        interrupted: None,
        mirrored: true,
    };
    assert!(workspace.prepare_retirement(&install)?.is_some());

    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    let unrelated = path.join("unrelated.txt");
    fs::write(&unrelated, b"local directory contents")?;
    assert!(matches!(
        workspace.prepare_retirement(&install),
        Err(Error::CheckoutConflict)
    ));
    install.choice = Checkout::IfClean;
    assert!(matches!(
        workspace.prepare_retirement(&install),
        Err(Error::CheckoutConflict)
    ));
    install.choice = Checkout::Backup;
    assert!(workspace.prepare_retirement(&install)?.is_none());
    assert_eq!(fs::read(&unrelated)?, b"local directory contents");
    Ok(())
}

#[test]
fn retirement_preserves_an_editor_replacement_without_installing_the_download() -> Result<()> {
    for (name, occupied) in [
        ("notes.txt", false),
        ("moved.zip", false),
        ("kept.zip", true),
    ] {
        check_retirement_rollback(name, occupied)?;
    }
    Ok(())
}

fn check_retirement_rollback(name: &str, occupied: bool) -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let workspace = Workspace::open(&root)?;
    let local = "disk1/notes.txt".to_owned().try_into()?;
    let path = workspace.layout.path(&local)?;
    let target = format!("disk1/{name}").try_into()?;
    let destination = workspace.layout.path(&target)?;
    let moving = path != destination;
    fs::create_dir_all(parent(&path)?)?;
    fs::write(&path, b"original")?;
    let remote = Remote::connect("http://127.0.0.1")?;
    let id = ContainerId::parse("a".repeat(32))?;
    let version = DownloadVersion {
        number: VersionNum::new(2)?,
        blake3: Blake3Hash::parse(blake3::hash(b"download").to_hex().to_string())?,
        size: None,
    };
    let track = Track {
        path: local.clone(),
        endpoint: remote.endpoint().into(),
        container_id: id.clone(),
        version: VersionNum::new(1)?,
        snapshot: recorded_file(&path)?,
        remote_missing: false,
        mirrored: true,
        remote_blake3: None,
        restored_from: None,
    };
    workspace.db.save_track(&track, None)?;
    let job = Publication {
        remote: &remote,
        id,
        install: Install {
            path: destination.clone(),
            local: target,
            previous: Some(track),
            source: Some(path.clone()),
            kind: if moving {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            choice: Checkout::ReplaceExisting,
            accept_untracked: false,
            interrupted: None,
            mirrored: true,
        },
        version: &version,
        restored_against: None,
    };
    let retirement = workspace.prepare_retirement(&job.install)?;
    assert!(retirement.is_some());
    let backup = workspace.record_pending_checkout(
        &job,
        retirement.as_ref().map(|r| r.backup.as_path()),
        None,
    )?;
    if moving {
        assert!(destination.is_dir());
        if occupied {
            fs::write(destination.join("draft.txt"), b"new local file")?;
        }
    }
    let edited = path.with_extension("save");
    fs::write(&edited, b"late editor save")?;
    fs::rename(edited, &path)?;

    assert!(matches!(
        workspace.retire_for_install(&job, retirement, backup.as_deref()),
        Err(Error::CheckoutConflict)
    ));
    assert_eq!(fs::read(&path)?, b"late editor save");
    if occupied {
        assert_eq!(fs::read(destination.join("draft.txt"))?, b"new local file");
    } else if moving {
        assert!(!destination.try_exists()?);
    }
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_none());
    assert_eq!(
        workspace.db.track(&local)?.map(|track| track.version),
        Some(VersionNum::new(1)?)
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_published_bundle(payload: &std::path::Path) -> Result<()> {
    use std::io::Write as _;
    use zip::{ZipWriter, write::SimpleFileOptions};

    let mut zip = ZipWriter::new(fs::File::create(payload)?);
    zip.start_file(".zxsignore", SimpleFileOptions::default())?;
    zip.start_file("notes.txt", SimpleFileOptions::default())?;
    zip.write_all(b"published notes")?;
    zip.finish()?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_bundle_on_another_mount_keeps_update_and_retry_backups_beside_it() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let mut workspace = Workspace::open(&root)?;
    // Use a distinct known mount without requiring mount permissions.
    workspace.layout.system = "/proc".into();
    let remote = Remote::connect("http://127.0.0.1")?;
    let version_number = VersionNum::new(2)?;
    for (name, id, retry) in [("update.zip", "a", false), ("resume.zip", "b", true)] {
        let local = format!("disk1/{name}").try_into()?;
        let path = workspace.layout.path(&local)?;
        fs::create_dir_all(&path)?;
        let stage = workspace.checkout_stage(&path, true)?;
        let payload = stage.child("payload");
        write_published_bundle(&payload)?;
        let version = DownloadVersion {
            number: version_number,
            blake3: digest::file(&payload)?,
            size: None,
        };
        let id = ContainerId::parse(id.repeat(32))?;
        let (previous, interrupted, old_backup) = if retry {
            let backup = workspace.layout.checkout_backup(parent(&path)?, None)?;
            fs::write(&backup, b"previous plain ZIP")?;
            let prior = Track {
                path: local.clone(),
                endpoint: remote.endpoint().into(),
                container_id: id.clone(),
                version: VersionNum::new(1)?,
                snapshot: recorded_file(&backup)?,
                remote_missing: false,
                mirrored: true,
                remote_blake3: None,
                restored_from: None,
            };
            workspace.db.save_track(&prior, None)?;
            let pending = crate::domain::InterruptedCheckout {
                placement: None,
                path: local.clone(),
                container_id: id.clone(),
                version: version.number,
                endpoint: remote.endpoint().into(),
                kind: EntryKind::Directory,
                remote_missing: false,
                mirrored: Some(true),
                payload_hash: Some(version.blake3.clone()),
                restored_against: None,
                backup: backup
                    .strip_prefix(&workspace.layout.root)
                    .ok()
                    .map(Into::into),
            };
            workspace.db.start_checkout(&pending)?;
            (Some(prior), Some(pending), Some(backup))
        } else {
            fs::write(path.join(".zxsignore"), b"")?;
            fs::write(path.join("notes.txt"), b"local draft")?;
            (None, None, None)
        };
        let bundle = super::Bundle::open(&payload)?
            .ok_or_else(|| super::invalid("expected a directory bundle"))?;
        let result = workspace.publish_bundle(
            Publication {
                remote: &remote,
                id: id.clone(),
                install: Install {
                    path: path.clone(),
                    local,
                    source: previous.as_ref().map(|_| path.clone()),
                    previous,
                    kind: EntryKind::Directory,
                    choice: Checkout::Backup,
                    accept_untracked: !retry,
                    interrupted,
                    mirrored: true,
                },
                version: &version,
                restored_against: None,
            },
            &stage,
            bundle,
        )?;
        let backup = result
            .backup
            .ok_or_else(|| super::invalid("the bundle has no backup"))?;
        assert_eq!(
            backup.parent(),
            Some(root.join("disk1/.zxs/backups").as_path())
        );
        assert!(!path.join(".zxs").try_exists()?);
        assert_eq!(fs::read(path.join("notes.txt"))?, b"published notes");
        if let Some(saved) = old_backup {
            assert_eq!(backup, saved);
            assert_eq!(fs::read(backup)?, b"previous plain ZIP");
        } else {
            assert_eq!(fs::read(backup.join("notes.txt"))?, b"local draft");
        }
        assert!(workspace.db.interrupted_checkout(&id)?.is_none());
        super::zip_bundle::plan_retirement(&path, None, true, None)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_bundle_reuses_a_previously_embedded_backup_slot() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let mut workspace = Workspace::open(&root)?;
    workspace.layout.system = "/proc".into();
    let local = "disk1/project.zip".to_owned().try_into()?;
    let path = workspace.layout.path(&local)?;
    fs::create_dir_all(&path)?;
    let backup = workspace.layout.checkout_backup(&path, None)?;
    fs::create_dir(&backup)?;
    fs::write(backup.join(".zxsignore"), b"# previous rules\n")?;
    fs::write(backup.join("notes.txt"), b"saved draft")?;
    let stage = workspace.checkout_stage(&path, true)?;
    let payload = stage.child("payload");
    write_published_bundle(&payload)?;
    let remote = Remote::connect("http://127.0.0.1")?;
    let version = DownloadVersion {
        number: VersionNum::new(2)?,
        blake3: digest::file(&payload)?,
        size: None,
    };
    let id = ContainerId::parse("a".repeat(32))?;
    let pending = crate::domain::InterruptedCheckout {
        placement: None,
        path: local.clone(),
        container_id: id.clone(),
        version: version.number,
        endpoint: remote.endpoint().into(),
        kind: EntryKind::Directory,
        remote_missing: false,
        mirrored: Some(true),
        payload_hash: Some(version.blake3.clone()),
        restored_against: None,
        backup: backup
            .strip_prefix(&workspace.layout.root)
            .ok()
            .map(Into::into),
    };
    workspace.db.start_checkout(&pending)?;
    let bundle = super::Bundle::open(&payload)?
        .ok_or_else(|| super::invalid("expected a directory bundle"))?;
    let result = workspace.publish_bundle(
        Publication {
            remote: &remote,
            id: id.clone(),
            install: Install {
                path: path.clone(),
                local,
                source: None,
                previous: None,
                kind: EntryKind::Directory,
                choice: Checkout::Backup,
                accept_untracked: false,
                interrupted: Some(pending),
                mirrored: true,
            },
            version: &version,
            restored_against: None,
        },
        &stage,
        bundle,
    )?;
    assert_eq!(result.backup.as_deref(), Some(backup.as_path()));
    assert_eq!(fs::read(backup.join(".zxsignore"))?, b"# previous rules\n");
    assert_eq!(fs::read(backup.join("notes.txt"))?, b"saved draft");
    assert_eq!(fs::read(path.join("notes.txt"))?, b"published notes");
    assert!(workspace.db.interrupted_checkout(&id)?.is_none());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn checkout_keeps_staging_and_backups_outside_the_replaced_directory() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let workspace_root = temporary.child("workspace");
    fs::create_dir(&workspace_root)?;
    let mut workspace = Workspace::open(&workspace_root)?;
    // A different system mount exercises local checkout storage without mount privileges.
    workspace.layout.system = "/proc".into();
    let remote = Remote::connect("http://127.0.0.1")?;
    let version = DownloadVersion {
        number: VersionNum::new(1)?,
        blake3: Blake3Hash::parse(blake3::hash(b"replacement").to_hex().to_string())?,
        size: None,
    };
    for (name, id, inspect_zip) in [("notes.txt", "a", false), ("ordinary.zip", "b", true)] {
        let local = format!("disk1/{name}").try_into()?;
        let path = workspace.layout.path(&local)?;
        fs::create_dir_all(&path)?;
        fs::write(path.join("draft.txt"), b"old bytes")?;
        let stage = workspace.checkout_stage(&path, inspect_zip)?;
        fs::write(stage.child("payload"), b"replacement")?;
        let result = workspace.publish_file(
            Publication {
                remote: &remote,
                id: ContainerId::parse(id.repeat(32))?,
                install: Install {
                    path: path.clone(),
                    local,
                    previous: None,
                    source: None,
                    kind: EntryKind::File,
                    choice: Checkout::Backup,
                    accept_untracked: true,
                    interrupted: None,
                    mirrored: false,
                },
                version: &version,
                restored_against: None,
            },
            &stage,
        )?;
        let backup = result
            .backup
            .ok_or_else(|| super::invalid("the retired directory has no backup"))?;
        assert_eq!(
            backup.parent(),
            Some(workspace_root.join("disk1/.zxs/backups").as_path())
        );
        assert_eq!(fs::read(backup.join("draft.txt"))?, b"old bytes");
        assert_eq!(fs::read(path)?, b"replacement");
    }
    Ok(())
}
