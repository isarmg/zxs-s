use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::ErrorKind,
    path::Path,
};

use serde::Deserialize;

use super::{archive::Bundle, rules::Rules};
use crate::{
    domain::ContentHashes,
    domain::{BundlePlan, CheckoutFile, EntryKind, Error, LocalPath, Member, Result, Snapshot},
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
    verified: Option<&ContentHashes>,
    backup_directories: bool,
    saved_backup: Option<&Path>,
) -> Result<BundlePlan> {
    let rules = Rules::from_file(local_rules_root(root, saved_backup)?)?;
    let members = super::rules::inventory(root, &rules)?;
    let expected = members.len();
    let mut files = BTreeMap::new();
    let mut directories = Vec::new();
    for (Member { path, kind, .. }, source) in members {
        match kind {
            EntryKind::Directory => directories.push(path),
            EntryKind::File => {
                let old = Some(if let Some(ContentHashes::Bundle(hashes)) = verified {
                    hashes.get(&path).cloned().ok_or(Error::CheckoutConflict)?
                } else {
                    super::check_source(&source, path.depth())?;
                    digest::file(&source)?
                });
                files.insert(path, CheckoutFile { old, new: None });
            }
        }
    }
    if fs::read_dir(root)?.count() + entry_count(root, directories.iter())? != expected {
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
    let prior = match previous {
        Some(Snapshot::Bundle(members)) => members.as_slice(),
        _ => &[],
    };
    let expanded = bundle.extract(stage)?;
    if kind(path)? == Some(EntryKind::Directory) {
        check_target_names(path, expanded.members.keys())?;
    }
    let rules_root = local_rules_root(path, saved_backup)?;
    let rules = Rules::from_file(rules_root)?;
    let incoming = bundle.rules();
    rules.check_replacement(path, incoming)?;
    let local_bundle = retry && previous.is_none() && super::manifest_path(rules_root)?.is_some();
    let backup_directories =
        retry && (local_bundle || matches!(previous, Some(Snapshot::Bundle(_))));
    let mut removal = if kind(path)? == Some(EntryKind::Directory) {
        let observed;
        let prior = if local_bundle {
            observed = super::rules::inventory(path, &rules)?
                .into_iter()
                .map(|(member, _)| member)
                .collect::<Vec<_>>();
            &observed
        } else {
            prior
        };
        let backup_additions = backup_directories && !local_bundle;
        let mut removal = plan(
            path,
            prior,
            &expanded.members,
            (&rules, incoming),
            retry,
            backup_additions,
        )?;
        if backup_additions {
            add_local_backups(
                path,
                &mut removal,
                prior,
                &expanded.members,
                (&rules, incoming),
            )?;
        }
        for directory in &removal.replacement_directories {
            require_removable_tree(
                path,
                directory,
                &removal.directories,
                removal.files.iter().chain(&removal.directories),
            )?;
        }
        removal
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
    replacement_directories: Vec<LocalPath>,
    new_type_replacements: BTreeMap<LocalPath, EntryKind>,
}

fn add_local_backups(
    path: &Path,
    removal: &mut Removal,
    prior: &[Member],
    next: &BTreeMap<LocalPath, EntryKind>,
    (local, incoming): (&Rules, &Rules),
) -> Result<()> {
    let first_added = removal.directories.len();
    let tracked: HashSet<_> = prior.iter().map(|member| &member.path).collect();
    for (member, _) in super::rules::inventory(path, local)? {
        let name = member.path;
        if tracked.contains(&name)
            || incoming.ignores(&name, member.kind == EntryKind::Directory)
            || (next.contains_key(&name)
                && removal.new_type_replacements.get(&name) != Some(&member.kind))
        {
            continue;
        }
        removal.new_type_replacements.remove(&name);
        match member.kind {
            EntryKind::File => removal.files.push(name),
            EntryKind::Directory => removal.directories.push(name),
        }
    }
    if let Some((missing, _)) = removal.new_type_replacements.first_key_value() {
        return Err(collision(&checked_join(path, missing)?));
    }
    check_added_directory_replacements(path, removal, first_added, next)
}

fn check_added_directory_replacements(
    root: &Path,
    removal: &Removal,
    first_added: usize,
    incoming: &BTreeMap<LocalPath, EntryKind>,
) -> Result<()> {
    let added = &removal.directories[first_added..];
    if added.is_empty() {
        return Ok(());
    }
    let mut checked = HashSet::new();
    for directory in added {
        if !incoming.contains_key(directory)
            || std::iter::successors(directory.parent(), LocalPath::parent)
                .any(|parent| checked.contains(&parent))
        {
            continue;
        }
        require_removable_tree(
            root,
            directory,
            &removal.directories,
            removal.files.iter().chain(&removal.directories),
        )?;
        checked.insert(directory);
    }
    Ok(())
}

fn plan(
    root: &Path,
    old: &[Member],
    next: &BTreeMap<LocalPath, EntryKind>,
    (local, incoming): (&Rules, &Rules),
    retry: bool,
    backup_additions: bool,
) -> Result<Removal> {
    let mut removal = Removal::default();
    let mut removable = BTreeMap::new();
    let mut paths = ExactPaths::default();
    for Member {
        path,
        kind: prior_kind,
        ..
    } in old
    {
        let actual = match kind(&paths.join(root, path)?)? {
            Some(actual) if retry || actual == *prior_kind => actual,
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
        removable.insert(path.clone(), actual);
        if is_dir {
            removal.directories.push(path.clone());
        } else {
            removal.files.push(path.clone());
        }
    }
    for (path, desired) in next {
        let target = paths.join(root, path)?;
        let previous = removable.get(path);
        if previous == Some(&EntryKind::Directory)
            && path.parent().and_then(|parent| removable.get(&parent))
                != Some(&EntryKind::Directory)
        {
            removal.replacement_directories.push(path.clone());
        }
        match (kind(&target)?, previous) {
            (None, _) | (Some(_), Some(_)) => {}
            (Some(EntryKind::Directory), None) if *desired == EntryKind::Directory => {}
            (Some(EntryKind::File), None) if retry && *desired == EntryKind::File => {
                removal.files.push(path.clone());
            }
            (Some(actual), None) if backup_additions => {
                removal.new_type_replacements.insert(path.clone(), actual);
            }
            (Some(_), None) => return Err(collision(&target)),
        }
    }
    Ok(removal)
}

fn require_removable_tree<'a>(
    root: &Path,
    removed: &LocalPath,
    directories: &[LocalPath],
    planned: impl Iterator<Item = &'a LocalPath>,
) -> Result<()> {
    let dirs = directories
        .iter()
        .filter(|dir| *dir == removed || dir.below(removed));
    if entry_count(root, dirs)? != planned.filter(|entry| entry.below(removed)).count() {
        return Err(collision(&checked_join(root, removed)?));
    }
    Ok(())
}

fn entry_count<'a>(root: &Path, dirs: impl Iterator<Item = &'a LocalPath>) -> Result<usize> {
    dirs.map(|dir| Ok(fs::read_dir(checked_join(root, dir)?)?.count()))
        .sum()
}

fn collision(path: &Path) -> Error {
    Error::LocalConflict(format!("本地存在未纳入目录包的内容：{}", path.display()))
}
