use rustix::fs::{Mode, OFlags, open};

use crate::store::Layout;

use super::{
    Change, Container, ContainerId, ContainerPage, Detail, Error, File, Filter, FolderPath, Patch,
    RecycleFilter, RecycleId, RecycleInfo, RecyclePage, Recycled, Resource, ResourceGuard, Restore,
    Result, State, Version, VersionNum, hex, invalid, new_tx_id, now,
    publication::finish_publication, random, sort_tags, uploads::check_expected,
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
        self.store
            .require_directory(&Layout::version(&container, version))?;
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
        let (previous, guard) = self.lock_patch(id, &patch)?;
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
        let change = Change::Patch {
            previous,
            container: container.clone(),
        };
        let retired = self.transact(&tx_id, &change)?;
        finish_publication(guard, Ok((container, retired)))
    }

    fn lock_patch(
        &self,
        id: &ContainerId,
        patch: &Patch,
    ) -> Result<(Container, ResourceGuard<'_>)> {
        let (container, (), guard) = self.lock_at(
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
                let guard = self.lock_resources(&[
                    Resource::Container(id),
                    Resource::Path(&from),
                    Resource::Path(&to),
                ])?;
                Ok(((), guard))
            },
        )?;
        Ok((container, guard))
    }

    pub fn recycle(
        &self,
        id: &ContainerId,
        expected: Option<VersionNum>,
        expected_path: Option<&FolderPath>,
    ) -> Result<Recycled> {
        let tx_id = new_tx_id()?;
        let (detail, guard) = self.lock_location(
            id,
            || self.detail(id),
            |d| (&d.container.folder, &d.container.name),
        )?;
        let container = &detail.container;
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
        self.store.verify_live(&detail)?;
        let entry = Recycled {
            recycle: RecycleInfo {
                recycle_id: RecycleId::parse(hex(random::<16>()?))?,
                recycled_at: now(),
            },
            container: container.into(),
        };
        let change = Change::Recycle {
            source: path,
            entry: entry.clone(),
        };
        let retired = self.transact(&tx_id, &change)?;
        finish_publication(guard, Ok((entry, retired)))
    }

    pub fn restore(&self, recycle_id: &RecycleId, restore: Restore) -> Result<Container> {
        self.healthy()?;
        let entry = self.db.recycled(recycle_id)?;
        let container = entry.container.restore(restore);
        let path = container.folder.child(&container.name)?;
        self.publish(
            (),
            &[
                Resource::Archive(recycle_id),
                Resource::Container(&container.id),
                Resource::Path(&path),
            ],
            || {
                self.db.require_recycle(recycle_id)?;
                if self.db.container(&container.id)?.is_some() {
                    return Err(Error::Conflict("container ID already active".into()));
                }
                self.available((&container.folder, &container.name), None)?;
                let versions = self.store.archived_versions(&entry)?;
                let detail = Detail {
                    container: container.clone(),
                    versions,
                };
                let retired = self.transact(&new_tx_id()?, &Change::Restore { detail, entry })?;
                Ok((container.clone(), retired))
            },
        )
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
