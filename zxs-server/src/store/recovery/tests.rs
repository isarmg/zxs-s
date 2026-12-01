use super::{Layout, Store, copy_tree, mkdir, rename};
use crate::{
    domain::{
        Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath,
        NewContainer, Patch, Prune, Restore, Result, TagName, TxId, Version, VersionNum,
    },
    service::{State, UploadHeaders, UploadIntent, verify},
    store::{
        Config, DiskKind,
        fs_ops::{atomic_json, container_meta},
    },
    test_support::{TestDir, prepare_disk},
};
use std::{fs, net::SocketAddr, os::unix::fs::PermissionsExt, path::Path};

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
    Config {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        recycle_dir: store.paths.recycle.clone(),
        password_hash: String::new(),
        data_disks: store.paths.data_disks.clone(),
        recycle_disks: store.paths.recycle_disks.clone(),
    }
}
fn boot(store: &Store, rebuild: bool) -> Result<State> {
    State::open(store.clone(), config(store), store.lock()?, rebuild)
}
fn dirty(store: &Store) -> Result<()> {
    store.start(&Change::CreateFolder {
        folder: FolderPath::parse("/disk1/fixture")?,
    })
}

#[test]
fn strict_upload_will_not_recreate_an_indexed_directory_missing_from_disk() -> Result<()> {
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
        require_folder: true,
    });
    let headers = || UploadHeaders {
        size: 0,
        hash: None,
    };
    let mut upload = state.begin_upload(&intent, headers())?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    upload.receive(receive)?;

    let displaced = root.0.join("temporarily-unavailable");
    fs::rename(&physical, &displaced)?;
    assert!(matches!(
        state.finish_upload(*upload),
        Err(Error::Missing(_))
    ));
    assert!(matches!(
        state.begin_upload(&intent, headers()),
        Err(Error::Missing(_))
    ));
    assert!(!physical.exists() && store.dirty_disks()?.is_none());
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
    let mut retry = state.begin_upload(&intent, headers())?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    retry.receive(receive)?;
    let result = state.finish_upload(*retry)?;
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
        let spool = store.stage_upload(&disk, &op)?;
        let v = ordinary_version(&Layout::staged_version(&spool.path), &c, 1)?;
        let change = Change::Publish {
            commit: Box::new(Commit {
                container: c.clone(),
                version: v,
            }),
        };
        store.prepare_publication(&change)?;
        store.start(&change)?;
        if published {
            store.apply(&op, &change)?;
        }
        let path = store.paths.container(&c);
        assert_eq!(path.exists(), published);
        let state = boot(&store, false)?;
        assert_eq!(state.detail(&c.id).is_ok(), published);
        if published {
            assert_eq!(Store::verify_versions(&path)?, 1);
        }
        assert!(!store.dirty_path().exists());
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
    dirty(&store)?;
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
    assert!(!store.dirty_path().exists());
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
        dirty(&store)?;
        assert!(boot(&store, false).is_err(), "{problem}");
        assert!(store.dirty_path().exists());
        assert_eq!(fs::read(Layout::metadata(&path))?, old);
    }
    Ok(())
}

#[test]
fn persisted_prune_boundary_retires_old_versions_without_resurrecting_them() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(5, "/disk1", "archive.zip")?;
    fixture(&store, &c, 3)?;
    let path = store.paths.container(&c);
    dirty(&store)?;
    let mut head = container_meta(&path)?;
    head.first_retained_version = num(3)?;
    atomic_json(&Layout::metadata(&path), &head)?;
    let retired = store
        .paths
        .trash(DiskKind::Data, &c.folder.disk()?, &tx(20)?);
    mkdir(&retired)?;
    rename(
        &Layout::version(&path, num(1)?),
        &Layout::version(&retired, num(1)?),
    )?;
    let state = boot(&store, false)?;
    let d = state.detail(&c.id)?;
    assert_eq!(
        d.versions.iter().map(|v| v.number).collect::<Vec<_>>(),
        [num(3)?]
    );
    assert!(!retired.exists() && !Layout::version(&path, num(2)?).exists());
    assert!(!store.dirty_path().exists());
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
    fixture(&store, &source, 2)?;
    let expected = boot(&store, true)?.detail(&source.id)?;
    let op = tx(8)?;
    let _stage = store.stage(&target.folder.disk()?, &op)?;
    let staged = store.paths.staged_tree(&target.folder.disk()?, &op);
    copy_tree(&store.paths.container(&source), &staged)?;
    Store::prepare_copy(&staged, &expected, &target.id)?;
    let change = Change::Patch {
        previous: source.clone(),
        container: target.clone(),
        staged: true,
    };
    store.start(&change)?;
    assert_eq!(store.dirty_disks()?.ok_or(Error::Recovery)?.len(), 2);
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
fn missing_dirty_disk_and_legacy_transaction_both_fail_closed() -> Result<()> {
    let r = TestDir::create()?;
    let mut store = r.store()?;
    let cfg = config(&store);
    let source = store.paths.data.join("disk1");
    let disconnected = r.0.join("disconnected");
    let unpublished = store
        .paths
        .stage(DiskKind::Data, &cfg.data_disks[0].name, &tx(1)?);
    mkdir(&unpublished)?;
    dirty(&store)?;
    fs::rename(&source, &disconnected)?;
    store.bind_online(&cfg)?;
    assert!(boot(&store, false).is_err());
    assert!(store.dirty_path().exists());
    fs::rename(disconnected, source)?;
    store.bind_online(&cfg)?;
    assert!(unpublished.is_dir());
    let journal = store.paths.inflight().join("old.json");
    fs::write(&journal, b"{}")?;
    assert!(
        matches!(boot(&store,false),Err(Error::Invalid(message)) if message.contains("previous server"))
    );
    assert!(journal.exists() && unpublished.exists() && store.dirty_path().exists());
    fs::remove_file(journal)?;
    drop(boot(&store, false)?);
    assert!(!unpublished.exists() && !store.dirty_path().exists());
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
    };
    assert!(matches!(state.patch(&c.id, mixed), Err(Error::Invalid(_))));
    let renamed = state.patch(
        &c.id,
        Patch {
            expected_path: Some(c.folder.child(c.name.as_str())?),
            folder: None,
            name: Some(FileName::parse("renamed")?),
            tags: None,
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
    let archived = state.recycle(&c.id, None)?;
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
        1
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
    let archived = state.recycle(&c.id, None)?;
    drop(state);
    // Actual immutable archive produced by DELETE; recreate the formal source as it was at the publish boundary.
    let batch = store.paths.recycled_entry(&archived);
    let inside = batch.join(c.name.as_str());
    copy_tree(&inside, &store.paths.container(&c))?;
    store.start(&Change::Recycle {
        source: c.folder.clone(),
        entry: archived.clone(),
    })?;
    let state = boot(&store, false)?;
    assert_eq!(state.detail(&c.id)?.versions.len(), 2);
    let backup = dir.0.join("held-archive-content");
    copy_tree(&batch, &backup)?;
    let restored = state.restore(
        &archived.recycle.recycle_id,
        Restore {
            folder: FolderPath::parse("/disk1/restored")?,
            name: None,
        },
    )?;
    assert_ne!(restored.id, c.id);
    let detail = state.detail(&restored.id)?;
    drop(state);
    copy_tree(&backup, &batch)?;
    store.start(&Change::Restore {
        detail,
        entry: archived.clone(),
    })?;
    let state = boot(&store, false)?;
    assert_eq!(
        state.detail(&restored.id)?.versions,
        state.detail(&c.id)?.versions
    );
    assert_eq!(Store::verify_versions(&inside)?, 2);
    let retained = state.restore(
        &archived.recycle.recycle_id,
        Restore {
            folder: FolderPath::parse("/disk1/fresh")?,
            name: None,
        },
    )?;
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
    let first = state.recycle(&a.id, None)?;
    let second = state.recycle(&b.id, None)?;
    drop(state);
    store.start(&Change::PurgeAll {
        entries: vec![first.clone(), second.clone()],
    })?;
    let detached = store.move_recycle_batches(&tx(20)?, std::slice::from_ref(&first), false)?;
    let state = boot(&store, false)?;
    assert!(
        detached.iter().all(|path| !path.exists()) && !store.paths.recycled_entry(&first).exists()
    );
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
    let _stage = store.stage_recycle(&entry.recycle_disk, &op)?;
    store.prepare_archive(&op, &entry, &expected)?;
    let incoming = store.paths.incoming_entry(&op, &entry);
    let batch = store.paths.recycled_entry(&entry);
    mkdir(&batch)?;
    let change = Change::Recycle {
        source: c.folder.clone(),
        entry,
    };
    store.start(&change)?;
    assert!(matches!(store.apply(&op, &change), Err(Error::Conflict(_))));
    assert!(fs::read_dir(batch)?.next().is_none());
    assert!(incoming.is_dir());
    assert_eq!(Store::verify_versions(&store.paths.container(&c))?, 1);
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
    let _stage = store.stage_recycle(&entry.recycle_disk, &op)?;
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
