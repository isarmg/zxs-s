use std::{sync::mpsc, thread, time::Duration};

use rusqlite::{Connection, StatementStatus, params};

use crate::{
    domain::{
        Blake3Hash, Change, Container, ContainerId, Error, FileName, Filter, FolderPath, Result,
        TagName, VersionNum,
    },
    test_support::TestDir,
};

use super::{
    Db, LIST_CONTAINERS, LIST_TAGGED_CONTAINERS, REBUILD_SCHEMA, SUBTREE_CONTAINERS, add_container,
    apply_change, container_listing,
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
         INSERT INTO containers SELECT name,folder,name,folder||'/'||name,'','{}' FROM keys",
    )?;
    Ok(connection)
}

#[test]
fn rename_does_not_rewrite_unchanged_tags() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    let tx = connection.unchecked_transaction()?;
    let previous = Container {
        id: ContainerId::parse("a".repeat(32))?,
        folder: FolderPath::parse("/disk/work")?,
        name: FileName::parse("old.txt")?,
        tags: vec![TagName::parse("first")?, TagName::parse("second")?],
        latest_version: VersionNum::FIRST,
        latest_blake3: Some(Blake3Hash::parse("a".repeat(64))?),
        created_at: 1,
        updated_at: 1,
    };
    add_container(&tx, &previous, true)?;
    let changes = tx.total_changes();
    let container = Container {
        name: FileName::parse("new.txt")?,
        updated_at: 2,
        ..previous.clone()
    };
    let change = Change::Patch {
        previous,
        container,
        staged: false,
    };
    apply_change(&tx, &change)?;
    assert_eq!(tx.total_changes() - changes, 1);
    assert_eq!(
        tx.query_row("SELECT count(*) FROM tags", [], |r| r.get::<_, u64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn path_checks_distinguish_folders_containers_and_the_rename_source() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    let tx = connection.unchecked_transaction()?;
    let folder = FolderPath::parse("/disk/Work")?;
    let id = ContainerId::parse("a".repeat(32))?;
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
        true,
    )?;
    let alias = FolderPath::parse("/disk/Work/Report.txt")?;
    let distinct = FolderPath::parse("/disk/Work/report.TXT")?;
    let expected = "the path is occupied by a container: /disk/Work/Report.txt";
    assert!(matches!(super::paths::container_slot(&tx, &alias, None),
        Err(Error::TargetOccupied(message)) if message == expected));
    assert!(matches!(super::paths::folder_target(&tx, &alias, None),
        Err(Error::TargetOccupied(message)) if message == expected));
    assert!(
        matches!(super::paths::folder_target(&tx, &alias.child("child")?, None),
        Err(Error::TargetOccupied(message)) if message == "a container occupies ancestor /disk/Work/Report.txt")
    );
    super::paths::container_slot(&tx, &alias, Some(&id))?;
    super::paths::container_slot(&tx, &distinct, None)?;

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
fn recycle_removes_the_exact_source_and_descendants_but_preserves_neighbors() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch(REBUILD_SCHEMA)?;
    let tx = connection.unchecked_transaction()?;
    for folder in ["/disk/Work/Empty", "/disk/Work-old", "/disk/work"] {
        super::paths::put_ancestors(&tx, &FolderPath::parse(folder)?)?;
    }
    tx.execute_batch(
        "WITH items(folder,name) AS (VALUES ('/disk/Work','file'),('/disk/Work','file-old'),
             ('/disk/Work-old','file'),('/disk/work','file'))
         INSERT INTO containers SELECT folder||'/'||name,folder,name,folder||'/'||name,'','{}' FROM items",
    )?;
    let paths = |sql| -> Result<Vec<String>> {
        Ok(tx
            .prepare(sql)?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let files = "SELECT path_key FROM containers ORDER BY path_key";
    super::remove_subtree(&tx, &FolderPath::parse("/disk/Work/file")?)?;
    assert_eq!(
        paths(files)?,
        [
            "/disk/Work-old/file",
            "/disk/Work/file-old",
            "/disk/work/file"
        ]
    );
    assert!(super::paths::folder_exists(
        &tx,
        &FolderPath::parse("/disk/Work")?
    )?);
    super::remove_subtree(&tx, &FolderPath::parse("/disk/Work")?)?;
    assert_eq!(paths(files)?, ["/disk/Work-old/file", "/disk/work/file"]);
    assert_eq!(
        paths("SELECT path FROM folders ORDER BY path")?,
        ["/", "/disk", "/disk/Work-old", "/disk/work"]
    );
    Ok(())
}

#[test]
fn pagination_peeks_at_the_next_row_without_decoding_it() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let sql = "SELECT '1' AS data UNION ALL SELECT 'not JSON'";
    let (page, more) = super::rows::many(&connection, sql, [], 1, super::rows::from_json::<u32>)?;
    assert_eq!(page, vec![1]);
    assert!(more);
    assert!(matches!(
        super::rows::all(&connection, sql, [], super::rows::from_json::<u32>),
        Err(Error::Json(_))
    ));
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
                params![
                    cursor_folder,
                    cursor_name,
                    cursor_name,
                    folder,
                    None::<String>,
                    None::<String>,
                    11,
                    first,
                    end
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
        "UPDATE containers SET folder='/disk-old',path_key='/disk-old/'||name WHERE folder='/disk';
         INSERT INTO containers VALUES ('parent','/disk','z','/disk/z','','{}')",
    )?;
    let mut listing = connection.prepare(LIST_CONTAINERS)?;
    for (cursor, expected) in [("", ["z", "010000"]), ("z", ["010000", "010001"])] {
        let names = listing
            .query_map(
                params![
                    "/disk",
                    cursor,
                    "parent",
                    "/disk",
                    None::<String>,
                    None::<String>,
                    2,
                    "/disk/",
                    "/disk0"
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
fn subtree_inventory_keeps_order_without_sorting_or_including_neighbors() -> Result<()> {
    let connection = listing_fixture()?;
    for sibling in ["/disk-old", "/disk0"] {
        connection.execute(
            "INSERT INTO containers VALUES (?1,?1,'other',?1||'/other','','{}')",
            [sibling],
        )?;
    }
    let mut listing = connection.prepare(SUBTREE_CONTAINERS)?;
    let names = listing
        .query_map(["/disk", "/disk/", "/disk0"], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let expected: Vec<_> = (0..20_000).map(|n| format!("{n:06}")).collect();
    assert_eq!(names, expected);
    assert_eq!(listing.get_status(StatementStatus::Sort), 0);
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
    for (tag, expected) in [("absent", 0), ("rare", 20), ("album", 90), ("common", 101)] {
        let filter = Filter {
            tag: Some(TagName::parse(tag)?),
            ..Filter::default()
        };
        let mut listing = connection.prepare(container_listing(&connection, &filter, 100)?)?;
        let names = listing
            .query_map(
                params!["/", "", "", "/", tag, None::<String>, 101, "/", "0"],
                |row| row.get::<_, String>(1),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(names.len(), expected);
        if tag == "album" {
            let expected_names: Vec<_> = (19_910..20_000).map(|n| format!("{n:06}")).collect();
            assert_eq!(names, expected_names);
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
