use rustix::fs::{Mode, OFlags, open};

use crate::{
    domain::{FileName, FolderMove, TagEdit},
    store::{DiskKind, Layout},
};

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, FolderPath,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Resource, Restore, Result, State,
    Store, Version, VersionNum, hex, invalid, new_tx_id, now, random, sort_tags,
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

    pub fn update_tags(&self, id: &ContainerId, edit: TagEdit) -> Result<Container> {
        if !edit.add.is_disjoint(&edit.remove) {
            return Err(invalid("a tag cannot be both added and removed"));
        }
        let (mut container, _guard) = self.locked_container(id)?;
        let kept = container
            .tags
            .iter()
            .filter(|tag| !edit.remove.contains(*tag));
        let tags = sort_tags(kept.cloned().chain(edit.add).collect());
        if tags == container.tags {
            self.store.require_current_container(&container)?;
        } else {
            container.tags = tags;
            container.updated_at = now().max(container.updated_at);
            self.transact(&new_tx_id()?, &Change::UpdateTags(container.clone()))?;
        }
        Ok(container)
    }

    pub fn move_container(&self, id: &ContainerId, movement: &FolderMove) -> Result<Container> {
        movement.from.require_child()?;
        movement.to.require_child()?;
        let keys = [
            Resource::Container(id),
            Resource::Path(&movement.from),
            Resource::Path(&movement.to),
        ];
        let guard = self.lock_resources(&keys)?;
        let previous = self.container(id)?;
        let source = previous.folder.child(&previous.name)?;
        if source != movement.from {
            return Err(Error::PathChanged(format!(
                "container path changed to {source}"
            )));
        }
        if movement.from == movement.to {
            self.store.require_current_container(&previous)?;
            return Ok(previous);
        }
        let (folder, name) = movement
            .to
            .as_str()
            .rsplit_once('/')
            .ok_or(Error::Recovery)?;
        let mut container = Container {
            folder: FolderPath::parse(folder)?,
            name: FileName::parse(name)?,
            ..previous.clone()
        };
        self.require_vacant_container(&movement.to)?;
        let tx_id = new_tx_id()?;
        if previous.folder.disk()? == container.folder.disk()? {
            let change = Change::MoveContainer {
                previous,
                container: container.clone(),
                staged: false,
            };
            self.transact(&tx_id, &change)?;
            return Ok(container);
        }
        drop(guard);
        container.id = super::new_container_id()?;
        let mut stage = None;
        let prepared = self
            .store
            .copy_for_move(movement, &tx_id, &mut stage)
            .and_then(|copied| {
                Store::prepare_copy(&copied, &self.indexed_history(&previous)?, &container.id)
            })
            .map_err(|error| match error {
                Error::Io(cause)
                    if stage.is_some() && cause.kind() == std::io::ErrorKind::NotFound =>
                {
                    Error::Conflict("source changed during copy".into())
                }
                error => error,
            });
        self.publish(&keys, || {
            self.check_snapshot(&previous, "container changed during move preparation")?;
            prepared?;
            self.require_vacant_container(&movement.to)?;
            let change = Change::MoveContainer {
                previous,
                container: container.clone(),
                staged: true,
            };
            Ok((container, self.transact(&tx_id, &change)?))
        })
    }

    pub fn recycle(
        &self,
        id: &ContainerId,
        expected: Option<VersionNum>,
        expected_path: Option<&FolderPath>,
    ) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
        let (snapshot, path) = {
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
            (container, path)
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
        let _stage = self
            .store
            .stage(DiskKind::Recycle, &entry.recycle_disk, &tx_id)?;
        let prepared = self.store.prepare_archive(&tx_id, &entry, &history);
        let recycle_id = entry.recycle.recycle_id.clone();
        let keys = [
            Resource::Container(id),
            Resource::Path(&path),
            Resource::Archive(&recycle_id),
        ];
        self.publish(&keys, || {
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
        container.updated_at = now().max(entry.container.updated_at);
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
            self.require_vacant_container(&path)?;
        }
        let disk = self.store.paths.data_disk(&container.folder)?;
        let (_stage, versions) = self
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
        self.publish(&keys, || {
            self.db.require_recycle(recycle_id)?;
            self.require_vacant_container(&path)?;
            let detail = Detail {
                container: container.clone(),
                versions,
            };
            let cleanup = self.transact(&tx_id, &Change::Restore { detail, entry })?;
            Ok((container, cleanup))
        })
    }

    pub fn purge(&self, id: &RecycleId) -> Result<()> {
        self.publish(&[Resource::Archive(id)], || {
            let entry = self.db.recycled(id)?;
            self.store.check_batch(&entry)?;
            let cleanup = self.transact(&new_tx_id()?, &Change::Purge(entry))?;
            Ok(((), cleanup))
        })
    }
}
