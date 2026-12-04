use super::{Layout, Store, copy_tree, copy_tree_contents, rename_into};
use crate::{
    domain::{
        Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath,
        METADATA_LIMIT, NewContainer, NewVersion, Restore, Result, TagEdit, TagName, TxId, Version,
        VersionNum,
    },
    service::{State, UploadHeaders, UploadIntent, verify},
    store::{
        Config, DiskKind,
        fs_ops::{atomic_bytes_limited, container_meta, mkdir},
    },
    test_support::{TestDir, prepare_disk},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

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
        latest_blake3: Blake3Hash::parse(blake3::hash(b"original body 1").to_hex().to_string())?,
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
    atomic_json(&Layout::metadata(&path), &c.metadata())
}
fn config(store: &Store) -> Config {
    TestDir::config(store)
}
fn boot(store: &Store) -> Result<State> {
    State::open(store.clone(), config(store), store.lock()?)
}
fn atomic_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    atomic_bytes_limited(path, &serde_json::to_vec(value)?, METADATA_LIMIT)
}
#[test]
fn upload_will_not_recreate_an_indexed_directory_missing_from_disk() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let folder = FolderPath::parse("/disk1/parent/selected")?;
    let physical = store.paths.folder(&folder);
    fs::create_dir_all(&physical)?;
    let state = boot(&store)?;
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
    assert!(!physical.exists());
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
        spool.prepare_upload(&v, Some(&c.metadata()))?;
        assert_eq!(Store::verify_versions(&spool.path)?, (c.id.clone(), 1));
        let path = store.paths.container(&c);
        assert!(!path.exists());
        let change = Change::Publish {
            commit: Box::new(Commit {
                container: c.clone(),
                version: v,
            }),
        };
        if published {
            store.apply(&op, &change)?;
        }
        assert_eq!(path.exists(), published);
        let state = boot(&store)?;
        assert_eq!(state.detail(&c.id).is_ok(), published);
        if published {
            assert_eq!(Store::verify_versions(&path)?, (c.id, 1));
        }
        assert!(!spool.path.exists());
    }
    Ok(())
}

#[test]
fn restart_indexes_sparse_versions_without_rewriting_metadata() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(5, "/disk1/docs", "notes.txt")?;
    fixture(&store, &c, 1)?;
    drop(boot(&store)?);
    let path = store.paths.container(&c);
    for n in [3, 10] {
        ordinary_version(&Layout::version(&path, num(n)?), &c, n)?;
    }
    // Recovery only reads layout/length, not all user bytes. Full verification remains explicit.
    let payload = Layout::version(&path, num(3)?).join(c.name.as_str());
    let replacement = path.join("temp-body");
    fs::write(&replacement, b"modified body 2")?;
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o444))?;
    fs::rename(replacement, payload)?;
    for _ in 0..2 {
        let state = boot(&store)?;
        let detail = state.detail(&c.id)?;
        assert_eq!(detail.container.latest_version, num(10)?);
        assert_eq!(detail.container.updated_at, 20);
        assert_eq!(
            detail.versions.iter().map(|v| v.number).collect::<Vec<_>>(),
            [num(1)?, num(3)?, num(10)?],
        );
        assert_eq!(container_meta(&path)?, c.metadata());
    }
    assert!(verify(&store).is_err());
    Ok(())
}

#[test]
fn restart_rejects_malformed_or_incomplete_versions() -> Result<()> {
    for problem in [
        "noncanonical name",
        "conflicting version number",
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
        let dir = if problem == "noncanonical name" {
            path.join("v02")
        } else {
            Layout::version(&path, num(2)?)
        };
        ordinary_version(
            &dir,
            &c,
            if problem == "conflicting version number" {
                3
            } else {
                2
            },
        )?;
        let payload = dir.join(c.name.as_str());
        match problem {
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
        let unpublished = store
            .paths
            .stage(DiskKind::Data, &c.folder.disk()?, &tx(1)?);
        mkdir(&unpublished)?;
        let evidence = unpublished.join("partial");
        fs::write(&evidence, b"unpublished bytes")?;
        assert!(boot(&store).is_err(), "{problem}");
        assert_eq!(fs::read(evidence)?, b"unpublished bytes");
        assert_eq!(fs::read(Layout::metadata(&path))?, old);
    }
    Ok(())
}

#[test]
fn startup_indexes_remaining_versions_after_interrupted_offline_prune() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let mut c = c(5, "/disk1", "archive.zip")?;
    c.latest_version = num(8)?;
    fixture(&store, &c, 8)?;
    let path = store.paths.container(&c);
    for number in [2, 4, 6] {
        fs::remove_dir_all(Layout::version(&path, num(number)?))?;
    }
    let op = tx(20)?;
    let retired = store.paths.stage(DiskKind::Data, &c.folder.disk()?, &op);
    mkdir(&retired)?;
    rename_into(
        &Layout::version(&path, num(1)?),
        &Layout::version(&retired, num(1)?),
    )?;
    let state = boot(&store)?;
    let d = state.detail(&c.id)?;
    assert_eq!(
        d.versions.iter().map(|v| v.number).collect::<Vec<_>>(),
        [num(3)?, num(5)?, num(7)?, num(8)?]
    );
    assert!(!retired.exists() && Layout::version(&path, num(3)?).is_dir());
    Ok(())
}

#[test]
fn append_rechecks_the_highest_disk_version_after_staging() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let c = c(6, "/disk1", "notes.txt")?;
    fixture(&store, &c, 1)?;
    let path = store.paths.container(&c);
    let state = boot(&store)?;
    let begin_append = |state: &State, expected_version| {
        state.begin_upload(
            &UploadIntent::Append(
                c.id.clone(),
                NewVersion {
                    expected_version: num(expected_version)?,
                    expected_path: c.folder.child(&c.name)?,
                },
            ),
            UploadHeaders {
                size: 0,
                expected: None,
            },
        )
    };
    let upload = begin_append(&state, 1)?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    let hash = upload.receive(receive)?;
    ordinary_version(&Layout::version(&path, num(7)?), &c, 7)?;
    assert!(matches!(
        state.finish_upload(*upload, hash),
        Err(Error::Recovery)
    ));
    assert!(!Layout::version(&path, num(2)?).exists());
    drop(state);
    let state = boot(&store)?;
    let upload = begin_append(&state, 7)?;
    let (send, receive) = tokio::sync::mpsc::channel(1);
    drop(send);
    let hash = upload.receive(receive)?;
    assert_eq!(state.finish_upload(*upload, hash)?.version.number, num(8)?);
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
    let expected = boot(&store)?.detail(&source.id)?;
    let movement = crate::domain::FolderMove {
        from: source.folder.child(&source.name)?,
        to: target.folder.child(&target.name)?,
    };
    let version = &expected.versions[0];
    let op = tx(8)?;
    let mut stage = None;
    let staged = store.copy_for_move(&movement, &op, &mut stage)?.to_owned();
    assert_eq!(
        staged,
        store
            .paths
            .stage(DiskKind::Data, &target.folder.disk()?, &op)
    );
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
    let expected = boot(&store)?.detail(&source.id)?;
    let op = tx(8)?;
    let target_stage = store.stage(DiskKind::Data, &target.folder.disk()?, &op)?;
    copy_tree_contents(&store.paths.container(&source), &target_stage.path)?;
    Store::prepare_copy(&target_stage.path, &expected, &target.id)?;
    let change = Change::MoveContainer {
        previous: source.clone(),
        container: target.clone(),
        staged: true,
    };
    let destination = store.paths.container(&target);
    fs::create_dir(&destination)?;
    assert!(matches!(store.apply(&op, &change), Err(Error::Conflict(_))));
    assert!(fs::read_dir(&destination)?.next().is_none());
    assert_eq!(
        Store::verify_versions(&store.paths.container(&source))?,
        (source.id.clone(), 2)
    );
    assert!(target_stage.path.is_dir());
    fs::remove_dir(destination)?;

    // Make the source detach fail *after* target publication using an existing nonempty temporary directory.
    let retired = store
        .paths
        .stage(DiskKind::Data, &source.folder.disk()?, &op);
    mkdir(&retired)?;
    fs::write(retired.join("occupied"), b"test")?;
    assert!(store.apply(&op, &change).is_err());
    assert!(store.paths.container(&source).is_dir() && store.paths.container(&target).is_dir());
    let state = boot(&store)?;
    let a = state.detail(&source.id)?;
    let b = state.detail(&target.id)?;
    assert_eq!(a.versions, b.versions);
    assert_eq!(a.container.tags, b.container.tags);
    assert_ne!(a.container.id, b.container.id);
    assert!(!retired.exists() && !target_stage.path.exists());
    Ok(())
}

#[test]
fn restart_indexes_online_disks_and_cleans_staging_after_reconnect() -> Result<()> {
    let root = TestDir::create()?;
    let mut store = root.store()?;
    let disk2 = store.paths.data.join("disk2");
    prepare_disk(&disk2, "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    store.prepare()?;
    let cfg = config(&store);
    let available = c(3, "/disk1", "available.txt")?;
    let unavailable = c(4, "/disk2", "unavailable.txt")?;
    fixture(&store, &available, 1)?;
    fixture(&store, &unavailable, 2)?;
    let unpublished = store
        .paths
        .stage(DiskKind::Data, &unavailable.folder.disk()?, &tx(1)?);
    mkdir(&unpublished)?;
    let evidence = unpublished.join("partial");
    fs::write(&evidence, b"unpublished bytes")?;
    let disconnected = root.0.join("disconnected");
    fs::rename(&disk2, &disconnected)?;
    store.bind_online(&cfg)?;
    let state = boot(&store)?;
    assert_eq!(state.detail(&available.id)?.versions.len(), 1);
    assert!(matches!(
        state.detail(&unavailable.id),
        Err(Error::Missing(_))
    ));
    let relative = evidence.strip_prefix(&disk2).map_err(|_| Error::Recovery)?;
    assert_eq!(fs::read(disconnected.join(relative))?, b"unpublished bytes");
    drop(state);

    fs::rename(disconnected, disk2)?;
    store.bind_online(&cfg)?;
    let state = boot(&store)?;
    assert_eq!(state.detail(&available.id)?.versions.len(), 1);
    assert_eq!(state.detail(&unavailable.id)?.versions.len(), 2);
    assert!(!unpublished.exists());
    Ok(())
}

#[test]
fn restart_indexes_a_published_folder_and_preserves_an_independent_commit() -> Result<()> {
    let root = TestDir::create()?;
    let mut store = root.store()?;
    prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
    store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
    let state = boot(&store)?;
    let pending = FolderPath::parse("/disk2/published-before-index")?;
    let change = Change::CreateFolder {
        folder: pending.clone(),
    };
    store.apply(&tx(31)?, &change)?;
    assert!(
        state
            .folders(&FolderPath::parse("/disk2")?, false)?
            .folders
            .is_empty()
    );
    let committed = FolderPath::parse("/disk1/independent")?;
    state.create_folder(committed.clone())?;
    drop(state);

    let state = boot(&store)?;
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
fn prepared_tag_metadata_is_private_to_each_transaction() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let before = c(8, "/disk1", "example.txt")?;
    fixture(&store, &before, 1)?;
    let path = store.paths.container(&before);
    let update = |tag| -> Result<_> {
        let mut container = before.clone();
        container.tags = vec![TagName::parse(tag)?];
        Ok(Change::UpdateTags(container))
    };
    let first = (tx(1)?, update("first")?);
    let second = (tx(2)?, update("second")?);
    store.prepare_publication(&first.0, &first.1)?;
    store.prepare_publication(&second.0, &second.1)?;
    for ((tx, change), tag) in [(first, "first"), (second, "second")] {
        store.apply(&tx, &change)?;
        assert_eq!(container_meta(&path)?.tags, [TagName::parse(tag)?]);
    }
    Ok(())
}

#[test]
fn copies_with_duplicate_ids_are_inspected_independently_and_rejected() -> Result<()> {
    let root = TestDir::create()?;
    let store = root.store()?;
    let a = c(7, "/disk1", "A")?;
    let mut b = c(7, "/disk1", "B")?;
    b.tags.clear();
    for container in [&a, &b] {
        fixture(&store, container, 3)?;
        let path = store.paths.container(container);
        fs::remove_dir_all(Layout::version(&path, num(2)?))?;
    }
    for container in [&a, &b] {
        let detail = store.snapshot(&store.paths.container(container))?;
        assert_eq!(detail.container.tags, container.tags);
        assert_eq!(detail.versions.len(), 2);
        assert_eq!(detail.container.latest_version, num(3)?);
    }
    assert!(
        matches!(boot(&store), Err(Error::Invalid(msg)) if msg.contains("duplicate container ID"))
    );
    for container in [&a, &b] {
        let path = store.paths.container(container);
        assert_eq!(container_meta(&path)?.tags, container.tags);
        assert_eq!(Store::verify_versions(&path)?, (container.id.clone(), 2));
        for number in [1, 3] {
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
        let state = boot(&store)?;
        let op = tx(1)?;
        let spool = store.stage(DiskKind::Data, &a.folder.disk()?, &op)?;
        a.latest_version = num(2)?;
        let staged = Layout::version(&spool.path, a.latest_version);
        let formal = Layout::version(&store.paths.container(&a), a.latest_version);
        let version = ordinary_version(&staged, &a, 2)?;
        spool.prepare_upload(&version, None)?;
        fs::rename(&staged, &formal)?; // Stop before syncing either parent.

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
        drop(state);

        if !keep_rename {
            fs::rename(&formal, &staged)?;
        }
        let state = boot(&store)?;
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
        assert!(!spool.path.exists());
    }
    Ok(())
}

#[test]
fn clean_start_rebuilds_and_validates_the_storage() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(1, "/disk1", "notes.txt")?;
    fixture(&store, &c, 1)?;
    assert_eq!(boot(&store)?.detail(&c.id)?.versions.len(), 1);
    let bad = store.paths.data.join("disk1/unmanaged");
    fs::write(&bad, b"corruption")?;
    assert!(boot(&store).is_err());
    Ok(())
}

#[test]
fn path_and_tag_changes_are_distinct() -> Result<()> {
    let r = TestDir::create()?;
    let store = r.store()?;
    let c = c(3, "/disk1", "history.zip")?;
    fixture(&store, &c, 4)?;
    let state = boot(&store)?;
    let movement = crate::domain::FolderMove {
        from: c.folder.child(&c.name)?,
        to: FolderPath::parse("/disk1/renamed")?,
    };
    let renamed = state.move_container(&c.id, &movement)?;
    assert_eq!(renamed.updated_at, 14);
    assert_eq!(renamed.id, c.id);
    assert!(matches!(
        state.move_container(&c.id, &movement),
        Err(Error::PathChanged(_))
    ));

    let edit = |add: &[&str], remove: &[&str]| -> Result<TagEdit> {
        Ok(serde_json::from_value(
            serde_json::json!({"add": add, "remove": remove}),
        )?)
    };
    assert!(matches!(
        state.update_tags(&c.id, edit(&["a"], &["a"])?),
        Err(Error::Invalid(_))
    ));
    let add = |name| state.update_tags(&c.id, edit(&[name, name], &["工作"])?);
    std::thread::scope(|scope| -> Result<()> {
        let other = scope.spawn(|| add("a"));
        add("b")?;
        other
            .join()
            .map_err(|_| Error::Internal("tag writer panicked"))??;
        Ok(())
    })?;
    let saved = state.detail(&c.id)?.container;
    assert_eq!(saved.tags, [TagName::parse("a")?, TagName::parse("b")?]);
    assert_eq!(
        state.update_tags(&c.id, edit(&["a"], &["missing"])?)?,
        saved
    );
    let archived = state.recycle(&c.id, None, None)?;
    let restored = state.restore(
        &archived.recycle.recycle_id,
        Restore {
            folder: c.folder.clone(),
            name: None,
        },
    )?;
    assert_ne!(restored.id, c.id);
    assert_eq!(
        state
            .detail(&restored.id)?
            .versions
            .last()
            .map(|v| v.number),
        Some(num(4)?)
    );
    assert_eq!(
        Store::verify_versions(&store.paths.container(&restored))?,
        (restored.id, 4)
    );
    Ok(())
}

#[test]
fn recycle_and_restore_preserve_visible_copies_after_a_target_only_publication() -> Result<()> {
    let dir = TestDir::create()?;
    let store = dir.store()?;
    let c = c(4, "/disk1/source", "archive.doc")?;
    fixture(&store, &c, 2)?;
    let state = boot(&store)?;
    let archived = state.recycle(&c.id, None, None)?;
    drop(state);
    // Actual immutable archive produced by DELETE; recreate the formal source as it was at the publish boundary.
    let batch = store.paths.recycled_entry(&archived);
    let inside = batch.join(c.name.as_str());
    copy_tree(&inside, &store.paths.container(&c))?;
    let state = boot(&store)?;
    assert_eq!(state.detail(&c.id)?.versions.len(), 2);
    let backup = dir.0.join("held-archive-content");
    copy_tree(&batch, &backup)?;
    let folder = FolderPath::parse("/disk1/restored")?;
    state.create_folder(folder.clone())?;
    let restored = state.restore(&archived.recycle.recycle_id, Restore { folder, name: None })?;
    assert_ne!(restored.id, c.id);
    drop(state);
    copy_tree(&backup, &batch)?;
    let state = boot(&store)?;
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
    let state = boot(&store)?;
    let first = state.recycle(&a.id, None, None)?;
    let second = state.recycle(&b.id, None, None)?;
    drop(state);
    let op = tx(20)?;
    let change = Change::Purge(first.clone());
    // The archive was detached, but the index update and cleanup did not run.
    let retired = store
        .paths
        .stage(DiskKind::Recycle, &first.recycle_disk, &op);
    assert_eq!(store.apply(&op, &change)?.as_ref(), Some(&retired));
    assert!(retired.is_dir());
    assert!(!store.paths.recycled_entry(&first).exists());
    assert!(store.paths.recycled_entry(&second).exists());
    let state = boot(&store)?;
    assert!(!retired.exists() && !store.paths.recycled_entry(&first).exists());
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
    let expected = boot(&store)?.detail(&c.id)?;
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
    let state = boot(&store)?;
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
        store.snapshot(&store.paths.container(&c))?.container.tags,
        actually
    );
    assert!(!store.paths.recycled_entry(&entry).exists());
    Ok(())
}
