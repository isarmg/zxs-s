use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{self, ErrorKind},
    path::Path,
};

use serde::Deserialize;

use super::{
    archive::Bundle,
    rules::{Rules, ScannedMember},
};
use crate::{
    domain::{BundlePlan, CheckoutFile, EntryKind, Error, LocalPath, Result, Snapshot},
    store::{
        digest,
        layout::{ExactPaths, IGNORE_FILE, TempDir, checked_join, exact_entry, kind, parent},
    },
};

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Checkout {
    #[default]
    IfClean,
    Backup,
    #[serde(skip)]
    ReplaceExisting,
}

pub fn plan_retirement(
    root: &Path,
    verified: Option<&Snapshot>,
    backup_directories: bool,
    saved_backup: Option<&Path>,
) -> Result<BundlePlan> {
    let rules = Rules::from_file(local_rules_root(root, saved_backup)?)?;
    let members = super::rules::inventory(root, &rules)?;
    let expected = members.len();
    let mut files = BTreeMap::new();
    let mut directories = Vec::new();
    for ScannedMember {
        path,
        source,
        stamp,
    } in members
    {
        if stamp.is_none() {
            directories.push(path);
            continue;
        }
        let hash = if let Some(Snapshot::Bundle(members)) = verified {
            members
                .get(&path)
                .and_then(Option::as_ref)
                .ok_or(Error::CheckoutConflict)?
                .blake3
                .clone()
        } else {
            super::check_source(&source, path.depth())?;
            digest::file(&source)?
        };
        files.insert(
            path,
            CheckoutFile {
                old: Some(hash),
                new: None,
            },
        );
    }
    if count_entries(fs::read_dir(root)?)? + entry_count(root, directories.iter())? != expected {
        return Err(collision(root));
    }
    directories.sort_unstable_by_key(|path| std::cmp::Reverse(path.depth()));
    Ok(BundlePlan {
        files,
        members: BTreeMap::new(),
        remove_directories: directories,
        backup_directories,
    })
}

pub fn plan_bundle(
    path: &Path,
    stage: &Path,
    bundle: &mut Bundle,
    previous: Option<&Snapshot>,
    retry: bool,
    saved_backup: Option<&Path>,
) -> Result<BundlePlan> {
    let expanded = bundle.extract(stage)?;
    if kind(path)? == Some(EntryKind::Directory) {
        check_target_names(path, expanded.members.keys())?;
    }
    let rules_root = local_rules_root(path, saved_backup)?;
    let rules = Rules::from_file(rules_root)?;
    let incoming = bundle.rules();
    rules.check_replacement(path, incoming)?;
    let local_bundle = retry && previous.is_none() && super::manifest_path(rules_root)?.is_some();
    let tracked = match previous {
        Some(Snapshot::Bundle(members)) => Some(members),
        _ => None,
    };
    let backup_directories = retry && (local_bundle || tracked.is_some());
    let mut removal = if kind(path)? == Some(EntryKind::Directory) {
        let observed = if local_bundle {
            super::rules::inventory(path, &rules)?
        } else {
            Vec::new()
        };
        let scanned = observed.iter().map(|member| {
            (
                &member.path,
                EntryKind::from_is_file(member.stamp.is_some()),
            )
        });
        let saved = tracked
            .into_iter()
            .flatten()
            .map(|(name, file)| (name, EntryKind::from_is_file(file.is_some())));
        plan(
            path,
            scanned.chain(saved),
            &expanded.members,
            (&rules, incoming),
            retry,
            backup_directories && !local_bundle,
        )?
    } else {
        Removal::default()
    };
    removal
        .directories
        .sort_unstable_by_key(|path| std::cmp::Reverse(path.depth()));
    let mut files = BTreeMap::<LocalPath, CheckoutFile>::new();
    let mut paths = ExactPaths::default();
    for member in removal.files {
        let old = digest::file(&paths.join(path, &member)?)?;
        files.entry(member).or_default().old = Some(old);
    }
    for (member, hash) in expanded.hashes {
        files.entry(member).or_default().new = Some(hash);
    }
    Ok(BundlePlan {
        files,
        members: expanded.members,
        remove_directories: removal.directories,
        backup_directories,
    })
}

pub(super) fn check_target_names<'a>(
    root: &Path,
    members: impl Iterator<Item = &'a LocalPath>,
) -> Result<()> {
    let mut paths = ExactPaths::default();
    let mut siblings = BTreeMap::<_, Vec<_>>::new();
    let all: BTreeSet<_> = members
        .flat_map(|member| std::iter::successors(Some(member.clone()), LocalPath::parent))
        .filter(|member| !member.is_root())
        .collect();
    for member in &all {
        if let Some(folder) = member.parent() {
            siblings.entry(folder).or_default().push(member.name());
        }
    }
    for (folder, names) in siblings {
        let directory = paths.join(root, &folder)?;
        let mut all_present = true;
        for name in &names {
            let candidate = paths.join(root, &folder.child(name)?)?;
            all_present &= paths.contains(&candidate)?;
        }
        if all_present {
            continue;
        }
        let mut base = directory.as_path();
        while kind(base)? != Some(EntryKind::Directory) {
            base = parent(base)?;
        }
        let probe = TempDir::create(base)?;
        for &name in &names {
            match fs::File::create_new(probe.child(name)) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    return Err(collision(&directory.join(name)));
                }
                Err(error) => return Err(error.into()),
            }
        }
        let mut probe_entries = ExactPaths::default();
        for name in names {
            if !probe_entries.contains(&probe.child(name))? {
                return Err(collision(&directory.join(name)));
            }
        }
    }
    Ok(())
}

fn local_rules_root<'a>(path: &'a Path, saved_backup: Option<&'a Path>) -> Result<&'a Path> {
    Ok(match saved_backup {
        Some(backup) if !exact_entry(&path.join(IGNORE_FILE))? => backup,
        _ => path,
    })
}

#[derive(Default)]
struct Removal {
    files: Vec<LocalPath>,
    directories: Vec<LocalPath>,
    new_type_replacements: BTreeMap<LocalPath, EntryKind>,
}

fn add_local_backups(
    path: &Path,
    removal: &mut Removal,
    prior: &HashSet<&LocalPath>,
    next: &BTreeMap<LocalPath, EntryKind>,
    (local, incoming): (&Rules, &Rules),
) -> Result<()> {
    for member in super::rules::inventory(path, local)? {
        let kind = EntryKind::from_is_file(member.stamp.is_some());
        let name = member.path;
        if prior.contains(&name)
            || incoming.ignores(&name, kind == EntryKind::Directory)
            || (next.contains_key(&name) && removal.new_type_replacements.get(&name) != Some(&kind))
        {
            continue;
        }
        removal.new_type_replacements.remove(&name);
        match kind {
            EntryKind::File => removal.files.push(name),
            EntryKind::Directory => removal.directories.push(name),
        }
    }
    if let Some((missing, _)) = removal.new_type_replacements.first_key_value() {
        return Err(collision(&checked_join(path, missing)?));
    }
    Ok(())
}

fn plan<'a>(
    root: &Path,
    old: impl Iterator<Item = (&'a LocalPath, EntryKind)> + Clone,
    next: &BTreeMap<LocalPath, EntryKind>,
    (local, incoming): (&Rules, &Rules),
    retry: bool,
    backup_additions: bool,
) -> Result<Removal> {
    let mut removal = Removal::default();
    let mut removable = HashSet::new();
    let mut paths = ExactPaths::default();
    for (path, prior_kind) in old.clone() {
        let actual = match kind(&paths.join(root, path)?)? {
            Some(actual) if retry || actual == prior_kind => actual,
            None if retry => continue,
            _ => return Err(Error::CheckoutConflict),
        };
        let is_dir = actual == EntryKind::Directory;
        if local.ignores(path, is_dir)
            || incoming.ignores(path, is_dir)
            || (is_dir && next.get(path) == Some(&EntryKind::Directory))
        {
            continue;
        }
        removable.insert(path);
        if is_dir {
            removal.directories.push(path.clone());
        } else {
            removal.files.push(path.clone());
        }
    }
    for (path, desired) in next {
        let target = paths.join(root, path)?;
        match kind(&target)? {
            None => {}
            Some(_) if removable.contains(path) => {}
            Some(EntryKind::Directory) if *desired == EntryKind::Directory => {}
            Some(EntryKind::File) if retry && *desired == EntryKind::File => {
                removal.files.push(path.clone());
            }
            Some(actual) if backup_additions => {
                removal.new_type_replacements.insert(path.clone(), actual);
            }
            Some(_) => return Err(collision(&target)),
        }
    }
    if backup_additions {
        let tracked = old.map(|(path, _)| path).collect();
        add_local_backups(root, &mut removal, &tracked, next, (local, incoming))?;
    }
    for directory in &removal.directories {
        if next.get(directory) == Some(&EntryKind::File) {
            require_removable_tree(root, directory, &removal)?;
        }
    }
    Ok(removal)
}

fn require_removable_tree(root: &Path, removed: &LocalPath, removal: &Removal) -> Result<()> {
    let dirs = removal
        .directories
        .iter()
        .filter(|dir| *dir == removed || dir.below(removed));
    let planned = removal.files.iter().chain(&removal.directories);
    if entry_count(root, dirs)? != planned.filter(|entry| entry.below(removed)).count() {
        return Err(collision(&checked_join(root, removed)?));
    }
    Ok(())
}

fn entry_count<'a>(root: &Path, dirs: impl Iterator<Item = &'a LocalPath>) -> Result<usize> {
    dirs.map(|dir| count_entries(fs::read_dir(checked_join(root, dir)?)?))
        .sum()
}

pub(super) fn count_entries(
    mut entries: impl Iterator<Item = io::Result<fs::DirEntry>>,
) -> Result<usize> {
    Ok(entries.try_fold(0, |count, entry| entry.map(|_| count + 1))?)
}

fn collision(path: &Path) -> Error {
    Error::LocalConflict(format!("本地存在未纳入目录包的内容：{}", path.display()))
}
