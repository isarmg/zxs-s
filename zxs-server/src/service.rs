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

pub fn sync_disks(mut store: Store, mut config: Config, _lock: File) -> Result<bool> {
    let added = store.extend_registrations(&mut config)?;
    store.bind_online(&config)?;
    let _data_disk_locks = store.lock_data_disks()?;
    load_index(&store)?;
    if added {
        store.save_config(&config)?;
    }
    Ok(added)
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
        match self.db.require_parent(folder) {
            Ok(()) => self.store.require_folder_on_disk(folder),
            Err(Error::Missing(_)) => {
                // A missing suffix can sit below an unindexed container, file or physical alias.
                for path in std::iter::successors(Some(folder.clone()), FolderPath::parent) {
                    match self.store.require_folder_on_disk(&path) {
                        Ok(()) if self.db.has_folder(&path)? => break,
                        Ok(()) => {
                            return Err(Error::TargetOccupied(format!(
                                "target folder already exists on disk: {path}"
                            )));
                        }
                        Err(Error::Missing(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(Error::Missing("folder not found"))
            }
            Err(error) => Err(error),
        }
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

fn load_index(store: &Store) -> Result<Db> {
    store.sync_online_disks()?;
    store.prepare()?;
    let db = maintenance::rebuild(store)?;
    store.clean_stages()?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::test_support::{TestDir, prepare_disk};

    use super::{Error, FolderPath, Result, load_index, sync_disks};

    #[test]
    fn history_preparation_preserves_path_version_and_missing_errors() -> Result<()> {
        use super::{FileName, NewContainer, NewVersion, State, UploadHeaders, UploadIntent};

        let root = TestDir::create()?;
        let store = root.store()?;
        let state = State::open(store.clone(), TestDir::config(&store), store.lock()?)?;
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
        assert!(!previous.has_folder(&folder)?);

        fs::create_dir(store.paths.folder(&folder))?;
        let current = load_index(&store)?;
        assert!(current.has_folder(&folder)?);
        assert!(!previous.has_folder(&folder)?);
        assert!(!store.paths.system().join("index.sqlite").exists());
        Ok(())
    }

    #[test]
    fn syncing_disks_validates_new_content_before_saving_registrations() -> Result<()> {
        let root = TestDir::create()?;
        let mut store = root.store()?;
        let config = TestDir::config(&store);
        store.save_config(&config)?;

        let added = FolderPath::parse("/disk2/added")?;
        prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
        let path = store.paths.folder(&added);
        fs::write(&path, b"unexpected file")?;
        assert!(sync_disks(store.clone(), config.clone(), store.lock()?).is_err());
        assert_eq!(store.config()?.data_disks, config.data_disks);

        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        assert!(sync_disks(store.clone(), config, store.lock()?)?);
        let saved = store.config()?;
        assert_eq!(saved.data_disks[1].name.as_str(), "disk2");
        store.bind_online(&saved)?;
        assert!(load_index(&store)?.has_folder(&added)?);
        Ok(())
    }
}
