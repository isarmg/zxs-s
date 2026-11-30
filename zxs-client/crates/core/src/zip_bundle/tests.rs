use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

use zip::{ZipArchive, ZipWriter, read::HasZipMetadata as _, write::SimpleFileOptions};

use crate::{
    domain::{ContentHashes, EntryKind, Error, LocalPath, Result, Snapshot, invalid},
    store::{
        digest,
        layout::{Layout, TempDir, parent, publish_staged_file, same_existing_path},
    },
};

use super::{
    Bundle, collect, finish_bundle, manifest_path, pack, plan_bundle, plan_retirement,
    retain_members,
    rules::{Rules, ScannedMember, inventory},
};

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
    let names: Vec<_> = members
        .iter()
        .map(|(member, _)| member.path.as_str())
        .collect();
    assert_eq!(names, [".zxsignore", "photo.txt"]);
    assert_eq!(fs::read(&temporary)?, b"local only");
    fs::write(manifest, b"")?;
    assert!(
        matches!(required_members(&root), Err(Error::Invalid(message))
        if message.contains("not UTF-8"))
    );
    Ok(())
}

#[test]
fn bundle_is_deterministic_and_honors_only_the_manifest() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    fs::create_dir(root.join("ignored"))?;
    fs::create_dir(root.join("empty"))?;
    let rules = b"ignored/\n*.tmp\n!keep.tmp\n";
    fs::write(root.join(".zxsignore"), rules)?;
    fs::write(root.join(".gitignore"), "visible.txt\n")?;
    fs::write(root.join("ignored/one.txt"), "ignore this")?;
    fs::write(root.join("skip.tmp"), "ignore this too")?;
    fs::write(root.join("keep.tmp"), "include")?;
    fs::write(root.join("visible.txt"), "include")?;
    let members = required_members(&root)?;
    let names: Vec<_> = members
        .iter()
        .map(|(member, _)| member.path.as_str())
        .collect();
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
    pack(&members, &first, blake3::hash(rules))?;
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
    wrong_case.0.path = LocalPath::parse(".ZXSIGNORE")?;
    manifest.0.kind = EntryKind::Directory;
    manifest.0.stamp = None;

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
        .0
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
fn pack_checks_that_the_manifest_matches_the_scan() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    fs::create_dir(&root)?;
    let manifest = root.join(".zxsignore");
    fs::write(&manifest, b"# selected rules\n")?;
    let scanned = super::collect_for_commit(&root, &manifest)?;
    assert!(matches!(
        pack(&scanned.members, &stage.child("mismatch.zip"), blake3::hash(b"# other rules\n")),
        Err(Error::LocalConflict(message)) if message.contains(".zxsignore")
    ));
    pack(
        &scanned.members,
        &stage.child("matched.zip"),
        scanned.manifest_hash,
    )?;
    Ok(())
}

#[test]
fn bundle_uses_the_canonical_manifest_entry_for_a_host_alias() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("root");
    fs::create_dir(&root)?;
    fs::write(root.join(".ZXSIGNORE"), b"*.tmp\n")?;
    fs::write(root.join("omit.tmp"), b"not included")?;
    if manifest_path(&root)?.is_some() {
        let members = required_members(&root)?;
        let destination = stage.child("bundle.zip");
        pack(&members, &destination, blake3::hash(b"*.tmp\n"))?;
        let mut archive = ZipArchive::new(File::open(destination)?)?;
        assert_eq!(archive.len(), 1);
        assert_eq!(archive.by_index(0)?.name(), ".zxsignore");
    } else {
        // Distinct case variants on a case-sensitive volume must never be collapsed.
        fs::write(root.join(".zxsignore"), b"")?;
        assert!(required_members(&root).is_err());
    }
    assert_eq!(fs::read(root.join(".ZXSIGNORE"))?, b"*.tmp\n");
    Ok(())
}

#[test]
fn pack_uses_observed_spelling_and_still_checks_source_ancestors() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("source");
    let folder = root.join("Cafe\u{301}");
    fs::create_dir_all(&folder)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let original = folder.join("re\u{301}sume\u{301}.txt");
    fs::write(&original, b"selected")?;
    let members = required_members(&root)?;
    let alias = folder.join("résumé.txt");
    if !alias.try_exists()? {
        fs::write(&alias, b"parallel")?;
        File::options()
            .write(true)
            .open(alias)?
            .set_modified(fs::metadata(&original)?.modified()?)?;
        assert!(required_members(&root).is_err());
    }

    let archive = stage.child("packed.zip");
    pack(&members, &archive, blake3::hash(b""))?;
    let mut archive = ZipArchive::new(File::open(archive)?)?;
    let mut contents = Vec::new();
    archive
        .by_name("Café/résumé.txt")?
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
    let members = inventory(&root, &Rules::from_file(&root)?)?;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].0.path.as_str(), "new.txt");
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
fn bundle_expands_normalized_paths_to_a_new_directory() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let path = stage.child("bundle.zip");
    let mut archive = ZipWriter::new(File::create(&path)?);
    let options = SimpleFileOptions::default();
    archive.start_file(".zxsignore", options)?;
    archive.start_file("Cafe\u{301}/note.txt", options)?;
    archive.write_all(b"normalized member")?;
    archive.add_directory("empty/", options)?;
    archive.finish()?;
    let mut bundle = Bundle::open(&path)?.ok_or_else(|| invalid("expected a test bundle"))?;
    let destination = stage.child("expanded");
    let expansion = bundle.extract(&destination)?;
    let member = LocalPath::parse("Café/note.txt")?;
    assert_eq!(expansion.members.get(&member), Some(&EntryKind::File));
    assert!(destination.join("empty").is_dir());
    assert!(bundle.extract(&destination).is_err());
    assert_eq!(
        fs::read(destination.join(member.as_str()))?,
        b"normalized member"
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
    let id = stage.id()?;
    let occupied = stage.child("directory");
    fs::create_dir(&occupied)?;
    assert!(publish_staged_file(&payload, &occupied, &id, &hash).is_err());
    assert!(!Layout::checkout_scratch(&occupied, &id).exists());
    fs::write(&payload, b"incoming content")?;
    assert!(publish_staged_file(&payload, &target, &id, &hash).is_err());
    assert_eq!(fs::read(&target)?, b"previous content");
    fs::remove_file(&target)?;
    fs::write(&payload, b"incoming content")?;
    publish_staged_file(&payload, &target, &id, &hash)?;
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
    let verified =
        ContentHashes::Bundle([(LocalPath::parse("notes.txt")?, digest::file(&file)?)].into());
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
    let scanned = super::collect_for_commit(&remote, &remote.join(".zxsignore"))?;
    pack(&scanned.members, &archive, scanned.manifest_hash)?;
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
fn case_only_member_renames_distinguish_aliases_from_separate_entries() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let local = stage.child("local");
    let remote = stage.child("remote");
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;
    fs::write(local.join(".zxsignore"), b"")?;
    fs::write(remote.join(".zxsignore"), b"")?;
    let changes = [
        ("config/nested/settings.txt", "Config/nested/settings.txt"),
        ("Note.txt", "note.txt"),
        ("J\u{30c}/nested/settings.txt", "ǰ/nested/settings.txt"),
        ("J\u{30c}.txt", "ǰ.txt"),
    ];
    for (old, new) in changes {
        let (source, target) = (local.join(old), remote.join(new));
        fs::create_dir_all(parent(&source)?)?;
        fs::create_dir_all(parent(&target)?)?;
        fs::write(source, b"old contents")?;
        fs::write(target, b"incoming contents")?;
    }
    let previous = required_snapshot(&local)?;
    let archive = stage.child("incoming.zip");
    let scanned = super::collect_for_commit(&remote, &remote.join(".zxsignore"))?;
    pack(&scanned.members, &archive, scanned.manifest_hash)?;
    let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a test bundle"))?;

    for (index, (old, new)) in changes.iter().enumerate() {
        let source = local.join(old);
        let target = local.join(new);
        if target.try_exists()? {
            assert!(same_existing_path(&source, &target));
            continue;
        }
        fs::create_dir_all(parent(&target)?)?;
        fs::write(&target, b"separate local contents")?;
        assert!(!same_existing_path(&source, &target));
        let rejected = stage.child(&format!("rejected-{index}"));
        assert!(matches!(
            plan_bundle(&local, &rejected, &mut bundle, Some(&previous), true, None),
            Err(Error::LocalConflict(_))
        ));
        assert_eq!(fs::read(source)?, b"old contents");
        assert_eq!(fs::read(&target)?, b"separate local contents");
        fs::remove_file(target)?;
        if let Some((directory, _)) = new.split_once('/') {
            fs::remove_dir_all(local.join(directory))?;
        }
    }

    let expanded = stage.child("expanded");
    let plan = plan_bundle(&local, &expanded, &mut bundle, Some(&previous), false, None)?;
    finish_bundle(&local, &plan, Some((&stage, Some(&stage.child("backup")))))?;
    let members = required_members(&local)?;
    for (old, new) in changes {
        assert!(
            !members
                .iter()
                .any(|(member, _)| member.path.as_str() == old)
        );
        assert!(
            members
                .iter()
                .any(|(member, _)| member.path.as_str() == new)
        );
        assert_eq!(fs::read(local.join(new))?, b"incoming contents");
    }
    Ok(())
}

#[test]
fn backup_preserves_one_source_for_an_untracked_case_alias() -> Result<()> {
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
    )?;
    assert!(plan.files[&LocalPath::parse("Report.txt")?].old.is_some());
    assert!(plan.files[&LocalPath::parse("report.txt")?].old.is_none());
    let backup = stage.child("backup");
    finish_bundle(&root, &plan, Some((&stage, Some(&backup))))?;
    assert_eq!(fs::read(backup.join("Report.txt"))?, b"local draft");
    assert_eq!(fs::read(root.join("report.txt"))?, b"published contents");
    let names = required_members(&root)?;
    assert!(
        names
            .iter()
            .any(|(entry, _)| entry.path.as_str() == "report.txt")
    );
    assert!(
        !names
            .iter()
            .any(|(entry, _)| entry.path.as_str() == "Report.txt")
    );
    Ok(())
}

#[test]
fn backup_retires_a_locally_renamed_tracked_member_only_once() -> Result<()> {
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
    )?;
    assert_eq!(
        plan.files
            .iter()
            .filter(|(path, change)| path.key() == "notes.txt" && change.old.is_some())
            .count(),
        1
    );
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
fn backup_keeps_untracked_case_aliases_that_change_entry_type() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let root = stage.child("local");
    fs::create_dir(&root)?;
    fs::write(root.join(".zxsignore"), b"")?;
    let previous = required_snapshot(&root)?;
    fs::write(root.join("README"), b"local file")?;
    fs::create_dir(root.join("Data"))?;
    fs::write(root.join("Data/private.txt"), b"local directory member")?;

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
    assert_eq!(fs::read(backup.join("README"))?, b"local file");
    assert_eq!(
        fs::read(backup.join("Data/private.txt"))?,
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
fn backup_checks_a_new_directory_alias_before_moving_local_members() -> Result<()> {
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

    let archive = stage.child("incoming.zip");
    let mut zip = ZipWriter::new(File::create(&archive)?);
    let options = SimpleFileOptions::default();
    zip.start_file(".zxsignore", options)?;
    zip.write_all(rules)?;
    zip.start_file("shared.txt", options)?;
    zip.write_all(b"second version")?;
    zip.start_file("draft/sub/report.txt", options)?;
    zip.write_all(b"published report")?;
    zip.finish()?;
    let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a test bundle"))?;

    assert!(matches!(
        plan_bundle(
            &root,
            &stage.child("rejected"),
            &mut bundle,
            Some(&previous),
            true,
            None,
        ),
        Err(Error::LocalConflict(_))
    ));
    assert_eq!(fs::read(&private)?, b"ignored contents");
    assert_eq!(fs::read(&draft)?, b"local draft");
    assert_eq!(fs::read(root.join("shared.txt"))?, b"first version");
    assert!(!root.join("draft/sub/report.txt").try_exists()?);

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
    assert_eq!(
        fs::read(root.join("draft/sub/report.txt"))?,
        b"published report"
    );
    assert_eq!(fs::read(root.join("shared.txt"))?, b"second version");
    Ok(())
}

#[test]
fn repeated_checkout_keeps_distinct_legacy_unicode_spellings() -> Result<()> {
    let stage = TempDir::create(&std::env::temp_dir())?;
    let local = stage.child("local");
    fs::create_dir(&local)?;
    fs::write(local.join(".zxsignore"), b"")?;
    let names = ["J\u{30c}.txt", "ǰ.txt"];
    let path = stage.child("legacy.zip");
    let mut archive = ZipWriter::new(File::create(&path)?);
    let options = SimpleFileOptions::default();
    archive.start_file(".zxsignore", options)?;
    for name in names {
        archive.start_file(name, options)?;
        archive.write_all(name.as_bytes())?;
    }
    archive.finish()?;
    let mut bundle = Bundle::open(&path)?.ok_or_else(|| invalid("expected a test bundle"))?;

    fs::write(local.join(names[0]), names[0].as_bytes())?;
    if local.join(names[1]).try_exists()? {
        return Ok(());
    }
    fs::write(local.join(names[1]), names[1].as_bytes())?;
    let previous = required_snapshot(&local)?;
    for retry in [false, true] {
        let expanded = stage.child(if retry { "retry" } else { "expanded" });
        let plan = plan_bundle(&local, &expanded, &mut bundle, Some(&previous), retry, None)?;
        for name in names {
            let member = LocalPath::parse(name)?;
            assert_eq!(plan.files[&member].old, plan.files[&member].new);
            assert_eq!(fs::read(local.join(name))?, name.as_bytes());
        }
    }
    Ok(())
}

fn required_members(root: &Path) -> Result<Vec<ScannedMember>> {
    let manifest = manifest_path(root)?.ok_or_else(|| invalid("test bundle missing manifest"))?;
    collect(root, &manifest)
}

fn required_snapshot(root: &Path) -> Result<Snapshot> {
    let entries = required_members(root)?;
    Ok(Snapshot::Bundle(
        entries.into_iter().map(|(member, _)| member).collect(),
    ))
}
