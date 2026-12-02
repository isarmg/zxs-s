mod transfer;

use tokio::sync::mpsc::Receiver;

use super::{
    Blake3Hash, Change, Commit, Container, ContainerId, Error, NewContainer, NewVersion, Resource,
    Result, StageGuard, State, TxId, Version, VersionNum, new_container_id, new_tx_id, now,
    sort_tags, writes::WritePermit,
};
use crate::store::Layout;

pub enum UploadIntent {
    Create(NewContainer),
    Append(ContainerId, NewVersion),
}

pub struct UploadHeaders {
    pub size: u64,
    /// The client's claimed payload hash, checked once the body has been received.
    pub expected: Option<Blake3Hash>,
}

/// What the publication re-checks: the folder requirement of a new container,
/// or the version an append was based on.
enum Base {
    Create(bool),
    Append(VersionNum),
}

pub struct Upload {
    tx_id: TxId,
    headers: UploadHeaders,
    container: Container,
    next: VersionNum,
    base: Base,
    // Release the path before cleaning up an unpublished upload.
    write: WritePermit,
    staging: StageGuard,
}

impl State {
    pub fn begin_upload(
        &self,
        intent: &UploadIntent,
        headers: UploadHeaders,
    ) -> Result<Box<Upload>> {
        let tx_id = new_tx_id()?;
        let (container, path, base, next, guard) = match intent {
            UploadIntent::Create(params) => {
                let path = params.folder.child(params.name.as_str())?;
                let guard = self.lock_resources(&[Resource::Target(&path)])?;
                let container = self.prepare_new(params.clone())?;
                let base = Base::Create(params.require_folder);
                (container, path, base, VersionNum::FIRST, guard)
            }
            UploadIntent::Append(id, params) => {
                let (container, guard) = self.locked_container(id)?;
                let path = container.folder.child(container.name.as_str())?;
                if let Some(expected) = &params.expected_path
                    && expected != &path
                {
                    return Err(Error::PathChanged(format!(
                        "container moved or was renamed before upload from {expected} to {path}"
                    )));
                }
                check_expected(container.latest_version, params.expected_version)?;
                let next = container.latest_version.next()?;
                (
                    container,
                    path,
                    Base::Append(params.expected_version),
                    next,
                    guard,
                )
            }
        };
        let write = self.writes.admit(&tx_id, &[&path])?;
        drop(guard);
        let disk = self.store.paths.data_disk(&container.folder)?;
        let staging = self.store.stage(&disk, &tx_id)?;
        staging.create_version_dir(next)?;
        Ok(Box::new(Upload {
            tx_id,
            headers,
            container,
            next,
            base,
            write,
            staging,
        }))
    }

    fn prepare_new(&self, params: NewContainer) -> Result<Container> {
        self.available((&params.folder, &params.name), None, params.require_folder)?;
        let created_at = now();
        Ok(Container {
            id: new_container_id()?,
            folder: params.folder,
            name: params.name,
            tags: sort_tags(params.tags),
            latest_version: VersionNum::FIRST,
            latest_blake3: None,
            created_at,
            updated_at: created_at,
        })
    }

    /// Publishes a received upload; `blake3` is the hash `Upload::receive` computed.
    pub fn finish_upload(&self, mut upload: Upload, blake3: Blake3Hash) -> Result<Commit> {
        let version = Version {
            number: upload.next,
            created_at: now(),
            name_at_commit: upload.container.name.clone(),
            size: upload.headers.size,
            blake3,
        };
        upload.container.updated_at = version.created_at;
        upload.staging.prepare_upload(&version, &upload.container)?;
        let id = upload.container.id.clone();
        let path = upload
            .container
            .folder
            .child(upload.container.name.as_str())?;
        let resource = match upload.base {
            Base::Create(_) => Resource::Target(&path),
            Base::Append(_) => Resource::Path(&path),
        };
        self.publish(upload.write, &[Resource::Container(&id), resource], || {
            let mut container = self.publication_target(upload.container, &upload.base)?;
            container.latest_version = upload.next;
            container.latest_blake3 = Some(version.blake3.clone());
            let commit = Commit { container, version };
            let change = Change::Publish {
                commit: Box::new(commit.clone()),
            };
            let cleanup = self.transact(&upload.tx_id, &change)?;
            Ok((commit, cleanup))
        })
    }

    fn publication_target(&self, container: Container, base: &Base) -> Result<Container> {
        match base {
            Base::Create(require_folder) => {
                self.available((&container.folder, &container.name), None, *require_folder)?;
                Ok(container)
            }
            Base::Append(expected) => {
                let mut current = self.container(&container.id)?;
                if current.name != container.name || current.folder != container.folder {
                    return Err(Error::PathChanged(
                        "container moved or was renamed during upload".into(),
                    ));
                }
                check_expected(current.latest_version, *expected)?;
                current.updated_at = now();
                Ok(current)
            }
        }
    }
}

pub(super) fn check_expected(latest: VersionNum, expected: VersionNum) -> Result<()> {
    if latest != expected {
        return Err(Error::VersionChanged(format!(
            "expected version {expected}, latest is {latest}"
        )));
    }
    Ok(())
}

impl Upload {
    /// Writes and seals the payload, returning its verified BLAKE3 hash.
    pub fn receive(&self, chunks: Receiver<Vec<u8>>) -> Result<Blake3Hash> {
        let path =
            Layout::version(&self.staging.path, self.next).join(self.container.name.as_str());
        transfer::receive(
            chunks,
            &path,
            self.headers.size,
            self.headers.expected.as_ref(),
        )
    }
}
