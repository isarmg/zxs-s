use std::{
    fs,
    io::{self, Read},
    net::SocketAddr,
    path::PathBuf,
};

use crate::{
    domain::Result,
    store::{Config, Layout, Store},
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
        fs::create_dir_all(data.join("disk1"))?;
        let store = Store {
            paths: Layout { data },
        };
        store.initialize_system()?;
        fs::create_dir(store.paths.recycle())?;
        store.prepare()?;
        Ok(store)
    }

    /// A configuration matching `store`, listening on an ephemeral loopback port.
    pub fn config() -> Config {
        Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            password_hash: String::new(),
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
