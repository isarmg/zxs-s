use std::{fs, path::Path};

use crate::{
    domain::{Blake3Hash, FileSnapshot, InterruptedCheckout, Stamp},
    store::layout::{TempDir, stamp},
    zip_bundle::tests::required_snapshot,
};

use super::{
    ContainerId, EntryKind, FileState, LocalPath, Result, Snapshot, Track, VersionNum, Workspace,
    browse::{ScanPurpose, WorkspaceEntry, WorkspacePage},
    invalid,
};

#[test]
fn workspace_listing_follows_the_current_directory() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir_all(root.join("notes/nested"))?;
    fs::create_dir(root.join("empty"))?;
    fs::write(root.join("draft.txt"), b"draft")?;
    fs::write(root.join("notes/report.txt"), b"report")?;
    fs::write(root.join("notes/nested/todo.txt"), b"todo")?;
    fs::write(root.join(".zxsignore"), b"")?;

    let bundle = root.join("tracked");
    fs::create_dir(&bundle)?;
    fs::write(bundle.join(".zxsignore"), b"")?;
    fs::write(bundle.join("member.txt"), b"bundle member")?;

    let workspace = Workspace::open(&root)?;
    workspace.db.save_track(
        &fixture_track("tracked", required_snapshot(&bundle)?)?,
        None,
    )?;

    assert_eq!(workspace.status()?.entries.len(), 4);
    let entries = change_rows(&workspace, ".")?;
    let paths: Vec<_> = entries
        .iter()
        .map(|entry| entry.status.path.as_str())
        .collect();
    assert_eq!(paths, ["empty", "notes", "tracked", "draft.txt"]);
    assert_eq!(entries[0].local_kind, Some(EntryKind::Directory));
    assert!(!entries[0].can_submit);
    assert_eq!(entries[2].local_kind, Some(EntryKind::Directory));
    assert!(entries[2].status.bundle && !entries[2].can_submit);
    assert_eq!(entries[3].local_kind, Some(EntryKind::File));
    assert!(entries[1].can_submit && entries[3].can_submit);
    assert!(change_rows(&workspace, "empty")?.is_empty());

    let notes = change_rows(&workspace, "notes")?;
    let paths: Vec<_> = notes
        .iter()
        .map(|entry| entry.status.path.as_str())
        .collect();
    assert_eq!(paths, ["notes/nested", "notes/report.txt"]);
    assert_eq!(
        change_rows(&workspace, "notes/nested")?[0]
            .status
            .path
            .as_str(),
        "notes/nested/todo.txt"
    );

    let WorkspacePage::Bundle(tracked) = workspace.browse(Path::new("tracked"))? else {
        return Err(invalid("expected contents of the clean tracked bundle"));
    };
    let paths: Vec<_> = tracked
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["tracked/.zxsignore", "tracked/member.txt"]);
    Ok(())
}

#[test]
fn workspace_listing_keeps_missing_tracked_paths_reachable() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir_all(root.join("removed"))?;
    let path = root.join("removed/draft.txt");
    fs::write(&path, b"draft")?;
    let workspace = Workspace::open(&root)?;
    workspace.db.save_track(
        &fixture_track("removed/draft.txt", fixture_file(stamp(&path)?)?)?,
        None,
    )?;
    fs::remove_dir_all(root.join("removed"))?;

    let root_entries = change_rows(&workspace, ".")?;
    assert_eq!(root_entries.len(), 1);
    assert_eq!(root_entries[0].status.path.as_str(), "removed");
    assert_eq!(root_entries[0].local_kind, Some(EntryKind::Directory));
    assert!(!root_entries[0].can_submit);
    let missing = change_rows(&workspace, "removed")?;
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].status.path.as_str(), "removed/draft.txt");
    assert!(matches!(missing[0].status.state, FileState::Missing));
    assert!(missing[0].can_submit);
    Ok(())
}

#[test]
fn workspace_listing_retains_the_directory_type_for_a_root_record() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let workspace = Workspace::open(&root)?;
    workspace
        .db
        .save_track(&fixture_track(".", fixture_file(stamp(&root)?)?)?, None)?;
    let rows = change_rows(&workspace, ".")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.path.as_str(), ".");
    assert_eq!(rows[0].local_kind, Some(EntryKind::Directory));
    Ok(())
}

#[test]
fn workspace_search_skips_paths_with_combining_marks() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir(&root)?;
    let duplicate = root.join("か\u{3099}.txt");
    fs::write(&duplicate, b"separate local file")?;
    let canonical = root.join("が.txt");
    if canonical.exists() {
        return Ok(()); // This filesystem cannot keep the two spellings as distinct names.
    }
    fs::write(&canonical, b"canonical file")?;
    fs::create_dir(root.join("が"))?;
    fs::create_dir(root.join("か\u{3099}"))?;
    fs::write(
        root.join("か\u{3099}/が-only-here.txt"),
        b"invalid parent spelling",
    )?;

    let page = Workspace::search_files(&root, "が")?;
    let paths: Vec<_> = page
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["が.txt"]);
    Ok(())
}

#[test]
fn workspace_search_matches_only_exact_substrings() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir_all(root.join("資料/.zxs"))?;
    fs::create_dir_all(root.join("docs/project.zip"))?;
    let clean = root.join("docs/Project.TXT");
    fs::write(&clean, b"first")?;
    fs::write(root.join("資料/no-match.txt"), b"")?;
    fs::write(root.join("資料/.zxs/Project-hidden.txt"), b"")?;
    fs::write(root.join("docs/project.zip/.zxsignore"), b"*.local\n")?;
    fs::write(
        root.join("docs/project.zip/PROJECT.local"),
        b"private local contents",
    )?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&clean, root.join("Project-link.txt"))?;

    let workspace = Workspace::open(&root)?;
    workspace.db.save_track(
        &fixture_track("docs/Project.TXT", fixture_file(stamp(&clean)?)?)?,
        None,
    )?;
    let matches = Workspace::search_files(&root, "Project")?;
    let entries: Vec<_> = matches
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.kind))
        .collect();
    assert_eq!(entries, [("docs/Project.TXT", EntryKind::File)]);
    assert!(!matches.truncated);
    assert_eq!(
        fs::read(Workspace::local_path(&root, Path::new("docs/Project.TXT"))?)?,
        b"first"
    );
    assert!(
        Workspace::search_files(&root, "zxsignore")?
            .entries
            .is_empty()
    );
    assert!(Workspace::search_files(&root, " ")?.entries.is_empty());
    Ok(())
}

#[test]
fn directory_submission_scan_covers_the_selected_tree_beyond_the_status_limit() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let directory = root.join("disk0/selected");
    fs::create_dir_all(directory.join("nested/empty"))?;
    fs::create_dir(directory.join("bundle"))?;
    fs::write(directory.join("bundle/.zxsignore"), b"")?;
    fs::write(directory.join("bundle/member.txt"), b"bundle member")?;
    fs::write(root.join("disk0/outside.txt"), b"outside scope")?;
    for index in 0..1001 {
        fs::write(directory.join(format!("nested/{index:04}.txt")), [])?;
    }

    let workspace = Workspace::open(&root)?;
    assert!(workspace.status()?.truncated);
    let matches = Workspace::search_files(&root, ".txt")?;
    assert_eq!(matches.entries.len(), 1_000);
    assert!(matches.truncated);
    let scan =
        workspace.scan_directory(&LocalPath::parse("disk0/selected")?, ScanPurpose::Commit)?;
    let status = scan.status;
    assert!(!status.truncated);
    assert_eq!(status.entries.len(), 1002);
    assert!(status.entries.iter().all(|entry| {
        entry.path.as_str() == "disk0/selected/bundle"
            || entry.path.as_str().starts_with("disk0/selected/nested/")
    }));
    assert!(status.entries.iter().any(|entry| entry.bundle));
    assert_eq!(
        scan.empty_directories,
        [LocalPath::parse("disk0/selected/nested/empty")?]
    );
    Ok(())
}

#[test]
fn bundle_navigation_lists_local_members_without_creating_changes() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let bundle = root.join("disk0/project");
    fs::create_dir_all(bundle.join("nested/empty"))?;
    fs::write(bundle.join(".zxsignore"), b"*.local\n")?;
    fs::write(bundle.join("nested/report.txt"), b"report")?;
    fs::write(bundle.join("nested/private.local"), b"ignored local file")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("report.txt", bundle.join("nested/link.txt"))?;

    let workspace = Workspace::open(&root)?;
    let status = workspace.status()?;
    assert_eq!(status.entries.len(), 1);
    assert_eq!(status.entries[0].path.as_str(), "disk0/project");
    assert!(status.entries[0].bundle);

    let WorkspacePage::Bundle(contents) = workspace.browse(&bundle.join("nested"))? else {
        return Err(invalid("expected contents of the nested bundle directory"));
    };
    assert_eq!(contents.root.as_str(), "disk0/project");
    let names: Vec<_> = contents
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.kind))
        .collect();
    assert_eq!(
        names,
        [
            ("disk0/project/nested/empty", EntryKind::Directory),
            ("disk0/project/nested/private.local", EntryKind::File),
            ("disk0/project/nested/report.txt", EntryKind::File),
        ]
    );
    let WorkspacePage::Bundle(empty) = workspace.browse(&bundle.join("nested/empty"))? else {
        return Err(invalid("expected contents of the empty bundle directory"));
    };
    assert!(empty.entries.is_empty());

    let report = bundle.join("nested/report.txt");
    workspace.db.save_track(
        &fixture_track(
            "disk0/project/nested/report.txt",
            fixture_file(stamp(&report)?)?,
        )?,
        None,
    )?;
    assert!(
        workspace
            .status()?
            .bundle_warnings
            .contains(&LocalPath::parse("disk0/project")?)
    );
    assert!(matches!(
        workspace.browse(&bundle)?,
        WorkspacePage::Changes(_)
    ));
    Ok(())
}

#[test]
fn nested_manifests_keep_the_outer_bundle_as_the_submission_root() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let project = root.join("disk0/project");
    let nested = project.join("nested");
    fs::create_dir_all(&nested)?;
    fs::write(project.join(".zxsignore"), b"")?;
    fs::write(nested.join(".zxsignore"), b"")?;
    fs::write(nested.join("report.txt"), b"report")?;

    let workspace = Workspace::open(&root)?;
    let status = workspace.status()?;
    assert_eq!(status.entries.len(), 1);
    assert_eq!(status.entries[0].path.as_str(), "disk0/project");
    let WorkspacePage::Bundle(page) = workspace.browse(&nested)? else {
        return Err(invalid("expected contents of the outer bundle"));
    };
    assert_eq!(page.root.as_str(), "disk0/project");
    assert_eq!(page.entries.len(), 2);
    Ok(())
}

#[test]
fn checkout_targets_cannot_enter_root_or_nested_untracked_bundles() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir_all(root.join("ordinary.ZIP"))?;
    let workspace = Workspace::open(&root)?;
    for directory in ["project.ZIP", "notes/project.zip"] {
        fs::create_dir_all(root.join(directory))?;
        fs::write(root.join(directory).join(".zxsignore"), b"")?;
        for parent in [directory.to_owned(), format!("{directory}/nested")] {
            let parent = LocalPath::parse(parent)?;
            assert!(matches!(
                workspace.require_outside_bundle(Some(&parent)),
                Err(crate::domain::Error::LocalConflict(_))
            ));
        }
    }
    workspace.require_outside_bundle(Some(&LocalPath::parse("ordinary.ZIP/nested")?))
}

#[test]
fn interrupted_bundle_checkout_can_list_partial_local_contents() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let target = root.join("disk0/recover");
    fs::create_dir_all(&target)?;
    fs::write(target.join("partial.txt"), b"published before interruption")?;

    let workspace = Workspace::open(&root)?;
    let path = LocalPath::parse("disk0/recover")?;
    workspace.db.start_checkout(&InterruptedCheckout {
        placement: None,
        path: path.clone(),
        kind: EntryKind::Directory,
        remote_missing: false,
        container_id: ContainerId::parse("c".repeat(32))?,
        version: VersionNum::new(2)?,
        endpoint: "http://127.0.0.1".into(),
        mirrored: None,
        payload_hash: None,
        restored_against: None,
        backup: None,
    })?;

    let statuses = change_rows(&workspace, "disk0")?;
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].status.bundle);
    assert!(matches!(statuses[0].status.state, FileState::Interrupted));
    let WorkspacePage::Bundle(page) = workspace.browse(&target)? else {
        return Err(invalid(
            "expected locally available contents of the interrupted checkout",
        ));
    };
    assert_eq!(page.root, path);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].path.as_str(), "disk0/recover/partial.txt");
    assert!(matches!(
        workspace.scan_directory(&path, ScanPurpose::Commit),
        Err(super::Error::Invalid(message)) if message == "请在工作区打开该目录包并提交"
    ));
    #[cfg(unix)]
    {
        let saved = temporary.child("saved");
        fs::rename(&target, &saved)?;
        std::os::unix::fs::symlink(&saved, &target)?;
        fs::write(root.join("disk0/sibling.txt"), b"sibling")?;
        let changes = serde_json::to_value(workspace.browse(Path::new("disk0"))?)?;
        assert_eq!(
            changes["symlink_warnings"],
            serde_json::json!(["disk0/recover"])
        );
        let rows = change_rows(&workspace, "disk0")?;
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0].status.state, FileState::Interrupted));
        assert_eq!(rows[0].local_kind, None);
        assert_eq!(rows[1].status.path.as_str(), "disk0/sibling.txt");
        fs::remove_file(&target)?;
        fs::rename(&saved, &target)?;
    }
    assert!(workspace.untrack(Path::new("disk0/RECOVER"), None).is_err());
    assert_eq!(workspace.db.all_checkouts()?.len(), 1);
    workspace.untrack(Path::new("disk0/recover"), None)?;
    assert!(workspace.db.all_checkouts()?.is_empty());
    assert_eq!(
        fs::read(target.join("partial.txt"))?,
        b"published before interruption"
    );
    assert!(workspace.untrack(Path::new("disk0/RECOVER"), None).is_err());
    Ok(())
}

#[test]
fn untracking_either_path_of_an_interrupted_move_releases_both_records() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    fs::create_dir_all(root.join("disk0"))?;
    let old = "disk0/old.txt";
    let new = "disk0/new.txt";
    fs::write(root.join(old), b"original")?;
    fs::write(root.join(new), b"partial")?;
    let workspace = Workspace::open(&root)?;
    let track = fixture_track(old, fixture_file(stamp(&root.join(old))?)?)?;
    for selected in [new, old] {
        workspace.db.save_track(&track, None)?;
        workspace.db.start_checkout(&InterruptedCheckout {
            placement: None,
            path: LocalPath::parse(new)?,
            container_id: track.container_id.clone(),
            version: track.version,
            endpoint: track.endpoint.clone(),
            kind: EntryKind::File,
            remote_missing: false,
            mirrored: Some(true),
            payload_hash: track.baseline_hash().cloned(),
            restored_against: None,
            backup: None,
        })?;
        workspace.untrack(Path::new(selected), Some(&track.container_id))?;
        assert!(workspace.db.all_tracks()?.is_empty());
        assert!(workspace.db.all_checkouts()?.is_empty());
        assert_eq!(fs::read(root.join(old))?, b"original");
        assert_eq!(fs::read(root.join(new))?, b"partial");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn absolute_workspace_aliases_keep_child_symlink_checks() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let alias = temporary.child("alias");
    fs::create_dir_all(root.join("disk0"))?;
    symlink(&root, &alias)?;
    symlink(&root, root.join("loop"))?;

    let relative = Path::new("disk0/new.txt");
    assert_eq!(
        Workspace::local_path(&root, &alias.join(relative))?,
        Workspace::local_path(&root, relative)?
    );
    assert!(matches!(
        Workspace::local_path(&root, &alias.join("loop/disk0/new.txt")),
        Err(super::Error::SymbolicLink(_))
    ));
    assert!(Workspace::local_path(&root, &alias.join("disk0/../new.txt")).is_err());
    assert!(!root.join(".zxs").exists());
    Ok(())
}

fn change_rows(workspace: &Workspace, folder: &str) -> Result<Vec<WorkspaceEntry>> {
    let WorkspacePage::Changes(changes) = workspace.browse(Path::new(folder))? else {
        return Err(invalid(format!("expected workspace changes for {folder}")));
    };
    Ok(changes.entries)
}

#[test]
fn recorded_snapshot_keeps_new_local_edits_dirty() -> Result<()> {
    for edit_after_send in [false, true] {
        let temporary = TempDir::create(&std::env::temp_dir())?;
        let root = temporary.child("workspace");
        fs::create_dir(&root)?;
        let workspace = Workspace::open(&root)?;
        let path = root.join("draft.txt");
        fs::write(&path, b"first")?;
        let tracked = fixture_track("draft.txt", fixture_file(stamp(&path)?)?)?;
        if edit_after_send {
            fs::write(&path, b"new changes after request")?;
        }
        workspace.db.save_track(&tracked, None)?;
        let statuses = workspace.status()?.entries;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].version, Some(VersionNum::new(1)?));
        assert_eq!(
            matches!(statuses[0].state, FileState::Modified),
            edit_after_send
        );
    }
    Ok(())
}

#[test]
fn lookup_rejects_aliases_that_the_filesystem_resolves() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let old_folder = root.join("disk1/docs");
    let new_folder = root.join("disk1/Docs");
    fs::create_dir_all(&old_folder)?;
    fs::write(old_folder.join("note"), b"tracked")?;
    fs::write(old_folder.join("local"), b"private")?;
    let workspace = Workspace::open(&root)?;
    let revised = LocalPath::parse("disk1/Docs/note")?;
    if new_folder.exists() {
        assert!(workspace.layout.path(&revised).is_err());
    } else {
        assert!(!workspace.layout.path(&revised)?.exists());
    }
    assert_eq!(fs::read(old_folder.join("local"))?, b"private");
    assert_eq!(fs::read(old_folder.join("note"))?, b"tracked");

    let transit = root.join("disk1/temporary");
    fs::rename(&old_folder, &transit)?;
    fs::rename(transit, &new_folder)?;
    let resolved = workspace.layout.path(&revised)?;
    assert_eq!(fs::read(&resolved)?, b"tracked");
    assert_eq!(
        resolved.parent(),
        Some(workspace.layout.root.join("disk1/Docs").as_path())
    );
    Ok(())
}

#[test]
fn tracked_paths_reserve_only_exact_spellings() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let folder = root.join("disk1/Docs");
    fs::create_dir_all(&folder)?;
    let file = folder.join("tracked.txt");
    fs::write(&file, b"first")?;
    let workspace = Workspace::open(&root)?;
    let track = fixture_track("disk1/Docs/tracked.txt", fixture_file(stamp(&file)?)?)?;
    workspace.db.save_track(&track, None)?;
    assert!(
        workspace
            .check_local_target(&LocalPath::parse("disk1/docs")?, None)
            .is_ok()
    );
    assert!(
        workspace
            .check_local_target(&LocalPath::parse("disk1/Docs-neighbor")?, None)
            .is_ok()
    );
    assert!(workspace.check_local_target(&track.path, None).is_err());
    assert!(
        workspace
            .check_local_target(&track.path, Some(&track.container_id))
            .is_ok()
    );

    Ok(())
}

#[test]
fn ignored_bundle_files_do_not_prevent_moving_the_directory() -> Result<()> {
    let temporary = TempDir::create(&std::env::temp_dir())?;
    let root = temporary.child("workspace");
    let bundle = root.join("disk1/project.zip");
    fs::create_dir_all(&bundle)?;
    fs::write(bundle.join(".zxsignore"), b"*.local\n")?;
    let filename = "が.txt";
    let member = bundle.join(filename);
    fs::write(&member, b"tracked")?;
    let modified = fs::metadata(&member)?.modified()?;
    let workspace = Workspace::open(&root)?;
    let mut track = fixture_track("disk1/project.zip", required_snapshot(&bundle)?)?;
    workspace.db.save_track(&track, None)?;
    fs::write(bundle.join("draft.local"), b"local data")?;
    let target = LocalPath::parse("disk1/renamed.zip")?;
    let file = fs::OpenOptions::new().write(true).open(&member)?;
    fs::write(&member, b"changed")?;
    file.set_modified(modified)?;
    assert!(matches!(
        super::inspect::local_state(&workspace.layout, &track, false)?,
        FileState::Clean
    ));
    assert!(workspace.relocate(&mut track, &target).is_err());
    assert_eq!(fs::read(&member)?, b"changed");
    fs::write(&member, b"tracked")?;
    file.set_modified(modified)?;
    drop(file);
    workspace.relocate(&mut track, &target)?;
    assert_eq!(
        fs::read(root.join("disk1/renamed.zip").join(filename))?,
        b"tracked"
    );
    assert_eq!(
        fs::read(root.join("disk1/renamed.zip/draft.local"))?,
        b"local data"
    );
    Ok(())
}

fn fixture_track(path: &str, snapshot: Snapshot) -> Result<Track> {
    Ok(Track {
        path: LocalPath::parse(path)?,
        container_id: ContainerId::parse("b".repeat(32))?,
        version: VersionNum::new(1)?,
        endpoint: "http://127.0.0.1".into(),
        snapshot,
        mirrored: true,
        remote_missing: false,
        remote_blake3: None,
        restored_from: None,
    })
}

fn fixture_file(stamp: Stamp) -> Result<Snapshot> {
    Ok(Snapshot::File(FileSnapshot {
        stamp,
        blake3: Blake3Hash::parse(blake3::hash(b"first").to_hex().to_string())?,
    }))
}
