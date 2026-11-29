use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    mem::DropGuard,
    path::{Path, PathBuf},
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use unicode_normalization::UnicodeNormalization;

use crate::{
    domain::{EntryKind, Error, LocalPath, Member, Result, Stamp, invalid},
    store::layout::{IGNORE_FILE, WORKSPACE_DIR, kind, move_new, read_small},
};

pub struct Rules(Gitignore, blake3::Hash);

impl Rules {
    pub fn from_file(root: &Path) -> Result<Self> {
        let file = root.join(IGNORE_FILE);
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
        for line in text.nfc().collect::<String>().lines() {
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
        if path.as_str() == IGNORE_FILE || path.is_root() {
            return false;
        }
        self.0.matched(Path::new(path.as_str()), is_dir).is_ignore()
            || path
                .parent()
                .is_some_and(|parent| self.ignores(&parent, true))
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
    if root != destination {
        move_new(root, destination)?;
    }
    drop(DropGuard::dismiss(created));
    Ok(())
}

pub fn manifest_path(root: &Path) -> Result<Option<PathBuf>> {
    let path = root.join(IGNORE_FILE);
    Ok((kind(&path)? == Some(EntryKind::File)).then_some(path))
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
    let mut keys = HashSet::new();
    if members
        .iter()
        .any(|(member, _)| !keys.insert(super::member_key(&member.path)))
    {
        return Err(invalid(
            "bundle contains paths that differ only by letter case",
        ));
    }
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
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(raw) => {
                let path = Path::new(current.as_str()).join(&raw);
                if !raw.as_encoded_bytes().contains(&b'\\')
                    && rules.0.matched(path, file_type.is_dir()).is_ignore()
                {
                    continue;
                }
                return Err(invalid("bundle path is not UTF-8"));
            }
        };
        if name.eq_ignore_ascii_case(WORKSPACE_DIR) {
            continue;
        }
        if file_type.is_symlink() {
            if let Some(links) = skipped_links
                && !raw_ignored(rules, current, &name, false)
            {
                links.push(entry.path());
            }
            continue;
        }
        let name = if current.is_root()
            && file_type.is_file()
            && name != IGNORE_FILE
            && name.eq_ignore_ascii_case(IGNORE_FILE)
            && directory.join(IGNORE_FILE).try_exists()?
        {
            IGNORE_FILE
        } else {
            &name
        };
        let relative = match current.child(name) {
            Ok(path) => path,
            Err(error) => {
                if !name.contains('\\') && raw_ignored(rules, current, name, file_type.is_dir()) {
                    continue;
                }
                return Err(error);
            }
        };
        if rules.ignores(&relative, file_type.is_dir()) {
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

fn raw_ignored(rules: &Rules, current: &LocalPath, name: &str, dir: bool) -> bool {
    let raw = Path::new(current.as_str()).join(name.nfc().collect::<String>());
    rules.0.matched(raw, dir).is_ignore()
}
