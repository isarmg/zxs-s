use std::{
    fs,
    io::{self, Read},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use crate::{
    domain::Result,
    store::{Config, DiskKind, Layout, Store},
};

pub struct TestDir(pub PathBuf);

impl TestDir {
    pub fn create() -> io::Result<Self> {
        let mut nonce = [0; 8];
        fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let path =
            std::env::temp_dir().join(format!("zxs-test-{:016x}", u64::from_le_bytes(nonce)));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    pub fn store(&self) -> Result<Store> {
        let data = self.0.join("data");
        let recycle = self.0.join("recycle");
        prepare_disk(&data.join("disk1"), "data", 1)?;
        prepare_disk(&recycle.join("rec1"), "recycle", 2)?;
        let mut store = Store {
            paths: Layout::new(data, recycle),
        };
        fs::create_dir(store.paths.system())?;
        store.paths.data_disks = store.register_disks(DiskKind::Data, &[])?;
        store.paths.recycle_disks = store.register_disks(DiskKind::Recycle, &[])?;
        store.prepare()?;
        Ok(store)
    }

    /// A configuration matching `store`, listening on an ephemeral loopback port.
    pub fn config(store: &Store) -> Config {
        Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            recycle_dir: store.paths.recycle.clone(),
            password_hash: String::new(),
            data_disks: store.paths.data_disks.clone(),
            recycle_disks: store.paths.recycle_disks.clone(),
        }
    }
}

pub fn prepare_disk(path: &Path, kind: &str, id: u32) -> io::Result<()> {
    let system = path.join(".zxs");
    fs::create_dir_all(&system)?;
    fs::write(
        system.join("disk.toml"),
        format!("kind = {kind:?}\ndisk_id = \"{id:032x}\"\n"),
    )
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
