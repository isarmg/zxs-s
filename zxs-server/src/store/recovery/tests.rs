use super::{Layout, Store, copy_tree, mkdir};
use crate::{
    domain::{
        Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath,
        METADATA_LIMIT, NewContainer, NewVersion, Patch, Prune, RecycleFilter, Restore, Result,
        TagName, TxId, Version, VersionNum,
    },
    service::{State, UploadHeaders, UploadIntent, verify},
    store::{
        Config, DiskKind,
        fs_ops::{atomic_bytes_limited, container_meta},
    },
    test_support::{TestDir, prepare_disk},
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

fn num(v: u32) -> Result<VersionNum> {
    VersionNum::new(v)
}
fn id(v: u8) -> Result<ContainerId> {
    ContainerId::parse(format!("{v:032x}"))
}
fn tx(v: u8) -> Result<TxId> {
    TxId::parse(format!("{v:032x}"))
}
fn c(id_: u8, folder: &str, name: &str) -> Result<Container> {
    Ok(Container {
        id: id(id_)?,
        folder: FolderPath::parse(folder)?,
        name: FileName::parse(name)?,
        tags: vec![TagName::parse("工作")?],
        latest_version: num(1)?,
        latest_blake3: None,
        created_at: 10,
        updated_at: 10,
    })
}
fn ordinary_version(dir: &Path, c: &Container, n: u32) -> Result<Version> {
    mkdir(dir)?;
    let bytes = format!("original body {n}");
    let v = Version {
        number: num(n)?,
        created_at: 10 + u64::from(n),
        name_at_commit: c.name.clone(),
        size: bytes.len() as u64,
        blake3: Blake3Hash::parse(blake3::hash(bytes.as_bytes()).to_hex().to_string())?,
    };
    let file = dir.join(c.name.as_str());
    fs::write(&file, bytes)?;
    fs::set_permissions(file, fs::Permissions::from_mode(0o444))?;
    atomic_json(&Layout::metadata(dir), &v)?;
    Ok(v)
}
fn fixture(store: &Store, c: &Container, last: u32) -> Result<()> {
    let path = store.paths.container(c);
    mkdir(&path)?;
    for n in 1..=last {
        ordinary_version(&Layout::version(&path, num(n)?), c, n)?;
    }
    let mut meta = c.metadata(num(1)?);
    meta.latest_version = num(last)?;
    atomic_json(&Layout::metadata(&path), &meta)
}
fn config(store: &Store) -> Config {
    TestDir::config(store)
}
fn boot(store: &Store, rebuild: bool) -> Result<State> {
    State::open(store.clone(), config(store), store.lock()?, rebuild)
}
fn atomic_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    atomic_bytes_limited(path, &serde_json::to_vec(value)?, METADATA_LIMIT)
}
fn start(store: &Store, tx: &TxId, change: &Change) -> Result<()> {
    atomic_json(&store.dirty_path(tx), &store.publication_disks(change)?)
}
fn dirty(store: &Store) -> Result<PathBuf> {
    let op = tx(1)?;
    atomic_json(
        &store.dirty_path(&op),
        &[&store.paths.data_disks[0].disk_id],
    )?;
    Ok(store.dirty_path(&op))
}

#[test]
fn upload_will_not_recreate_an_indexed_directory_missing_from_disk() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let folder = FolderPath::parse("/disk1/parent/selected")?;
    let physical = store.paths.folder(&folder);
    fs::create_dir_all(&physical)?;
    let state = boot(&store, false)?;
    let intent = UploadIntent::Create(NewContainer {
        folder: folder.clone(),
        name: FileName::parse("note.txt")?,
        tags: Vec::new(),
    });
    let headers = || UploadHeaders {
        size: 0,
        expected: None,
    };
    let upload = state.begin_upload(&intent, headers())?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    let hash = upload.receive(receive)?;

    let displaced = root.0.join("temporarily-unavailable");
    fs::rename(&physical, &displaced)?;
    assert!(matches!(
        state.finish_upload(*upload, hash),
        Err(Error::Missing(_))
    ));
    assert!(matches!(
        state.begin_upload(&intent, headers()),
        Err(Error::Missing(_))
    ));
    assert!(!physical.exists() && store.dirty_disks()?.is_empty());
    assert!(
        fs::read_dir(store.paths.staging_root(DiskKind::Data, &folder.disk()?))?
            .next()
            .is_none()
    );

    fs::write(&physical, b"existing entry")?;
    assert!(matches!(
        state.begin_upload(&intent, headers()),
        Err(Error::TargetOccupied(_))
    ));
    assert_eq!(fs::read(&physical)?, b"existing entry");
    fs::remove_file(&physical)?;

    let parent = physical.parent().ok_or(Error::Recovery)?;
    fs::remove_dir(parent)?;
    fs::write(parent, b"non-directory ancestor")?;
    assert!(matches!(
        state.begin_upload(&intent, headers()),
        Err(Error::TargetOccupied(_))
    ));
    assert_eq!(fs::read(parent)?, b"non-directory ancestor");
    fs::remove_file(parent)?;
    fs::create_dir(parent)?;
    fs::rename(displaced, &physical)?;
    let retry = state.begin_upload(&intent, headers())?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    let hash = retry.receive(receive)?;
    let result = state.finish_upload(*retry, hash)?;
    assert_eq!(result.container.folder, folder);
    Ok(())
}

#[test]
fn complete_first_container_is_visible_only_after_publishing_the_whole_tree() -> Result<()> {
    for published in [false, true] {
        let r = TestDir::create()?;
        let store = r.store()?;
        let c = c(4, "/disk1", "初始化.txt")?;
        let disk = c.folder.disk()?;
        let op = tx(7)?;
        let spool = store.stage(DiskKind::Data, &disk, &op)?;
        let v = ordinary_version(&Layout::version(&spool.path, VersionNum::FIRST), &c, 1)?;
        spool.prepare_upload(&v, &c)?;
        assert_eq!(Store::verify_versions(&spool.path)?, (c.id.clone(), 1));
        let path = store.paths.container(&c);
        assert!(!path.exists() && !store.dirty_path(&op).exists());
        let change = Change::Publish {
            commit: Box::new(Commit {
                container: c.clone(),
                version: v,
            }),
        };
        store.prepare_publication(&op, &change)?;
        start(&store, &op, &change)?;
        if published {
            store.apply(&op, &change)?;
        }
        assert_eq!(path.exists(), published);
        let state = boot(&store, false)?;
        assert_eq!(state.detail(&c.id).is_ok(), published);
        if published {
            assert_eq!(Store::verify_versions(&path)?, (c.id, 1));
        }
        assert!(!store.dirty_path(&op).exists());
        assert!(!spool.path.exists());
    }
    Ok(())
}

#[test]
fn dirty_restart_advances_only_a_complete_contiguous_tail_and_is_idempotent() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(5, "/disk1/docs", "notes.txt")?;
    fixture(&store, &c, 1)?;
    drop(boot(&store, true)?);
    let path = store.paths.container(&c);
    let marker = dirty(&store)?;
    for n in [2, 3] {
        ordinary_version(&Layout::version(&path, num(n)?), &c, n)?;
    }
    // Recovery only reads layout/length, not all user bytes. Full verification remains explicit.
    let payload = Layout::version(&path, num(2)?).join(c.name.as_str());
    let replacement = path.join("temp-body");
    fs::write(&replacement, b"modified body 2")?;
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o444))?;
    fs::rename(replacement, payload)?;
    for _ in 0..2 {
        let state = boot(&store, false)?;
        let detail = state.detail(&c.id)?;
        assert_eq!(detail.container.latest_version, num(3)?);
        assert_eq!(detail.versions.len(), 3);
        assert_eq!(container_meta(&path)?.updated_at, 13);
    }
    assert!(verify(&store).is_err());
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn dirty_restart_never_fills_a_gap_or_rewinds_a_missing_or_incomplete_head() -> Result<()> {
    for problem in [
        "gap",
        "pointer ahead",
        "bad size",
        "missing body",
        "bad mode",
        "missing version metadata",
    ] {
        let r = TestDir::create()?;
        let store = r.store()?;
        let c = c(5, "/disk1", "notes.txt")?;
        fixture(&store, &c, 1)?;
        let path = store.paths.container(&c);
        let dir = Layout::version(&path, num(if problem == "gap" { 3 } else { 2 })?);
        ordinary_version(&dir, &c, if problem == "gap" { 3 } else { 2 })?;
        let payload = dir.join(c.name.as_str());
        match problem {
            "pointer ahead" => {
                let mut m = container_meta(&path)?;
                m.latest_version = num(3)?;
                atomic_json(&Layout::metadata(&path), &m)?;
            }
            "bad size" => {
                fs::remove_file(&payload)?;
                fs::write(&payload, b"!")?;
                fs::set_permissions(&payload, fs::Permissions::from_mode(0o444))?;
            }
            "missing body" => fs::remove_file(payload)?,
            "bad mode" => fs::set_permissions(payload, fs::Permissions::from_mode(0o600))?,
            "missing version metadata" => fs::remove_file(Layout::metadata(&dir))?,
            _ => {}
        }
        let old = fs::read(Layout::metadata(&path))?;
        let marker = dirty(&store)?;
        assert!(boot(&store, false).is_err(), "{problem}");
        assert!(marker.exists());
        assert_eq!(fs::read(Layout::metadata(&path))?, old);
    }
    Ok(())
}

#[test]
fn persisted_prune_boundary_retires_old_versions_without_resurrecting_them() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let mut c = c(5, "/disk1", "archive.zip")?;
    c.latest_version = num(3)?;
    fixture(&store, &c, 3)?;
    let path = store.paths.container(&c);
    let op = tx(20)?;
    let retired = store.paths.trash(DiskKind::Data, &c.folder.disk()?, &op);
    // Stop the batch on its second rename, before syncing either parent.
    mkdir(&Layout::version(&retired, num(2)?))?;
    let change = Change::Prune {
        container: c.clone(),
        retired_versions: num(1)?..num(3)?,
    };
    store.prepare_publication(&op, &change)?;
    start(&store, &op, &change)?;
    assert!(matches!(store.apply(&op, &change), Err(Error::Conflict(_))));
    assert_eq!(container_meta(&path)?.first_retained_version, num(3)?);
    assert!(Layout::version(&retired, num(1)?).is_dir());
    assert!(Layout::version(&path, num(2)?).is_dir());
    let state = boot(&store, false)?;
    let d = state.detail(&c.id)?;
    assert_eq!(
        d.versions.iter().map(|v| v.number).collect::<Vec<_>>(),
        [num(3)?]
    );
    assert!(!retired.exists() && !Layout::version(&path, num(2)?).exists());
    assert!(!store.dirty_path(&op).exists());
    Ok(())
}

#[test]
fn cross_disk_move_rejects_a_corrupt_historical_payload_in_the_staged_copy() -> Result<()> {
    let dir = TestDir::create()?;
    let mut store = dir.store()?;
    prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    store.prepare()?;
    let source = c(1, "/disk1", "notes.txt")?;
    let target = c(2, "/disk2", "notes.txt")?;
    fixture(&store, &source, 2)?;
    let expected = boot(&store, true)?.detail(&source.id)?;
    let movement = crate::domain::FolderMove {
        from: source.folder.child(&source.name)?,
        to: target.folder.child(&target.name)?,
    };
    let version = &expected.versions[0];
    let op = tx(8)?;
    let mut stage = None;
    let staged = store.copy_for_move(&movement, &op, &mut stage)?;
    // Alter only the destination after copy and keep its recorded size and permissions.
    let affected = Layout::payload(&staged, version);
    fs::remove_file(&affected)?;
    fs::write(&affected, b"damaged! body 1")?;
    fs::set_permissions(&affected, fs::Permissions::from_mode(0o444))?;
    let result = Store::prepare_copy(&staged, &expected, &target.id);
    assert!(matches!(result, Err(Error::CorruptPayload(path)) if path == affected));
    assert!(staged.is_dir());
    drop(stage);
    assert!(!staged.exists());
    assert!(!store.paths.container(&target).exists());
    assert_eq!(
        fs::read(Layout::payload(&store.paths.container(&source), version))?,
        b"original body 1"
    );
    Ok(())
}

#[test]
fn cross_disk_move_publishes_target_before_detaching_and_crash_keeps_both() -> Result<()> {
    let r = TestDir::create()?;
    let mut store = r.store()?;
    prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    store.prepare()?;
    let source = c(1, "/disk1/original", "name.txt")?;
    let target = c(2, "/disk2/archive", "copy.txt")?;
    fs::create_dir(store.paths.folder(&target.folder))?;
    fixture(&store, &source, 2)?;
    let expected = boot(&store, true)?.detail(&source.id)?;
    let op = tx(8)?;
    let _stage = store.stage(DiskKind::Data, &target.folder.disk()?, &op)?;
    let staged = store.paths.staged_tree(&target.folder.disk()?, &op);
    copy_tree(&store.paths.container(&source), &staged)?;
    Store::prepare_copy(&staged, &expected, &target.id)?;
    let change = Change::Patch {
        previous: source.clone(),
        container: target.clone(),
        staged: true,
    };
    start(&store, &op, &change)?;
    assert_eq!(store.dirty_disks()?.len(), 2);
    // Make the source detach fail *after* target publication using an existing nonempty temporary directory.
    let trash = store
        .paths
        .trash(DiskKind::Data, &source.folder.disk()?, &op);
    mkdir(&trash)?;
    fs::write(trash.join("occupied"), b"test")?;
    assert!(store.apply(&op, &change).is_err());
    assert!(store.paths.container(&source).is_dir() && store.paths.container(&target).is_dir());
    let state = boot(&store, false)?;
    let a = state.detail(&source.id)?;
    let b = state.detail(&target.id)?;
    assert_eq!(a.versions, b.versions);
    assert_eq!(a.container.tags, b.container.tags);
    assert_ne!(a.container.id, b.container.id);
    assert!(!trash.exists());
    Ok(())
}

#[test]
fn missing_dirty_disk_and_unrecognized_markers_preserve_recovery_state() -> Result<()> {
    let r = TestDir::create()?;
    let mut store = r.store()?;
    let cfg = config(&store);
    let source = store.paths.data.join("disk1");
    let disconnected = r.0.join("disconnected");
    let unpublished = store
        .paths
        .stage(DiskKind::Data, &cfg.data_disks[0].name, &tx(1)?);
    mkdir(&unpublished)?;
    let marker = dirty(&store)?;
    let disk_ids = fs::read(&marker)?;
    fs::rename(&source, &disconnected)?;
    store.bind_online(&cfg)?;
    assert!(boot(&store, false).is_err());
    assert_eq!(fs::read(&marker)?, disk_ids);
    fs::rename(disconnected, source)?;
    store.bind_online(&cfg)?;
    assert!(unpublished.is_dir());
    for name in ["dirty", "old.json", "old.items", "invalid.dirty", "unknown"] {
        let unexpected = store.paths.inflight().join(name);
        fs::write(&unexpected, &disk_ids)?;
        let prefix = format!("unexpected transaction file {}", unexpected.display());
        assert!(
            matches!(boot(&store, false), Err(Error::Invalid(message)) if message.starts_with(&prefix))
        );
        assert_eq!(fs::read(&unexpected)?, disk_ids);
        assert_eq!(fs::read(&marker)?, disk_ids);
        assert!(unpublished.is_dir());
        fs::remove_file(unexpected)?;
    }
    let empty = store.dirty_path(&tx(2)?);
    fs::write(&empty, b"[]")?;
    let expected = format!("transaction file {} lists no disks", empty.display());
    assert!(matches!(boot(&store, true), Err(Error::Invalid(message)) if message == expected));
    assert_eq!(fs::read(&empty)?, b"[]");
    assert_eq!(fs::read(&marker)?, disk_ids);
    assert!(unpublished.is_dir());
    fs::remove_file(empty)?;
    drop(boot(&store, false)?);
    assert!(!unpublished.exists() && !marker.exists());
    Ok(())
}

#[test]
fn recovery_keeps_indexed_history_on_each_unmarked_online_disk() -> Result<()> {
    let root = TestDir::create()?;
    let mut store = root.store()?;
    prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    let moving = c(1, "/disk1", "old")?;
    let other = c(2, "/disk2", "history")?;
    let archived = c(3, "/disk1", "archived")?;
    fixture(&store, &moving, 1)?;
    fixture(&store, &other, 2)?;
    fixture(&store, &archived, 1)?;
    let state = boot(&store, true)?;
    let entry = state.recycle(&archived.id, None, None)?;
    drop(state);

    let marker = dirty(&store)?;
    let source = store.paths.container(&moving);
    fs::rename(&source, source.with_file_name("renamed"))?;
    let original = store.paths.container(&other);
    let backup = root.0.join("backup");
    fs::rename(&original, &backup)?;
    let batch = store.paths.recycled_entry(&entry);
    fs::rename(&batch, root.0.join("saved-batch"))?;

    assert!(matches!(boot(&store, false),
        Err(Error::IncompleteHistory(path)) if path.starts_with(&original)));
    assert!(marker.is_file());
    fs::rename(backup, &original)?;
    assert!(matches!(boot(&store, false),
        Err(Error::IncompleteHistory(path)) if path.starts_with(&batch)));
    assert!(marker.is_file());
    let (index, _) = crate::store::db::Db::open(&store.paths.index())?;
    assert_eq!(
        index.container(&moving.id)?.ok_or(Error::Recovery)?.name,
        moving.name
    );
    assert_eq!(
        index
            .detail(&other.id)?
            .ok_or(Error::Recovery)?
            .versions
            .len(),
        2
    );
    assert_eq!(
        index.recycled(&entry.recycle.recycle_id)?.container.id,
        archived.id
    );
    drop(index);

    // A separate pending purge accounts for this batch having already left its formal path.
    start(&store, &tx(2)?, &Change::Purge(entry))?;
    let recovered = boot(&store, false)?;
    assert_eq!(
        recovered.detail(&moving.id)?.container.name.as_str(),
        "renamed"
    );
    assert_eq!(recovered.detail(&other.id)?.versions.len(), 2);
    assert!(
        recovered
            .recycle_list(&RecycleFilter::default())?
            .entries
            .is_empty()
    );
    assert_eq!(store.dirty_disks()?, []);
    Ok(())
}

#[test]
fn overlapping_dirty_markers_survive_another_commit_and_recover_all_required_disks() -> Result<()> {
    let root = TestDir::create()?;
    let mut store = root.store()?;
    let disk2 = store.paths.data.join("disk2");
    prepare_disk(&disk2, "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    let cfg = config(&store);
    let state = boot(&store, true)?;
    let occupied = FolderPath::parse("/disk1/existing")?;
    state.create_folder(occupied.clone())?;
    let first = tx(30)?;
    let conflicting = Change::CreateFolder { folder: occupied };
    start(&store, &first, &conflicting)?;
    assert!(store.apply(&first, &conflicting).is_err());

    let second = tx(31)?;
    let pending = FolderPath::parse("/disk2/published-before-index")?;
    let change = Change::CreateFolder {
        folder: pending.clone(),
    };
    start(&store, &second, &change)?;
    store.apply(&second, &change)?;
    let committed = FolderPath::parse("/disk1/independent")?;
    state.create_folder(committed.clone())?;
    drop(state);
    let files = [store.dirty_path(&first), store.dirty_path(&second)];
    assert!(files.iter().all(|path| path.exists()));
    assert_eq!(store.dirty_disks()?.len(), 2);

    let disconnected = root.0.join("offline");
    fs::rename(&disk2, &disconnected)?;
    store.bind_online(&cfg)?;
    assert!(boot(&store, false).is_err());
    assert!(files.iter().all(|path| path.exists()));
    fs::rename(disconnected, &disk2)?;
    store.bind_online(&cfg)?;
    let bytes = fs::read(&files[1])?;
    fs::write(&files[1], b"[")?;
    assert!(boot(&store, false).is_err());
    assert!(files.iter().all(|path| path.exists()));
    fs::write(&files[1], bytes)?;

    let state = boot(&store, false)?;
    assert!(files.iter().all(|path| !path.exists()));
    for folder in [pending, committed] {
        let parent = folder.parent().ok_or(Error::Recovery)?;
        assert!(
            state
                .folders(&parent, false)?
                .folders
                .iter()
                .any(|entry| entry.folder == folder)
        );
    }
    Ok(())
}

#[test]
fn prepared_pointers_are_private_to_each_transaction() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let before = c(8, "/disk1", "example.txt")?;
    fixture(&store, &before, 1)?;
    let path = store.paths.container(&before);
    let update = |tag| -> Result<_> {
        let mut container = before.clone();
        container.tags = vec![TagName::parse(tag)?];
        Ok(Change::Patch {
            previous: before.clone(),
            container,
            staged: false,
        })
    };
    let first = (tx(1)?, update("first")?);
    let second = (tx(2)?, update("second")?);
    store.prepare_publication(&first.0, &first.1)?;
    store.prepare_publication(&second.0, &second.1)?;
    for ((tx, change), tag) in [(first, "first"), (second, "second")] {
        start(&store, &tx, &change)?;
        store.apply(&tx, &change)?;
        assert_eq!(container_meta(&path)?.tags, [TagName::parse(tag)?]);
    }
    Ok(())
}

#[test]
fn dirty_copies_with_duplicate_ids_are_repaired_independently_and_rejected() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let a = c(7, "/disk1", "A")?;
    let mut b = c(7, "/disk1", "B")?;
    b.tags.clear();
    for container in [&a, &b] {
        fixture(&store, container, 3)?;
        let mut meta = container.metadata(num(2)?);
        meta.latest_version = num(2)?;
        atomic_json(&Layout::metadata(&store.paths.container(container)), &meta)?;
    }
    dirty(&store)?;
    for container in [&a, &b] {
        let detail = store.snapshot(&store.paths.container(container), true)?;
        assert_eq!(detail.container.tags, container.tags);
        assert_eq!(detail.versions.len(), 2);
        assert_eq!(detail.container.latest_version, num(3)?);
    }
    assert!(
        matches!(boot(&store, false), Err(Error::Invalid(msg)) if msg.contains("duplicate container ID"))
    );
    assert_eq!(
        store.dirty_disks()?,
        [store.paths.data_disks[0].disk_id.clone()]
    );
    for container in [&a, &b] {
        let path = store.paths.container(container);
        assert_eq!(container_meta(&path)?.tags, container.tags);
        assert_eq!(Store::verify_versions(&path)?, (container.id.clone(), 2));
        for number in [2, 3] {
            let original = Layout::version(&path, num(number)?).join(container.name.as_str());
            assert_eq!(
                fs::read(original)?,
                format!("original body {number}").as_bytes()
            );
        }
    }
    Ok(())
}

#[test]
fn acknowledged_append_survives_both_outcomes_of_an_unflushed_unrelated_rename() -> Result<()> {
    for keep_rename in [false, true] {
        let root = TestDir::create()?;
        let store = root.store()?;
        let mut a = c(5, "/disk1", "interrupted")?;
        let b = c(6, "/disk1", "acknowledged")?;
        fixture(&store, &a, 1)?;
        fixture(&store, &b, 1)?;
        let state = boot(&store, true)?;
        let op = tx(1)?;
        let spool = store.stage(DiskKind::Data, &a.folder.disk()?, &op)?;
        a.latest_version = num(2)?;
        let staged = Layout::version(&spool.path, a.latest_version);
        let formal = Layout::version(&store.paths.container(&a), a.latest_version);
        let version = ordinary_version(&staged, &a, 2)?;
        spool.prepare_upload(&version, &a)?;
        let change = Change::Publish {
            commit: Box::new(Commit {
                container: a.clone(),
                version,
            }),
        };
        store.prepare_publication(&op, &change)?;
        start(&store, &op, &change)?;
        fs::rename(&staged, &formal)?; // Stop before syncing either parent or installing the pointer.

        let bytes = b"independent committed payload";
        let intent = UploadIntent::Append(
            b.id.clone(),
            NewVersion {
                expected_version: num(1)?,
                expected_path: b.folder.child(&b.name)?,
            },
        );
        let upload = state.begin_upload(
            &intent,
            UploadHeaders {
                size: bytes.len() as u64,
                expected: None,
            },
        )?;
        let (send, receive) = tokio::sync::mpsc::channel(1);
        assert!(send.try_send(bytes.to_vec()).is_ok());
        drop(send);
        let hash = upload.receive(receive)?;
        let committed = state.finish_upload(*upload, hash)?;
        assert_eq!(
            super::entries(&store.paths.inflight())?,
            [store.dirty_path(&op)]
        );
        drop(state);

        if !keep_rename {
            fs::rename(&formal, &staged)?;
        }
        let state = boot(&store, false)?;
        let recovered = state.detail(&b.id)?;
        assert_eq!(recovered.container, committed.container);
        assert_eq!(recovered.versions.last(), Some(&committed.version));
        assert_eq!(
            fs::read(Layout::payload(
                &store.paths.container(&b),
                &committed.version
            ))?,
            bytes
        );
        assert_eq!(
            state.detail(&a.id)?.versions.len(),
            if keep_rename { 2 } else { 1 }
        );
        assert_eq!(store.dirty_disks()?, []);
    }
    Ok(())
}

#[test]
fn clean_start_uses_index_and_explicit_rebuild_still_validates_storage() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(1, "/disk1", "notes.txt")?;
    fixture(&store, &c, 1)?;
    drop(boot(&store, false)?);
    let bad = store.paths.data.join("disk1/unmanaged");
    fs::write(&bad, b"corruption")?;
    assert_eq!(boot(&store, false)?.detail(&c.id)?.versions.len(), 1);
    assert!(boot(&store, true).is_err());
    Ok(())
}

#[test]
fn path_only_tags_only_and_compare_and_prune_are_distinct_changes() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(3, "/disk1", "history.zip")?;
    fixture(&store, &c, 4)?;
    let state = boot(&store, false)?;
    let mixed = Patch {
        expected_path: None,
        folder: None,
        name: Some(FileName::parse("new")?),
        tags: Some(vec![TagName::parse("tag")?]),
        expected_tags: Some(vec![]),
    };
    assert!(matches!(state.patch(&c.id, mixed), Err(Error::Invalid(_))));
    let renamed = state.patch(
        &c.id,
        Patch {
            expected_path: Some(c.folder.child(&c.name)?),
            folder: None,
            name: Some(FileName::parse("renamed")?),
            ..Patch::default()
        },
    )?;
    assert_eq!(renamed.updated_at, c.updated_at);
    assert_eq!(renamed.id, c.id);
    let p = |first, start, latest| -> Result<Prune> {
        Ok(Prune {
            retain_from: num(first)?,
            expected_first: num(start)?,
            expected_latest: num(latest)?,
        })
    };
    assert!(matches!(
        state.prune(&c.id, p(3, 1, 3)?),
        Err(Error::VersionChanged(_))
    ));
    assert!(matches!(
        state.prune(&c.id, p(5, 1, 4)?),
        Err(Error::Invalid(_))
    ));
    state.prune(&c.id, p(3, 1, 4)?)?;
    state.prune(&c.id, p(3, 1, 4)?)?;
    assert!(matches!(
        state.prune(&c.id, p(4, 1, 4)?),
        Err(Error::VersionChanged(_))
    ));
    state.prune(&c.id, p(4, 3, 4)?)?;
    assert_eq!(state.detail(&c.id)?.versions.len(), 1);
    let archived = state.recycle(&c.id, None, None)?;
    let restored = state.restore(
        &archived.recycle.recycle_id,
        Restore {
            folder: c.folder.clone(),
            name: None,
        },
    )?;
    assert_ne!(restored.id, c.id);
    assert_eq!(state.detail(&restored.id)?.versions[0].number, num(4)?);
    assert_eq!(
        Store::verify_versions(&store.paths.container(&restored))?,
        (restored.id, 1)
    );
    Ok(())
}

#[test]
fn recycle_and_restore_preserve_visible_copies_after_a_target_only_publication() -> Result<()> {
    let dir = TestDir::create()?;
    let store = dir.store()?;
    let c = c(4, "/disk1/source", "archive.doc")?;
    fixture(&store, &c, 2)?;
    let state = boot(&store, false)?;
    let archived = state.recycle(&c.id, None, None)?;
    drop(state);
    // Actual immutable archive produced by DELETE; recreate the formal source as it was at the publish boundary.
    let batch = store.paths.recycled_entry(&archived);
    let inside = batch.join(c.name.as_str());
    copy_tree(&inside, &store.paths.container(&c))?;
    start(
        &store,
        &tx(10)?,
        &Change::Recycle {
            source: c.folder.child(&c.name)?,
            entry: archived.clone(),
        },
    )?;
    let state = boot(&store, false)?;
    assert_eq!(state.detail(&c.id)?.versions.len(), 2);
    let backup = dir.0.join("held-archive-content");
    copy_tree(&batch, &backup)?;
    let folder = FolderPath::parse("/disk1/restored")?;
    state.create_folder(folder.clone())?;
    let restored = state.restore(&archived.recycle.recycle_id, Restore { folder, name: None })?;
    assert_ne!(restored.id, c.id);
    let detail = state.detail(&restored.id)?;
    drop(state);
    copy_tree(&backup, &batch)?;
    start(
        &store,
        &tx(11)?,
        &Change::Restore {
            detail,
            entry: archived.clone(),
        },
    )?;
    let state = boot(&store, false)?;
    assert_eq!(
        state.detail(&restored.id)?.versions,
        state.detail(&c.id)?.versions
    );
    assert_eq!(Store::verify_versions(&inside)?, (c.id, 2));
    let folder = FolderPath::parse("/disk1/fresh")?;
    state.create_folder(folder.clone())?;
    let retained = state.restore(&archived.recycle.recycle_id, Restore { folder, name: None })?;
    assert_ne!(retained.id, restored.id);
    Ok(())
}

#[test]
fn only_explicitly_detached_recycle_items_disappear_after_interrupted_purge() -> Result<()> {
    let dir = TestDir::create()?;
    let store = dir.store()?;
    let a = c(4, "/disk1", "A")?;
    let b = c(5, "/disk1", "B")?;
    fixture(&store, &a, 1)?;
    fixture(&store, &b, 1)?;
    let state = boot(&store, false)?;
    let first = state.recycle(&a.id, None, None)?;
    let second = state.recycle(&b.id, None, None)?;
    drop(state);
    let op = tx(20)?;
    let change = Change::Purge(first.clone());
    start(&store, &op, &change)?;
    // The archive was detached, but the index update and cleanup did not run.
    let trash = store
        .paths
        .trash(DiskKind::Recycle, &first.recycle_disk, &op);
    assert_eq!(store.apply(&op, &change)?.as_ref(), Some(&trash));
    assert!(trash.is_dir());
    assert!(!store.paths.recycled_entry(&first).exists());
    assert!(store.paths.recycled_entry(&second).exists());
    let state = boot(&store, false)?;
    assert!(!trash.exists() && !store.paths.recycled_entry(&first).exists());
    assert!(store.paths.recycled_entry(&second).exists());
    assert!(matches!(
        state.restore(
            &first.recycle.recycle_id,
            Restore {
                folder: a.folder.clone(),
                name: None
            }
        ),
        Err(Error::Missing(_))
    ));
    assert!(
        state
            .restore(
                &second.recycle.recycle_id,
                Restore {
                    folder: b.folder,
                    name: None
                }
            )
            .is_ok()
    );
    Ok(())
}

#[test]
fn recycle_publication_preserves_an_existing_empty_batch_and_the_source() -> Result<()> {
    let dir = TestDir::create()?;
    let store = dir.store()?;
    let c = c(4, "/disk1", "archived.txt")?;
    fixture(&store, &c, 1)?;
    let expected = boot(&store, false)?.detail(&c.id)?;
    let entry = crate::domain::Recycled {
        container: (&expected.container).into(),
        recycle_disk: store.paths.recycle_disks[0].name.clone(),
        recycle: crate::domain::RecycleInfo {
            recycle_id: crate::domain::RecycleId::parse(format!("{:032x}", 1))?,
            recycled_at: 10,
        },
    };
    let op = tx(12)?;
    let _stage = store.stage(DiskKind::Recycle, &entry.recycle_disk, &op)?;
    store.prepare_archive(&op, &entry, &expected)?;
    let incoming = store
        .paths
        .stage(DiskKind::Recycle, &entry.recycle_disk, &op);
    let batch = store.paths.recycled_entry(&entry);
    mkdir(&batch)?;
    let change = Change::Recycle {
        source: c.folder.child(&c.name)?,
        entry,
    };
    start(&store, &op, &change)?;
    assert!(matches!(store.apply(&op, &change), Err(Error::Conflict(_))));
    assert!(fs::read_dir(batch)?.next().is_none());
    assert!(incoming.is_dir());
    assert_eq!(
        Store::verify_versions(&store.paths.container(&c))?,
        (c.id, 1)
    );
    Ok(())
}

#[test]
fn recycle_preparation_checks_all_tags_even_if_timestamps_match() -> Result<()> {
    let dir = TestDir::create()?;
    let store = dir.store()?;
    let c = c(4, "/disk1", "A")?;
    fixture(&store, &c, 1)?;
    let state = boot(&store, false)?;
    let mut expected = state.detail(&c.id)?;
    let actually = expected.container.tags.clone();
    expected.container.tags = vec![TagName::parse("stale tag")?];
    let entry = crate::domain::Recycled {
        container: (&expected.container).into(),
        recycle_disk: store.paths.recycle_disks[0].name.clone(),
        recycle: crate::domain::RecycleInfo {
            recycle_id: crate::domain::RecycleId::parse(format!("{:032x}", 1))?,
            recycled_at: 10,
        },
    };
    let op = tx(12)?;
    let _stage = store.stage(DiskKind::Recycle, &entry.recycle_disk, &op)?;
    assert!(matches!(
        store.prepare_archive(&op, &entry, &expected),
        Err(Error::IncompleteHistory(_))
    ));
    assert_eq!(
        store
            .snapshot(&store.paths.container(&c), false)?
            .container
            .tags,
        actually
    );
    assert!(!store.paths.recycled_entry(&entry).exists());
    Ok(())
}
