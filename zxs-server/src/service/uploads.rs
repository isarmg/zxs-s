mod transfer;

use tokio::sync::mpsc::Receiver;

use super::{
    Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath, NewContainer,
    NewVersion, Resource, Result, StageGuard, State, TxId, Version, VersionNum, new_container_id,
    new_tx_id, now, sort_tags,
};
use crate::domain::ContainerMeta;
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
    target: UploadTarget,
    next: VersionNum,
    staging: StageGuard,
}

enum UploadTarget {
    Create {
        folder: FolderPath,
        name: FileName,
        metadata: ContainerMeta,
    },
    Append(Container),
}

impl UploadTarget {
    fn location(&self) -> (&FolderPath, &FileName) {
        match self {
            Self::Create { folder, name, .. } => (folder, name),
            Self::Append(container) => (&container.folder, &container.name),
        }
    }
}

impl State {
    pub fn begin_upload(
        &self,
        intent: &UploadIntent,
        headers: UploadHeaders,
    ) -> Result<Box<Upload>> {
        let tx_id = new_tx_id()?;
        let (target, next) = match intent {
            UploadIntent::Create(params) => {
                let path = params.folder.child(&params.name)?;
                let _guard = self.lock_resources(&[Resource::Path(&path)])?;
                self.require_vacant_container(&path)?;
                let created_at = now();
                let draft = UploadTarget::Create {
                    folder: params.folder.clone(),
                    name: params.name.clone(),
                    metadata: ContainerMeta {
                        id: new_container_id()?,
                        tags: sort_tags(params.tags.clone()),
                        created_at,
                        updated_at: created_at,
                    },
                };
                (draft, VersionNum::FIRST)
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
                (UploadTarget::Append(container), next)
            }
        };
        let disk = self.store.paths.data_disk(target.location().0)?;
        let staging = self.store.stage(DiskKind::Data, &disk, &tx_id)?;
        let upload = Box::new(Upload {
            tx_id,
            headers,
            target,
            next,
            staging,
        });
        upload.staging.create_version_dir(next)?;
        Ok(upload)
    }

    /// Publishes a received upload; `blake3` is the hash `Upload::receive` computed.
    pub fn finish_upload(&self, upload: Upload, blake3: Blake3Hash) -> Result<Commit> {
        let updated_at = match &upload.target {
            UploadTarget::Create { metadata, .. } => metadata.updated_at,
            UploadTarget::Append(container) => container.updated_at,
        };
        let version = Version {
            number: upload.next,
            created_at: now().max(updated_at),
            name_at_commit: upload.target.location().1.clone(),
            size: upload.headers.size,
            blake3,
        };
        let container = match upload.target {
            UploadTarget::Create {
                folder,
                name,
                metadata,
            } => {
                upload.staging.prepare_upload(&version, Some(&metadata))?;
                Container::at(folder, name, metadata, &version)
            }
            UploadTarget::Append(container) => {
                upload.staging.prepare_upload(&version, None)?;
                container
            }
        };
        let id = container.id.clone();
        let path = container.folder.child(&container.name)?;
        self.publish(&[Resource::Container(&id), Resource::Path(&path)], || {
            let mut container = self.publication_target(container, upload.next, &path)?;
            container.updated_at = container.updated_at.max(version.created_at);
            container.latest_version = upload.next;
            container.latest_blake3 = version.blake3.clone();
            let commit = Commit { container, version };
            let change = Change::Publish {
                commit: Box::new(commit.clone()),
            };
            let cleanup = self.transact(&upload.tx_id, &change)?;
            Ok((commit, cleanup))
        })
    }

    fn publication_target(
        &self,
        container: Container,
        next: VersionNum,
        path: &FolderPath,
    ) -> Result<Container> {
        if next == VersionNum::FIRST {
            self.require_vacant_container(path)?;
            return Ok(container);
        }
        let current = self.container(&container.id)?;
        if current.name != container.name || current.folder != container.folder {
            return Err(Error::PathChanged(
                "container moved or was renamed during upload".into(),
            ));
        }
        check_expected(current.latest_version, container.latest_version)?;
        self.store.check_append(&current)?;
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
            Layout::version(&self.staging.path, self.next).join(self.target.location().1.as_str());
        transfer::receive(
            chunks,
            &path,
            self.headers.size,
            self.headers.expected.as_ref(),
        )
    }
}
