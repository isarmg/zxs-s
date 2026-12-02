use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::layout::{
    TempDir, create_private, if_present, open_lock, parent, read_small, sync_parent,
};
use crate::{
    domain::{Error, METADATA_LIMIT, Result, invalid},
    transport::Remote,
};

const PROFILE: &str = "profile.json";

#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub endpoint: String,
    password: String,
}

impl Profile {
    /// # Errors
    ///
    /// Returns an error if the origin, password, or local profile cannot be used.
    pub fn login(endpoint: &str, password: &str) -> Result<(Self, Remote)> {
        let (profile, remote) = Self::prepare_login(endpoint, password)?;
        profile.save_login(&remote).inspect_err(|_| {
            let _ = remote.logout();
        })?;
        Ok((profile, remote))
    }

    /// Authenticates without writing the profile or attaching its rejection observer.
    /// # Errors
    /// Returns an error if the server origin or credentials cannot be used.
    pub fn prepare_login(endpoint: &str, password: &str) -> Result<(Self, Remote)> {
        let remote = Remote::connect(endpoint)?;
        remote.use_password(password.into())?;
        remote.authenticate()?;
        let profile = Self {
            endpoint: remote.endpoint().into(),
            password: password.into(),
        };
        Ok((profile, remote))
    }

    /// Saves this profile and attaches its observer to the paired authenticated remote.
    /// # Errors
    /// Returns an error if the profile or observer cannot be installed.
    pub fn save_login(&self, remote: &Remote) -> Result<()> {
        let dir = writable_directory()?;
        {
            let _lock = profile_lock(&dir)?;
            save_metadata(&dir, PROFILE, self)?;
        }
        self.observe(remote)
    }

    /// # Errors
    ///
    /// Returns an error if the local profile cannot be read or decoded.
    pub fn load() -> Result<Option<Self>> {
        load_metadata(&directory()?.join(PROFILE))
    }

    /// # Errors
    ///
    /// Returns an error if the configured server origin cannot be resolved or used.
    pub fn remote(&self) -> Result<Remote> {
        let remote = Remote::connect(&self.endpoint)?;
        remote.use_password(self.password.clone())?;
        self.observe(&remote)?;
        Ok(remote)
    }

    fn observe(&self, remote: &Remote) -> Result<()> {
        let current = self.clone();
        remote.on_password_rejected(Arc::new(move || current.clear()))
    }

    /// # Errors
    /// Returns an error if the current credentials cannot be checked or removed.
    pub fn clear(&self) -> Result<()> {
        self.clear_in(&directory()?)
    }

    fn clear_in(&self, dir: &Path) -> Result<()> {
        let _lock = match profile_lock(dir) {
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let path = dir.join(PROFILE);
        if load_metadata(&path)?.as_ref() == Some(self)
            && if_present(fs::remove_file(&path))?.is_some()
        {
            sync_parent(&path)?;
        }
        Ok(())
    }
}

// Lock a stable sibling: replacing or unlinking the profile changes its inode.
fn profile_lock(dir: &Path) -> Result<fs::File> {
    let lock = open_lock(&dir.join(".profile.lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn load_metadata<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_small(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(in crate::store) fn save_metadata(
    dir: &Path,
    name: &str,
    value: &impl Serialize,
) -> Result<()> {
    let metadata = serde_json::to_vec(value)?;
    if metadata.len() > METADATA_LIMIT {
        return Err(invalid("local configuration exceeds 1 MiB"));
    }
    let stage = TempDir::create(dir)?;
    let path = stage.child(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(&metadata)?;
    file.sync_all()?;
    drop(file);
    let destination = dir.join(name);
    fs::rename(path, &destination)?;
    sync_parent(&destination)
}

pub(super) fn writable_directory() -> Result<PathBuf> {
    let dir = directory()?;
    fs::create_dir_all(parent(&dir)?)?;
    create_private(&dir)?;
    Ok(dir)
}

pub(in crate::store) fn directory() -> Result<PathBuf> {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = PATH.get() {
        return Ok(path.clone());
    }
    let path = absolute_config_path()?;
    Ok(PATH.get_or_init(|| path).clone())
}

fn absolute_config_path() -> Result<PathBuf> {
    let path = std::path::absolute(config_path()?)?;
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => {
                let suffix = path
                    .strip_prefix(ancestor)
                    .map_err(|error| invalid(error.to_string()))?;
                return Ok(resolved.join(suffix));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

fn config_path() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("ZXS_CONFIG_DIR") {
        return Ok(dir.into());
    }
    if cfg!(windows) {
        return env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("ZXS"))
            .ok_or_else(|| invalid("APPDATA is unavailable; set ZXS_CONFIG_DIR"));
    }
    if !cfg!(target_os = "macos")
        && let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|dir| Path::new(dir).is_absolute())
    {
        return Ok(PathBuf::from(dir).join("zxs"));
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or_else(|| invalid("set ZXS_CONFIG_DIR"))?);
    Ok(home.join(if cfg!(target_os = "macos") {
        "Library/Application Support/ZXS"
    } else {
        ".config/zxs"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Barrier, mpsc},
        thread,
        time::Duration,
    };

    #[cfg(target_os = "linux")]
    #[test]
    fn reading_profile_or_workspace_index_rejects_a_fifo_without_a_writer() -> Result<()> {
        use crate::store::db::Db;
        use rustix::fs::{CWD, Mode, mkfifoat};

        let temp = TempDir::create(&env::temp_dir())?;
        let path = temp.child(PROFILE);
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send([
                load_metadata::<Profile>(&path).map(drop),
                Db::read_only(&path).map(drop),
            ]);
        });
        let results = receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        for result in results {
            assert!(
                matches!(result, Err(Error::Invalid(message)) if message.contains("regular file"))
            );
        }
        Ok(())
    }

    #[test]
    fn a_rejected_login_waits_for_the_profile_writer_and_preserves_its_replacement() -> Result<()> {
        let temp = TempDir::create(&std::env::temp_dir())?;
        let dir = temp.child("config");
        create_private(&dir)?;
        let old = Profile {
            endpoint: "http://localhost".into(),
            password: "old".into(),
        };
        let new = Profile {
            password: "new".into(),
            ..old.clone()
        };
        let lock = profile_lock(&dir)?;
        save_metadata(&dir, PROFILE, &old)?;
        let started = Barrier::new(2);
        let (cleared, done) = mpsc::channel();
        thread::scope(|scope| -> Result<()> {
            scope.spawn(|| {
                started.wait();
                let _ = cleared.send(old.clear_in(&dir));
            });
            started.wait();
            assert!(matches!(
                done.recv_timeout(Duration::from_millis(150)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            save_metadata(&dir, PROFILE, &new)?;
            drop(lock);
            done.recv_timeout(Duration::from_secs(5))
                .map_err(io::Error::other)??;
            Ok(())
        })?;
        assert!(load_metadata::<Profile>(&dir.join(PROFILE))?.as_ref() == Some(&new));
        new.clear_in(&dir)?;
        assert!(load_metadata::<Profile>(&dir.join(PROFILE))?.is_none());
        Ok(())
    }
}
