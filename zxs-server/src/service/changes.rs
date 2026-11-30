use crate::{domain::FolderMove, store::Layout};

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Restore, Result, State, Store,
    Version, VersionNum, hex, new_tx_id, normalize_tags, now, publication::Prepared, random,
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
        let tx_id = new_tx_id()?;
        let (previous, mut container, movement, write) = self.read_publication(|| {
            let previous = self.container(id)?;
            let mut container = previous.clone();
            container.folder = patch.folder.unwrap_or(container.folder);
            container.name = patch.name.unwrap_or(container.name);
            container.tags = patch.tags.map_or(container.tags, normalize_tags);
            self.available((&container.folder, &container.name), Some(&previous), false)?;
            let movement = FolderMove {
                from: previous.folder.child(previous.name.as_str())?,
                to: container.folder.child(container.name.as_str())?,
            };
            let write = self.writes.admit(&tx_id, &[&movement.from, &movement.to])?;
            Ok((previous, container, movement, write))
        })?;
        if previous == container {
            return Ok(previous);
        }
        container.updated_at = now();
        let (mut stage, prepared) = self.store.prepare_move(&movement, &tx_id, |copied| {
            Store::check_history(copied, &self.indexed_history(&previous)?)
        });
        self.publish(write, || {
            if self.container(id)? != previous {
                return Err(Error::Conflict(
                    "container changed during move preparation".into(),
                ));
            }
            prepared?;
            self.available((&container.folder, &container.name), Some(&previous), false)?;
            let change = Change::Patch {
                previous,
                container: container.clone(),
                staged: stage.is_some(),
            };
            let cleanup = self.transact(tx_id, change, stage.as_mut_slice(), Prepared::None)?;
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
        let entry = Recycled {
            recycle: RecycleInfo {
                recycle_id: RecycleId::parse(hex(random::<16>()?))?,
                recycled_at: now(),
            },
            container: container.into(),
            recycle_disk,
        };
        let mut stage = self.store.stage_recycle(&entry.recycle_disk, &tx_id)?;
        let prepared = self.store.prepare_archive(&tx_id, &entry, &history);
        self.publish(write, || {
            if self.container(id)? != *container {
                return Err(Error::Conflict(
                    "container changed during recycle preparation".into(),
                ));
            }
            prepared?;
            let change = Change::Recycle {
                source: container.folder.clone(),
                entry: entry.clone(),
            };
            let cleanup = self.transact(
                tx_id,
                change,
                std::slice::from_mut(&mut stage),
                Prepared::Archives(std::slice::from_ref(&entry)),
            )?;
            Ok((entry, cleanup))
        })
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        let tx_id = new_tx_id()?;
        // Drop the path registration before discarding a rejected copy.
        let mut stage = None;
        let (entry, mut container, write) = self.read_publication(|| {
            let entry = self.db.recycled(recycle_id)?;
            let container = entry.container.restore(restore);
            self.available((&container.folder, &container.name), None, false)?;
            let path = container.folder.child(container.name.as_str())?;
            let write = self.writes.admit(&tx_id, &[&path])?;
            Ok((entry, container, write))
        })?;
        let disk = self.store.paths.data_disk(&container.folder)?;
        let versions = (|| {
            stage = Some(self.store.stage(&disk, &tx_id)?);
            self.store
                .prepare_restore(&entry, &self.store.paths.staged_tree(&disk, &tx_id))
        })()
        .or_else(|error| {
            self.read_publication(|| self.db.recycled(recycle_id))?;
            Err(error)
        })?;
        self.publish(write, || {
            self.db.recycled(recycle_id)?;
            self.available((&container.folder, &container.name), None, false)?;
            container.updated_at = now();
            container.latest_blake3 = versions.last().map(|version| version.blake3.clone());
            let change = Change::Restore {
                container: container.clone(),
                entry,
            };
            let restored = Detail {
                container,
                versions,
            };
            let cleanup = self.transact(
                tx_id,
                change,
                stage.as_mut_slice(),
                Prepared::Restore(&restored),
            )?;
            Ok((restored.container, cleanup))
        })
    }

    pub fn purge(&self, id: Option<&RecycleId>) -> Result<u64> {
        self.publish((), || {
            let entries;
            let (change, count, prepared) = if let Some(id) = id {
                let entry = Box::new(self.db.recycled(id)?);
                let batch = self.store.paths.recycled_entry(&entry);
                if !batch.try_exists()? {
                    return Err(Error::IncompleteHistory(batch));
                }
                (Change::Purge { entry }, 1, Prepared::None)
            } else {
                entries = self.store.prepare_purge(None)?;
                self.db.check_purge(&self.store.paths, &entries)?;
                let online = &self.store.paths.recycle_disks;
                let disks = online.iter().map(|disk| disk.name.clone()).collect();
                let prepared = Prepared::Archives(&entries);
                (Change::PurgeAll { disks }, entries.len() as u64, prepared)
            };
            let cleanup = self.transact(new_tx_id()?, change, &mut [], prepared)?;
            Ok((count, cleanup))
        })
    }
}
