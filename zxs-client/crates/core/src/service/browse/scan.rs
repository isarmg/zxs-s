use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use super::{
    EntryKind, IGNORE_FILE, LocalPath, MAX_UNTRACKED, Result, ScanPurpose, Status, WORKSPACE_DIR,
    WorkspaceSearch, has_manifest, invalid, local_entry, local_kind, read_directory, untracked,
};
use crate::store::layout::Layout;

pub(super) fn search_files(
    physical: &Path,
    directory: &LocalPath,
    query: &str,
    page: &mut WorkspaceSearch,
) -> Result<bool> {
    for child in read_directory(physical)?.into_iter().flatten() {
        let child = child?;
        let name = child.file_name();
        let Some(entry) = local_entry(directory, &name, child.file_type()?) else {
            continue;
        };
        if entry.kind == EntryKind::File
            && (name == IGNORE_FILE || !entry.path.name().contains(query))
        {
            continue;
        }
        if entry.kind == EntryKind::Directory {
            if search_files(&child.path(), &entry.path, query, page)? {
                return Ok(true);
            }
        } else {
            if page.entries.len() == MAX_UNTRACKED {
                return Ok(true);
            }
            page.entries.push(entry);
        }
    }
    Ok(false)
}

pub(super) struct Scan<'a> {
    layout: &'a Layout,
    parents: &'a HashSet<LocalPath>,
    tracked: &'a HashSet<LocalPath>,
    links: &'a mut Vec<PathBuf>,
    pub(super) entries: Vec<Status>,
    pub(super) invalid_locations: BTreeSet<LocalPath>,
    pub(super) directories: Vec<LocalPath>,
    pub(super) local_kinds: BTreeMap<LocalPath, EntryKind>,
    pub(super) invalid_names: Vec<(PathBuf, String)>,
    purpose: ScanPurpose,
}

impl<'a> Scan<'a> {
    pub(super) fn new(
        layout: &'a Layout,
        (parents, tracked): (&'a HashSet<LocalPath>, &'a HashSet<LocalPath>),
        links: &'a mut Vec<PathBuf>,
        purpose: ScanPurpose,
    ) -> Self {
        Self {
            layout,
            parents,
            tracked,
            links,
            entries: Vec::new(),
            invalid_locations: BTreeSet::new(),
            directories: Vec::new(),
            local_kinds: BTreeMap::new(),
            invalid_names: Vec::new(),
            purpose,
        }
    }

    pub(super) fn scan(&mut self, root: &LocalPath) -> Result<bool> {
        if self.tracked.contains(root) {
            return Ok(false);
        }
        let physical = self.layout.path(root)?;
        self.is_new_bundle(root, &physical)?;
        self.scan_children(root, &physical)
    }

    fn scan_children(&mut self, directory: &LocalPath, physical: &Path) -> Result<bool> {
        let Some(children) = read_directory(physical)? else {
            return Ok(false);
        };
        let committing = matches!(self.purpose, ScanPurpose::Commit);
        let mut has_entries = false;
        for next in children {
            let next = next?;
            let name = next.file_name();
            let file_type = next.file_type()?;
            if file_type.is_symlink() {
                if committing || self.links.len() < MAX_UNTRACKED {
                    self.links.push(next.path());
                }
                continue;
            }
            let Some(kind) = local_kind(file_type) else {
                continue;
            };
            let regular = kind == EntryKind::File;
            if name == WORKSPACE_DIR || regular && name == IGNORE_FILE {
                continue;
            }
            has_entries = true;
            let path = match name
                .to_str()
                .ok_or_else(|| invalid("invalid_name: local name is not UTF-8"))
                .and_then(|name| directory.child(name))
            {
                Ok(path) => path,
                Err(error) => {
                    if committing {
                        self.invalid_names.push((next.path(), error.to_string()));
                    }
                    continue;
                }
            };
            let actual = next.path();
            if matches!(self.purpose, ScanPurpose::Browse) {
                self.local_kinds.insert(path.clone(), kind);
            }
            if self.tracked.contains(&path) {
                continue;
            }
            let bundle = !regular && self.is_new_bundle(&path, &actual)?;
            if regular || bundle {
                if self.full() {
                    return Ok(true);
                }
                self.entries.push(untracked(path, bundle));
            } else if matches!(self.purpose, ScanPurpose::Browse) {
                self.directories.push(path);
            } else if self.scan_children(&path, &actual)? {
                return Ok(true);
            }
        }
        if committing && !has_entries && directory.depth() > 1 {
            self.directories.push(directory.clone());
        }
        Ok(false)
    }

    fn full(&self) -> bool {
        matches!(self.purpose, ScanPurpose::Status) && self.entries.len() >= MAX_UNTRACKED
    }

    fn is_new_bundle(&mut self, path: &LocalPath, physical: &Path) -> Result<bool> {
        if !has_manifest(physical)? {
            return Ok(false);
        }
        if path.depth() < 2 || self.parents.contains(path) {
            self.invalid_locations.insert(path.clone());
            return Ok(false);
        }
        Ok(true)
    }
}
