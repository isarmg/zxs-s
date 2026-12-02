use std::path::PathBuf;

use crate::{
    domain::{FolderMove, Purge},
    store::Layout,
};

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Resource, ResourceGuard, Restore,
    Result, State, Store, TxId, Version, VersionNum, hex, invalid, new_tx_id, now, random,
    sort_tags, uploads::check_expected,
};

impl State {
    fn check_snapshot(&self, previous: &Container, message: &str) -> Result<()> {
        let current = self.container(&previous.id)?;
        if current.folder != previous.folder || current.name != previous.name {
            Err(Error::PathChanged(message.into()))
        } else if current.latest_version != previous.latest_version {
            Err(Error::VersionChanged(message.into()))
        } else if current != *previous {
            Err(Error::Conflict(message.into()))
        } else {
            Ok(())
        }
    }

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
        let container = self.store.paths.container_at(&folder, &name);
        let file = File::open(Layout::payload(&container, &revision))?;
        if file.metadata()?.len() != revision.size {
            return Err(Error::Recovery);
        }
        Ok((revision, file))
    }

    pub fn patch(&self, id: &ContainerId, patch: Patch) -> Result<Container> {
        let moving = patch.name.is_some() || patch.folder.is_some();
        if moving && patch.tags.is_some() {
            return Err(invalid("rename and tag changes are separate operations"));
        }
        if moving != patch.expected_path.is_some() {
            return Err(invalid("expected_path must accompany a path change"));
        }
        let (previous, movement, guard) = self.lock_patch(id, &patch)?;
        let mut container = previous.clone();
        container.folder = patch.folder.unwrap_or(container.folder);
        container.name = patch.name.unwrap_or(container.name);
        container.tags = patch.tags.map_or(container.tags, sort_tags);
        self.available((&container.folder, &container.name), Some(&previous), false)?;
        let tx_id = new_tx_id()?;
        let write = self.writes.admit(&tx_id, &[&movement.from, &movement.to])?;
        if previous == container {
            return Ok(previous);
        }
        if previous.tags != container.tags {
            container.updated_at = now();
        }
        if previous.folder.disk()? == container.folder.disk()? {
            let result = self.transact_patch(&tx_id, previous, container, false);
            drop(guard);
            drop(write);
            let (container, cleanup) = result?;
            Store::finish(cleanup);
            return Ok(container);
        }
        drop(guard);
        container.id = super::new_container_id()?;
        let (stage, prepared) = self.store.prepare_move(&movement, &tx_id, |copied| {
            Store::prepare_copy(copied, &self.indexed_history(&previous)?, &container.id)
        });
        self.publish(write, &patch_resources(id, &movement), || {
            self.check_snapshot(&previous, "container changed during move preparation")?;
            prepared?;
            self.available((&container.folder, &container.name), Some(&previous), false)?;
            self.transact_patch(&tx_id, previous, container, stage.is_some())
        })
    }

    fn lock_patch(
        &self,
        id: &ContainerId,
        patch: &Patch,
    ) -> Result<(Container, FolderMove, ResourceGuard<'_>)> {
        self.healthy()?;
        let mut observed = self.container(id)?;
        loop {
            let from = observed.folder.child(observed.name.as_str())?;
            if patch
                .expected_path
                .as_ref()
                .is_some_and(|path| *path != from)
            {
                return Err(Error::PathChanged(format!(
                    "container path changed to {from}"
                )));
            }
            let folder = patch.folder.as_ref().unwrap_or(&observed.folder);
            let name = patch.name.as_ref().unwrap_or(&observed.name);
            let movement = FolderMove {
                from,
                to: folder.child(name.as_str())?,
            };
            let guard = self.lock_resources(&patch_resources(id, &movement))?;
            let current = self.container(id)?;
            // The locks depend on location. The patch applies to the latest version and tags.
            if current.folder == observed.folder && current.name == observed.name {
                return Ok((current, movement, guard));
            }
            observed = current;
        }
    }

    fn transact_patch(
        &self,
        tx_id: &TxId,
        previous: Container,
        container: Container,
        staged: bool,
    ) -> Result<(Container, Vec<PathBuf>)> {
        let change = Change::Patch {
            previous,
            container: container.clone(),
            staged,
        };
        Ok((container, self.transact(tx_id, &change)?))
    }

    pub fn recycle(&self, id: &ContainerId, expected: Option<VersionNum>) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
        let (history, path, write) = {
            let (container, _guard) = self.locked_container(id)?;
            if let Some(expected) = expected {
                check_expected(container.latest_version, expected)?;
            }
            let path = container.folder.child(container.name.as_str())?;
            let write = self.writes.admit(&tx_id, &[&path])?;
            (self.db.frozen_history(container)?, path, write)
        };
        let container = &history.container;
        self.store.paths.data_disk(&container.folder)?;
        let recycle_disk = self
            .store
            .recycle_targets()?
            .select(history.payload_size())?;
        let entry = recycle_entry(now(), container, recycle_disk)?;
        let _stage = self.store.stage_recycle(&entry.recycle_disk, &tx_id)?;
        let prepared = self.store.prepare_archive(&tx_id, &entry, &history);
        let recycle_id = entry.recycle.recycle_id.clone();
        let keys = [
            Resource::Container(id),
            Resource::Path(&path),
            Resource::Archive(&recycle_id),
        ];
        self.publish(write, &keys, || {
            self.check_snapshot(container, "container changed during recycle preparation")?;
            prepared?;
            let change = Change::Recycle {
                source: path.clone(),
                entries: vec![entry.clone()],
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((entry, cleanup))
        })
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        let tx_id = new_tx_id()?;
        // Drop the path registration before discarding a rejected copy.
        let mut _stage = None;
        self.healthy()?;
        let entry = self.db.recycled(recycle_id)?;
        let mut container = entry.container.restore(restore);
        container.id = super::new_container_id()?;
        container.updated_at = now();
        let id = container.id.clone();
        let path = container.folder.child(container.name.as_str())?;
        let keys = [
            Resource::Archive(recycle_id),
            Resource::Container(&id),
            Resource::Target(&path),
        ];
        let write = {
            let _guard = self.lock_resources(&keys)?;
            self.db.recycled(recycle_id)?;
            self.available((&container.folder, &container.name), None, false)?;
            self.writes.admit(&tx_id, &[&path])?
        };
        let disk = self.store.paths.data_disk(&container.folder)?;
        let versions = (|| {
            _stage = Some(self.store.stage(&disk, &tx_id)?);
            self.store.prepare_restore(
                &entry,
                &self.store.paths.staged_tree(&disk, &tx_id),
                &container,
            )
        })()
        .or_else(|error| {
            let _guard = self.lock_resources(&[Resource::Archive(recycle_id)])?;
            self.db.recycled(recycle_id)?;
            Err(error)
        })?;
        self.publish(write, &keys, || {
            self.db.recycled(recycle_id)?;
            self.available((&container.folder, &container.name), None, false)?;
            container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
            let detail = Detail {
                container: container.clone(),
                versions,
            };
            let cleanup = self.transact(&tx_id, &Change::Restore { detail, entry })?;
            Ok((container, cleanup))
        })
    }

    pub fn purge(&self, id: Option<&RecycleId>) -> Result<u64> {
        let key = id.map_or(Resource::RecycleBin, Resource::Archive);
        self.publish((), &[key], || {
            let purge = if let Some(id) = id {
                let entry = Box::new(self.db.recycled(id)?);
                self.store.checked_batch(&entry)?;
                Purge::One(entry)
            } else {
                let batches = self.store.prepare_purge()?;
                self.db.check_purge(&self.store.paths, &batches)?;
                if batches.is_empty() {
                    return Ok((0, Vec::new()));
                }
                Purge::All(batches.into_values().collect())
            };
            let count = purge.entries().len() as u64;
            let cleanup = self.transact(&new_tx_id()?, &Change::Purge(purge))?;
            Ok((count, cleanup))
        })
    }
}

fn patch_resources<'a>(id: &'a ContainerId, movement: &'a FolderMove) -> [Resource<'a>; 3] {
    [
        Resource::Container(id),
        Resource::Path(&movement.from),
        Resource::Target(&movement.to),
    ]
}

pub(super) fn recycle_entry(
    at: u64,
    c: &Container,
    recycle_disk: crate::domain::DiskName,
) -> Result<Recycled> {
    Ok(Recycled {
        recycle: RecycleInfo {
            recycle_id: RecycleId::parse(hex(random::<16>()?))?,
            recycled_at: at,
        },
        container: c.into(),
        recycle_disk,
    })
}
