use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use super::{ContainerId, Error, FolderPath, RecycleId, Result, TxId};

/// One mutex guards three cooperating mechanisms, because a cross-disk move must
/// register its destination write and freeze its source atomically:
/// FIFO resource locks, admitted writes, and frozen folder trees.
#[derive(Default)]
pub(super) struct Writes {
    state: Mutex<Active>,
    completed: Condvar,
    available: Condvar,
}

#[derive(Default)]
struct Active {
    writes: HashMap<TxId, Vec<String>>,
    frozen: HashMap<String, FolderOperation>,
    locks: Vec<Arc<[Key]>>,
}

#[derive(Clone, Copy)]
pub(super) enum Resource<'a> {
    Path(&'a FolderPath),
    Target(&'a FolderPath),
    Container(&'a ContainerId),
    Archive(&'a RecycleId),
    RecycleBin,
    ArchiveWrite,
}

#[derive(PartialEq, Eq)]
enum Key {
    Path(FolderPath),
    Container(ContainerId),
    Archive(RecycleId),
    RecycleBin,
    ArchiveWrite,
}

impl Resource<'_> {
    fn key(self) -> Key {
        match self {
            Self::Path(p) | Self::Target(p) => Key::Path(p.clone()),
            Self::Container(id) => Key::Container(id.clone()),
            Self::Archive(id) => Key::Archive(id.clone()),
            Self::RecycleBin => Key::RecycleBin,
            Self::ArchiveWrite => Key::ArchiveWrite,
        }
    }
}

impl Key {
    fn conflicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Path(a), Self::Path(b)) => overlaps(a.as_str(), b.as_str()),
            (Self::RecycleBin, Self::Archive(_) | Self::ArchiveWrite)
            | (Self::Archive(_) | Self::ArchiveWrite, Self::RecycleBin) => true,
            (Self::ArchiveWrite, Self::ArchiveWrite) => false,
            _ => self == other,
        }
    }
}

pub(super) struct ResourceGuard<'a> {
    owner: &'a Writes,
    keys: Arc<[Key]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FolderOperation {
    Move,
    Recycle,
    Prune,
}

pub(super) struct WritePermit {
    owner: Arc<Writes>,
    id: TxId,
}

pub(super) struct FrozenFolder<'a> {
    owner: &'a Writes,
    path: String,
}

impl Writes {
    /// A poisoned lock means a writer panicked mid-update, so the service needs recovery.
    fn active(&self) -> Result<MutexGuard<'_, Active>> {
        self.state.lock().map_err(|_| Error::Recovery)
    }

    pub(super) fn lock<'r>(
        &self,
        resources: impl IntoIterator<Item = Resource<'r>>,
    ) -> Result<ResourceGuard<'_>> {
        let keys: Arc<[_]> = resources.into_iter().map(Resource::key).collect();
        let mut state = self.active()?;
        state.locks.push(Arc::clone(&keys));
        // Only earlier conflicting requests have priority. No partially held resource set.
        let _ready = self
            .available
            .wait_while(state, |state| {
                state
                    .locks
                    .iter()
                    .take_while(|other| !Arc::ptr_eq(other, &keys))
                    .any(|other| other.iter().any(|a| keys.iter().any(|b| a.conflicts(b))))
            })
            .map_err(|_| Error::Recovery)?;
        Ok(ResourceGuard { owner: self, keys })
    }

    #[cfg(test)]
    pub(super) fn held(&self, resource: Resource<'_>) -> bool {
        let key = resource.key();
        self.active()
            .is_ok_and(|state| state.locks.iter().any(|keys| keys.contains(&key)))
    }

    pub(super) fn admit(self: &Arc<Self>, id: &TxId, paths: &[&FolderPath]) -> Result<WritePermit> {
        self.register(&mut *self.active()?, id, paths)
    }

    fn register(
        self: &Arc<Self>,
        state: &mut Active,
        id: &TxId,
        paths: &[&FolderPath],
    ) -> Result<WritePermit> {
        let paths: Vec<_> = paths.iter().map(|path| path.as_str().to_owned()).collect();
        if let Some((folder, operation)) = state
            .frozen
            .iter()
            .find(|(folder, _)| paths.iter().any(|path| overlaps(folder, path)))
        {
            if *operation == FolderOperation::Prune {
                return Err(Error::Conflict("container history is being pruned".into()));
            }
            return Err(Error::FolderMoving(format!(
                "folder {folder} is moving across disks or being recycled. Retry after the operation completes"
            )));
        }
        state.writes.insert(id.clone(), paths);
        Ok(WritePermit {
            owner: Arc::clone(self),
            id: id.clone(),
        })
    }

    pub(super) fn freeze(
        &self,
        folder: &FolderPath,
        operation: FolderOperation,
    ) -> Result<FrozenFolder<'_>> {
        self.freeze_locked(self.active()?, folder, operation)
    }

    pub(super) fn freeze_move(
        self: &Arc<Self>,
        tx: &TxId,
        from: &FolderPath,
        to: &FolderPath,
    ) -> Result<(WritePermit, FrozenFolder<'_>)> {
        if overlaps(from.as_str(), to.as_str()) {
            return Err(Error::Conflict(
                "cross-disk source and target overlap".into(),
            ));
        }
        let mut state = self.active()?;
        let destination = self.register(&mut state, tx, &[to])?;
        // Register both ends before waiting, so a reverse move cannot wait on our destination.
        let frozen = self.freeze_locked(state, from, FolderOperation::Move)?;
        Ok((destination, frozen))
    }

    fn freeze_locked(
        &self,
        mut state: MutexGuard<'_, Active>,
        folder: &FolderPath,
        operation: FolderOperation,
    ) -> Result<FrozenFolder<'_>> {
        let key = folder.as_str().to_owned();
        if let Some((path, &active)) = state.frozen.iter().find(|(path, _)| overlaps(path, &key)) {
            if operation == FolderOperation::Prune && active == operation && path.len() == key.len()
            {
                return Err(Error::Conflict("container history is being pruned".into()));
            }
            return Err(Error::FolderMoving(
                "another folder is being moved or recycled. Retry after the operation completes"
                    .into(),
            ));
        }
        state.frozen.insert(key.clone(), operation);
        let frozen = FrozenFolder {
            owner: self,
            path: key,
        };
        // Existing writers can still publish while this waits.
        let _ready = self
            .completed
            .wait_while(state, |active| {
                active
                    .writes
                    .values()
                    .flatten()
                    .any(|path| overlaps(&frozen.path, path))
            })
            .map_err(|_| Error::Recovery)?;
        Ok(frozen)
    }
}

impl Drop for ResourceGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.owner.state.lock() {
            state.locks.retain(|entry| !Arc::ptr_eq(entry, &self.keys));
            self.owner.available.notify_all();
        }
    }
}

impl Drop for WritePermit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.owner.state.lock() {
            state.writes.remove(&self.id);
            if !state.frozen.is_empty() {
                self.owner.completed.notify_all();
            }
        }
    }
}

impl Drop for FrozenFolder<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.owner.state.lock() {
            state.frozen.remove(&self.path);
        }
    }
}

fn overlaps(a: &str, b: &str) -> bool {
    if a == "/" || b == "/" {
        return true;
    }
    let mut left = a[1..].split('/');
    let mut right = b[1..].split('/');
    // Disk names identify distinct registrations. Within a disk, ASCII aliases may coincide.
    left.next() == right.next() && left.zip(right).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use crate::service::new_tx_id;

    use super::*;

    #[test]
    fn publications_conflict_by_identity_tree_and_archive_scope() -> Result<()> {
        use Resource::*;

        let parent = FolderPath::parse("/disk/目录")?;
        let child = parent.child("a")?;
        let sibling = parent.child("b")?;
        let neighbor = FolderPath::parse("/disk/目录-old/a")?;
        let id = ContainerId::parse("a".repeat(32))?;
        let archive = RecycleId::parse("a".repeat(32))?;
        let other = RecycleId::parse("b".repeat(32))?;
        let mixed = FolderPath::parse("/data/Foo")?;
        let alias = FolderPath::parse("/data/foo/bar")?;
        let other_disk = FolderPath::parse("/DATA/foo/bar")?;
        let distinct = FolderPath::parse("/data/Foobar")?;
        for (a, b, conflict) in [
            (Path(&parent), Target(&child), true),
            (Target(&mixed), Path(&alias), true),
            (Target(&mixed), Path(&other_disk), false),
            (Path(&mixed), Target(&distinct), false),
            (Path(&parent), Path(&neighbor), false),
            (Path(&child), Target(&sibling), false),
            (Container(&id), Container(&id), true),
            (Container(&id), Archive(&archive), false),
            (Archive(&archive), Archive(&archive), true),
            (Archive(&archive), Archive(&other), false),
            (RecycleBin, Archive(&archive), true),
            (RecycleBin, ArchiveWrite, true),
            (ArchiveWrite, ArchiveWrite, false),
            (ArchiveWrite, Archive(&archive), false),
            (RecycleBin, Path(&parent), false),
        ] {
            assert_eq!(a.key().conflicts(&b.key()), conflict);
            assert_eq!(b.key().conflicts(&a.key()), conflict);
        }
        Ok(())
    }

    #[test]
    fn waiting_for_a_move_does_not_block_an_independent_publication() -> Result<()> {
        let writes = &Writes::default();
        let id = ContainerId::parse("a".repeat(32))?;
        let first = FolderPath::parse("/disk/one")?;
        let second = FolderPath::parse("/disk/two")?;
        let other = FolderPath::parse("/disk/three")?;
        thread::scope(|threads| -> Result<()> {
            let hold = writes.lock([Resource::Path(&first), Resource::Container(&id)])?;
            let timeout = Duration::from_secs(2);
            let (moved, movement) = mpsc::channel();
            let target = &second;
            threads.spawn(move || {
                let permit = writes.lock([Resource::Container(&id), Resource::Target(target)]);
                let _ = moved.send(permit.is_ok());
            });
            let deadline = Instant::now() + timeout;
            while !writes.held(Resource::Target(target)) {
                assert!(
                    Instant::now() < deadline,
                    "the move did not queue for its source container"
                );
                thread::yield_now();
            }
            let (done, independent) = mpsc::channel();
            threads.spawn(move || {
                let permit = writes.lock([Resource::Target(&other)]);
                let _ = done.send(permit.is_ok());
            });
            assert_eq!(independent.recv_timeout(timeout), Ok(true));
            assert!(movement.try_recv().is_err());
            drop(hold);
            assert_eq!(movement.recv_timeout(timeout), Ok(true));
            Ok(())
        })
    }

    #[test]
    fn freezing_a_tree_covers_case_aliases_and_leaves_prefix_neighbors_writable() -> Result<()> {
        let writes = Arc::new(Writes::default());
        let path = FolderPath::parse("/data/Foo")?;
        let _held = writes.freeze(&path, FolderOperation::Recycle)?;
        let alias = FolderPath::parse("/data/foo/file")?;
        let neighbor = FolderPath::parse("/DATA/foobar/file")?;
        assert!(matches!(
            writes.admit(&new_tx_id()?, &[&alias]),
            Err(Error::FolderMoving(_))
        ));
        let _admitted = writes.admit(&new_tx_id()?, &[&neighbor])?;
        Ok(())
    }

    #[test]
    fn pruning_only_rejects_aliased_paths_on_the_same_registered_disk() -> Result<()> {
        let writes = Writes::default();
        let first = FolderPath::parse("/disk/Foo")?;
        let alias = FolderPath::parse("/disk/foo")?;
        let second = FolderPath::parse("/DISK/foo")?;
        let _first = writes.freeze(&first, FolderOperation::Prune)?;
        assert!(matches!(
            writes.freeze(&alias, FolderOperation::Prune),
            Err(Error::Conflict(_))
        ));
        let _second = writes.freeze(&second, FolderOperation::Prune)?;
        Ok(())
    }

    #[test]
    fn independent_cross_disk_moves_can_freeze_and_reverse_moves_are_rejected() -> Result<()> {
        let writes = Arc::new(Writes::default());
        let from = FolderPath::parse("/a/source")?;
        let to = FolderPath::parse("/b/destination")?;
        let _first = writes.freeze_move(&new_tx_id()?, &from, &to)?;
        let _disjoint = writes.freeze_move(
            &new_tx_id()?,
            &FolderPath::parse("/a/two")?,
            &FolderPath::parse("/b/two")?,
        )?;
        assert!(matches!(
            writes.freeze_move(&new_tx_id()?, &to, &from),
            Err(Error::FolderMoving(_))
        ));
        let different = FolderPath::parse("/c/different")?;
        assert!(matches!(
            writes.freeze_move(&new_tx_id()?, &from, &different),
            Err(Error::FolderMoving(_))
        ));
        assert_eq!(writes.active()?.writes.len(), 2);
        Ok(())
    }
}
