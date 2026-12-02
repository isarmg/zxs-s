mod transfer;

use tokio::sync::mpsc::Receiver;

use super::{
    Blake3Hash, Change, Commit, Container, ContainerId, Error, NewContainer, NewVersion, Resource,
    Result, StageGuard, State, TxId, Version, VersionNum, new_container_id, new_tx_id, now,
    sort_tags, writes::WritePermit,
};
use crate::store::{DiskKind, Layout};

pub enum UploadIntent {
    Create(NewContainer),
    Append(ContainerId, NewVersion),
}

pub struct UploadHeaders {
    pub size: u64,
    /// The client's claimed payload hash, checked once the body has been received.
    pub expected: Option<Blake3Hash>,
}

pub struct Upload {
    tx_id: TxId,
    headers: UploadHeaders,
    container: Container,
    next: VersionNum,
    // Release the append permit before cleaning up an unpublished upload.
    write: Option<WritePermit>,
    staging: StageGuard,
}

impl State {
    pub fn begin_upload(
        &self,
        intent: &UploadIntent,
        headers: UploadHeaders,
    ) -> Result<Box<Upload>> {
        let tx_id = new_tx_id()?;
        let (container, next, write) = match intent {
            UploadIntent::Create(params) => {
                let path = params.folder.child(&params.name)?;
                let _guard = self.lock_resources(&[Resource::Path(&path)])?;
                let container = self.prepare_new(params.clone())?;
                (container, VersionNum::FIRST, None)
            }
            UploadIntent::Append(id, params) => {
                let _guard = if params.expected_path.require_child().is_ok() {
                    self.lock_resources(&[
                        Resource::Container(id),
                        Resource::Path(&params.expected_path),
                    ])?
                } else {
                    // A root can never identify a container. Preserve the normal lookup errors.
                    self.lock_resources(&[Resource::Container(id)])?
                };
                let container = self.container(id)?;
                let path = container.folder.child(&container.name)?;
                if params.expected_path != path {
                    return Err(Error::PathChanged(format!(
                        "container moved or was renamed before upload from {} to {path}",
                        params.expected_path
                    )));
                }
                check_expected(container.latest_version, params.expected_version)?;
                let next = container.latest_version.next()?;
                (container, next, Some(self.writes.admit(id)?))
            }
        };
        let disk = self.store.paths.data_disk(&container.folder)?;
        let staging = self.store.stage(DiskKind::Data, &disk, &tx_id)?;
        let upload = Box::new(Upload {
            tx_id,
            headers,
            container,
            next,
            write,
            staging,
        });
        upload.staging.create_version_dir(next)?;
        Ok(upload)
    }

    fn prepare_new(&self, params: NewContainer) -> Result<Container> {
        self.available((&params.folder, &params.name), None)?;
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
        let path = upload.container.folder.child(&upload.container.name)?;
        self.publish(
            upload.write,
            &[Resource::Container(&id), Resource::Path(&path)],
            || {
                let mut container = self.publication_target(upload.container, upload.next)?;
                container.latest_version = upload.next;
                container.latest_blake3 = Some(version.blake3.clone());
                let commit = Commit { container, version };
                let change = Change::Publish {
                    commit: Box::new(commit.clone()),
                };
                let cleanup = self.transact(&upload.tx_id, &change)?;
                Ok((commit, cleanup))
            },
        )
    }

    fn publication_target(&self, container: Container, next: VersionNum) -> Result<Container> {
        if next == VersionNum::FIRST {
            self.available((&container.folder, &container.name), None)?;
            return Ok(container);
        }
        let mut current = self.container(&container.id)?;
        if current.name != container.name || current.folder != container.folder {
            return Err(Error::PathChanged(
                "container moved or was renamed during upload".into(),
            ));
        }
        check_expected(current.latest_version, container.latest_version)?;
        current.updated_at = now();
        Ok(current)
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
