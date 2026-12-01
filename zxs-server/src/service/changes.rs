use crate::{domain::FolderMove, store::Layout};

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Restore, Result, State, Store,
    Version, VersionNum, hex, invalid, new_tx_id, now, random, sort_tags, uploads::check_expected,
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
        self.read_publication(|| {
            let (folder, name, version) = self.db.payload(id, version)?;
            let container = self.store.paths.container_at(&folder, &name);
            let file = File::open(Layout::payload(&container, &version))?;
            if file.metadata()?.len() != version.size {
                return Err(Error::Recovery);
            }
            Ok((version, file))
        })
    }

    pub fn patch(&self, id: &ContainerId, patch: Patch) -> Result<Container> {
        let moving = patch.name.is_some() || patch.folder.is_some();
        if moving && patch.tags.is_some() {
            return Err(invalid("rename and tag changes are separate operations"));
        }
        if moving != patch.expected_path.is_some() {
            return Err(invalid("expected_path must accompany a path change"));
        }
        let tx_id = new_tx_id()?;
        let (previous, mut container, movement, write) = self.read_publication(|| {
            let previous = self.container(id)?;
            let from = previous.folder.child(previous.name.as_str())?;
            if patch.expected_path.is_some_and(|expected| expected != from) {
                return Err(Error::PathChanged(format!(
                    "container path changed to {from}"
                )));
            }
            let mut container = previous.clone();
            container.folder = patch.folder.unwrap_or(container.folder);
            container.name = patch.name.unwrap_or(container.name);
            container.tags = patch.tags.map_or(container.tags, sort_tags);
            self.available((&container.folder, &container.name), Some(&previous), false)?;
            let movement = FolderMove {
                from,
                to: container.folder.child(container.name.as_str())?,
            };
            let write = self.writes.admit(&tx_id, &[&movement.from, &movement.to])?;
            Ok((previous, container, movement, write))
        })?;
        if previous == container {
            return Ok(previous);
        }
        if previous.tags != container.tags {
            container.updated_at = now();
        }
        if previous.folder.disk()? != container.folder.disk()? {
            container.id = super::new_container_id()?;
        }
        let (stage, prepared) = self.store.prepare_move(&movement, &tx_id, |copied| {
            Store::prepare_copy(copied, &self.indexed_history(&previous)?, &container.id)
        });
        self.publish(write, || {
            self.check_snapshot(&previous, "container changed during move preparation")?;
            prepared?;
            self.available((&container.folder, &container.name), Some(&previous), false)?;
            let change = Change::Patch {
                previous,
                container: container.clone(),
                staged: stage.is_some(),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((container, cleanup))
        })
    }

    pub fn recycle(&self, id: &ContainerId, expected: Option<VersionNum>) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
        let (history, write) = self.read_publication(|| {
            let history = self
                .db
                .detail_checked(id, |container| {
                    expected.map_or(Ok(()), |expected| {
                        check_expected(container.latest_version, expected)
                    })
                })?
                .ok_or(Error::Missing("container not found"))?;
            let container = &history.container;
            let path = container.folder.child(container.name.as_str())?;
            let write = self.writes.admit(&tx_id, &[&path])?;
            Ok((history, write))
        })?;
        let container = &history.container;
        self.store.paths.data_disk(&container.folder)?;
        let recycle_disk = self
            .store
            .recycle_targets()?
            .select(history.payload_size())?;
        let entry = recycle_entry(now(), container, recycle_disk)?;
        let _stage = self.store.stage_recycle(&entry.recycle_disk, &tx_id)?;
        let prepared = self.store.prepare_archive(&tx_id, &entry, &history);
        self.publish(write, || {
            self.check_snapshot(container, "container changed during recycle preparation")?;
            prepared?;
            let change = Change::Recycle {
                source: container.folder.clone(),
                entry: entry.clone(),
            };
            let cleanup = self.transact(&tx_id, &change)?;
            Ok((entry, cleanup))
        })
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        let tx_id = new_tx_id()?;
        // Drop the path registration before discarding a rejected copy.
        let mut _stage = None;
        let (entry, mut container, write) = self.read_publication(|| {
            let entry = self.db.recycled(recycle_id)?;
            let mut container = entry.container.restore(restore);
            container.id = super::new_container_id()?;
            container.updated_at = now();
            self.available((&container.folder, &container.name), None, false)?;
            let path = container.folder.child(container.name.as_str())?;
            let write = self.writes.admit(&tx_id, &[&path])?;
            Ok((entry, container, write))
        })?;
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
            self.read_publication(|| self.db.recycled(recycle_id))?;
            Err(error)
        })?;
        self.publish(write, || {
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
        self.publish((), || {
            let (change, count) = if let Some(id) = id {
                let entry = Box::new(self.db.recycled(id)?);
                self.store.checked_batch(&entry)?;
                (Change::Purge { entry }, 1)
            } else {
                let entries = self.store.prepare_purge()?;
                self.db.check_purge(&self.store.paths, &entries)?;
                let count = entries.len() as u64;
                (Change::PurgeAll { entries }, count)
            };
            let cleanup = self.transact(&new_tx_id()?, &change)?;
            Ok((count, cleanup))
        })
    }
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
