mod auth;
mod changes;
mod folders;
mod maintenance;
mod publication;
mod uploads;
mod writes;

use std::{
    collections::HashSet,
    fs::File,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    domain::{
        Blake3Hash, Change, Commit, Container, ContainerId, ContainerPage, Detail, Error, FileName,
        Filter, FolderPath, NewContainer, NewVersion, RecycleFilter, RecycleId, RecycleInfo,
        RecyclePage, Recycled, Restore, Result, SessionToken, TxId, Version, VersionNum, invalid,
        sort_tags,
    },
    store::{
        Config, DiskKind, StageGuard, Store,
        db::{self, Db},
    },
};

pub use auth::password_hash;
pub use maintenance::verify;
pub use uploads::{UploadHeaders, UploadIntent};
use writes::{Resource, ResourceGuard};

pub const BLOCKING_THREADS: usize = 32;

pub struct State {
    store: Store,
    db: Db,
    config: Config,
    writes: writes::Writes,
    password_check: Arc<tokio::sync::Mutex<()>>,
    sessions: Mutex<HashSet<blake3::Hash>>,
    needs_recovery: AtomicBool,
    transfers: Arc<Semaphore>,
    short_reads: Arc<Semaphore>,
    _data_disk_locks: Vec<File>,
    _disk_lock: File,
}

impl State {
    pub fn open(store: Store, config: Config, lock: File) -> Result<Self> {
        let data_disk_locks = store.lock_data_disks()?;
        let db = load_index(&store)?;
        Ok(Self {
            store,
            db,
            config,
            writes: writes::Writes::default(),
            password_check: Arc::default(),
            sessions: Mutex::default(),
            needs_recovery: AtomicBool::new(false),
            transfers: Arc::new(Semaphore::new(8)),
            short_reads: Arc::new(Semaphore::new(4)),
            _data_disk_locks: data_disk_locks,
            _disk_lock: lock,
        })
    }

    pub fn transfer_slots(&self, download_size: Option<u64>) -> Arc<Semaphore> {
        let permits = if download_size.is_some_and(|size| size <= 64 * 1024) {
            &self.short_reads
        } else {
            &self.transfers
        };
        Arc::clone(permits)
    }

    pub async fn transfer(&self, download_size: Option<u64>) -> Result<OwnedSemaphorePermit> {
        self.transfer_slots(download_size)
            .acquire_owned()
            .await
            .map_err(|_| Error::Recovery)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn healthy(&self) -> Result<()> {
        if self.needs_recovery.load(Ordering::Acquire) {
            Err(Error::Recovery)
        } else {
            Ok(())
        }
    }

    fn indexed_history(&self, container: &Container) -> Result<Detail> {
        let detail = self
            .db
            .detail(&container.id)?
            .ok_or(Error::Missing("container not found"))?;
        compare_snapshot(
            container,
            &detail.container,
            "container changed during storage preparation",
        )?;
        Ok(detail)
    }

    fn check_snapshot(&self, previous: &Container, message: &str) -> Result<()> {
        compare_snapshot(previous, &self.container(&previous.id)?, message)
    }

    fn lock_resources(&self, resources: &[Resource<'_>]) -> Result<ResourceGuard<'_>> {
        let guard = self.writes.lock(resources.iter().copied())?;
        self.healthy()?;
        Ok(guard)
    }

    fn locked_container(&self, id: &ContainerId) -> Result<(Container, ResourceGuard<'_>)> {
        self.lock_location(id, || self.container(id), |c| (&c.folder, &c.name))
    }

    fn lock_location<T>(
        &self,
        id: &ContainerId,
        lookup: impl Fn() -> Result<T>,
        location: impl Fn(&T) -> (&FolderPath, &FileName),
    ) -> Result<(T, ResourceGuard<'_>)> {
        self.healthy()?;
        let mut before = lookup()?;
        loop {
            let (folder, name) = location(&before);
            let path = folder.child(name)?;
            let guard = self.lock_resources(&[Resource::Container(id), Resource::Path(&path)])?;
            let current = lookup()?;
            if location(&current) == (folder, name) {
                return Ok((current, guard));
            }
            before = current;
        }
    }

    fn container(&self, id: &ContainerId) -> Result<Container> {
        self.db
            .container(id)?
            .ok_or(Error::Missing("container not found"))
    }

    fn require_parent(&self, folder: &FolderPath) -> Result<()> {
        let disk = self.store.paths.data_disk(folder)?;
        self.store.require_disk(DiskKind::Data, &disk)?;
        self.db.require_parent(folder)?;
        self.store.require_folder_on_disk(folder)
    }

    fn require_vacant_container(&self, path: &FolderPath) -> Result<()> {
        self.require_parent(&path.parent().ok_or(Error::Recovery)?)?;
        self.db.check_container(path)?;
        self.store.require_vacant_target(path)
    }
}

fn compare_snapshot(previous: &Container, current: &Container, message: &str) -> Result<()> {
    if current.folder != previous.folder || current.name != previous.name {
        Err(Error::PathChanged(message.into()))
    } else if current.latest_version != previous.latest_version {
        Err(Error::VersionChanged(message.into()))
    } else if current != previous {
        Err(Error::Conflict(message.into()))
    } else {
        Ok(())
    }
}

fn elapsed() -> std::time::Duration {
    std::time::UNIX_EPOCH.elapsed().unwrap_or_default()
}

fn now() -> u64 {
    elapsed().as_secs()
}

fn new_tx_id() -> Result<TxId> {
    TxId::parse(hex(random::<16>()?))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| Error::Config(format!("OS random source: {error}")))?;
    Ok(bytes)
}

fn hex<const N: usize>(bytes: [u8; N]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(2 * N);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn new_container_id() -> Result<ContainerId> {
    let mut bytes = random::<16>()?;
    let milliseconds = elapsed().as_millis();
    bytes[..6].copy_from_slice(&milliseconds.to_be_bytes()[10..]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    ContainerId::parse(hex(bytes))
}

// Only the benchmark build reads the clock. Normal release builds fold all samples to zero.
fn benchmark_clock() -> impl Fn() -> u128 {
    let start = cfg!(feature = "perf-timings").then(std::time::Instant::now);
    move || start.map_or(0, |instant| instant.elapsed().as_nanos())
}

fn load_index(store: &Store) -> Result<Db> {
    let elapsed = benchmark_clock();
    store.sync_online_disks()?;
    let syncfs_ns = elapsed();
    let db = maintenance::rebuild(store)?;
    let ready = elapsed();
    store.reset_staging()?;
    if cfg!(feature = "perf-timings") {
        let load_ns = elapsed();
        tracing::info!(
            syncfs_ns,
            staging_ns = load_ns - ready,
            load_ns,
            "zxs-startup"
        );
    }
    Ok(db)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::test_support::{TestDir, prepare_disk};

    use super::{Error, FolderPath, Result, load_index};

    #[test]
    fn history_preparation_preserves_path_version_and_missing_errors() -> Result<()> {
        use super::{FileName, NewContainer, NewVersion, State, UploadHeaders, UploadIntent};

        let root = TestDir::create()?;
        let store = root.store()?;
        let state = State::open(store.clone(), TestDir::config(), store.lock()?)?;
        let upload = |intent| -> Result<_> {
            let upload = state.begin_upload(
                &intent,
                UploadHeaders {
                    size: 0,
                    expected: None,
                },
            )?;
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            drop(sender);
            let hash = upload.receive(receiver)?;
            Ok(state.finish_upload(*upload, hash)?.container)
        };
        let original = upload(UploadIntent::Create(NewContainer {
            folder: FolderPath::parse("/disk1")?,
            name: FileName::parse("before.txt")?,
            tags: Vec::new(),
        }))?;
        let moved = state.move_container(
            &original.id,
            &crate::domain::FolderMove {
                from: original.folder.child(&original.name)?,
                to: FolderPath::parse("/disk1/after.txt")?,
            },
        )?;
        assert!(matches!(
            state.indexed_history(&original),
            Err(Error::PathChanged(_))
        ));
        let latest = upload(UploadIntent::Append(
            moved.id.clone(),
            NewVersion {
                expected_version: moved.latest_version,
                expected_path: moved.folder.child(&moved.name)?,
            },
        ))?;
        assert!(matches!(
            state.indexed_history(&moved),
            Err(Error::VersionChanged(_))
        ));
        state.recycle(&latest.id, None, None)?;
        assert!(matches!(
            state.indexed_history(&latest),
            Err(Error::Missing(_))
        ));
        Ok(())
    }

    #[test]
    fn startup_rebuilds_the_catalog_from_online_directories() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let folder = FolderPath::parse("/disk1/example")?;
        let previous = load_index(&store)?;
        assert!(!previous.folder_slot(&folder)?);

        fs::create_dir(store.paths.folder(&folder))?;
        let current = load_index(&store)?;
        assert!(current.folder_slot(&folder)?);
        assert!(!previous.folder_slot(&folder)?);
        assert!(!store.paths.system().join("index.sqlite").exists());
        Ok(())
    }

    #[test]
    fn startup_validates_newly_discovered_content_without_changing_config() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        let config = TestDir::config();
        store.save_config(&config)?;
        let saved = fs::read(store.paths.config())?;

        let added = FolderPath::parse("/disk2/added")?;
        prepare_disk(&store.paths.root.join("disk2"), "data", 3)?;
        let path = store.paths.folder(&added);
        fs::write(&path, b"unexpected file")?;
        let residue = store.paths.root.join("disk1/.zxs/staging/previous.tmp");
        let new_staging = store.paths.root.join("disk2/.zxs/staging");
        fs::write(&residue, b"unpublished")?;
        store.discover_disks()?;
        assert!(load_index(&store).is_err());
        assert!(residue.is_file());
        assert!(!new_staging.exists());
        assert_eq!(fs::read(store.paths.config())?, saved);

        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        assert!(load_index(&store)?.folder_slot(&added)?);
        assert!(!residue.exists());
        assert!(new_staging.is_dir());
        assert_eq!(fs::read(store.paths.config())?, saved);
        Ok(())
    }

    #[test]
    fn startup_rejects_a_linked_staging_directory() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let staging = store.paths.root.join("disk1/.zxs/staging");
        let outside = root.0.join("outside");
        fs::create_dir(&outside)?;
        let unrelated = outside.join("unrelated.tmp");
        fs::write(&unrelated, b"outside storage")?;
        fs::remove_dir(&staging)?;
        std::os::unix::fs::symlink(&outside, &staging)?;
        assert!(load_index(&store).is_err());
        assert_eq!(fs::read(&unrelated)?, b"outside storage");
        Ok(())
    }
}
