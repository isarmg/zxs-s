use std::{fs::OpenOptions, io::Write};

use tokio::sync::mpsc::Receiver;

use super::{
    Blake3Hash, Change, Commit, Container, ContainerId, Error, FileName, FolderPath, NewContainer,
    NewVersion, Resource, Result, StageGuard, State, TxId, Version, VersionNum, new_container_id,
    new_tx_id, now, sort_tags,
};
use crate::domain::{ContainerMeta, invalid, update_hash};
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
        let staging = self.store.create_stage(DiskKind::Data, &disk, &tx_id)?;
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
            let mut container = self.recheck_upload_target(container, upload.next, &path)?;
            container.updated_at = container.updated_at.max(version.created_at);
            container.latest_version = upload.next;
            container.latest_blake3 = version.blake3.clone();
            let commit = Commit { container, version };
            let change = Change::Publish { commit: &commit };
            let cleanup = self.apply_and_index(&upload.tx_id, &change)?;
            Ok((commit, cleanup))
        })
    }

    fn recheck_upload_target(
        &self,
        container: Container,
        next: VersionNum,
        path: &FolderPath,
    ) -> Result<Container> {
        if next == VersionNum::FIRST {
            self.require_vacant_container(path)?;
            return Ok(container);
        }
        // Append checks the path and version, and keeps tag edits made during upload.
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
    pub fn receive(&self, mut chunks: Receiver<Vec<u8>>) -> Result<Blake3Hash> {
        let path =
            Layout::version(&self.staging.path, self.next).join(self.target.location().1.as_str());
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut remaining = self.headers.size;
        while let Some(chunk) = chunks.blocking_recv() {
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .ok_or_else(|| invalid("payload exceeds Content-Length"))?;
            update_hash(&mut hasher, &chunk);
            file.write_all(&chunk)?;
        }
        if remaining != 0 {
            return Err(invalid("payload length does not match Content-Length"));
        }
        let actual = Blake3Hash::parse(hasher.finalize().to_hex().to_string())?;
        if self
            .headers
            .expected
            .as_ref()
            .is_some_and(|expected| expected != &actual)
        {
            return Err(invalid("payload BLAKE3 does not match headers"));
        }
        file.sync_all()?;
        Ok(actual)
    }
}
