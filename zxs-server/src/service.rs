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
        Filter, FolderPath, NewContainer, NewVersion, Patch, RecycleFilter, RecycleId, RecycleInfo,
        RecyclePage, Recycled, Restore, Result, SessionToken, TxId, Version, VersionNum, invalid,
        sort_tags,
    },
    store::{
        Config, StageGuard, Store, Tree,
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
    writes: Arc<writes::Writes>,
    password_check: Arc<tokio::sync::Mutex<()>>,
    sessions: Mutex<HashSet<blake3::Hash>>,
    needs_recovery: AtomicBool,
    transfers: Arc<Semaphore>,
    short_reads: Arc<Semaphore>,
    _disk_lock: File,
}

impl State {
    pub fn open(store: Store, config: Config, lock: File) -> Result<Self> {
        let db = load_index(&store)?;
        Ok(Self {
            store,
            db,
            config,
            writes: Arc::default(),
            password_check: Arc::default(),
            sessions: Mutex::default(),
            needs_recovery: AtomicBool::new(false),
            transfers: Arc::new(Semaphore::new(8)),
            short_reads: Arc::new(Semaphore::new(4)),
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
        self.lock_at(lookup, location, |folder, name| {
            let path = folder.child(name)?;
            self.lock_resources(&[Resource::Container(id), Resource::Path(&path)])
        })
    }

    fn lock_at<'state, T>(
        &'state self,
        lookup: impl Fn() -> Result<T>,
        location: impl Fn(&T) -> (&FolderPath, &FileName),
        acquire: impl Fn(&FolderPath, &FileName) -> Result<ResourceGuard<'state>>,
    ) -> Result<(T, ResourceGuard<'state>)> {
        self.healthy()?;
        let mut before = lookup()?;
        loop {
            let (folder, name) = location(&before);
            let guard = acquire(folder, name)?;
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

    fn available(
        &self,
        target: (&FolderPath, &FileName),
        previous: Option<&Container>,
    ) -> Result<()> {
        self.require_parent(target.0)?;
        self.db
            .check_container(target, previous.map(|container| &container.id))?;
        if previous.is_none_or(|container| (&container.folder, &container.name) != target) {
            self.store
                .require_vacant_target(&target.0.child(target.1)?)?;
        }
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

pub fn initialize_index(store: &Store, tree: &Tree) -> Result<()> {
    store.prepare()?;
    maintenance::build_index(store, tree, &[]).map(drop)
}

pub fn load_index(store: &Store) -> Result<Db> {
    store.prepare()?;
    let pending = publication::recover(store)?;
    let db = maintenance::build_index(store, &store.live_tree()?, &pending)?;
    store.clean_stages()?;
    Ok(db)
}
