use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

use zip::{ZipArchive, ZipWriter, read::HasZipMetadata as _, write::SimpleFileOptions};

use crate::{
    domain::{Error, FileSnapshot, LocalPath, Result, Snapshot, invalid},
    store::{
        digest,
        layout::{Layout, TempDir, publish_staged_file},
    },
};

use super::{
    Bundle, collect, finish_bundle, manifest_path, pack, plan_bundle, plan_retirement,
    retain_members,
    rules::{Rules, ScannedMember, inventory},
};

#[test]
fn an_unreadable_bundle_directory_entry_cannot_count_as_a_planned_member() {
    let error = std::io::Error::other("volume could not list the directory");
    assert!(matches!(
        super::apply::count_entries(std::iter::once(Err(error))),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::Other
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn bundle_skips_explicitly_ignored_non_utf8_names() -> Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    let manifest = root.join(".zxsignore");
    let temporary = root.join(OsStr::from_bytes(b"\xc4\xd0.tmp"));
    fs::write(&manifest, b"*.tmp\n")?;
    fs::write(&temporary, b"local only")?;
    fs::write(root.join("photo.txt"), b"include")?;
    let members = required_members(&root)?;
    let names: Vec<_> = members.iter().map(|member| member.path.as_str()).collect();
    assert_eq!(names, [".zxsignore", "photo.txt"]);
    assert_eq!(fs::read(&temporary)?, b"local only");
    fs::write(manifest, b"")?;
    assert!(
        matches!(required_members(&root), Err(Error::Invalid(message))
        if message.contains("not UTF-8"))
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn bundle_skips_and_reports_unrepresentable_symlink_names() -> Result<()> {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    let manifest = root.join(".zxsignore");
    fs::write(&manifest, b"*.tmp\n")?;
    let warning = root.join(OsStr::from_bytes(b"note\xff"));
    symlink("missing", &warning)?;
    symlink("missing", root.join(OsStr::from_bytes(b"note\xff.tmp")))?;
    let mut links = Vec::new();
    let (members, hash) = collect(&root, &manifest, Some(&mut links))?;
    assert_eq!(members.len(), 1);
    assert_eq!(links, [warning]);
    let (quiet, quiet_hash) = collect(&root, &manifest, None)?;
    assert_eq!(quiet.len(), members.len());
    assert_eq!(quiet[0].path, members[0].path);
    assert_eq!(quiet_hash, hash);
    Ok(())
}

#[test]
fn bundle_is_deterministic_and_honors_only_the_manifest() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    fs::create_dir(root.join("ignored"))?;
    fs::create_dir(root.join("empty"))?;
    let rules = b".zxsignore\nignored/\n!ignored/one.txt\n*.tmp\n!keep.tmp\n";
    fs::write(root.join(".zxsignore"), rules)?;
    fs::write(root.join(".gitignore"), "visible.txt\n")?;
    fs::write(root.join("ignored/one.txt"), "ignore this")?;
    fs::write(root.join("skip.tmp"), "ignore this too")?;
    fs::write(root.join("keep.tmp"), "include")?;
    fs::write(root.join("visible.txt"), "include")?;
    let members = required_members(&root)?;
    let names: Vec<_> = members.iter().map(|member| member.path.as_str()).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            ".zxsignore",
            "empty",
            "keep.tmp",
            "visible.txt"
        ]
    );
    let first = stage.child("first.zip");
    let second = stage.child("second.zip");
    let packed = pack(&members, &first, blake3::hash(rules))?;
    assert_eq!(Snapshot::Bundle(packed), required_snapshot(&root)?);
    pack(&members, &second, blake3::hash(rules))?;
    assert_eq!(fs::read(&first)?, fs::read(second)?);
    let mut archive = ZipArchive::new(File::open(first)?)?;
    for index in 0..archive.len() {
        assert_eq!(
            archive.by_index(index)?.get_metadata().system,
            zip::System::Unix
        );
    }
    let mut manifest = archive.by_index(0)?;
    assert_eq!(manifest.name(), ".zxsignore");
    assert_eq!(manifest.header_start(), 0);
    let mut bytes = Vec::new();
    manifest.read_to_end(&mut bytes)?;
    assert_eq!(bytes, rules);
    Ok(())
}

#[test]
fn pack_requires_a_regular_manifest_with_the_canonical_name() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"private.local\n")?;
    fs::write(root.join("public.txt"), b"article")?;
    let mut members = required_members(&root)?;
    let mut manifest = members.remove(0);
    let mut wrong_case = manifest.clone();
    wrong_case.path = LocalPath::parse(".ZXSIGNORE")?;
    manifest.stamp = None;

    for (archive, entry) in [
        ("missing.zip", None),
        ("wrong-case.zip", Some(wrong_case)),
        ("directory.zip", Some(manifest)),
    ] {
        let mut entries = members.clone();
        entries.extend(entry);
        assert!(matches!(
            pack(&entries, &stage.child(archive), blake3::hash(b"private.local\n")),
            Err(Error::Invalid(message)) if message.contains("regular root file named .zxsignore")
        ));
    }
    assert!(!stage.child("directory.zip").exists());
    assert_eq!(fs::read(root.join(".zxsignore"))?, b"private.local\n");
    assert_eq!(fs::read(root.join("public.txt"))?, b"article");
    Ok(())
}

#[test]
fn pack_rejects_over_budget_before_writing_an_archive() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    fs::write(stage.child(".zxsignore"), b"#")?;
    fs::write(stage.child("payload"), [])?;
    let mut members = required_members(&stage.child("."))?;
    members[1]
        .stamp
        .as_mut()
        .ok_or_else(|| invalid("expected regular test file"))?
        .size = u64::MAX;
    let destination = stage.child("rejected.zip");
    assert!(
        matches!(pack(&members, &destination, blake3::hash(b"#")), Err(Error::Invalid(message)) if message.contains("解压体积"))
    );
    assert!(!destination.exists());
    assert!(super::SizeBudget::new(200_000).is_ok());
    assert!(super::SizeBudget::new(200_001).is_err());
    let mut exact = super::SizeBudget { limit: 2, used: 0 };
    exact.include(2)?;
    assert!(exact.include(1).is_err());
    Ok(())
}

#[test]
fn pack_rejects_a_scanned_directory_replaced_by_a_file() -> Result<()> {
    let scratch = TempDir::create(&std::env::temp_dir())?;
    let root = scratch.child("source");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let changed = root.join("notes");
    fs::create_dir(&changed)?;
    let members = required_members(&root)?;
    fs::remove_dir(&changed)?;
    fs::write(&changed, b"new local notes")?;
    assert!(matches!(
        pack(&members, &scratch.child("archive.zip"), blake3::hash(b"")),
        Err(Error::LocalConflict(_))
    ));
    assert_eq!(fs::read(changed)?, b"new local notes");
    Ok(())
}

#[test]
fn a_directory_entry_with_file_contents_is_not_silently_extracted_as_empty() -> Result<()> {
    let scratch = TempDir::create(&std::env::temp_dir())?;
    let archive = scratch.child("notes.zip");
    let mut writer = ZipWriter::new(File::create(&archive)?);
    writer.start_file(".zxsignore", SimpleFileOptions::default())?;
    writer.start_file("drafts/", SimpleFileOptions::default())?;
    writer.write_all(b"written as a directory by mistake")?;
    writer.finish()?;
    assert!(matches!(Bundle::open(&archive), Err(Error::Invalid(_))));
    Ok(())
}

#[test]
fn pack_checks_that_the_manifest_matches_the_scan() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    let manifest = root.join(".zxsignore");
    fs::write(&manifest, b"# selected rules\n")?;
    let (members, hash) = collect(&root, &manifest, None)?;
    assert!(matches!(
        pack(&members, &stage.child("mismatch.zip"), blake3::hash(b"# other rules\n")),
        Err(Error::LocalConflict(message)) if message.contains(".zxsignore")
    ));
    pack(&members, &stage.child("matched.zip"), hash)?;
    Ok(())
}

#[test]
fn bundle_recognizes_only_the_exact_manifest_spelling() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("root");
    fs::create_dir(&root)?;
    fs::write(root.join(".ZXSIGNORE"), b"*.tmp\n")?;
    assert!(manifest_path(&root)?.is_none());
    if !root.join(".zxsignore").exists() {
        fs::write(root.join(".zxsignore"), b"")?;
        let destination = stage.child("bundle.zip");
        pack(&required_members(&root)?, &destination, blake3::hash(b""))?;
        let mut archive = ZipArchive::new(File::open(destination)?)?;
        assert_eq!(archive.by_index(0)?.name(), ".zxsignore");
        assert!(archive.by_name(".ZXSIGNORE").is_ok());
    }
    assert_eq!(fs::read(root.join(".ZXSIGNORE"))?, b"*.tmp\n");
    Ok(())
}

#[test]
fn pack_uses_observed_spelling_and_still_checks_source_ancestors() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    let folder = root.join("資料");
    fs::create_dir_all(&folder)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let original = folder.join("履歴.txt");
    fs::write(&original, b"selected")?;
    let members = required_members(&root)?;

    let archive = stage.child("packed.zip");
    pack(&members, &archive, blake3::hash(b""))?;
    let mut archive = ZipArchive::new(File::open(archive)?)?;
    let mut contents = Vec::new();
    archive
        .by_name("資料/履歴.txt")?
        .read_to_end(&mut contents)?;
    assert_eq!(contents, b"selected");

    #[cfg(unix)]
    {
        let relocated = stage.child("outside");
        fs::rename(&folder, &relocated)?;
        std::os::unix::fs::symlink(relocated, &folder)?;
        assert!(
            matches!(pack(&members, &stage.child("rejected.zip"), blake3::hash(b"")),
            Err(Error::SymbolicLink(path)) if path == folder)
        );
    }
    Ok(())
}

#[test]
fn backup_without_manifest_skips_workspace_metadata() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    fs::create_dir(root.join(".zxs"))?;
    fs::write(root.join(".zxs/internal"), "metadata")?;
    fs::write(root.join("new.txt"), "edit to preserve")?;
    assert!(manifest_path(&root)?.is_none());
    let members = inventory(&root, &Rules::from_file(&root)?, None)?;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].path.as_str(), "new.txt");
    Ok(())
}

#[test]
fn bundle_rejects_parent_traversal() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let path = stage.child("bundle.zip");
    let mut archive = ZipWriter::new(File::create(&path)?);
    archive.start_file(".zxsignore", SimpleFileOptions::default())?;
    archive.start_file("../outside.txt", SimpleFileOptions::default())?;
    archive.write_all(b"fixture")?;
    archive.finish()?;
    assert!(Bundle::open(&path).is_err());
    Ok(())
}

#[test]
fn bundle_expands_exact_member_paths_to_a_new_directory() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let path = stage.child("bundle.zip");
    let mut archive = ZipWriter::new(File::create(&path)?);
    let options = SimpleFileOptions::default();
    archive.start_file(".zxsignore", options)?;
    archive.start_file("資料/note.txt", options)?;
    archive.write_all(b"exact member")?;
    archive.add_directory("empty/", options)?;
    archive.finish()?;
    let mut bundle = Bundle::open(&path)?.ok_or_else(|| invalid("expected a test bundle"))?;
    let destination = stage.child("expanded");
    let expansion = bundle.extract(&destination)?;
    let member = LocalPath::parse("資料/note.txt")?;
    assert_eq!(
        expansion[&member],
        Some(digest::file(&destination.join(member.as_str()))?)
    );
    assert_eq!(expansion[&LocalPath::parse("資料")?], None);
    assert_eq!(expansion[&LocalPath::parse("empty")?], None);
    assert!(destination.join("empty").is_dir());
    assert!(bundle.extract(&destination).is_err());
    assert_eq!(
        fs::read(destination.join(member.as_str()))?,
        b"exact member"
    );
    Ok(())
}

#[test]
fn file_publication_preserves_occupied_target_and_cleans_failed_staging() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let target = stage.child("current.txt");
    fs::write(&target, b"previous content")?;
    let payload = stage.child("incoming.txt");
    fs::write(&payload, b"incoming content")?;
    let hash = digest::file(&payload)?;
    let id = stage.id();
    let occupied = stage.child("directory");
    fs::create_dir(&occupied)?;
    assert!(publish_staged_file(&payload, &occupied, id, &hash).is_err());
    assert!(!Layout::checkout_scratch(&occupied, id).exists());
    fs::write(&payload, b"incoming content")?;
    assert!(publish_staged_file(&payload, &target, id, &hash).is_err());
    assert_eq!(fs::read(&target)?, b"previous content");
    fs::remove_file(&target)?;
    fs::write(&payload, b"incoming content")?;
    publish_staged_file(&payload, &target, id, &hash)?;
    assert_eq!(fs::read(&target)?, b"incoming content");
    Ok(())
}

#[test]
fn bundle_retirement_rejects_an_edit_after_the_hash_was_verified() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    let file = root.join("notes.txt");
    fs::write(&file, b"original")?;
    let verified = Snapshot::Bundle(
        [(
            LocalPath::parse("notes.txt")?,
            Some(FileSnapshot {
                stamp: crate::store::layout::stamp(&file)?,
                blake3: digest::file(&file)?,
            }),
        )]
        .into(),
    );
    let plan = plan_retirement(&root, Some(&verified), false, None)?;
    let edited = stage.child("editor-save.tmp");
    fs::write(&edited, b"new edit")?;
    fs::rename(edited, &file)?;

    let backup = stage.child("backup");
    assert!(matches!(
        retain_members(&root, &plan, Some(&backup)),
        Err(Error::LocalConflict(_))
    ));
    assert_eq!(fs::read(&file)?, b"new edit");
    assert!(!backup.join("notes.txt").exists());
    Ok(())
}

#[test]
fn incremental_checkout_keeps_locally_ignored_files() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let local = stage.child("local");
    let remote = stage.child("source");
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;

    fs::write(local.join(".zxsignore"), b"")?;
    fs::write(local.join("notes.local"), b"previous tracked content")?;
    fs::write(local.join("remove.txt"), b"removed upstream")?;
    fs::write(local.join("keep.txt"), b"old version")?;
    let previous = required_snapshot(&local)?;
    fs::write(local.join(".zxsignore"), b"*.local\n")?;
    fs::write(local.join("notes.local"), b"local edit to preserve")?;

    fs::write(remote.join(".zxsignore"), b"notes.local\n")?;
    fs::write(remote.join("new.local"), b"newly included member")?;
    fs::write(remote.join("keep.txt"), b"new version")?;
    let archive = stage.child("incoming.zip");
    let (members, hash) = collect(&remote, &remote.join(".zxsignore"), None)?;
    pack(&members, &archive, hash)?;
    let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a test bundle"))?;

    let expanded = stage.child("expanded");
    let plan = plan_bundle(&local, &expanded, &mut bundle, Some(&previous), false, None)?;
    finish_bundle(&local, &plan, Some((&stage, Some(&stage.child("backup")))))?;
    assert_eq!(
        fs::read(local.join("notes.local"))?,
        b"local edit to preserve"
    );
    assert_eq!(fs::read(local.join("keep.txt"))?, b"new version");
    assert_eq!(fs::read(local.join("new.local"))?, b"newly included member");
    assert!(!local.join("remove.txt").try_exists()?);
    Ok(())
}

#[test]
fn extraction_uses_the_target_filesystems_actual_name_rules() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    fs::create_dir(stage.child("Probe"))?;
    let mut bundle = replacement_bundle(
        &stage.child("incoming.zip"),
        &[
            ("Config/a.txt", b"upper directory"),
            ("config/a.txt", b"lower directory"),
            ("Note.txt", b"upper file"),
            ("note.txt", b"lower file"),
        ],
    )?;
    let target = stage.child("expanded");
    let result = bundle.extract(&target);
    if stage.child("probe").exists() {
        assert!(result.is_err());
    } else {
        result?;
        assert_eq!(fs::read(target.join("Config/a.txt"))?, b"upper directory");
        assert_eq!(fs::read(target.join("config/a.txt"))?, b"lower directory");
        assert_eq!(fs::read(target.join("Note.txt"))?, b"upper file");
        assert_eq!(fs::read(target.join("note.txt"))?, b"lower file");
    }
    Ok(())
}

#[test]
fn backup_refuses_a_real_alias_and_preserves_a_distinct_spelling() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let previous = required_snapshot(&root)?;
    fs::write(root.join("Report.txt"), b"local draft")?;

    let archive = stage.child("incoming.zip");
    let mut zip = ZipWriter::new(File::create(&archive)?);
    let options = SimpleFileOptions::default();
    zip.start_file(".zxsignore", options)?;
    zip.start_file("report.txt", options)?;
    zip.write_all(b"published contents")?;
    zip.finish()?;
    let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a test bundle"))?;

    let plan = plan_bundle(
        &root,
        &stage.child("expanded"),
        &mut bundle,
        Some(&previous),
        true,
        None,
    );
    if root.join("report.txt").exists() {
        assert!(matches!(plan, Err(Error::LocalConflict(_))));
        assert_eq!(fs::read(root.join("Report.txt"))?, b"local draft");
        return Ok(());
    }
    let plan = plan?;
    assert!(
        plan.old_files
            .contains_key(&LocalPath::parse("Report.txt")?)
    );
    assert!(
        !plan
            .old_files
            .contains_key(&LocalPath::parse("report.txt")?)
    );
    let backup = stage.child("backup");
    finish_bundle(&root, &plan, Some((&stage, Some(&backup))))?;
    assert_eq!(fs::read(backup.join("Report.txt"))?, b"local draft");
    assert_eq!(fs::read(root.join("report.txt"))?, b"published contents");
    let names = required_members(&root)?;
    assert!(
        names
            .iter()
            .any(|entry| entry.path.as_str() == "report.txt")
    );
    assert!(
        !names
            .iter()
            .any(|entry| entry.path.as_str() == "Report.txt")
    );
    Ok(())
}

#[test]
fn backup_keeps_a_distinct_local_rename_without_rebinding_it() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    fs::write(root.join("notes.txt"), b"previous local revision")?;
    let previous = required_snapshot(&root)?;
    // A temporary spelling makes the intermediate rename independent of host case rules.
    fs::rename(root.join("notes.txt"), root.join("temp.txt"))?;
    fs::rename(root.join("temp.txt"), root.join("Notes.txt"))?;
    fs::write(root.join("Notes.txt"), b"local draft")?;

    let mut bundle = replacement_bundle(
        &stage.child("incoming.zip"),
        &[("notes.txt", b"published revision")],
    )?;
    let plan = plan_bundle(
        &root,
        &stage.child("expanded"),
        &mut bundle,
        Some(&previous),
        true,
        None,
    );
    if root.join("notes.txt").exists() {
        assert!(matches!(plan, Err(Error::LocalConflict(_))));
        assert_eq!(fs::read(root.join("Notes.txt"))?, b"local draft");
        return Ok(());
    }
    let plan = plan?;
    assert!(plan.old_files.contains_key(&LocalPath::parse("Notes.txt")?));
    let backup = stage.child("backup");
    finish_bundle(&root, &plan, Some((&stage, Some(&backup))))?;
    let mut saved = fs::read_dir(&backup)?;
    let draft = saved
        .next()
        .transpose()?
        .ok_or_else(|| invalid("no local draft was backed up"))?;
    assert_eq!(fs::read(draft.path())?, b"local draft");
    assert!(saved.next().is_none());
    assert_eq!(fs::read(root.join("notes.txt"))?, b"published revision");
    Ok(())
}

#[test]
fn backup_keeps_exact_untracked_names_that_change_entry_type() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let previous = required_snapshot(&root)?;
    fs::write(root.join("readme"), b"local file")?;
    fs::create_dir(root.join("data"))?;
    fs::write(root.join("data/private.txt"), b"local directory member")?;

    let mut bundle = replacement_bundle(
        &stage.child("incoming.zip"),
        &[
            ("readme/note.txt", b"published directory member"),
            ("data", b"published file"),
        ],
    )?;
    let plan = plan_bundle(
        &root,
        &stage.child("expanded"),
        &mut bundle,
        Some(&previous),
        true,
        None,
    )?;
    let backup = stage.child("backup");
    finish_bundle(&root, &plan, Some((&stage, Some(&backup))))?;
    assert_eq!(fs::read(backup.join("readme"))?, b"local file");
    assert_eq!(
        fs::read(backup.join("data/private.txt"))?,
        b"local directory member"
    );
    assert_eq!(
        fs::read(root.join("readme/note.txt"))?,
        b"published directory member"
    );
    assert_eq!(fs::read(root.join("data"))?, b"published file");
    Ok(())
}

fn replacement_bundle(archive: &Path, members: &[(&str, &[u8])]) -> Result<Bundle> {
    let mut zip = ZipWriter::new(File::create(archive)?);
    let options = SimpleFileOptions::default();
    zip.start_file(".zxsignore", options)?;
    for &(name, content) in members {
        zip.start_file(name, options)?;
        zip.write_all(content)?;
    }
    zip.finish()?;
    Bundle::open(archive)?.ok_or_else(|| invalid("expected a test bundle"))
}

#[test]
fn backup_checks_a_directory_replacement_before_moving_local_members() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    let rules = b"*.local\n";
    fs::write(root.join(".zxsignore"), rules)?;
    fs::write(root.join("shared.txt"), b"first version")?;
    let previous = required_snapshot(&root)?;
    fs::create_dir_all(root.join("Draft/sub"))?;
    let private = root.join("Draft/sub/private.local");
    let draft = root.join("Draft/sub/notes.txt");
    fs::write(&private, b"ignored contents")?;
    fs::write(&draft, b"local draft")?;
    let with_draft = required_snapshot(&root)?;

    let archive = stage.child("incoming.zip");
    let mut zip = ZipWriter::new(File::create(&archive)?);
    let options = SimpleFileOptions::default();
    for (name, contents) in [
        (".zxsignore", rules.as_slice()),
        ("shared.txt", b"second version".as_slice()),
        ("Draft", b"replacement file".as_slice()),
    ] {
        zip.start_file(name, options)?;
        zip.write_all(contents)?;
    }
    zip.finish()?;
    let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a test bundle"))?;

    for (name, snapshot) in [("untracked", &previous), ("tracked", &with_draft)] {
        assert!(matches!(
            plan_bundle(
                &root,
                &stage.child(name),
                &mut bundle,
                Some(snapshot),
                true,
                None
            ),
            Err(Error::LocalConflict(_))
        ));
    }
    assert_eq!(fs::read(&private)?, b"ignored contents");
    assert_eq!(fs::read(&draft)?, b"local draft");
    assert_eq!(fs::read(root.join("shared.txt"))?, b"first version");

    fs::remove_file(private)?;
    let plan = plan_bundle(
        &root,
        &stage.child("expanded"),
        &mut bundle,
        Some(&previous),
        true,
        None,
    )?;
    let backup = stage.child("backup");
    finish_bundle(&root, &plan, Some((&stage, Some(&backup))))?;
    assert_eq!(
        fs::read(backup.join("Draft/sub/notes.txt"))?,
        b"local draft"
    );
    assert_eq!(fs::read(root.join("Draft"))?, b"replacement file");
    assert_eq!(fs::read(root.join("shared.txt"))?, b"second version");
    Ok(())
}

#[test]
fn checkout_preserves_a_member_replaced_with_an_empty_directory() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let member = root.join("notes.txt");
    fs::write(&member, b"tracked contents")?;
    let previous = required_snapshot(&root)?;
    let mut bundle = replacement_bundle(&stage.child("incoming.zip"), &[])?;
    // A local type change while downloading must still be visible after synchronization.
    fs::remove_file(&member)?;
    fs::create_dir(&member)?;
    assert!(matches!(
        plan_bundle(
            &root,
            &stage.child("expanded"),
            &mut bundle,
            Some(&previous),
            false,
            None
        ),
        Err(Error::CheckoutConflict)
    ));
    assert!(member.is_dir());
    Ok(())
}

#[test]
fn bundle_rejects_members_outside_the_name_whitelist() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let path = stage.child("unsupported.zip");
    let mut archive = ZipWriter::new(File::create(&path)?);
    let options = SimpleFileOptions::default();
    archive.start_file(".zxsignore", options)?;
    archive.start_file("か\u{3099}/资料.txt", options)?;
    archive.write_all(b"unsupported member path")?;
    archive.finish()?;
    assert!(matches!(Bundle::open(&path), Err(Error::Invalid(_))));
    Ok(())
}

fn required_members(root: &Path) -> Result<Vec<ScannedMember>> {
    let manifest = manifest_path(root)?.ok_or_else(|| invalid("test bundle missing manifest"))?;
    collect(root, &manifest, None).map(|(members, _)| members)
}

pub(crate) fn required_snapshot(root: &Path) -> Result<Snapshot> {
    let mut entries = crate::domain::BundleSnapshot::new();
    for member in required_members(root)? {
        let file = match member.stamp {
            Some(stamp) => Some(FileSnapshot {
                stamp,
                blake3: digest::file(&member.source)?,
            }),
            None => None,
        };
        entries.insert(member.path, file);
    }
    Ok(Snapshot::Bundle(entries))
}
