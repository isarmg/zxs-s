use crate::store::Layout;

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, FolderPath, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Resource, ResourceGuard, Restore,
    Result, State, Version, VersionNum, hex, invalid, new_tx_id, now, random, sort_tags,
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
        let container = self.store.paths.container_at(&folder, &name);
        let file = self
            .store
            .open_payload(&Layout::payload(&container, &revision), revision.size)?;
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
        let (previous, _guard) = self.lock_patch(id, &patch)?;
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
            container.updated_at = now().max(previous.updated_at);
        }
        let change = Change::Patch {
            previous,
            container: container.clone(),
        };
        self.transact(&tx_id, &change)?;
        Ok(container)
    }

    fn lock_patch(
        &self,
        id: &ContainerId,
        patch: &Patch,
    ) -> Result<(Container, ResourceGuard<'_>)> {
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
                let to = target_folder.child(target_name)?;
                self.lock_resources(&[
                    Resource::Container(id),
                    Resource::Path(&from),
                    Resource::Path(&to),
                ])
            },
        )
    }

    pub fn recycle(
        &self,
        id: &ContainerId,
        expected: Option<VersionNum>,
        expected_path: Option<&FolderPath>,
    ) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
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
        self.store.require_directory(&self.store.paths.recycle())?;
        let entry = Recycled {
            recycle: RecycleInfo {
                recycle_id: RecycleId::parse(hex(random::<16>()?))?,
                recycled_at: now(),
            },
            container: (&container).into(),
        };
        self.store
            .check_summary(&self.store.paths.container(&container), &entry.container)?;
        let change = Change::Recycle {
            source: path,
            entry: entry.clone(),
        };
        self.transact(&tx_id, &change)?;
        Ok(entry)
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        self.healthy()?;
        let entry = self.db.recycled(recycle_id)?;
        let container = entry.container.restore(restore);
        let path = container.folder.child(&container.name)?;
        let _guard = self.lock_resources(&[
            Resource::Archive(recycle_id),
            Resource::Container(&container.id),
            Resource::Path(&path),
        ])?;
        self.db.require_recycle(recycle_id)?;
        if self.db.container(&container.id)?.is_some() {
            return Err(Error::Conflict("container ID already active".into()));
        }
        self.available((&container.folder, &container.name), None)?;
        self.store.checked_archive(&entry)?;
        self.transact(
            &new_tx_id()?,
            &Change::Restore {
                container: container.clone(),
                entry,
            },
        )?;
        Ok(container)
    }

    pub fn purge(&self, id: &RecycleId) -> Result<()> {
        let guard = self.lock_resources(&[Resource::Archive(id)])?;
        let entry = self.db.recycled(id)?;
        let path = self.store.checked_archive(&entry)?;
        if self.store.version_bounds(&path)?
            != (
                self.db.first_version(&entry.container.id)?,
                entry.container.latest_version,
            )
        {
            return Err(Error::IncompleteHistory(path));
        }
        self.retire(guard, &Change::Purge(entry))
    }
}
