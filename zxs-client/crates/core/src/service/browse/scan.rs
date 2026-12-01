use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use unicode_normalization::{UnicodeNormalization, is_nfc};

use super::{
    DirectoryEntry, EntryKind, FileState, IGNORE_FILE, LocalPath, MAX_UNTRACKED, Result,
    ScanPurpose, Status, WORKSPACE_DIR, WorkspaceSearch, has_manifest, local_entry, read_directory,
    untracked,
};
use crate::{domain::file_name_key, store::layout::Layout};

pub(super) fn search_files(
    physical: &Path,
    directory: &LocalPath,
    query: &str,
    page: &mut WorkspaceSearch,
) -> Result<bool> {
    let mut duplicate_names = None;
    for child in read_directory(physical)?.into_iter().flatten() {
        let child = child?;
        let name = child.file_name();
        let Some(entry) = local_entry(directory, &name, child.file_type()?) else {
            continue;
        };
        if entry.kind == EntryKind::File
            && (name.eq_ignore_ascii_case(IGNORE_FILE)
                || !file_name_key(entry.path.name()).contains(query))
        {
            continue;
        }
        if name.to_str().is_some_and(|name| !is_nfc(name)) {
            let duplicates = match &duplicate_names {
                Some(names) => names,
                None => duplicate_names.insert(duplicate_spellings(physical)?),
            };
            if duplicates.contains(entry.path.name()) {
                page.name_conflicts = true;
                continue;
            }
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

fn duplicate_spellings(physical: &Path) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    let mut duplicates = HashSet::new();
    for child in read_directory(physical)?.into_iter().flatten() {
        if let Ok(name) = child?.file_name().into_string() {
            let normalized: String = name.nfc().collect();
            if !names.insert(normalized.clone()) {
                duplicates.insert(normalized);
            }
        }
    }
    Ok(duplicates)
}

pub(super) struct Scan<'a> {
    layout: &'a Layout,
    parents: &'a HashSet<String>,
    tracked: &'a HashSet<String>,
    aliases: HashMap<String, (EntryKind, BTreeSet<LocalPath>)>,
    links: &'a mut Vec<PathBuf>,
    pub(super) entries: Vec<Status>,
    pub(super) invalid_locations: BTreeSet<LocalPath>,
    pub(super) directories: Vec<LocalPath>,
    pub(super) name_conflicts: HashSet<(LocalPath, String)>,
    pub(super) invalid_names: Vec<PathBuf>,
    purpose: ScanPurpose,
}

impl<'a> Scan<'a> {
    pub(super) fn new(
        layout: &'a Layout,
        (parents, tracked): (&'a HashSet<String>, &'a HashSet<String>),
        statuses: &[Status],
        links: &'a mut Vec<PathBuf>,
        purpose: ScanPurpose,
    ) -> Self {
        Self {
            layout,
            parents,
            tracked,
            aliases: statuses
                .iter()
                .filter(|entry| matches!(entry.state, FileState::Missing))
                .map(|entry| {
                    let kind = if entry.bundle {
                        EntryKind::Directory
                    } else {
                        EntryKind::File
                    };
                    (entry.path.key(), (kind, BTreeSet::new()))
                })
                .collect(),
            links,
            entries: Vec::new(),
            invalid_locations: BTreeSet::new(),
            directories: Vec::new(),
            name_conflicts: HashSet::new(),
            invalid_names: Vec::new(),
            purpose,
        }
    }

    pub(super) fn attach_aliases(&mut self, entries: &mut [Status]) {
        for entry in entries {
            if self.aliases.is_empty() {
                break;
            }
            if matches!(entry.state, FileState::Missing)
                && let Some((_, paths)) = self.aliases.remove(&entry.path.key())
            {
                entry.spelling_aliases = paths
                    .into_iter()
                    .filter(|path| path != &entry.path)
                    .collect();
            }
        }
    }

    pub(super) fn scan(&mut self, root: &LocalPath) -> Result<bool> {
        if self.tracked.contains(&root.key()) {
            return Ok(false);
        }
        let physical = self.layout.path(root)?;
        self.is_new_bundle(root, &physical)?;
        let truncated = self.scan_children(root, &physical)?;
        if matches!(self.purpose, ScanPurpose::Browse)
            && !root.is_root()
            && !self.aliases.is_empty()
        {
            // Browse only lists the current level. Check equivalent parent spellings
            // without adding their untracked entries to this page.
            let parts: Vec<_> = root.as_str().split('/').map(file_name_key).collect();
            self.scan_alias_parents(
                &LocalPath::parse(".")?,
                &self.layout.root,
                &parts,
                &physical,
            )?;
        }
        Ok(truncated)
    }

    fn scan_alias_parents(
        &mut self,
        directory: &LocalPath,
        physical: &Path,
        parts: &[String],
        scanned: &Path,
    ) -> Result<()> {
        if parts.is_empty() && physical == scanned {
            return Ok(());
        }
        for child in read_directory(physical)?.into_iter().flatten() {
            let child = child?;
            let name = child.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some((part, remaining)) = parts.split_first() {
                if file_name_key(name) == *part
                    && child.file_type()?.is_dir()
                    && let Ok(path) = directory.child(name)
                {
                    self.scan_alias_parents(&path, &child.path(), remaining, scanned)?;
                }
            } else if let Some(entry) = local_entry(directory, name.as_ref(), child.file_type()?) {
                let key = entry.path.key();
                self.record_alias(&key, entry.path, entry.kind);
            }
        }
        Ok(())
    }

    fn scan_children(&mut self, directory: &LocalPath, physical: &Path) -> Result<bool> {
        let Some(children) = read_directory(physical)? else {
            return Ok(false);
        };
        let committing = matches!(self.purpose, ScanPurpose::Commit);
        let mut names = HashSet::new();
        let mut has_entries = false;
        for next in children {
            let next = next?;
            let name = next.file_name();
            if committing
                && let Some(name) = name.to_str()
                && let Some(key) = names.replace(file_name_key(name))
            {
                self.name_conflicts.insert((directory.clone(), key));
            }
            let file_type = next.file_type()?;
            if file_type.is_symlink() {
                if committing || self.links.len() < MAX_UNTRACKED {
                    self.links.push(next.path());
                }
                continue;
            }
            let regular = file_type.is_file();
            if !(regular || file_type.is_dir())
                || name.eq_ignore_ascii_case(WORKSPACE_DIR)
                || regular && name.eq_ignore_ascii_case(IGNORE_FILE)
            {
                continue;
            }
            has_entries = true;
            let Some(DirectoryEntry { path, kind }) = local_entry(directory, &name, file_type)
            else {
                if committing {
                    self.invalid_names.push(next.path());
                }
                continue;
            };
            let actual = next.path();
            if !committing && name.to_str().is_some_and(|name| !is_nfc(name)) {
                self.layout.local(&actual)?;
            }
            let key = path.key();
            if self.tracked.contains(&key) {
                self.record_alias(&key, path, kind);
                continue;
            }
            let bundle = kind == EntryKind::Directory && self.is_new_bundle(&path, &actual)?;
            if kind == EntryKind::File || bundle {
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

    fn record_alias(&mut self, key: &str, path: LocalPath, kind: EntryKind) {
        if let Some((expected, paths)) = self.aliases.get_mut(key)
            && kind == *expected
        {
            paths.insert(path);
        }
    }

    fn full(&self) -> bool {
        matches!(self.purpose, ScanPurpose::Status) && self.entries.len() >= MAX_UNTRACKED
    }

    fn is_new_bundle(&mut self, path: &LocalPath, physical: &Path) -> Result<bool> {
        if !has_manifest(physical)? {
            return Ok(false);
        }
        if path.depth() < 2 || self.parents.contains(&path.key()) {
            self.invalid_locations.insert(path.clone());
            return Ok(false);
        }
        Ok(true)
    }
}
