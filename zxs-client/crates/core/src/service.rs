mod browse;
mod bundle_workspace;
mod catalog;
mod checkout;
mod commit;
mod inspect;
mod relocate;
mod sync;
#[cfg(test)]
mod tests;
mod tracking;

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use crate::{
    domain::{
        Commit, Container, ContainerId, EntryKind, Error, FileName, FileState, FolderPath,
        InterruptedCheckout, LocalPath, NewContainer, Result, Snapshot, Status, Track, VersionNum,
        invalid,
    },
    store::{
        db::Db,
        layout::{Layout, kind},
    },
    transport::Remote,
    zip_bundle,
};

pub use crate::zip_bundle::Checkout;
pub use catalog::Catalog;
pub use checkout::{CheckoutRequest, CheckoutResult};
pub use commit::{CommitOutcome, CommitRequest, ConflictChoice};
use inspect::local_state;
pub use sync::{SyncReport, TreeReport};

fn occupied_path(path: &Path) -> Error {
    Error::LocalConflict(format!("本地目标已被占用 {}", path.display()))
}

pub struct Workspace {
    layout: Layout,
    db: Db,
    _lock: Option<File>,
}

impl Workspace {
    /// # Errors
    ///
    /// Returns an error if the workspace cannot be opened or is locked by another operation.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let (layout, lock) = Layout::open(root.as_ref())?;
        let db = Db::open(&Layout::index_at(&layout.root))?;
        Ok(Self {
            layout,
            db,
            _lock: Some(lock),
        })
    }

    /// # Errors
    ///
    /// Returns an error if the root is inaccessible or the path escapes it or uses a symbolic link.
    pub fn local_path(root: &Path, path: &Path) -> Result<PathBuf> {
        let layout = Layout::new(root)?;
        layout.path(&layout.local(path)?)
    }

    fn check_local_target(
        &self,
        candidate: &LocalPath,
        except: Option<&ContainerId>,
    ) -> Result<()> {
        if let Some(existing) = self.db.overlapping_path(candidate, except)? {
            return Err(Error::LocalConflict(format!(
                "local path overlaps tracked entry {}",
                existing.as_str()
            )));
        }
        Ok(())
    }

    // Only call this with a container returned by the authenticated server.
    fn bind_container(
        &self,
        remote: &Remote,
        container: &Container,
        (track, checkout): (Option<&mut Track>, Option<&mut InterruptedCheckout>),
    ) -> Result<()> {
        let endpoint = remote.endpoint();
        if track
            .as_ref()
            .is_some_and(|track| track.endpoint != endpoint || track.remote_missing)
            || checkout
                .as_ref()
                .is_some_and(|checkout| checkout.endpoint != endpoint || checkout.remote_missing)
        {
            self.db.bind_container(&container.container_id, endpoint)?;
            if let Some(track) = track {
                track.endpoint = endpoint.into();
                track.remote_missing = false;
            }
            if let Some(checkout) = checkout {
                checkout.endpoint = endpoint.into();
                checkout.remote_missing = false;
            }
        }
        Ok(())
    }

    fn tracked_container(&self, remote: &Remote, track: &mut Track) -> Result<Container> {
        let summary = remote.summary(&track.container_id);
        self.bind_tracked_summary(remote, track, summary)
    }

    fn bind_tracked_summary(
        &self,
        remote: &Remote,
        track: &mut Track,
        summary: Result<Container>,
    ) -> Result<Container> {
        match summary {
            Ok(container) => {
                self.bind_container(remote, &container, (Some(track), None))?;
                Ok(container)
            }
            Err(Error::Remote { status: 404, .. }) if track.endpoint != remote.endpoint() => {
                Err(Error::LocalConflict(format!(
                    "本地路径关联 {}，当前服务器没有对应的文件容器",
                    track.endpoint
                )))
            }
            Err(error) => Err(error),
        }
    }
}
