use std::fs;

use super::{
    Blake3Hash, Checkout, ContainerId, ContentHashes, DownloadVersion, EntryKind, Error, Install,
    Publication, Remote, Result, Snapshot, TempDir, Track, Workspace, digest, parent, stamp,
};
use crate::VersionNum;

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
        workspace.start_publication(&job, None),
        Err(Error::LocalConflict(_))
    ));
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_none());
    assert_eq!(fs::read(unrelated)?, b"local contents");

    fs::remove_dir_all(&path)?;
    workspace.start_publication(&job, None)?;
    assert!(path.is_dir());
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_some());

    fs::remove_dir(&path)?;
    job.id = ContainerId::parse("b".repeat(32))?;
    assert!(workspace.start_publication(&job, None).is_err());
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
        snapshot: Snapshot::File(stamp(&path)?),
        hashes: ContentHashes::File(digest::file(&path)?),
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
        choice: Checkout::Sync,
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
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let workspace = Workspace::open(&root)?;
    let local = "disk1/notes.txt".to_owned().try_into()?;
    let path = workspace.layout.path(&local)?;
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
        path: local,
        endpoint: remote.endpoint().into(),
        container_id: id.clone(),
        version: VersionNum::new(1)?,
        snapshot: Snapshot::File(stamp(&path)?),
        hashes: ContentHashes::File(digest::file(&path)?),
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
            path: path.clone(),
            local: track.path.clone(),
            previous: Some(track),
            source: Some(path.clone()),
            kind: EntryKind::File,
            choice: Checkout::Sync,
            accept_untracked: false,
            interrupted: None,
            mirrored: true,
        },
        version: &version,
        restored_against: None,
    };
    let retirement = workspace.prepare_retirement(&job.install)?;
    assert!(retirement.is_some());
    let backup =
        workspace.start_publication(&job, retirement.as_ref().map(|r| r.backup.as_path()))?;
    let edited = path.with_extension("save");
    fs::write(&edited, b"late editor save")?;
    fs::rename(edited, &path)?;

    assert!(matches!(
        workspace.retire_for_install(&job, retirement, backup.as_deref()),
        Err(Error::CheckoutConflict)
    ));
    assert_eq!(fs::read(&path)?, b"late editor save");
    assert!(workspace.db.interrupted_checkout(&job.id)?.is_none());
    assert_eq!(
        workspace
            .db
            .track(&job.install.local)?
            .map(|track| track.version),
        Some(VersionNum::new(1)?)
    );
    Ok(())
}
