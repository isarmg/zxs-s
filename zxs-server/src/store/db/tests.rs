use rusqlite::{Connection, StatementStatus, params};

use crate::domain::{
    Blake3Hash, Change, Container, ContainerCursor, ContainerId, DiskName, Error, FileName, Filter,
    FolderPath, RecycleId, RecycleInfo, Recycled, Result, TagName, VersionNum,
};

use super::{
    Db, LIST_CONTAINERS, LIST_TAGGED_CONTAINERS, SCHEMA, add_container, apply_change,
    container_listing,
};

fn listing_fixture() -> Result<Connection> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(SCHEMA)?;
    connection.execute_batch(
        "WITH RECURSIVE entries(i) AS (
            VALUES(0) UNION ALL SELECT i+1 FROM entries WHERE i<19999
         ), keys(folder,name) AS (
            SELECT CASE WHEN i<10000 THEN '/disk' ELSE printf('/disk/%03d',(i-10000)/1000) END,
                   printf('%06d',i) FROM entries
         )
         INSERT INTO containers(id,folder,name,data) SELECT name,folder,name,'{}' FROM keys",
    )?;
    Ok(connection)
}

fn patch_fixture() -> Result<(Connection, Container)> {
    let mut connection = Connection::open_in_memory()?;
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    connection.execute_batch(SCHEMA)?;
    let container = Container {
        id: ContainerId::parse("a".repeat(32))?,
        folder: FolderPath::parse("/disk/work")?,
        name: FileName::parse("old.txt")?,
        tags: vec![TagName::parse("first")?, TagName::parse("second")?],
        latest_version: VersionNum::FIRST,
        latest_blake3: Blake3Hash::parse("a".repeat(64))?,
        created_at: 1,
        updated_at: 1,
    };
    super::write_index(&mut connection, |tx| {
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
        "CREATE TEMP TRIGGER keep_summary BEFORE UPDATE OF data
        ON containers BEGIN SELECT RAISE(ABORT,'path patch rewrote metadata'); END",
    )?;
    let renamed = Container {
        name: FileName::parse("new.txt")?,
        ..previous.clone()
    };
    let changes = tx.total_changes();
    super::move_container(&tx, &previous, &renamed)?;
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
    super::move_container(&tx, &renamed, &moved)?;
    // One container, one version and two tags changed IDs.
    assert_eq!(tx.total_changes() - changes, 4);
    assert!(super::rows::container(&tx, &previous.id)?.is_none());
    assert_eq!(super::rows::container(&tx, &moved.id)?, Some(moved));
    assert!(matches!(
        super::move_container(&tx, &previous, &renamed),
        Err(Error::Recovery)
    ));
    Ok(())
}

#[test]
fn tag_patch_only_updates_summary_and_tag_rows() -> Result<()> {
    let (connection, previous) = patch_fixture()?;
    let tx = connection.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TRIGGER keep_location BEFORE UPDATE OF id,folder,name
        ON containers BEGIN SELECT RAISE(ABORT,'tag patch rewrote location'); END",
    )?;
    let tagged = Container {
        tags: vec![TagName::parse("new")?],
        updated_at: 2,
        ..previous.clone()
    };
    let changes = tx.total_changes();
    super::update_tags(&tx, &tagged)?;
    // One summary update, two removed tags and one inserted tag.
    assert_eq!(tx.total_changes() - changes, 4);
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
        super::update_tags(&tx, &tagged),
        Err(Error::Recovery)
    ));
    Ok(())
}

#[test]
fn reidentification_collision_preserves_the_original_container_and_history() -> Result<()> {
    let (mut connection, previous) = patch_fixture()?;
    let occupied = ContainerId::parse("b".repeat(32))?;
    connection.execute(
        "INSERT INTO containers(id,folder,name,data) VALUES (?1,'/other','neighbor','{}')",
        [occupied.as_str()],
    )?;
    let target = Container {
        id: occupied,
        folder: FolderPath::parse("/other")?,
        ..previous.clone()
    };
    let failed = super::write_index(&mut connection, |tx| {
        super::put_folder(tx, &target.folder)?;
        super::move_container(tx, &previous, &target)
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
    connection.execute_batch(SCHEMA)?;
    let tx = connection.unchecked_transaction()?;
    let folder = FolderPath::parse("/disk/Work")?;
    let id = ContainerId::parse("a".repeat(32))?;
    super::put_folder(&tx, &FolderPath::parse("/disk")?)?;
    super::put_folder(&tx, &folder)?;
    add_container(
        &tx,
        &Container {
            id,
            folder: folder.clone(),
            name: FileName::parse("Report.txt")?,
            tags: Vec::new(),
            latest_version: VersionNum::FIRST,
            latest_blake3: Blake3Hash::parse("b".repeat(64))?,
            created_at: 1,
            updated_at: 1,
        },
    )?;
    let alias = FolderPath::parse("/disk/Work/Report.txt")?;
    let distinct = FolderPath::parse("/disk/Work/report.TXT")?;
    let expected = "the path is occupied by a container: /disk/Work/Report.txt";
    assert!(matches!(super::paths::container_slot(&tx, &alias),
        Err(Error::TargetOccupied(message)) if message == expected));
    assert!(matches!(super::paths::folder_slot(&tx, &alias),
        Err(Error::TargetOccupied(message)) if message == expected));
    assert!(matches!(super::paths::require_parent(&tx, &alias),
        Err(Error::TargetOccupied(message)) if message == expected));
    let deep_alias = alias
        .child(&FileName::parse("missing")?)?
        .child(&FileName::parse("deeper")?)?;
    assert!(matches!(
        super::paths::require_parent(&tx, &deep_alias),
        Err(Error::Missing(_))
    ));
    super::paths::container_slot(&tx, &distinct)?;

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
    assert!(!super::paths::folder_slot(&tx, &renamed)?);
    super::paths::container_slot(&tx, &renamed)?;
    assert!(super::paths::folder_slot(&tx, &folder)?);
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
        source: &container.folder.child(&neighbor.name)?,
        entry: &entry,
    };
    assert!(matches!(apply_change(&tx, &wrong), Err(Error::Recovery)));
    apply_change(
        &tx,
        &Change::Recycle {
            source: &container.folder.child(&container.name)?,
            entry: &entry,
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
    assert!(tx.query_row(
        "SELECT wr AND strict FROM pragma_table_list WHERE name='versions'",
        [],
        |row| row.get::<_, bool>(0)
    )?);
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
            row.get::<_, String>("id")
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
    for (sql, first, second, expected) in [
        (LIST_CONTAINERS.0, "/disk", "009980", "009981"),
        (LIST_CONTAINERS.1, "/disk/009/019980", "/disk0", "019981"),
        (LIST_CONTAINERS.1, "/disk/009/019980", "0", "019981"),
    ] {
        let mut listing = connection.prepare(sql)?;
        let names = listing
            .query_map(
                params![first, second, None::<String>, None::<String>, 11],
                |row| row.get::<_, String>(1),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names.len(), 11);
        assert_eq!(names[0], expected);
        let steps = listing.reset_status(StatementStatus::VmStep);
        assert!(
            steps < 1_000,
            "listing range ({first}, {second}) took {steps} SQLite instructions"
        );
    }
    Ok(())
}

#[test]
fn recursive_pages_use_complete_path_order_and_skip_sibling_prefixes() -> Result<()> {
    let connection = listing_fixture()?;
    connection.execute_batch(
        "UPDATE containers SET folder='/disk-old' WHERE folder='/disk';
         INSERT INTO containers(id,folder,name,data) VALUES
             ('before','/disk','!','{}'), ('after','/disk','z','{}'),
             ('sibling','/disk0','next','{}')",
    )?;
    let mut listing = connection.prepare(LIST_CONTAINERS.1)?;
    for (cursor, expected) in [
        ("/disk/", ["!", "010000"]),
        ("/disk/!", ["010000", "010001"]),
        ("/disk/009/019998", ["019999", "z"]),
    ] {
        let names = listing
            .query_map(
                params![cursor, "/disk0", None::<String>, None::<String>, 2],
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
fn cursor_must_match_the_listing_scope() -> Result<()> {
    let db = Db::new()?;
    for (folder, recursive, cursor, allowed) in [
        ("/disk", false, "/disk/file.txt", true),
        ("/disk", false, "/disk/child/file.txt", false),
        ("/disk", true, "/disk/child/file.txt", true),
        ("/disk", true, "/disk-old/file.txt", false),
        ("/disk", true, "/disk0/file.txt", false),
        ("/", true, "/disk/file.txt", true),
    ] {
        let filter = Filter {
            folder: Some(FolderPath::parse(folder)?),
            recursive,
            cursor: Some(ContainerCursor(FolderPath::parse(cursor)?)),
            ..Filter::default()
        };
        let page = db.containers(&filter);
        if allowed {
            assert_eq!(page?.containers, []);
        } else {
            assert!(matches!(page, Err(Error::Invalid(_))));
        }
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
    for (tag, scope, recursive, first, second, expected) in [
        ("absent", None, false, "/", "0", 0),
        ("rare", None, false, "/", "0", 20),
        ("album", None, false, "/", "0", 90),
        ("common", None, false, "/", "0", 101),
        ("rare", Some("/disk"), true, "/disk/", "/disk0", 20),
        ("rare", Some("/disk"), false, "/disk", "", 0),
        ("rare", Some("/disk/009"), false, "/disk/009", "019997", 2),
    ] {
        let filter = Filter {
            tag: Some(TagName::parse(tag)?),
            folder: scope.map(FolderPath::parse).transpose()?,
            recursive,
            ..Filter::default()
        };
        let direct = scope.is_some() && !recursive;
        let mut listing =
            connection.prepare(container_listing(&connection, &filter, 100, direct)?)?;
        let names = listing
            .query_map(params![first, second, tag, None::<String>, 101], |row| {
                row.get::<_, String>(1)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names.len(), expected);
        if tag == "album" {
            let expected_names: Vec<_> = (19_910..20_000).map(|n| format!("{n:06}")).collect();
            assert_eq!(names, expected_names);
        }
        if second == "019997" {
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
        let direct = folder.is_some();
        assert_eq!(
            container_listing(&connection, &filter, limit, direct)?,
            if direct { expected.0 } else { expected.1 }
        );
    }
    Ok(())
}

#[test]
fn each_index_has_an_independent_memory_database() -> Result<()> {
    let indexed = Db::new()?;
    let fresh = Db::new()?;
    let folder = FolderPath::parse("/disk")?;
    indexed.write(|tx| super::put_folder(tx, &folder))?;
    assert!(indexed.folder_slot(&folder)?);
    assert!(!fresh.folder_slot(&folder)?);
    Ok(())
}

#[test]
fn oversized_catalog_pages_return_a_cursor_for_the_remaining_items() -> Result<()> {
    let db = Db::new()?;
    let folder = FolderPath::parse("/disk")?;
    let disk = DiskName::parse("recycle")?;
    let hash = Blake3Hash::parse("a".repeat(64))?;
    db.write(|tx| {
        super::put_folder(tx, &folder)?;
        for index in 0..257 {
            let id = format!("{index:032x}");
            let container = Container {
                id: ContainerId::parse(&id)?,
                folder: folder.clone(),
                name: FileName::parse(format!("{index:03}"))?,
                tags: vec![],
                latest_version: VersionNum::FIRST,
                latest_blake3: hash.clone(),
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
    let db = Db::new()?;
    let paths = [
        "/",
        "/disk",
        "/disk/a",
        "/disk/a-",
        "/disk/a/中",
        "/disk/a/中/子",
        "/disk/a0",
    ];
    db.write(|tx| {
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
