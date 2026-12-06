use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::{ContainerId, Error, FolderPath, RecycleId, Result};

/// FIFO publication locks for overlapping resources.
#[derive(Default)]
pub(super) struct Writes {
    locks: Mutex<Vec<Arc<[Key]>>>,
    available: Condvar,
}

#[derive(Clone, Copy)]
pub(super) enum Resource<'a> {
    Path(&'a FolderPath),
    Container(&'a ContainerId),
    Archive(&'a RecycleId),
}

#[derive(PartialEq, Eq)]
enum Key {
    Path(FolderPath),
    Container(ContainerId),
    Archive(RecycleId),
}

impl Resource<'_> {
    fn key(self) -> Key {
        match self {
            Self::Path(p) => Key::Path(p.clone()),
            Self::Container(id) => Key::Container(id.clone()),
            Self::Archive(id) => Key::Archive(id.clone()),
        }
    }
}

impl Key {
    fn conflicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Path(a), Self::Path(b)) => overlaps(a.as_str(), b.as_str()),
            _ => self == other,
        }
    }
}

#[must_use = "dropping this guard releases the resource locks"]
pub(super) struct ResourceGuard<'a> {
    owner: &'a Writes,
    keys: Arc<[Key]>,
}

impl Writes {
    /// A poisoned lock means a writer panicked mid-update, so the service needs recovery.
    fn pending(&self) -> Result<MutexGuard<'_, Vec<Arc<[Key]>>>> {
        self.locks.lock().map_err(|_| Error::Recovery)
    }

    pub(super) fn lock<'r>(
        &self,
        resources: impl IntoIterator<Item = Resource<'r>>,
    ) -> Result<ResourceGuard<'_>> {
        let keys: Arc<[_]> = resources.into_iter().map(Resource::key).collect();
        let mut pending = self.pending()?;
        pending.push(Arc::clone(&keys));
        // Only earlier conflicting requests have priority. No partially held resource set.
        let _ready = self
            .available
            .wait_while(pending, |pending| {
                pending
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
        self.pending()
            .is_ok_and(|pending| pending.iter().any(|keys| keys.contains(&key)))
    }
}

impl Drop for ResourceGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.owner.locks.lock() {
            pending.retain(|entry| !Arc::ptr_eq(entry, &self.keys));
            self.owner.available.notify_all();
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

    use crate::domain::FileName;

    use super::*;

    #[test]
    fn publications_conflict_by_identity_tree_and_archive_scope() -> Result<()> {
        use Resource::*;

        let parent = FolderPath::parse("/disk/目录")?;
        let child = parent.child(&FileName::parse("a")?)?;
        let sibling = parent.child(&FileName::parse("b")?)?;
        let neighbor = FolderPath::parse("/disk/目录-old/a")?;
        let id = ContainerId::parse("a".repeat(32))?;
        let archive = RecycleId::parse("a".repeat(32))?;
        let other = RecycleId::parse("b".repeat(32))?;
        let mixed = FolderPath::parse("/data/Foo")?;
        let alias = FolderPath::parse("/data/foo/bar")?;
        let other_disk = FolderPath::parse("/DATA/foo/bar")?;
        let distinct = FolderPath::parse("/data/Foobar")?;
        for (a, b, conflict) in [
            (Path(&parent), Path(&child), true),
            (Path(&mixed), Path(&alias), true),
            (Path(&mixed), Path(&other_disk), false),
            (Path(&mixed), Path(&distinct), false),
            (Path(&parent), Path(&neighbor), false),
            (Path(&child), Path(&sibling), false),
            (Container(&id), Container(&id), true),
            (Container(&id), Archive(&archive), false),
            (Archive(&archive), Archive(&archive), true),
            (Archive(&archive), Archive(&other), false),
            (Archive(&archive), Path(&parent), false),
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
                let permit = writes.lock([Resource::Container(&id), Resource::Path(target)]);
                let _ = moved.send(permit.is_ok());
            });
            let deadline = Instant::now() + timeout;
            while !writes.held(Resource::Path(target)) {
                assert!(
                    Instant::now() < deadline,
                    "the move did not queue for its source container"
                );
                thread::yield_now();
            }
            let (done, independent) = mpsc::channel();
            threads.spawn(move || {
                let permit = writes.lock([Resource::Path(&other)]);
                let _ = done.send(permit.is_ok());
            });
            assert_eq!(independent.recv_timeout(timeout), Ok(true));
            assert!(movement.try_recv().is_err());
            drop(hold);
            assert_eq!(movement.recv_timeout(timeout), Ok(true));
            Ok(())
        })
    }
}
