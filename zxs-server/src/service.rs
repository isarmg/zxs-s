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
        Config, StageGuard, Store,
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
    freeze_jobs: Arc<Semaphore>,
    short_reads: Arc<Semaphore>,
    _disk_lock: File,
}

impl State {
    pub fn initialize(mut store: Store, mut config: Config, lock: File) -> Result<()> {
        store.extend_registrations(&mut config)?;
        store.bind_online(&config)?;
        let state = Self::open(store, config, lock, true)?;
        state.store.save_config(&state.config)
    }

    pub fn open(store: Store, config: Config, lock: File, rebuild: bool) -> Result<Self> {
        store.prepare()?;
        let db = open_index(&store, rebuild)?;
        Ok(Self {
            store,
            db,
            config,
            writes: Arc::default(),
            password_check: Arc::default(),
            sessions: Mutex::default(),
            needs_recovery: AtomicBool::new(false),
            transfers: Arc::new(Semaphore::new(8)),
            freeze_jobs: Arc::new(Semaphore::new(BLOCKING_THREADS / 2)),
            short_reads: Arc::new(Semaphore::new(4)),
            _disk_lock: lock,
        })
    }

    pub fn sync_disks(mut self) -> Result<bool> {
        if !self.store.extend_registrations(&mut self.config)? {
            return Ok(false);
        }
        self.store.bind_online(&self.config)?;
        self.store.prepare()?;
        drop(self.db);
        open_index(&self.store, true)?;
        self.store.save_config(&self.config)?;
        Ok(true)
    }

    pub async fn freeze_slot(&self) -> Result<OwnedSemaphorePermit> {
        Arc::clone(&self.freeze_jobs)
            .acquire_owned()
            .await
            .map_err(|_| Error::Recovery)
    }

    pub async fn transfer(&self, download_size: Option<u64>) -> Result<OwnedSemaphorePermit> {
        let permits = if download_size.is_some_and(|size| size <= 64 * 1024) {
            &self.short_reads
        } else {
            &self.transfers
        };
        Arc::clone(permits)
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
        self.db
            .detail(&container.id)?
            .filter(|detail| &detail.container == container)
            .ok_or_else(|| Error::Conflict("container changed during storage preparation".into()))
    }

    fn mark_on_error<T>(&self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.needs_recovery.store(true, Ordering::Release);
        }
        result
    }

    fn lock_resources(&self, resources: &[Resource<'_>]) -> Result<ResourceGuard<'_>> {
        let mut ancestors = Vec::new();
        loop {
            let keys = resources
                .iter()
                .copied()
                .chain(ancestors.iter().map(Resource::Path));
            let guard = self.writes.lock(keys)?;
            self.healthy()?;
            // Two independent files may both need to create the same absent directory.
            let previous = ancestors.len();
            for resource in resources {
                if let Resource::Target(path) = resource
                    && let Some(missing) = self.db.missing_parent(path)?
                    && !ancestors.contains(&missing)
                {
                    ancestors.push(missing);
                }
            }
            if ancestors.len() == previous {
                return Ok(guard);
            }
            // Reacquire the whole set together; never wait with a partial set held.
        }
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
        let (value, (), guard) = self.lock_at(lookup, location, |folder, name| {
            let path = folder.child(name.as_str())?;
            let guard = self.lock_resources(&[Resource::Container(id), Resource::Path(&path)])?;
            Ok(((), guard))
        })?;
        Ok((value, guard))
    }

    fn lock_at<'state, T, Plan>(
        &'state self,
        lookup: impl Fn() -> Result<T>,
        location: impl Fn(&T) -> (&FolderPath, &FileName),
        acquire: impl Fn(&FolderPath, &FileName) -> Result<(Plan, ResourceGuard<'state>)>,
    ) -> Result<(T, Plan, ResourceGuard<'state>)> {
        self.healthy()?;
        let mut before = lookup()?;
        loop {
            let (folder, name) = location(&before);
            let (plan, guard) = acquire(folder, name)?;
            let current = lookup()?;
            if location(&current) == (folder, name) {
                return Ok((current, plan, guard));
            }
            before = current;
        }
    }

    fn container(&self, id: &ContainerId) -> Result<Container> {
        self.db
            .container(id)?
            .ok_or(Error::Missing("container not found"))
    }

    fn available(
        &self,
        target: (&FolderPath, &FileName),
        previous: Option<&Container>,
        require_folder: bool,
    ) -> Result<()> {
        self.store.paths.data_disk(target.0)?;
        let missing = self.db.check_container(
            target,
            previous.map(|container| &container.id),
            require_folder,
        )?;
        if require_folder {
            self.store.require_folder_on_disk(target.0)?;
        }
        if previous.is_none_or(|container| (&container.folder, &container.name) != target) {
            self.store
                .require_vacant_target(&target.0.child(target.1.as_str())?, missing.as_ref())?;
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

fn open_index(store: &Store, rebuild: bool) -> Result<Db> {
    let recover = || {
        let (db, missing) = Db::open(&store.paths.index())?;
        publication::recover(store, &db, rebuild || missing, !missing)?;
        Ok(db)
    };
    match recover() {
        Err(Error::Index(rusqlite::Error::SqliteFailure(error, _)))
            if matches!(
                error.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            tracing::warn!(%error, "rebuilding corrupt index from disk");
            store.discard_index()?;
            recover()
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, net::SocketAddr, os::unix::fs::FileExt, path::Path};

    use crate::test_support::{TestDir, prepare_disk};

    use super::{Config, Db, Error, FolderPath, Result, State, open_index};

    #[test]
    fn rebuilding_replaces_a_corrupt_disposable_index() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        fs::write(store.paths.index(), b"corrupt index\n".repeat(128))?;
        assert!(open_index(&store, true)?.has_folder(&FolderPath::parse("/disk1")?)?);
        Ok(())
    }

    #[test]
    fn rebuilding_repairs_corruption_detected_after_opening_the_index() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let folder = FolderPath::parse("/disk1/example")?;
        fs::create_dir(store.paths.folder(&folder))?;
        assert!(open_index(&store, true)?.has_folder(&folder)?);

        let index = store.paths.index();
        damage_folder_index(&index)?;
        let (db, _) = Db::open(&index)?;
        assert!(matches!(db.rebuild(None, |_| Ok(())), Err(Error::Index(_))));
        drop(db);
        assert!(open_index(&store, true)?.has_folder(&folder)?);
        Ok(())
    }

    #[test]
    fn syncing_disks_rebuilds_a_partially_corrupt_index() -> Result<()> {
        let root = TestDir::create()?;
        let store = root.store()?;
        let config = Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            recycle_dir: store.paths.recycle.clone(),
            password_hash: String::new(),
            data_disks: store.paths.data_disks.clone(),
            recycle_disks: store.paths.recycle_disks.clone(),
        };
        let existing = FolderPath::parse("/disk1/existing")?;
        fs::create_dir(store.paths.folder(&existing))?;
        open_index(&store, true)?;
        damage_folder_index(&store.paths.index())?;

        let added = FolderPath::parse("/disk2/added")?;
        prepare_disk(&store.paths.data.join("disk2"), "data", 3)?;
        fs::create_dir(store.paths.folder(&added))?;
        let state = State::open(store.clone(), config, store.lock()?, false)?;
        assert!(state.sync_disks()?);
        assert_eq!(store.config()?.data_disks[1].name.as_str(), "disk2");
        let (db, _) = Db::open(&store.paths.index())?;
        assert!(db.has_folder(&existing)?);
        assert!(db.has_folder(&added)?);
        Ok(())
    }

    fn damage_folder_index(index: &Path) -> Result<()> {
        let connection = rusqlite::Connection::open(index)?;
        let page_size: u64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let page: u64 = connection.query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name='folder_parent'",
            [],
            |row| row.get(0),
        )?;
        drop(connection);
        fs::OpenOptions::new()
            .write(true)
            .open(index)?
            .write_all_at(&[0], (page - 1) * page_size)?;
        Ok(())
    }
}
