use std::{sync::mpsc, thread, time::Duration};

use rusqlite::{Connection, StatementStatus, named_params};

use crate::{
    domain::{
        Blake3Hash, Change, Container, ContainerId, DiskName, Error, FileName, Filter, FolderPath,
        RecycleId, RecycleInfo, Recycled, Result, TagName, VersionNum,
    },
    test_support::TestDir,
};

use super::{
    Db, LIST_CONTAINERS, LIST_TAGGED_CONTAINERS, REBUILD_SCHEMA, add_container, apply_change,
    container_listing,
};

fn listing_fixture() -> Result<Connection> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    connection.execute_batch(
        "WITH RECURSIVE entries(i) AS (
            VALUES(0) UNION ALL SELECT i+1 FROM entries WHERE i<19999
         ), keys(folder,name) AS (
            SELECT CASE WHEN i<10000 THEN '/disk' ELSE printf('/disk/%03d',(i-10000)/1000) END,
                   printf('%06d',i) FROM entries
         )
         INSERT INTO containers(id,folder,name,latest_blake3,data) SELECT name,folder,name,'','{}' FROM keys",
    )?;
    Ok(connection)
}

fn patch_fixture() -> Result<(Connection, Container)> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    let container = Container {
        id: ContainerId::parse("a".repeat(32))?,
        folder: FolderPath::parse("/disk/work")?,
        name: FileName::parse("old.txt")?,
        tags: vec![TagName::parse("first")?, TagName::parse("second")?],
        latest_version: VersionNum::FIRST,
        latest_blake3: Some(Blake3Hash::parse("a".repeat(64))?),
        created_at: 1,
        updated_at: 1,
    };
    super::write_index(&connection, |tx| {
        super::put_folder(tx, &container.folder)?;
        add_container(tx, &container)?;
        tx.execute(
            "INSERT INTO versions VALUES(?1,1,'{}')",
            [container.id.as_str()],
        )?;
        Ok(())
    })?;
    Ok((connection, container))
}

#[test]
fn path_patch_writes_one_parent_row_and_preserves_its_summary() -> Result<()> {
    let (connection, previous) = patch_fixture()?;
    let tx = connection.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TRIGGER keep_summary BEFORE UPDATE OF data,latest_blake3
        ON containers BEGIN SELECT RAISE(ABORT,'path patch rewrote metadata'); END",
    )?;
    let renamed = Container {
        name: FileName::parse("new.txt")?,
        ..previous.clone()
    };
    let changes = tx.total_changes();
    super::patch_container(&tx, &previous, &renamed)?;
    assert_eq!(tx.total_changes() - changes, 1);
    assert_eq!(
        super::rows::container(&tx, &previous.id)?,
        Some(renamed.clone())
    );

    let moved = Container {
        id: ContainerId::parse("b".repeat(32))?,
        folder: FolderPath::parse("/other")?,
        ..renamed.clone()
    };
    super::put_folder(&tx, &moved.folder)?;
    let changes = tx.total_changes();
    super::patch_container(&tx, &renamed, &moved)?;
    // One container, one version and two tags changed IDs.
    assert_eq!(tx.total_changes() - changes, 4);
    assert!(super::rows::container(&tx, &previous.id)?.is_none());
    assert_eq!(super::rows::container(&tx, &moved.id)?, Some(moved));
    assert!(matches!(
        super::patch_container(&tx, &previous, &renamed),
        Err(Error::Recovery)
    ));
    Ok(())
}

#[test]
fn tag_patch_only_updates_summary_and_tag_rows() -> Result<()> {
    let (connection, previous) = patch_fixture()?;
    let tx = connection.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TRIGGER keep_location BEFORE UPDATE OF id,folder,name,latest_blake3
        ON containers BEGIN SELECT RAISE(ABORT,'tag patch rewrote location or hash'); END",
    )?;
    let tagged = Container {
        tags: vec![TagName::parse("new")?],
        updated_at: 2,
        ..previous.clone()
    };
    super::patch_container(&tx, &previous, &tagged)?;
    assert_eq!(
        super::rows::container(&tx, &previous.id)?,
        Some(tagged.clone())
    );
    let tags: Vec<String> = super::rows::all(
        &tx,
        "SELECT tag FROM tags WHERE id=?1",
        [previous.id.as_str()],
        |row| Ok(row.get(0)?),
    )?;
    assert_eq!(tags, ["new"]);
    assert!(tx.query_row(
        "SELECT wr AND strict FROM pragma_table_list WHERE name='tags'",
        [],
        |row| row.get::<_, bool>(0)
    )?);
    tx.execute("DELETE FROM containers WHERE id=?1", [previous.id.as_str()])?;
    assert!(matches!(
        super::patch_container(&tx, &previous, &tagged),
        Err(Error::Recovery)
    ));
    Ok(())
}

#[test]
fn reidentification_collision_preserves_the_original_container_and_history() -> Result<()> {
    let (connection, previous) = patch_fixture()?;
    let occupied = ContainerId::parse("b".repeat(32))?;
    connection.execute(
        "INSERT INTO containers(id,folder,name,latest_blake3,data) VALUES (?1,'/other','neighbor','','{}')",
        [occupied.as_str()],
    )?;
    let target = Container {
        id: occupied,
        folder: FolderPath::parse("/other")?,
        ..previous.clone()
    };
    let failed = super::write_index(&connection, |tx| {
        super::put_folder(tx, &target.folder)?;
        super::patch_container(tx, &previous, &target)
    });
    assert!(matches!(failed, Err(Error::Index(error))
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)));
    let owners: Vec<String> = super::rows::all(
        &connection,
        "SELECT id FROM versions UNION ALL SELECT id FROM tags",
        [],
        |row| Ok(row.get(0)?),
    )?;
    assert_eq!(owners, [previous.id.as_str(); 3]);
    assert_eq!(
        super::rows::container(&connection, &previous.id)?,
        Some(previous)
    );
    Ok(())
}

#[test]
fn moved_tree_keeps_unique_paths_and_seeks_by_the_new_prefix() -> Result<()> {
    let connection = listing_fixture()?;
    let tx = connection.unchecked_transaction()?;
    let source = FolderPath::parse("/disk/000")?;
    let target = FolderPath::parse("/disk/資料")?;
    super::put_folder(&tx, &FolderPath::parse("/disk")?)?;
    super::put_folder(&tx, &source)?;
    super::paths::move_folder(&tx, &source, &target)?;

    let collision = tx.execute("UPDATE containers SET name='010001' WHERE id='010000'", []);
    assert!(
        matches!(collision, Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
    );
    let mut query = tx.prepare(
        "SELECT path_key FROM containers WHERE path_key>=?1 AND path_key<?2 ORDER BY path_key LIMIT 1",
    )?;
    for (folder, expected) in [(source, None), (target, Some("/disk/資料/010000"))] {
        let (first, end) = super::paths::descendants(folder.as_str());
        let got = query
            .query_map([first, end], |row| row.get::<_, String>(0))?
            .next()
            .transpose()?;
        assert_eq!(got.as_deref(), expected);
        assert!(query.reset_status(StatementStatus::VmStep) < 100);
    }
    Ok(())
}

#[test]
fn path_checks_distinguish_folders_containers_and_the_rename_source() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    let tx = connection.unchecked_transaction()?;
    let folder = FolderPath::parse("/disk/Work")?;
    let id = ContainerId::parse("a".repeat(32))?;
    super::put_folder(&tx, &FolderPath::parse("/disk")?)?;
    super::put_folder(&tx, &folder)?;
    add_container(
        &tx,
        &Container {
            id: id.clone(),
            folder: folder.clone(),
            name: FileName::parse("Report.txt")?,
            tags: Vec::new(),
            latest_version: VersionNum::FIRST,
            latest_blake3: Some(Blake3Hash::parse("b".repeat(64))?),
            created_at: 1,
            updated_at: 1,
        },
    )?;
    let alias = FolderPath::parse("/disk/Work/Report.txt")?;
    let distinct = FolderPath::parse("/disk/Work/report.TXT")?;
    let expected = "the path is occupied by a container: /disk/Work/Report.txt";
    assert!(matches!(super::paths::container_slot(&tx, &alias, None),
        Err(Error::TargetOccupied(message)) if message == expected));
    assert!(matches!(super::paths::folder_target(&tx, &alias, None),
        Err(Error::TargetOccupied(message)) if message == expected));
    let deep_alias = alias
        .child(&FileName::parse("missing")?)?
        .child(&FileName::parse("deeper")?)?;
    for parent in [&alias, &deep_alias] {
        assert!(matches!(super::paths::require_parent(&tx, parent),
            Err(Error::TargetOccupied(message)) if message == "a container occupies ancestor /disk/Work/Report.txt"));
    }
    super::paths::container_slot(&tx, &alias, Some(&id))?;
    super::paths::container_slot(&tx, &distinct, None)?;

    let missing = folder.child(&FileName::parse("absent")?)?;
    let child = missing.child(&FileName::parse("new")?)?;
    for parent in [&missing, &child] {
        assert!(matches!(
            super::paths::require_parent(&tx, parent),
            Err(Error::Missing(_))
        ));
    }
    assert!(matches!(
        apply_change(&tx, &Change::CreateFolder { folder: child }),
        Err(Error::Missing(_))
    ));
    assert!(!super::paths::folder_exists(&tx, &missing)?);

    let renamed = FolderPath::parse("/disk/work")?;
    assert!(matches!(
        super::paths::require_folder(&tx, &renamed),
        Err(Error::Missing(_))
    ));
    super::paths::folder_target(&tx, &renamed, None)?;
    super::paths::container_slot(&tx, &renamed, Some(&id))?;
    super::paths::folder_target(&tx, &renamed, Some(&folder))?;
    Ok(())
}

#[test]
fn recycling_requires_the_exact_source_and_preserves_neighboring_entries() -> Result<()> {
    let (connection, container) = patch_fixture()?;
    let tx = connection.unchecked_transaction()?;
    let neighbor = Container {
        id: ContainerId::parse("b".repeat(32))?,
        name: FileName::parse("old.txt.bak")?,
        ..container.clone()
    };
    add_container(&tx, &neighbor)?;
    let entry = Recycled {
        recycle: RecycleInfo {
            recycle_id: RecycleId::parse("c".repeat(32))?,
            recycled_at: 2,
        },
        container: (&container).into(),
        recycle_disk: DiskName::parse("rec")?,
    };
    let wrong = Change::Recycle {
        source: container.folder.child(&neighbor.name)?,
        entry: entry.clone(),
    };
    assert!(matches!(apply_change(&tx, &wrong), Err(Error::Recovery)));
    apply_change(
        &tx,
        &Change::Recycle {
            source: container.folder.child(&container.name)?,
            entry,
        },
    )?;
    assert!(super::rows::container(&tx, &container.id)?.is_none());
    assert_eq!(super::rows::container(&tx, &neighbor.id)?, Some(neighbor));
    assert!(super::paths::folder_exists(&tx, &container.folder)?);
    Ok(())
}

#[test]
fn a_duplicate_version_preserves_the_indexed_metadata() -> Result<()> {
    let (connection, container) = patch_fixture()?;
    let tx = connection.unchecked_transaction()?;
    let proposed = crate::domain::Version {
        number: VersionNum::FIRST,
        created_at: 1,
        name_at_commit: container.name,
        size: 7,
        blake3: Blake3Hash::parse("b".repeat(64))?,
    };
    assert!(matches!(
        super::put_version(&tx, &container.id, &proposed),
        Err(Error::Index(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == rusqlite::ErrorCode::ConstraintViolation
    ));
    let original: String = tx.query_row(
        "SELECT data FROM versions WHERE id=?1 AND version=1",
        [container.id.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(original, "{}");
    Ok(())
}

#[test]
fn pagination_peeks_at_the_next_row_without_decoding_it() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let sql = "SELECT '1' AS data UNION ALL SELECT 'not JSON'";
    let decode = |row: &rusqlite::Row<'_>| super::rows::decode_json::<u32>(row, 0);
    let (page, more) = super::rows::many(&connection, sql, [], 1, decode)?;
    assert_eq!(page, vec![1]);
    assert!(more);
    assert!(matches!(
        super::rows::all(&connection, sql, [], decode),
        Err(Error::Json(_))
    ));
    Ok(())
}

#[test]
fn id_lookup_omits_missing_and_repeated_ids_without_sorting() -> Result<()> {
    let connection = listing_fixture()?;
    let mut lookup = connection.prepare(super::LOOKUP_CONTAINERS)?;
    let mut ids = lookup
        .query_map([r#"["019999","000000","absent","019999"]"#], |row| {
            row.get::<_, String>(4)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.sort_unstable();
    assert_eq!(ids, ["000000", "019999"]);
    assert_eq!(lookup.get_status(StatementStatus::Sort), 0);
    Ok(())
}

#[test]
fn late_container_pages_seek_to_the_cursor() -> Result<()> {
    let connection = listing_fixture()?;
    let mut listing = connection.prepare(LIST_CONTAINERS)?;
    for (folder, first, end, cursor_folder, cursor_name) in [
        ("/disk", "/disk", "/disk", "/disk", "009980"),
        ("/disk", "/disk/", "/disk0", "/disk/009", "019980"),
        ("/", "/", "0", "/disk/009", "019980"),
    ] {
        let names = listing
            .query_map(
                named_params![
                    ":cursor_folder": cursor_folder,
                    ":cursor_name": cursor_name,
                    ":cursor_id": cursor_name,
                    ":folder": folder,
                    ":tag": None::<String>,
                    ":keyword": None::<String>,
                    ":page_limit": 11,
                    ":desc_start": first,
                    ":desc_end": end,
                ],
                |row| row.get::<_, String>(1),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names.len(), 11);
        let steps = listing.reset_status(StatementStatus::VmStep);
        assert!(
            steps < 1_000,
            "listing {folder} after {cursor_name} took {steps} SQLite instructions"
        );
    }
    Ok(())
}

#[test]
fn recursive_pages_seek_past_siblings_between_parent_and_children() -> Result<()> {
    let connection = listing_fixture()?;
    connection.execute_batch(
        "UPDATE containers SET folder='/disk-old' WHERE folder='/disk';
         INSERT INTO containers(id,folder,name,latest_blake3,data) VALUES ('parent','/disk','z','','{}')",
    )?;
    let mut listing = connection.prepare(LIST_CONTAINERS)?;
    for (cursor, expected) in [("", ["z", "010000"]), ("z", ["010000", "010001"])] {
        let names = listing
            .query_map(
                named_params![
                    ":cursor_folder": "/disk",
                    ":cursor_name": cursor,
                    ":cursor_id": "parent",
                    ":folder": "/disk",
                    ":tag": None::<String>,
                    ":keyword": None::<String>,
                    ":page_limit": 2,
                    ":desc_start": "/disk/",
                    ":desc_end": "/disk0",
                ],
                |row| row.get::<_, String>(1),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names, expected);
        assert_eq!(listing.reset_status(StatementStatus::Sort), 0);
        assert!(listing.reset_status(StatementStatus::VmStep) < 1_000);
    }
    Ok(())
}

#[test]
fn tagged_pages_use_the_tag_index_for_sparse_filters() -> Result<()> {
    let connection = listing_fixture()?;
    connection.execute_batch(
        "INSERT INTO tags SELECT id,'rare' FROM containers WHERE name >= '019980';
         INSERT INTO tags SELECT id,'album' FROM containers WHERE name >= '019910';
         INSERT INTO tags SELECT id,'over-budget' FROM containers WHERE name >= '019899';
         INSERT INTO tags SELECT id,'common' FROM containers WHERE substr(name,6,1) < '5'",
    )?;
    for (tag, scope, cursor, expected) in [
        ("absent", None, "", 0),
        ("rare", None, "", 20),
        ("album", None, "", 90),
        ("common", None, "", 101),
        ("rare", Some("/disk"), "", 0),
        ("rare", Some("/disk/009"), "019997", 2),
    ] {
        let filter = Filter {
            tag: Some(TagName::parse(tag)?),
            folder: scope.map(FolderPath::parse).transpose()?,
            ..Filter::default()
        };
        let folder = scope.unwrap_or("/");
        let mut listing = connection.prepare(container_listing(&connection, &filter, 100)?)?;
        let names = listing
            .query_map(
                named_params![
                    ":cursor_folder": folder,
                    ":cursor_name": cursor,
                    ":cursor_id": cursor,
                    ":folder": folder,
                    ":tag": tag,
                    ":keyword": None::<String>,
                    ":page_limit": 101,
                    ":desc_start": folder,
                    ":desc_end": scope.unwrap_or("0"),
                ],
                |row| row.get::<_, String>(1),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names.len(), expected);
        if tag == "album" {
            let expected_names: Vec<_> = (19_910..20_000).map(|n| format!("{n:06}")).collect();
            assert_eq!(names, expected_names);
        }
        if !cursor.is_empty() {
            assert_eq!(names, ["019998", "019999"]);
        }
        let steps = listing.get_status(StatementStatus::VmStep);
        assert!(
            steps < 10_000,
            "listing tag {tag} took {steps} SQLite instructions"
        );
    }
    for (tag, folder, limit, expected) in [
        ("album", None, 10, LIST_CONTAINERS),
        ("album", None, 100, LIST_TAGGED_CONTAINERS),
        ("album", Some("/disk/009"), 100, LIST_CONTAINERS),
        ("over-budget", None, usize::MAX, LIST_CONTAINERS),
    ] {
        let filter = Filter {
            tag: Some(TagName::parse(tag)?),
            folder: folder.map(FolderPath::parse).transpose()?,
            ..Filter::default()
        };
        assert_eq!(container_listing(&connection, &filter, limit)?, expected);
    }
    Ok(())
}

#[test]
fn sqlite_waits_for_locks_and_readers_skip_a_busy_slot() -> Result<()> {
    let directory = TestDir::create()?;
    let (db, missing) = Db::open(&directory.0.join("index.sqlite"))?;
    assert!(missing);
    db.rebuild(None, |_| Ok(()))?;
    let held = db.readers[0].lock().map_err(|_| Error::Recovery)?;
    let timeout = thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let db = &db;
        scope.spawn(move || {
            let result: Result<u64> = db.read().and_then(|reader| {
                Ok(reader.pragma_query_value(None, "busy_timeout", |row| row.get(0))?)
            });
            let _ = sender.send(result);
        });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        drop(held);
        result
    });
    assert_eq!(timeout.map_err(|_| Error::Recovery)??, 5_000);
    Ok(())
}

#[test]
fn oversized_catalog_pages_return_a_cursor_for_the_remaining_items() -> Result<()> {
    let root = TestDir::create()?;
    let (db, _) = Db::open(&root.0.join("index.sqlite"))?;
    let folder = FolderPath::parse("/disk")?;
    let disk = DiskName::parse("recycle")?;
    let hash = Blake3Hash::parse("a".repeat(64))?;
    db.rebuild(None, |tx| {
        super::put_folder(tx, &folder)?;
        for index in 0..257 {
            let id = format!("{index:032x}");
            let container = Container {
                id: ContainerId::parse(&id)?,
                folder: folder.clone(),
                name: FileName::parse(format!("{index:03}"))?,
                tags: vec![],
                latest_version: VersionNum::FIRST,
                latest_blake3: Some(hash.clone()),
                created_at: 1,
                updated_at: 1,
            };
            add_container(tx, &container)?;
            let archived = Recycled {
                recycle: RecycleInfo {
                    recycle_id: RecycleId::parse(id)?,
                    recycled_at: 1,
                },
                container: (&container).into(),
                recycle_disk: disk.clone(),
            };
            super::put_recycle(tx, &archived)?;
        }
        Ok(())
    })?;
    let query = |cursor: Option<String>| serde_json::json!({"limit": u64::MAX, "cursor": cursor});
    let first = db.containers(&serde_json::from_value(query(None))?)?;
    assert_eq!(first.containers.len(), 256);
    assert!(first.next_cursor.is_some());
    let last = db.containers(&serde_json::from_value(query(first.next_cursor))?)?;
    assert_eq!(last.containers.len(), 1);
    assert_eq!(last.containers[0].name.as_str(), "256");
    assert!(last.next_cursor.is_none());

    let first = db.recycle(&serde_json::from_value(query(None))?)?;
    assert_eq!(first.entries.len(), 256);
    assert!(first.next_cursor.is_some());
    let last = db.recycle(&serde_json::from_value(query(first.next_cursor))?)?;
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.entries[0].container.name.as_str(), "000");
    db.require_recycle(&last.entries[0].recycle.recycle_id)?;
    assert!(matches!(
        db.require_recycle(&RecycleId::parse("f".repeat(32))?),
        Err(Error::Missing("recycle entry not found"))
    ));
    assert!(last.next_cursor.is_none());
    Ok(())
}

#[test]
fn folder_lists_exclude_the_parent_and_similarly_named_neighbors() -> Result<()> {
    let root = TestDir::create()?;
    let (db, _) = Db::open(&root.0.join("index.sqlite"))?;
    let paths = [
        "/",
        "/disk",
        "/disk/a",
        "/disk/a-",
        "/disk/a/中",
        "/disk/a/中/子",
        "/disk/a0",
    ];
    db.rebuild(None, |tx| {
        for path in paths {
            super::put_folder(tx, &FolderPath::parse(path)?)?;
        }
        Ok(())
    })?;
    let list = |path: &str, recursive| -> Result<Vec<String>> {
        Ok(db
            .folders(&FolderPath::parse(path)?, recursive)?
            .folders
            .into_iter()
            .map(|entry| entry.folder.to_string())
            .collect())
    };
    assert_eq!(list("/", false)?, ["/disk"]);
    assert_eq!(list("/", true)?, &paths[1..]);
    assert_eq!(list("/disk/a", false)?, ["/disk/a/中"]);
    assert_eq!(list("/disk/a", true)?, ["/disk/a/中", "/disk/a/中/子"]);
    assert!(matches!(
        list("/disk/missing", true),
        Err(Error::Missing(_))
    ));
    Ok(())
}
