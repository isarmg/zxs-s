use std::{
    fs::{self, File},
    io::Read,
    path::PathBuf,
};

use serde_json::Value;
use zip::{System, ZipArchive, read::HasZipMetadata};

use super::{Disk, DiskKind, Pending, Status, init, prepare, resume, scan};
use crate::{Result, build, bundle, identifier, invalid, paths};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("zxs-prepare-test-{}", identifier(None)?));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn empty_disks_get_distinct_identities_without_replacing_an_existing_marker() -> Result<()> {
    let data = Fixture::new()?;
    let recycle = Fixture::new()?;
    assert!(matches!(scan(&data.0, "")?.status, Status::Empty));
    let first = init(&data.0, DiskKind::Data)?;
    let second = init(&recycle.0, DiskKind::Recycle)?;
    assert_ne!(first.disk_id, second.disk_id);
    let marker = recycle.0.join(".zxs/disk.toml");
    let contents = fs::read_to_string(&marker)?;
    assert!(contents.contains("kind = \"recycle\""));
    assert!(init(&recycle.0, DiskKind::Data).is_err());
    assert_eq!(contents, fs::read_to_string(&marker)?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn disk_path_encoding_is_rejected_before_writing() -> Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let fixture = Fixture::new()?;
    let legacy = fixture.0.join(OsStr::from_bytes(b"legacy-\xe9"));
    let data = legacy.join("data");
    let recycle = legacy.join("recycle");
    fs::create_dir_all(&data)?;
    fs::create_dir(&recycle)?;
    fs::write(data.join("notes.txt"), b"original")?;

    for result in [
        scan(&data, "").map(|_| ()),
        prepare(&data, None, &[]).map(|_| ()),
        init(&recycle, DiskKind::Recycle).map(|_| ()),
    ] {
        let error = result
            .err()
            .ok_or_else(|| invalid("预期拒绝非 UTF-8 的磁盘挂载路径"))?;
        assert!(error.to_string().contains("磁盘目录路径含非 UTF-8"));
    }
    assert_eq!(fs::read(data.join("notes.txt"))?, b"original");
    assert!(!data.join(paths::SYSTEM).exists());
    assert!(!recycle.join(paths::SYSTEM).exists());

    let usable = fixture.0.join("legacy");
    fs::rename(legacy, &usable)?;
    let data = usable.join("data");
    let recycle = usable.join("recycle");
    assert_eq!(prepare(&data, None, &[])?.containers, 1);
    assert_eq!(init(&recycle, DiskKind::Recycle)?.containers, 0);
    assert!(matches!(scan(&data, "")?.status, Status::Prepared));
    assert!(matches!(scan(&recycle, "")?.status, Status::Prepared));
    assert_eq!(
        fs::read(data.join(".zxs/originals/notes.txt"))?,
        b"original"
    );
    Ok(())
}

#[test]
fn directories_inside_a_prepared_disk_cannot_be_new_disk_roots() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk = fixture.0.join("disk1");
    fs::create_dir(fixture.0.join("lost+found"))?;
    fs::create_dir(&disk)?;
    init(&disk, DiskKind::Data)?;
    let marker = disk.join(".zxs/disk.toml");
    let identity = fs::read(&marker)?;

    let folder = disk.join("Tax/2025");
    let container = disk.join("note.txt");
    let version = container.join("v000001");
    fs::create_dir_all(&folder)?;
    fs::create_dir_all(&version)?;
    fs::write(container.join(paths::SYSTEM), b"container metadata")?;
    for nested in [&folder, &version] {
        for result in [
            scan(nested, "").map(|_| ()),
            init(nested, DiskKind::Data).map(|_| ()),
            prepare(nested, None, &[]).map(|_| ()),
        ] {
            let error = result
                .err()
                .ok_or_else(|| invalid("预期拒绝磁盘内部目录"))?;
            assert!(error.to_string().contains("所选目录位于已准备磁盘内"));
        }
        assert!(!nested.join(paths::SYSTEM).exists());
    }
    assert!(matches!(scan(&disk, "")?.status, Status::Prepared));
    assert_eq!(fs::read(marker)?, identity);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_parent_prepare_record_blocks_nested_initialization() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new()?;
    let disk = Disk::read(&fixture.0)?;
    let child = disk.root.join("Album");
    fs::create_dir(&child)?;
    let lock = disk.lock()?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(&disk.root, &disk.stage(), "disk1", &[])?;
    paths::write_json(&disk.pending(), &Pending::prepared(tree)?)?;
    drop(lock);

    let permissions = disk.work.metadata()?.permissions();
    fs::set_permissions(&disk.work, fs::Permissions::from_mode(0o000))?;
    let result = init(&child, DiskKind::Data);
    fs::set_permissions(&disk.work, permissions)?;
    assert!(result.is_err());
    assert!(!child.join(paths::SYSTEM).exists());
    assert_eq!(resume(&disk.root)?.containers, 0);
    Ok(())
}

#[test]
fn mixed_input_creates_v1_containers_and_client_readable_bundles() -> Result<()> {
    let disk = Fixture::new()?;
    let root = &disk.0;
    fs::create_dir_all(root.join("Docs/空/.zxsignore"))?;
    fs::create_dir_all(root.join("Docs/相册.ZIP/空"))?;
    fs::write(root.join(".zxsignore"), b"ordinary file")?;
    fs::write(root.join("Docs/空文件.txt"), [])?;
    let manifest = "\u{feff}忽略.txt\r\nCafe\u{301}.txt\r\n";
    fs::write(root.join("Docs/相册.ZIP/.zxsignore"), manifest)?;
    fs::write(root.join("Docs/相册.ZIP/忽略.txt"), "保留在备份")?;
    fs::write(root.join("Docs/相册.ZIP/Cafe\u{301}.txt"), "also ignored")?;
    fs::write(root.join("Docs/相册.ZIP/照片.jpg"), b"photo")?;
    fs::write(root.join("single.zip"), b"original")?;
    let result = prepare(root, None, &["Docs/相册.ZIP".into(), "single.zip".into()])?;
    assert_eq!(result.containers, 4);
    assert!(root.join("Docs/空/.zxsignore").is_dir());
    assert_eq!(
        fs::read(root.join(".zxsignore/v000001/.zxsignore"))?,
        b"ordinary file"
    );
    assert_eq!(
        fs::read(root.join("Docs/空文件.txt/v000001/空文件.txt"))?,
        b""
    );
    let published = root.join("Docs/相册.ZIP/v000001/相册.ZIP");
    assert!(!published.metadata()?.permissions().readonly());
    assert!(
        !root
            .join("Docs/空文件.txt/v000001/空文件.txt")
            .metadata()?
            .permissions()
            .readonly()
    );
    let metadata: Value = serde_json::from_slice(&fs::read(published.with_file_name(".zxs"))?)?;
    assert_eq!(
        metadata["blake3"],
        blake3::hash(&fs::read(&published)?).to_hex().as_str()
    );
    let mut zip = ZipArchive::new(File::open(published)?)?;
    assert_eq!(zip.by_index(0)?.name(), ".zxsignore");
    assert!(zip.by_name(".ZXSIGNORE").is_err());
    for index in 0..zip.len() {
        assert_eq!(zip.by_index(index)?.get_metadata().system, System::Unix);
    }
    assert_eq!(
        fs::read_to_string(root.join(".zxs/originals/Docs/相册.ZIP/.zxsignore"))?,
        manifest
    );
    assert!(zip.by_name("空/")?.is_dir());
    assert!(zip.by_name("忽略.txt").is_err());
    assert!(zip.by_name("Cafe\u{301}.txt").is_err());
    let mut rules = String::new();
    zip.by_name(".zxsignore")?.read_to_string(&mut rules)?;
    assert_eq!(rules, manifest);
    let mut photo = Vec::new();
    zip.by_name("照片.jpg")?.read_to_end(&mut photo)?;
    assert_eq!(photo, b"photo");
    let mut single = ZipArchive::new(File::open(
        root.join("single.zip.zip/v000001/single.zip.zip"),
    )?)?;
    let mut bytes = Vec::new();
    single.by_name("single.zip")?.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"original");
    assert_eq!(
        fs::read_to_string(root.join(".zxs/originals/Docs/相册.ZIP/忽略.txt"))?,
        "保留在备份"
    );
    assert!(matches!(scan(root, "")?.status, Status::Prepared));
    let marker = root.join(".zxs/disk.toml");
    let identity = fs::read(&marker)?;
    let error = init(root, DiskKind::Data)
        .err()
        .ok_or_else(|| invalid("预期拒绝重新初始化已有数据的准备盘"))?;
    assert!(error.to_string().contains("已准备"));
    assert_eq!(fs::read(marker)?, identity);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn bundle_skips_only_explicitly_ignored_non_utf8_names() -> Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let disk = Fixture::new()?;
    let root = &disk.0;
    let photos = root.join("Photos");
    let cache = photos.join("cache");
    fs::create_dir_all(&cache)?;
    let raw = OsStr::from_bytes(b"\xc4\xd0.tmp");
    let temporary = cache.join(raw);
    fs::write(&temporary, b"local only")?;
    fs::write(photos.join("cover.jpg"), b"photo")?;
    let selected = ["Photos".into()];

    let rejects = |bundles: &[String]| -> Result<()> {
        let error = prepare(root, None, bundles)
            .err()
            .ok_or_else(|| invalid("预期拒绝非 UTF-8 名称"))?;
        assert!(error.to_string().contains("非 UTF-8"));
        assert_eq!(fs::read(&temporary)?, b"local only");
        assert!(!root.join(".zxs/disk.toml").exists());
        assert!(!root.join(".zxs/prepare/tree").exists());
        Ok(())
    };
    rejects(&selected)?;
    fs::write(photos.join(".zxsignore"), b"cache/*.tmp\n")?;
    rejects(&[])?;

    assert_eq!(prepare(root, None, &selected)?.containers, 1);
    let mut archive = ZipArchive::new(File::open(root.join("Photos.zip/v000001/Photos.zip"))?)?;
    assert_eq!(archive.len(), 3);
    assert_eq!(archive.by_index(0)?.name(), ".zxsignore");
    assert!(archive.by_name("cache/")?.is_dir());
    let mut photo = Vec::new();
    archive.by_name("cover.jpg")?.read_to_end(&mut photo)?;
    assert_eq!(photo, b"photo");
    assert_eq!(
        fs::read(root.join(".zxs/originals/Photos/cache").join(raw))?,
        b"local only"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn bundle_selection_distinguishes_case_sensitive_source_names() -> Result<()> {
    let disk = Fixture::new()?;
    let root = &disk.0;
    let parent = "が";
    for (folder, content) in [("Album", "selected"), ("album", "unselected")] {
        let source = root.join(parent).join(folder);
        fs::create_dir_all(&source)?;
        fs::write(source.join("note.txt"), content)?;
    }
    prepare(root, None, &[format!("{parent}/Album")])?;

    let payload = root.join("が/Album.zip/v000001/Album.zip");
    let mut zip = ZipArchive::new(File::open(payload)?)?;
    let mut text = String::new();
    zip.by_name("note.txt")?.read_to_string(&mut text)?;
    assert_eq!(text, "selected");
    assert_eq!(
        fs::read_to_string(root.join("が/album/note.txt/v000001/note.txt"))?,
        "unselected"
    );
    Ok(())
}

#[test]
fn selected_path_spelling_is_checked_before_staging() -> Result<()> {
    let disk = Fixture::new()?;
    let output = Fixture::new()?;
    fs::create_dir_all(disk.0.join("Photos/Trip"))?;
    fs::write(disk.0.join("ordinary.txt"), b"must not be staged")?;
    for selected in ["photos/Trip", "Photos/trip"] {
        let error = crate::build::stage(&disk.0, &output.0, "disk1", &[selected.into()])
            .err()
            .ok_or_else(|| crate::invalid("case alias was accepted"))?;
        assert!(error.to_string().contains(selected));
        assert_eq!(fs::read_dir(&output.0)?.count(), 0);
    }
    Ok(())
}

#[test]
fn scan_does_not_list_bundle_paths_under_a_directory_alias() -> Result<()> {
    let disk = Fixture::new()?;
    let root = &disk.0;
    let folder = root.join("Photos/Trip");
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("notes.txt"), b"original")?;

    for alias in ["photos/Trip", "Photos/trip"] {
        assert!(scan(root, alias).is_err(), "{alias}");
    }
    let listing = scan(root, "Photos/Trip")?;
    let selected = listing
        .entries
        .into_iter()
        .map(|entry| entry.path)
        .collect::<Vec<_>>();
    assert_eq!(selected, ["Photos/Trip/notes.txt"]);
    assert_eq!(prepare(root, None, &selected)?.containers, 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_a_selected_symbolic_link_before_staging_other_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture.0.join("source");
    let stage = fixture.0.join("stage");
    fs::create_dir_all(source.join("First"))?;
    fs::create_dir(source.join("Last"))?;
    fs::create_dir(&stage)?;
    fs::write(source.join("First/notes.txt"), b"original")?;
    std::os::unix::fs::symlink("../First/notes.txt", source.join("Last/link"))?;

    let error = build::stage(&source, &stage, "disk1", &["Last/link".into()])
        .err()
        .ok_or_else(|| invalid("预期拒绝所选链接"))?;
    assert!(error.to_string().contains("Last/link"));
    assert_eq!(fs::read_dir(stage)?.count(), 0);
    Ok(())
}

#[test]
fn nested_scan_and_selection_accept_native_separators() -> Result<()> {
    let disk = Fixture::new()?;
    let root = &disk.0;
    let separator = std::path::MAIN_SEPARATOR;
    let native = format!("Docs{separator}Photos");
    let directory = root.join(&native);
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("image.jpg"), b"photo")?;
    fs::write(root.join("note.txt"), b"note")?;

    for path in ["", ".", "./", &format!(".{separator}")] {
        let listing = scan(root, path)?;
        let paths = listing.entries.into_iter().map(|entry| entry.path);
        assert!(paths.eq(["Docs", "note.txt"]));
    }
    let complete = format!("{native}{separator}");
    let prefixed = format!(".{separator}{complete}");
    for path in [&native, &complete, &prefixed] {
        let listing = scan(root, path)?;
        let paths = listing.entries.into_iter().map(|entry| entry.path);
        assert!(paths.eq(["Docs/Photos/image.jpg"]));
    }
    for path in [
        "/",
        "/Docs/Photos/",
        "Docs//Photos/",
        "Docs/Photos//",
        "Docs/../",
        "./../Docs/Photos/",
        ".//",
        ".//Docs/Photos/",
        "./Docs//Photos/",
    ] {
        assert!(scan(root, path).is_err(), "{path}");
        assert!(prepare(root, None, &[path.into()]).is_err(), "{path}");
    }
    assert!(scan(root, "Docs/Photos/image.jpg/").is_err());
    assert!(prepare(root, None, &[".".into()]).is_err());
    assert!(prepare(root, None, &["./note.txt/".into()]).is_err());
    let report = prepare(
        root,
        None,
        &[native, prefixed, format!(".{separator}note.txt")],
    )?;
    assert_eq!(report.containers, 2);
    assert!(root.join("Docs/Photos.zip/v000001/Photos.zip").is_file());
    assert!(root.join("note.txt.zip/v000001/note.txt.zip").is_file());
    Ok(())
}

#[test]
fn name_whitelist_preserves_source_when_a_zip_member_is_rejected() -> Result<()> {
    assert_eq!(paths::name("が・資料 (2026).txt")?, "が・資料 (2026).txt");
    for rejected in [
        "emoji😀",
        "か\u{3099}",
        "ｶﾅ",
        "россия",
        "ΠΡΟΣ",
        "zero\u{200b}width",
        "中文?",
        "CON.txt",
    ] {
        assert!(paths::name(rejected).is_err(), "{rejected}");
    }
    let disk = Fixture::new()?;
    let archive = disk.0.join("資料");
    fs::create_dir(&archive)?;
    let invalid = archive.join("照片😀.txt");
    fs::write(&invalid, b"original")?;
    let selected = ["資料".into()];
    assert!(prepare(&disk.0, Some("硬盘"), &selected).is_err());
    assert_eq!(fs::read(&invalid)?, b"original");
    assert!(!disk.0.join(".zxs/disk.toml").exists());
    fs::rename(invalid, archive.join("照片.txt"))?;
    assert_eq!(prepare(&disk.0, Some("硬盘"), &selected)?.containers, 1);
    Ok(())
}

#[test]
fn output_collision_keeps_originals_in_their_locations() -> Result<()> {
    let disk = Fixture::new()?;
    let file = disk.0.join("Album.zip");
    fs::create_dir(disk.0.join("Album"))?;
    fs::write(&file, b"existing ZIP")?;
    let error = prepare(&disk.0, None, &["Album".into()])
        .err()
        .ok_or_else(|| invalid("预期名称冲突"))?;
    assert!(error.to_string().contains("输出名称冲突"));
    assert!(disk.0.join("Album").is_dir());
    assert_eq!(fs::read(file)?, b"existing ZIP");
    assert!(!disk.0.join(".zxs/disk.toml").exists());
    assert!(!disk.0.join(".zxs/originals").exists());
    Ok(())
}

#[test]
fn invalid_bundle_selections_leave_staging_empty() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture.0.join("source");
    let stage = fixture.0.join("stage");
    fs::create_dir_all(source.join("Album"))?;
    fs::create_dir(&stage)?;
    fs::write(source.join("Album/notes.txt"), b"original")?;
    fs::write(source.join(".zxsignore"), b"ordinary file")?;
    let long_name = "文".repeat(84);
    let oversized = format!("{long_name}.zip");
    fs::write(source.join(&long_name), b"normal long name")?;

    for (selection, message) in [
        (vec!["missing".into()], "找不到所选项目 missing"),
        (
            vec!["Album/notes.txt".into(), "Album".into()],
            "已包含在上级 ZIP 中 Album/notes.txt",
        ),
        (vec!["Album/notes.txt/".into()], "所选项目不是目录"),
        (vec![".zxsignore".into()], "无法作为独立的 ZIP 成员"),
        (vec![long_name.clone()], oversized.as_str()),
    ] {
        let error = build::stage(&source, &stage, "disk1", &selection)
            .err()
            .ok_or_else(|| invalid("预期拒绝所选路径"))?;
        assert!(error.to_string().contains(message));
        assert!(paths::entries(&stage, false)?.is_empty());
    }
    build::stage(&source, &stage, "disk1", &[])?;
    assert_eq!(
        fs::read(stage.join(&long_name).join("v000001").join(long_name))?,
        b"normal long name"
    );
    Ok(())
}

#[test]
fn only_the_exact_manifest_controls_bundle_members() -> Result<()> {
    let disk = Fixture::new()?;
    let directory = disk.0.join("Album");
    fs::create_dir(&directory)?;
    fs::write(directory.join(".zxsignore"), "ignored.txt\n")?;
    let alias = directory.join(".ZXSIGNORE");
    if alias.try_exists()? {
        return Ok(()); // This volume cannot contain both spellings.
    }
    fs::write(&alias, b"note.txt\n")?;
    fs::write(directory.join("note.txt"), b"keep")?;
    fs::write(directory.join("ignored.txt"), b"local")?;
    prepare(&disk.0, None, &["Album".into()])?;
    let mut zip = ZipArchive::new(File::open(disk.0.join("Album.zip/v000001/Album.zip"))?)?;
    assert_eq!(zip.by_index(0)?.name(), ".zxsignore");
    assert!(zip.by_name(".ZXSIGNORE").is_ok());
    assert!(zip.by_name("note.txt").is_ok());
    assert!(zip.by_name("ignored.txt").is_err());
    assert_eq!(
        fs::read(disk.0.join(".zxs/originals/Album/.ZXSIGNORE"))?,
        b"note.txt\n"
    );
    Ok(())
}

#[test]
fn invalid_manifest_reports_its_source_path() -> Result<()> {
    let disk = Fixture::new()?;
    let root = &disk.0;
    fs::create_dir_all(root.join("events/January"))?;
    fs::create_dir(root.join("events/February"))?;
    let note = root.join("events/February/note.txt");
    let manifest = root.join("events/February/.zxsignore");
    fs::write(&note, b"original")?;

    let selected = ["events/January".into(), "events/February".into()];
    for (contents, diagnostic) in [
        (b"\xff\xfe#\0\n\0".as_slice(), "UTF-8"),
        (b"logs\\\n".as_slice(), "dangling"),
    ] {
        fs::write(&manifest, contents)?;
        let error = prepare(root, None, &selected)
            .err()
            .ok_or_else(|| invalid("预期拒绝无效清单"))?
            .to_string();
        assert!(error.contains(&manifest.canonicalize()?.display().to_string()));
        assert!(error.contains(diagnostic));
        assert_eq!(fs::read(&note)?, b"original");
        assert!(matches!(scan(root, "")?.status, Status::Data));
        assert!(!root.join(".zxs/prepare/tree").exists());
    }

    fs::write(&manifest, b"")?;
    assert_eq!(prepare(root, None, &selected)?.containers, 2);
    assert_eq!(
        fs::read(root.join(".zxs/originals/events/February/note.txt"))?,
        b"original"
    );
    Ok(())
}

#[test]
fn manifest_limit_counts_bytes_before_decoding() -> Result<()> {
    let disk = Fixture::new()?;
    let album = disk.0.join("Album");
    fs::create_dir(&album)?;
    let manifest = album.join(".zxsignore");
    let mut contents = format!("#{}", "x".repeat(1024 * 1024 - 1));
    contents.push('字');
    fs::write(&manifest, &contents)?;
    let selection = ["Album".into()];
    let error = prepare(&disk.0, None, &selection)
        .err()
        .ok_or_else(|| invalid("预期拒绝超过 1 MiB 的清单"))?
        .to_string();
    assert!(error.contains(&manifest.canonicalize()?.display().to_string()));
    assert!(error.contains("超过 1 MiB"), "{error}");
    assert!(!disk.0.join(".zxs/disk.toml").exists());

    contents.pop();
    fs::write(&manifest, &contents)?;
    assert_eq!(prepare(&disk.0, None, &selection)?.containers, 1);
    let mut zip = ZipArchive::new(File::open(disk.0.join("Album.zip/v000001/Album.zip"))?)?;
    assert_eq!(zip.by_index(0)?.size(), 1024 * 1024);
    Ok(())
}

#[test]
fn bundle_limit_is_checked_before_opening_an_oversized_member() -> Result<()> {
    let disk = Fixture::new()?;
    let source = paths::Entry {
        name: "image.raw".into(),
        path: disk.0.join("image.raw"),
        kind: paths::EntryKind::File,
        bytes: 65 * 1024 * 1024 * 1024,
    };
    let error = bundle::pack(&source, std::io::sink())
        .err()
        .ok_or_else(|| invalid("预期 ZIP 体积超限"))?;
    assert!(error.to_string().contains("64 GiB"));
    Ok(())
}

#[test]
fn copying_a_growing_source_stops_at_the_planned_size() -> Result<()> {
    use std::io::{self, Write};
    struct AppendDuringCopy {
        source: File,
        copied: Vec<u8>,
    }
    impl Write for AppendDuringCopy {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.copied.is_empty() {
                self.source.write_all(b" appended")?;
            }
            self.copied.write(data)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let fixture = Fixture::new()?;
    let path = fixture.0.join("export");
    fs::write(&path, b"original")?;
    let source = paths::entries(&fixture.0, false)?
        .pop()
        .ok_or_else(|| invalid("missing input"))?;
    let mut output = AppendDuringCopy {
        source: File::options().append(true).open(&path)?,
        copied: Vec::new(),
    };
    assert!(paths::copy_file(&source, &mut output).is_err());
    assert_eq!(output.copied, b"original");
    assert_eq!(fs::read(path)?, b"original appended");
    Ok(())
}

#[test]
fn resume_finishes_a_partially_published_disk() -> Result<()> {
    for published in 0..=2 {
        let fixture = Fixture::new()?;
        let root = &fixture.0;
        let disk = Disk::read(root)?;
        let lock = disk.lock()?;
        fs::write(root.join("a.txt"), b"alpha")?;
        let photos = root.join("Photos");
        fs::create_dir(&photos)?;
        fs::write(photos.join("b.txt"), b"beta")?;
        fs::create_dir(disk.stage())?;
        let tree = build::stage(root, &disk.stage(), "disk1", &[])?;
        let record = Pending::prepared(tree)?;
        paths::write_json(&disk.pending(), &record)?;
        for attempt in [
            scan(&photos, "").map(|_| ()),
            prepare(&photos, None, &["b.txt".into()]).map(|_| ()),
        ] {
            let error = attempt
                .err()
                .ok_or_else(|| invalid("预期待完成准备的磁盘拒绝嵌套准备"))?;
            assert!(error.to_string().contains("位于待完成准备的磁盘内"));
        }
        assert!(!photos.join(paths::SYSTEM).exists());
        let originals = root.join(".zxs/originals");
        fs::create_dir(&originals)?;
        paths::rename_new(&root.join("a.txt"), &originals.join("a.txt"))?;
        if published >= 1 {
            paths::rename_new(&photos, &originals.join("Photos"))?;
            paths::rename_new(&disk.stage().join("a.txt"), &root.join("a.txt"))?;
        }
        if published == 2 {
            paths::rename_new(&disk.stage().join("Photos"), &photos)?;
            fs::remove_dir(disk.stage())?;
        }
        drop(lock);
        assert!(matches!(scan(root, "")?.status, Status::Pending));
        let error = init(root, DiskKind::Data)
            .err()
            .ok_or_else(|| invalid("预期待完成准备不接受重新初始化"))?;
        assert!(error.to_string().contains("请使用 resume"));
        assert!(disk.pending().is_file());
        let result = resume(root)?;
        assert_eq!(result.disk_id, record.disk_id);
        assert_eq!(fs::read(root.join("a.txt/v000001/a.txt"))?, b"alpha");
        assert_eq!(fs::read(photos.join("b.txt/v000001/b.txt"))?, b"beta");
        assert_eq!(fs::read(originals.join("a.txt"))?, b"alpha");
        assert_eq!(fs::read(originals.join("Photos/b.txt"))?, b"beta");
        assert!(!disk.pending().exists());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn resume_rejects_linked_preparation_metadata() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new()?;
    let disk = Disk::read(&fixture.0)?;
    let lock = disk.lock()?;
    let record = Pending::empty(DiskKind::Recycle)?;
    let pending = disk.pending();
    let copy = disk.work.join("record-copy");
    paths::write_json(&copy, &record)?;
    symlink(&copy, &pending)?;
    drop(lock);
    assert!(resume(&disk.root).is_err());
    assert!(!disk.marker().exists());
    assert_eq!(fs::read_link(&pending)?, copy);

    fs::remove_file(&pending)?;
    fs::rename(copy, &pending)?;
    let marker = disk.marker();
    let copy = disk.work.join("marker-copy");
    fs::write(
        &copy,
        format!("kind = \"recycle\"\ndisk_id = {:?}\n", record.disk_id),
    )?;
    symlink(&copy, &marker)?;
    assert!(resume(&disk.root).is_err());
    assert!(pending.is_file());
    assert_eq!(fs::read_link(&marker)?, copy);

    fs::remove_file(marker)?;
    assert_eq!(resume(&disk.root)?.disk_id, record.disk_id);
    Ok(())
}

#[test]
fn resume_checks_staged_output_before_relocating_sources() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.0;
    let disk = Disk::read(root)?;
    let lock = disk.lock()?;
    fs::write(root.join("note.txt"), b"original")?;
    fs::create_dir(root.join("Photos"))?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(root, &disk.stage(), "disk1", &[])?;
    paths::write_json(&disk.pending(), &Pending::prepared(tree)?)?;
    drop(lock);
    let staged = disk.stage().join("Photos");
    fs::remove_dir(&staged)?;
    assert!(resume(root).is_err());
    assert!(!root.join(".zxs/originals").exists());
    assert!(root.join("Photos").is_dir());
    assert_eq!(fs::read(root.join("note.txt"))?, b"original");

    fs::create_dir(&staged)?;
    let unexpected = disk.stage().join("extra");
    fs::create_dir(&unexpected)?;
    assert!(resume(root).is_err());
    assert!(!disk.marker().exists());
    assert!(!root.join(".zxs/originals").exists());

    fs::remove_dir(unexpected)?;
    assert_eq!(resume(root)?.containers, 1);
    assert_eq!(
        fs::read(root.join("note.txt/v000001/note.txt"))?,
        b"original"
    );
    Ok(())
}

#[test]
fn resume_checks_nested_outputs_and_preserves_sources_until_repaired() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.0;
    let disk = Disk::read(root)?;
    let lock = disk.lock()?;
    fs::create_dir_all(root.join("Photos/Empty"))?;
    fs::write(root.join("Photos/note.txt"), b"original")?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(root, &disk.stage(), "disk1", &[])?;
    paths::write_json(&disk.pending(), &Pending::prepared(tree)?)?;
    drop(lock);
    let pending = fs::read(disk.pending())?;
    let rejected = || -> Result<()> {
        assert!(resume(root).is_err());
        assert!(!disk.marker().exists());
        assert!(!disk.system.join("originals").exists());
        assert_eq!(fs::read(disk.pending())?, pending);
        assert_eq!(fs::read(root.join("Photos/note.txt"))?, b"original");
        Ok(())
    };

    let stage = disk.stage().join("Photos");
    for name in [
        "note.txt",
        "Empty",
        "note.txt/.zxs",
        "note.txt/v000001/.zxs",
    ] {
        let missing = stage.join(name);
        let saved = disk.work.join("saved");
        fs::rename(&missing, &saved)?;
        rejected()?;
        fs::rename(&saved, &missing)?;
    }
    let payload = stage.join("note.txt/v000001/note.txt");
    for replacement in [b"short".as_slice(), b"modified"] {
        fs::write(&payload, replacement)?;
        rejected()?;
        assert_eq!(fs::read(&payload)?, replacement);
    }
    fs::write(&payload, b"original")?;
    fs::rename(stage.join("Empty"), stage.join("Different"))?;
    rejected()?;
    fs::rename(stage.join("Different"), stage.join("Empty"))?;
    let extra = stage.join("note.txt/v000001/extra");
    fs::write(&extra, "extra")?;
    rejected()?;
    fs::remove_file(extra)?;
    let metadata = stage.join("note.txt/.zxs");
    let saved = fs::read(&metadata)?;
    let mut changed: Value = serde_json::from_slice(&saved)?;
    changed["container_id"] = Value::String(identifier(None)?);
    fs::write(&metadata, serde_json::to_vec(&changed)?)?;
    rejected()?;
    fs::write(&metadata, saved)?;
    assert_eq!(resume(root)?.containers, 1);
    assert_eq!(
        fs::read(root.join("Photos/note.txt/v000001/note.txt"))?,
        b"original"
    );
    Ok(())
}

#[test]
fn resume_verifies_already_installed_folders_and_packed_output_names() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.0;
    let disk = Disk::read(root)?;
    let lock = disk.lock()?;
    fs::create_dir_all(root.join("Photos/a"))?;
    fs::write(root.join("Photos/a/note.txt"), b"packed")?;
    fs::write(root.join("Photos/a.txt"), b"plain")?;
    fs::write(root.join("next.txt"), b"next")?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(root, &disk.stage(), "disk1", &["Photos/a".into()])?;
    paths::write_json(&disk.pending(), &Pending::prepared(tree)?)?;
    let originals = disk.system.join("originals");
    fs::create_dir(&originals)?;
    for name in ["Photos", "next.txt"] {
        paths::rename_new(&root.join(name), &originals.join(name))?;
    }
    paths::rename_new(&disk.stage().join("Photos"), &root.join("Photos"))?;
    drop(lock);

    let packed = root.join("Photos/a.zip/v000001/a.zip");
    let saved = fs::read(&packed)?;
    fs::write(&packed, b"damaged")?;
    assert!(resume(root).is_err());
    assert!(disk.pending().is_file());
    assert!(!disk.marker().exists());
    assert!(disk.stage().join("next.txt").is_dir());
    assert_eq!(fs::read(&packed)?, b"damaged");
    assert_eq!(fs::read(originals.join("Photos/a/note.txt"))?, b"packed");
    fs::write(&packed, saved)?;
    assert_eq!(resume(root)?.containers, 3);
    Ok(())
}

#[test]
fn resume_rejects_unpublished_records_without_an_inventory() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk = Disk::read(&fixture.0)?;
    let lock = disk.lock()?;
    fs::write(disk.root.join("note.txt"), b"original")?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(&disk.root, &disk.stage(), "disk1", &[])?;
    let mut record = Pending::prepared(tree)?;
    record.inventory = None;
    paths::write_json(&disk.pending(), &record)?;
    drop(lock);
    let error = resume(&disk.root)
        .err()
        .ok_or_else(|| invalid("旧记录应被拒绝"))?;
    assert!(error.to_string().contains("原版本"));
    assert!(disk.pending().is_file());
    assert!(!disk.marker().exists());
    assert!(!disk.system.join("originals").exists());
    assert_eq!(fs::read(disk.root.join("note.txt"))?, b"original");
    Ok(())
}

#[test]
fn resume_checks_all_root_entries_before_relocating_sources() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.0;
    let disk = Disk::read(root)?;
    let lock = disk.lock()?;
    fs::create_dir(root.join("Album"))?;
    fs::write(root.join("Album/photo.txt"), b"photo")?;
    fs::write(root.join("note.txt"), b"note")?;
    fs::create_dir(disk.stage())?;
    let tree = build::stage(root, &disk.stage(), "disk1", &["Album".into()])?;
    paths::write_json(&disk.pending(), &Pending::prepared(tree)?)?;
    drop(lock);

    for name in ["unplanned.txt", "Album.zip"] {
        let extra = root.join(name);
        fs::write(&extra, b"keep")?;
        let error = resume(root)
            .err()
            .ok_or_else(|| invalid("预期拒绝计划外的根目录项目"))?;
        assert!(error.to_string().contains(name));
        assert_eq!(fs::read(&extra)?, b"keep");
        assert_eq!(fs::read(root.join("Album/photo.txt"))?, b"photo");
        assert_eq!(fs::read(root.join("note.txt"))?, b"note");
        assert!(!root.join(".zxs/originals").exists());
        assert!(!disk.marker().exists());
        assert!(disk.pending().is_file());
        assert!(disk.stage().join("Album.zip").is_dir());
        fs::remove_file(extra)?;
    }
    assert_eq!(resume(root)?.containers, 2);
    assert_eq!(
        fs::read(root.join(".zxs/originals/Album/photo.txt"))?,
        b"photo"
    );
    assert_eq!(fs::read(root.join("note.txt/v000001/note.txt"))?, b"note");
    Ok(())
}

#[test]
fn empty_disk_resume_keeps_an_unexpected_stage_or_backup_and_withholds_identity() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk = Disk::read(&fixture.0)?;
    let lock = disk.lock()?;
    let record = Pending::empty(DiskKind::Recycle)?;
    paths::write_json(&disk.pending(), &record)?;
    drop(lock);
    for directory in [disk.stage(), disk.system.join("originals")] {
        fs::create_dir(&directory)?;
        let extra = directory.join("notes.txt");
        fs::write(&extra, b"keep these bytes")?;
        assert!(resume(&disk.root).is_err());
        assert!(!disk.marker().exists());
        assert!(disk.pending().is_file());
        assert_eq!(fs::read(&extra)?, b"keep these bytes");
        fs::remove_file(extra)?;
        fs::remove_dir(directory)?;
    }
    assert_eq!(resume(&disk.root)?.disk_id, record.disk_id);
    Ok(())
}

#[test]
fn invalid_prepare_plans_do_not_move_the_first_source() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk = Disk::read(&fixture.0)?;
    let lock = disk.lock()?;
    let name = "notes.txt";
    fs::write(disk.root.join(name), b"original")?;
    fs::create_dir(disk.stage())?;
    fs::create_dir(disk.stage().join(name))?;
    drop(lock);
    for (kind, sources, outputs) in [
        (DiskKind::Data, vec![name], vec![]),
        (DiskKind::Data, vec![name, name], vec![name, name]),
        (DiskKind::Data, vec![name], vec!["other.txt"]),
        (DiskKind::Recycle, vec![name], vec![name]),
    ] {
        let record = Pending {
            kind,
            disk_id: identifier(None)?,
            originals: sources.into_iter().map(str::to_owned).collect(),
            published: outputs.into_iter().map(str::to_owned).collect(),
            containers: 1,
            inventory: Some(crate::inventory::Inventory::default().digest()),
        };
        paths::write_json(&disk.pending(), &record)?;
        assert!(resume(&disk.root).is_err());
        assert!(!disk.marker().exists());
        assert!(!disk.system.join("originals").exists());
        assert_eq!(fs::read(disk.root.join(name))?, b"original");
        assert!(disk.stage().join(name).is_dir());
        fs::remove_file(disk.pending())?;
    }
    Ok(())
}

#[test]
fn resume_cleans_a_published_disk_after_server_changes() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.0;
    fs::write(root.join("notes.txt"), "original")?;
    let report = prepare(root, None, &[])?;
    let disk = Disk::read(root)?;
    fs::create_dir(disk.stage())?;
    paths::write_json(
        &disk.pending(),
        &Pending {
            kind: DiskKind::Data,
            disk_id: report.disk_id.clone(),
            originals: vec!["notes.txt".into()],
            published: vec!["notes.txt".into()],
            containers: 1,
            inventory: None,
        },
    )?;
    fs::rename(root.join("notes.txt"), root.join("renamed.txt"))?;
    fs::create_dir(root.join("July"))?;

    assert_eq!(resume(root)?.disk_id, report.disk_id);
    assert!(matches!(scan(root, "")?.status, Status::Prepared));
    assert!(!disk.stage().exists());
    assert!(!disk.pending().exists());
    assert!(root.join("July").is_dir());
    assert_eq!(
        fs::read_to_string(root.join("renamed.txt/v000001/notes.txt"))?,
        "original"
    );
    assert_eq!(
        fs::read_to_string(root.join(".zxs/originals/notes.txt"))?,
        "original"
    );
    Ok(())
}
