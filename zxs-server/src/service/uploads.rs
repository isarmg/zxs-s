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
    pub hash: Option<Blake3Hash>,
}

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
        let (container, base, guard) = match intent {
            UploadIntent::Create(params) => {
                let path = params.folder.child(params.name.as_str())?;
                let guard = self.lock_resources(&[Resource::Target(&path)])?;
                (
                    self.prepare_new(params.clone())?,
                    Base::Create(params.require_folder),
                    guard,
                )
            }
            UploadIntent::Append(id, params) => {
                let (container, guard) = self.locked_container(id)?;
                (container, Base::Append(params.expected_version), guard)
            }
        };
        let path = container.folder.child(container.name.as_str())?;
        if let UploadIntent::Append(_, params) = intent {
            if let Some(expected) = &params.expected_path
                && expected != &path
            {
                return Err(Error::PathChanged(format!(
                    "container moved or was renamed before upload from {expected} to {path}"
                )));
            }
            check_expected(container.latest_version, params.expected_version)?;
        }
        let write = self.writes.admit(&tx_id, &[&path])?;
        drop(guard);
        let next = match base {
            Base::Create(_) => VersionNum::FIRST,
            Base::Append(_) => container.latest_version.next()?,
        };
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

    pub fn finish_upload(&self, mut upload: Upload) -> Result<Commit> {
        let version = Version {
            number: upload.next,
            created_at: now(),
            name_at_commit: upload.container.name.clone(),
            size: upload.headers.size,
            blake3: upload
                .headers
                .hash
                .take()
                .ok_or(Error::Internal("upload completed without a payload hash"))?,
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
    pub fn receive(&mut self, chunks: Receiver<Vec<u8>>) -> Result<()> {
        let path =
            Layout::version(&self.staging.path, self.next).join(self.container.name.as_str());
        self.headers.hash = Some(transfer::receive(
            chunks,
            &path,
            self.headers.size,
            self.headers.hash.as_ref(),
        )?);
        Ok(())
    }
}
