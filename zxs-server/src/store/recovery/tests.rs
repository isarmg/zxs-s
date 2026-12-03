use super::{Layout, Store};
use crate::{
    domain::{
        Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath,
        NewContainer, NewVersion, Patch, Prune, RecycleFilter, Restore, Result, TagName, TxId,
        Version, VersionNum,
    },
    service::{State, UploadHeaders, UploadIntent, verify},
    store::{
        Config,
        fs_ops::{rename, write_json_file},
    },
    test_support::TestDir,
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
    fs::create_dir_all(dir)?;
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
    fs::create_dir_all(&path)?;
    for n in 1..=last {
        ordinary_version(&Layout::version(&path, num(n)?), c, n)?;
    }
    let mut meta = c.metadata(num(1)?);
    meta.latest_version = num(last)?;
    atomic_json(&Layout::metadata(&path), &meta)
}
fn config() -> Config {
    TestDir::config()
}
fn boot(store: &Store, rebuild: bool) -> Result<State> {
    State::open(store.clone(), config(), store.lock()?, rebuild)
}
fn atomic_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let temp = path.with_extension("tmp");
    write_json_file(&temp, value)?;
    rename(&temp, path)
}
fn start(store: &Store, tx: &TxId, change: &Change) -> Result<()> {
    atomic_json(&store.dirty_path(tx), &change.pending()?)
}
fn dirty(store: &Store) -> Result<PathBuf> {
    let op = tx(1)?;
    atomic_json(
        &store.dirty_path(&op),
        &crate::domain::Pending::Path(FolderPath::root()),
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
    assert!(!physical.exists() && store.pending()?.is_empty());
    assert!(fs::read_dir(store.paths.staging_root())?.next().is_none());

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
        let op = tx(7)?;
        let spool = store.stage(&op)?;
        let v = ordinary_version(&Layout::version(&spool.path, VersionNum::FIRST), &c, 1)?;
        spool.prepare_upload(&v, &c)?;
        assert_eq!(store.verify_versions(&spool.path)?, (c.id.clone(), 1));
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
            assert_eq!(store.verify_versions(&path)?, (c.id, 1));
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
        assert_eq!(store.container_meta(&path)?.updated_at, 13);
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
                let mut m = store.container_meta(&path)?;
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
    let retired = store.paths.stage(&op);
    // Interrupt the second detach by temporarily withholding that source directory.
    let second = Layout::version(&path, num(2)?);
    let held = r.0.join("withheld");
    fs::rename(&second, &held)?;
    let change = Change::Prune {
        container: c.clone(),
        retired_versions: num(1)?..num(3)?,
    };
    store.prepare_publication(&op, &change)?;
    start(&store, &op, &change)?;
    assert!(
        matches!(store.apply(&op, &change), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound)
    );
    fs::rename(held, &second)?;
    assert_eq!(store.container_meta(&path)?.first_retained_version, num(3)?);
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
fn unrecognized_markers_preserve_recovery_state() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let unpublished = store.paths.stage(&tx(1)?);
    fs::create_dir_all(&unpublished)?;
    let marker = dirty(&store)?;
    let disk_ids = fs::read(&marker)?;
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
    assert!(boot(&store, true).is_err());
    assert_eq!(fs::read(&empty)?, b"[]");
    assert_eq!(fs::read(&marker)?, disk_ids);
    assert!(unpublished.is_dir());
    fs::remove_file(empty)?;
    drop(boot(&store, false)?);
    assert!(!unpublished.exists() && !marker.exists());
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
        })
    };
    let first = (tx(1)?, update("first")?);
    let second = (tx(2)?, update("second")?);
    store.prepare_publication(&first.0, &first.1)?;
    store.prepare_publication(&second.0, &second.1)?;
    for ((tx, change), tag) in [(first, "first"), (second, "second")] {
        start(&store, &tx, &change)?;
        store.apply(&tx, &change)?;
        assert_eq!(store.container_meta(&path)?.tags, [TagName::parse(tag)?]);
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
    assert!(!store.pending()?.is_empty());
    for container in [&a, &b] {
        let path = store.paths.container(container);
        assert_eq!(store.container_meta(&path)?.tags, container.tags);
        assert_eq!(store.verify_versions(&path)?, (container.id.clone(), 2));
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
        let spool = store.stage(&op)?;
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
        assert!(store.pending()?.is_empty());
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
    assert_eq!(restored.id, c.id);
    assert_eq!(state.detail(&restored.id)?.versions[0].number, num(4)?);
    assert_eq!(
        store.verify_versions(&store.paths.container(&restored))?,
        (restored.id, 1)
    );
    Ok(())
}

#[test]
fn restart_after_each_recycle_or_restore_rename_recovers_exactly_one_copy() -> Result<()> {
    use crate::domain::{RecycleId, RecycleInfo, Recycled};
    use std::os::unix::fs::MetadataExt;
    for step in 0..4 {
        let dir = TestDir::create()?;
        let store = dir.store()?;
        let c = c(4, "/", "archive.doc")?;
        fixture(&store, &c, 2)?;
        let state = boot(&store, true)?;
        let detail = state.detail(&c.id)?;
        let live = store.paths.container(&c);
        let inode = fs::metadata(&live)?.ino();
        let entry = if step < 2 {
            Recycled {
                container: (&detail.container).into(),
                recycle: RecycleInfo {
                    recycle_id: RecycleId::parse("1".repeat(32))?,
                    recycled_at: 10,
                },
            }
        } else {
            state.recycle(&c.id, None, None)?
        };
        let batch = store.paths.recycled_entry(&entry);
        let inside = batch.join(c.name.as_str());
        drop(state);
        atomic_json(
            &store.dirty_path(&tx(7)?),
            &crate::domain::Pending::Transfer(
                c.folder.child(&c.name)?,
                entry.recycle.recycle_id.clone(),
            ),
        )?;
        if step < 2 {
            fs::create_dir(&batch)?;
            if step == 1 {
                fs::rename(&live, &inside)?;
            }
        } else if step == 3 {
            fs::rename(&inside, &live)?;
        }
        let archived = step == 1 || step == 2;
        for _ in 0..2 {
            let recovered = boot(&store, false)?;
            assert_eq!(inside.exists(), archived);
            assert_eq!(live.exists(), !archived);
            assert_eq!(
                fs::metadata(if archived { &inside } else { &live })?.ino(),
                inode
            );
            assert_eq!(
                recovered
                    .recycle_list(&RecycleFilter::default())?
                    .entries
                    .len(),
                usize::from(archived)
            );
            if !archived {
                assert_eq!(recovered.detail(&c.id)?.versions, detail.versions);
            }
            assert_eq!(verify(&store)?, 2);
        }
    }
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
    let trash = store.paths.stage(&op);
    store.apply(&op, &change)?;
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
        recycle: crate::domain::RecycleInfo {
            recycle_id: crate::domain::RecycleId::parse(format!("{:032x}", 1))?,
            recycled_at: 10,
        },
    };
    let op = tx(12)?;
    let batch = store.paths.recycled_entry(&entry);
    fs::create_dir_all(&batch)?;
    let change = Change::Recycle {
        source: c.folder.child(&c.name)?,
        entry,
    };
    start(&store, &op, &change)?;
    assert!(matches!(store.apply(&op, &change), Err(Error::Conflict(_))));
    assert!(fs::read_dir(batch)?.next().is_none());
    assert_eq!(
        store.verify_versions(&store.paths.container(&c))?,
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
    assert!(matches!(
        store.verify_live(&expected),
        Err(Error::IncompleteHistory(_))
    ));
    assert_eq!(
        store
            .snapshot(&store.paths.container(&c), false)?
            .container
            .tags,
        actually
    );
    Ok(())
}
