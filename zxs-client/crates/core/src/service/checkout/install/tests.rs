use std::fs;

use super::{
    Blake3Hash, Checkout, ContainerId, DownloadVersion, EntryKind, Error, Install, Publication,
    Remote, Result, TempDir, Workspace,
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
