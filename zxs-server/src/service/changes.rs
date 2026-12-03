use std::path::PathBuf;

use rustix::fs::{Mode, OFlags, open};

use crate::{
    domain::FolderMove,
    store::{DiskKind, Layout},
};

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, FolderPath, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Resource, ResourceGuard, Restore,
    Result, State, Store, TxId, Version, VersionNum, hex, invalid, new_tx_id, now,
    publication::{Staged, finish_publication},
    random, sort_tags,
    uploads::check_expected,
};

impl State {
    pub fn list(&self, filter: &Filter) -> Result<ContainerPage> {
        self.healthy()?;
        self.db.containers(filter)
    }

    pub fn detail(&self, id: &ContainerId) -> Result<Detail> {
        self.healthy()?;
        self.db
            .detail(id)?
            .ok_or(Error::Missing("container not found"))
    }

    pub fn recycle_list(&self, filter: &RecycleFilter) -> Result<RecyclePage> {
        self.healthy()?;
        self.db.recycle(filter)
    }

    pub fn open_payload(&self, id: &ContainerId, version: VersionNum) -> Result<(Version, File)> {
        let ((folder, name, revision), _guard) = self.lock_location(
            id,
            || self.db.payload(id, version),
            |(folder, name, _)| (folder, name),
        )?;
        self.store.require_disk(DiskKind::Data, &folder.disk()?)?;
        let container = self.store.paths.container_at(&folder, &name);
        let path = Layout::payload(&container, &revision);
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty()).map_err(|error| {
            if error == rustix::io::Errno::LOOP {
                Error::Recovery
            } else {
                Error::Io(error.into())
            }
        })?);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != revision.size {
            return Err(Error::Recovery);
        }
        Ok((revision, file))
    }

    pub fn patch(&self, id: &ContainerId, mut patch: Patch) -> Result<Container> {
        let moving = patch.name.is_some() || patch.folder.is_some();
        if moving && patch.tags.is_some() {
            return Err(invalid("rename and tag changes are separate operations"));
        }
        if moving != patch.expected_path.is_some() {
            return Err(invalid("expected_path must accompany a path change"));
        }
        if patch.tags.is_some() != patch.expected_tags.is_some() {
            return Err(invalid("tags and expected_tags must be supplied together"));
        }
        patch.expected_tags = patch.expected_tags.map(sort_tags);
        patch.tags = patch.tags.map(sort_tags);
        let (previous, movement, guard) = self.lock_patch(id, &patch)?;
        if patch
            .expected_tags
            .is_some_and(|tags| tags != previous.tags)
        {
            return Err(Error::TagsChanged);
        }
        let mut container = previous.clone();
        container.folder = patch.folder.unwrap_or(container.folder);
        container.name = patch.name.unwrap_or(container.name);
        container.tags = patch.tags.unwrap_or(container.tags);
        self.available((&container.folder, &container.name), Some(&previous))?;
        if previous == container {
            return Ok(previous);
        }
        let tx_id = new_tx_id()?;
        if previous.tags != container.tags {
            container.updated_at = now();
        }
        if previous.folder.disk()? == container.folder.disk()? {
            let result = self.transact_patch(&tx_id, previous, container, false);
            return finish_publication(guard, result);
        }
        let write = self.writes.admit(id)?;
        drop(guard);
        container.id = super::new_container_id()?;
        let mut staged = Staged::new(write, None);
        let prepared = self
            .store
            .copy_for_move(&movement, &tx_id, &mut staged.stage)
            .and_then(|copied| {
                Store::prepare_copy(&copied, &self.indexed_history(&previous)?, &container.id)
            })
            .map_err(|error| match error {
                Error::Io(cause)
                    if staged.stage.is_some() && cause.kind() == std::io::ErrorKind::NotFound =>
                {
                    Error::Conflict("source changed during copy".into())
                }
                error => error,
            });
        self.publish(staged, &patch_resources(id, &movement), || {
            self.check_snapshot(&previous, "container changed during move preparation")?;
            prepared?;
            self.available((&container.folder, &container.name), Some(&previous))?;
            self.transact_patch(&tx_id, previous, container, true)
        })
    }

    fn lock_patch(
        &self,
        id: &ContainerId,
        patch: &Patch,
    ) -> Result<(Container, FolderMove, ResourceGuard<'_>)> {
        self.lock_at(
            || self.container(id),
            |container| (&container.folder, &container.name),
            |folder, name| {
                let from = folder.child(name)?;
                if let Some(expected) = &patch.expected_path
                    && expected != &from
                {
                    return Err(Error::PathChanged(format!(
                        "container path changed to {from}"
                    )));
                }
                let target_folder = patch.folder.as_ref().unwrap_or(folder);
                let target_name = patch.name.as_ref().unwrap_or(name);
                let movement = FolderMove {
                    from,
                    to: target_folder.child(target_name)?,
                };
                let guard = self.lock_resources(&patch_resources(id, &movement))?;
                Ok((movement, guard))
            },
        )
    }

    fn transact_patch(
        &self,
        tx_id: &TxId,
        previous: Container,
        container: Container,
        staged: bool,
    ) -> Result<(Container, Option<PathBuf>)> {
        let change = Change::Patch {
            previous,
            container: container.clone(),
            staged,
        };
        Ok((container, self.transact(tx_id, &change)?))
    }

    pub fn recycle(
        &self,
        id: &ContainerId,
        expected: Option<VersionNum>,
        expected_path: Option<&FolderPath>,
    ) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
        let (snapshot, path, write) = {
            let (container, _guard) = self.locked_container(id)?;
            let path = container.folder.child(&container.name)?;
            if expected_path.is_some_and(|expected| expected != &path) {
                return Err(Error::PathChanged(format!(
                    "container path changed to {path}"
                )));
            }
            if let Some(expected) = expected {
                check_expected(container.latest_version, expected)?;
            }
            let write = self.writes.admit(id)?;
            (container, path, write)
        };
        let history = self.indexed_history(&snapshot)?;
        let container = &history.container;
        self.store.paths.data_disk(&container.folder)?;
        let entry = Recycled {
            recycle: RecycleInfo {
                recycle_id: RecycleId::parse(hex(random::<16>()?))?,
                recycled_at: now(),
            },
            container: container.into(),
            recycle_disk: self.store.recycle_target(history.payload_size())?,
        };
        let staged = Staged::new(
            write,
            Some(
                self.store
                    .stage(DiskKind::Recycle, &entry.recycle_disk, &tx_id)?,
            ),
        );
        let prepared = self.store.prepare_archive(&tx_id, &entry, &history);
        let recycle_id = entry.recycle.recycle_id.clone();
        let keys = [
            Resource::Container(id),
            Resource::Path(&path),
            Resource::Archive(&recycle_id),
        ];
        self.publish(staged, &keys, || {
            self.check_snapshot(container, "container changed during recycle preparation")?;
            prepared?;
            let change = Change::Recycle {
                source: path.clone(),
                entry: entry.clone(),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((entry, cleanup))
        })
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        let tx_id = new_tx_id()?;
        self.healthy()?;
        let entry = self.db.recycled(recycle_id)?;
        let mut container = entry.container.restore(restore);
        container.id = super::new_container_id()?;
        container.updated_at = now();
        let id = container.id.clone();
        let path = container.folder.child(&container.name)?;
        let keys = [
            Resource::Archive(recycle_id),
            Resource::Container(&id),
            Resource::Path(&path),
        ];
        {
            let _guard = self.lock_resources(&keys)?;
            self.db.require_recycle(recycle_id)?;
            self.available((&container.folder, &container.name), None)?;
        }
        let disk = self.store.paths.data_disk(&container.folder)?;
        let (stage, versions) = self
            .store
            .stage(DiskKind::Data, &disk, &tx_id)
            .and_then(|stage| {
                let versions = self.store.prepare_restore(
                    &entry,
                    &self.store.paths.staged_tree(&disk, &tx_id),
                    &container,
                )?;
                Ok((stage, versions))
            })
            .or_else(|error| {
                let _guard = self.lock_resources(&[Resource::Archive(recycle_id)])?;
                self.db.require_recycle(recycle_id)?;
                Err(error)
            })?;
        self.publish(stage, &keys, || {
            self.db.require_recycle(recycle_id)?;
            self.available((&container.folder, &container.name), None)?;
            container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
            let detail = Detail {
                container: container.clone(),
                versions,
            };
            let cleanup = self.transact(&tx_id, &Change::Restore { detail, entry })?;
            Ok((container, cleanup))
        })
    }

    pub fn purge(&self, id: &RecycleId) -> Result<()> {
        self.publish((), &[Resource::Archive(id)], || {
            let entry = self.db.recycled(id)?;
            self.store.checked_batch(&entry)?;
            let cleanup = self.transact(&new_tx_id()?, &Change::Purge(entry))?;
            Ok(((), cleanup))
        })
    }
}

fn patch_resources<'a>(id: &'a ContainerId, movement: &'a FolderMove) -> [Resource<'a>; 3] {
    [
        Resource::Container(id),
        Resource::Path(&movement.from),
        Resource::Path(&movement.to),
    ]
}
