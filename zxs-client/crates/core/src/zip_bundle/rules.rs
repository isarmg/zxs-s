use std::{
    fs::{self, File},
    io::Write,
    mem::DropGuard,
    path::{Path, PathBuf},
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{
    domain::{EntryKind, Error, LocalPath, Member, Result, Stamp, invalid},
    store::layout::{
        IGNORE_FILE, WORKSPACE_DIR, exact_entry, kind, move_new, read_small, sync_directory,
    },
};

pub struct Rules(Gitignore, blake3::Hash);

impl Rules {
    pub fn from_file(root: &Path) -> Result<Self> {
        let file = root.join(IGNORE_FILE);
        if !exact_entry(&file)? {
            return Self::from_bytes(&[]);
        }
        match kind(&file)? {
            Some(EntryKind::File) => Self::from_bytes(&read_small(&file)?),
            Some(EntryKind::Directory) => Err(invalid(".zxsignore must be a regular file")),
            None => Self::from_bytes(&[]),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid(".zxsignore must be UTF-8"))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut builder = GitignoreBuilder::new("");
        let invalid_rule = |error| invalid(format!(".zxsignore: {error}"));
        for line in text.lines() {
            builder.add_line(None, line).map_err(invalid_rule)?;
        }
        let rules = builder.build().map_err(invalid_rule)?;
        Ok(Self(rules, blake3::hash(bytes)))
    }

    pub(super) fn check_replacement(&self, root: &Path, next: &Self) -> Result<()> {
        if self.0.num_ignores() != 0
            && self.1 != next.1
            && let Some((member, _)) = inventory(root, next)?
                .into_iter()
                .find(|(member, _)| self.ignores(&member.path, member.kind == EntryKind::Directory))
        {
            return Err(Error::LocalConflict(format!(
                "新忽略规则将纳入本地文件：{}",
                member.path.as_str()
            )));
        }
        Ok(())
    }

    pub fn ignores(&self, path: &LocalPath, is_dir: bool) -> bool {
        if self.0.num_ignores() == 0 || path.is_root() {
            return false;
        }
        let path = Path::new(path.as_str());
        path.ancestors()
            .take_while(|ancestor| !ancestor.as_os_str().is_empty())
            .any(|ancestor| self.ignores_entry(ancestor, is_dir || ancestor != path))
    }

    fn ignores_entry(&self, path: &Path, is_dir: bool) -> bool {
        path != Path::new(IGNORE_FILE) && self.0.matched(path, is_dir).is_ignore()
    }
}

/// # Errors
///
/// Returns an error if the target is unavailable or already contains a .zxsignore file.
pub fn init_bundle(root: &Path, destination: &Path) -> Result<()> {
    if kind(root)? != Some(EntryKind::Directory) {
        return Err(invalid("init-bundle requires an existing directory"));
    }
    let manifest = root.join(IGNORE_FILE);
    let mut file = File::create_new(&manifest)?;
    let created = DropGuard::new(manifest, |path| drop(fs::remove_file(path)));
    file.write_all(b"# Gitignore syntax. Only these rules control the zxs-s bundle.\n.git/\n.zxs/\ntarget/\nnode_modules/\n.DS_Store\n")?;
    file.sync_all()?;
    drop(file);
    sync_directory(root)?;
    if root != destination {
        move_new(root, destination)?;
    }
    drop(DropGuard::dismiss(created));
    Ok(())
}

pub fn manifest_path(root: &Path) -> Result<Option<PathBuf>> {
    let path = root.join(IGNORE_FILE);
    Ok((exact_entry(&path)? && kind(&path)? == Some(EntryKind::File)).then_some(path))
}

pub type ScannedMember = (Member, PathBuf);

pub(crate) fn check_source(source: &Path, depth: usize) -> Result<()> {
    for path in source.ancestors().take(depth) {
        kind(path)?;
    }
    Ok(())
}

pub fn collect(root: &Path, manifest: &Path) -> Result<Vec<ScannedMember>> {
    inventory(root, &Rules::from_bytes(&read_small(manifest)?)?)
}

pub(crate) struct ScannedBundle {
    pub members: Vec<ScannedMember>,
    pub links: Vec<PathBuf>,
    pub manifest_hash: blake3::Hash,
}

pub(crate) fn collect_for_commit(root: &Path, manifest: &Path) -> Result<ScannedBundle> {
    let mut links = Vec::new();
    let rules = Rules::from_bytes(&read_small(manifest)?)?;
    let members = inventory_with_links(root, &rules, Some(&mut links))?;
    Ok(ScannedBundle {
        members,
        links,
        manifest_hash: rules.1,
    })
}

pub(super) fn inventory(root: &Path, rules: &Rules) -> Result<Vec<ScannedMember>> {
    inventory_with_links(root, rules, None)
}

fn inventory_with_links(
    root: &Path,
    rules: &Rules,
    mut skipped_links: Option<&mut Vec<PathBuf>>,
) -> Result<Vec<ScannedMember>> {
    let mut members = Vec::new();
    scan(
        root,
        &LocalPath::parse(".")?,
        rules,
        &mut members,
        &mut skipped_links,
    )?;
    members.sort_unstable_by(|left, right| left.0.path.cmp(&right.0.path));
    Ok(members)
}

fn scan(
    directory: &Path,
    current: &LocalPath,
    rules: &Rules,
    members: &mut Vec<ScannedMember>,
    skipped_links: &mut Option<&mut Vec<PathBuf>>,
) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let raw_name = entry.file_name();
        if raw_name == WORKSPACE_DIR {
            continue;
        }
        let raw_ignored = || {
            let path = Path::new(current.as_str()).join(&raw_name);
            rules.0.matched(path, file_type.is_dir()).is_ignore()
        };
        if file_type.is_symlink() {
            if let Some(links) = skipped_links
                && !raw_ignored()
            {
                links.push(entry.path());
            }
            continue;
        }
        let relative = raw_name
            .to_str()
            .ok_or_else(|| invalid("invalid_name: bundle path is not UTF-8"))
            .and_then(|name| current.child(name));
        let relative = match relative {
            Ok(path) => path,
            Err(_) if !raw_name.as_encoded_bytes().contains(&b'\\') && raw_ignored() => continue,
            Err(error) => return Err(error),
        };
        // The scan only descends into included directories.
        if rules.ignores_entry(Path::new(relative.as_str()), file_type.is_dir()) {
            continue;
        }
        let source = entry.path();
        let kind = if file_type.is_dir() {
            check_source(&source, relative.depth())?;
            scan(&source, &relative, rules, members, skipped_links)?;
            EntryKind::Directory
        } else if file_type.is_file() {
            EntryKind::File
        } else {
            return Err(invalid(format!(
                "unsupported bundle entry {}",
                source.display()
            )));
        };
        let stamp = (kind == EntryKind::File)
            .then(|| Stamp::from_metadata(&entry.metadata()?))
            .transpose()?;
        let member = Member {
            path: relative,
            kind,
            stamp,
        };
        members.push((member, source));
    }
    Ok(())
}
