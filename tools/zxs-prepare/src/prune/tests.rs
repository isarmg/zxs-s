use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;

const CONTAINER: &str = "文档/文件.txt";
const DISK_ID: &str = "0123456789abcdef0123456789abcdef";
const CONTAINER_ID: &str = "fedcba9876543210fedcba9876543210";

struct Fixture(PathBuf);

impl Fixture {
    fn new(versions: &[u32]) -> Result<Self> {
        let home = std::env::temp_dir().join(format!("zxs-prune-test-{}", identifier(None)?));
        fs::create_dir(&home)?;
        let fixture = Self(home);
        fs::create_dir(fixture.0.join(SYSTEM))?;
        let marker = fixture.0.join(".zxs/disk.toml");
        fs::write(&marker, format!("kind = 'data'\ndisk_id = '{DISK_ID}'\n"))?;
        fs::set_permissions(marker, fs::Permissions::from_mode(0o444))?;
        let container = fixture.container();
        fs::create_dir_all(&container)?;
        paths::write_json(
            &container.join(SYSTEM),
            &ContainerMeta {
                id: CONTAINER_ID.to_owned(),
                tags: vec!["留存".to_owned()],
                created_at: 1,
                updated_at: 2,
            },
        )?;
        for &number in versions {
            let directory = container.join(version_name(number));
            fs::create_dir(&directory)?;
            let payload = number.to_le_bytes();
            let original = directory.join("文件.txt");
            fs::write(&original, payload)?;
            fs::set_permissions(original, fs::Permissions::from_mode(0o444))?;
            paths::write_json(
                &directory.join(SYSTEM),
                &VersionMeta {
                    number,
                    created_at: u64::from(number) + 2,
                    name_at_commit: "文件.txt".to_owned(),
                    size: 4,
                    blake3: blake3::hash(&payload).to_hex().to_string(),
                },
            )?;
        }
        Ok(fixture)
    }

    fn container(&self) -> PathBuf {
        self.0.join(CONTAINER)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn detached_disk_uses_the_marker_lock_and_creates_staging_only_to_prune() -> Result<()> {
    let fixture = Fixture::new(&[1, 3, 8])?;
    let lock = paths::open_plain(&fixture.0.join(".zxs/disk.toml"))?;
    lock.try_lock()?;
    assert!(inspect(&fixture.0, CONTAINER).is_err());
    assert!(prune(&fixture.0, CONTAINER, Some(3), false, Expected::None).is_err());
    drop(lock);
    assert!(inspect(&fixture.0, "/文档/文件.txt").is_err());
    assert!(inspect(&fixture.0, "../文件.txt").is_err());
    assert!(prune(&fixture.0, CONTAINER, Some(2), false, Expected::None).is_err());
    assert_eq!(inspect(&fixture.0, CONTAINER)?.versions, [1, 3, 8]);
    let staging = fixture.0.join(".zxs/staging");
    assert!(!staging.exists());
    let report = prune(&fixture.0, CONTAINER, Some(3), false, Expected::None)?;
    assert_eq!(report.removed, [1]);
    assert_eq!(report.retained, [3, 8]);
    assert_eq!(inspect(&fixture.0, CONTAINER)?.container_id, CONTAINER_ID);
    assert_eq!(fs::read_dir(staging)?.count(), 0);
    Ok(())
}

#[test]
fn renumber_keeps_retained_payloads_and_publishes_new_identity() -> Result<()> {
    let fixture = Fixture::new(&[1, 4, 8])?;
    let container = fixture.container();
    let old_inode = fs::metadata(container.join("v000008/文件.txt"))?.ino();
    let before = inspect(&fixture.0, CONTAINER)?;
    assert!(prune(&fixture.0, CONTAINER, Some(4), true, Expected::None).is_err());
    let output = prune(
        &fixture.0,
        CONTAINER,
        Some(4),
        true,
        Expected::Identity(&before.container_id),
    )?;
    assert_eq!(output.removed, [1]);
    assert_eq!(output.retained, [1, 2]);
    let now = inspect(&fixture.0, CONTAINER)?;
    assert_ne!(now.container_id, before.container_id);
    assert_eq!(
        output.container_id.as_deref(),
        Some(now.container_id.as_str())
    );
    assert_eq!(now.versions, [1, 2]);
    let newest = container.join("v000002/文件.txt");
    assert_eq!(fs::read(&newest)?, 8_u32.to_le_bytes());
    assert_eq!(fs::metadata(newest)?.ino(), old_inode);
    assert!(
        prune(
            &fixture.0,
            CONTAINER,
            Some(2),
            true,
            Expected::History(&before)
        )
        .is_err()
    );
    assert!(
        prune(
            &fixture.0,
            CONTAINER,
            Some(2),
            true,
            Expected::Identity(&before.container_id)
        )
        .is_err()
    );
    assert!(
        prune(&fixture.0, CONTAINER, None, true, Expected::None)?
            .container_id
            .is_none()
    );
    Ok(())
}

#[test]
fn missing_head_and_symlinked_container_leave_history_in_place() -> Result<()> {
    let fixture = Fixture::new(&[1, 4, 8])?;
    let alias = fixture.0.join("alias");
    symlink(fixture.container(), alias)?;
    assert!(prune(&fixture.0, "alias", Some(4), false, Expected::None).is_err());
    fs::remove_file(fixture.container().join("v000008/文件.txt"))?;
    assert!(prune(&fixture.0, CONTAINER, Some(4), false, Expected::None).is_err());
    assert!(fixture.container().join("v000001/文件.txt").is_file());
    assert!(fixture.container().join("v000004/文件.txt").is_file());
    Ok(())
}

#[test]
fn prune_rejects_a_same_size_corrupt_retained_payload() -> Result<()> {
    let fixture = Fixture::new(&[1, 4])?;
    let retained = fixture.container().join("v000004/文件.txt");
    fs::set_permissions(&retained, fs::Permissions::from_mode(0o600))?;
    fs::write(&retained, b"bad!")?;
    fs::set_permissions(&retained, fs::Permissions::from_mode(0o444))?;
    let before = inspect(&fixture.0, CONTAINER)?;
    let noop = prune(&fixture.0, CONTAINER, Some(1), false, Expected::None)?;
    assert_eq!(noop.removed, [0_u32; 0]);
    assert_eq!(noop.retained, before.versions);
    for renumber in [false, true] {
        let result = prune(
            &fixture.0,
            CONTAINER,
            Some(4),
            renumber,
            Expected::Identity(&before.container_id),
        );
        assert!(result.is_err());
        assert!(inspect(&fixture.0, CONTAINER)? == before);
        assert_eq!(
            fs::read(fixture.container().join("v000001/文件.txt"))?,
            1_u32.to_le_bytes()
        );
        assert!(!fixture.0.join(".zxs/staging").exists());
    }
    Ok(())
}

#[test]
fn failed_renumber_preparation_removes_only_its_staging() -> Result<()> {
    let fixture = Fixture::new(&[2, 4])?;
    let target = Target::open(&fixture.0, CONTAINER)?;
    let (container, mut versions) = target.history()?;
    fs::create_dir(&target.staging)?;
    let unrelated = target.staging.join("other");
    fs::write(&unrelated, b"pending data")?;
    let mappings = [
        Renumbered {
            old_version: 2,
            new_version: 1,
        },
        Renumbered {
            old_version: 4,
            new_version: 2,
        },
    ];
    fs::remove_file(fixture.container().join("v000004/文件.txt"))?;
    assert!(
        target
            .replace(&container, &mut versions, &mappings)
            .is_err()
    );
    assert_eq!(fs::read_dir(&target.staging)?.count(), 1);
    assert_eq!(fs::read(unrelated)?, b"pending data");
    assert_eq!(
        fs::read(fixture.container().join("v000002/文件.txt"))?,
        2_u32.to_le_bytes()
    );
    Ok(())
}

#[test]
fn pending_preparation_and_recycle_marker_refuse_prune() -> Result<()> {
    let fixture = Fixture::new(&[1, 2])?;
    let work = fixture.0.join(".zxs/prepare");
    fs::create_dir(&work)?;
    fs::write(work.join("pending.json"), b"{}")?;
    assert!(prune(&fixture.0, CONTAINER, Some(2), false, Expected::None).is_err());
    fs::remove_dir_all(work)?;
    let marker = fixture.0.join(".zxs/disk.toml");
    fs::remove_file(&marker)?;
    fs::write(marker, format!("kind = 'recycle'\ndisk_id = '{DISK_ID}'\n"))?;
    assert!(prune(&fixture.0, CONTAINER, Some(2), false, Expected::None).is_err());
    assert!(fixture.container().join("v000001/文件.txt").is_file());
    assert!(!fixture.0.join(".zxs/staging").exists());
    Ok(())
}
