use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, BufReader, Read, Seek},
    iter::successors,
    path::Path,
};

use zip::ZipArchive;

use super::{
    SizeBudget,
    header::{LENGTH, has_manifest},
    rules::Rules,
};
use crate::{
    domain::{
        BUFFER, Blake3Hash, EntryKind, LocalPath, METADATA_LIMIT, MemberHashes, Result, invalid,
    },
    store::{
        digest,
        layout::{IGNORE_FILE, parent},
        space,
    },
};

pub struct Bundle {
    zip: ZipArchive<BufReader<File>>,
    members: BTreeMap<LocalPath, ArchiveMember>,
    rules: Rules,
    size: u64,
}

pub struct Expansion {
    pub members: BTreeMap<LocalPath, EntryKind>,
    pub hashes: MemberHashes,
}

struct ArchiveMember {
    kind: EntryKind,
    index: usize,
    size: u64,
}

impl Bundle {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let mut header = [0u8; LENGTH];
        match file.read_exact(&mut header) {
            Ok(()) if has_manifest(&header) => {}
            Ok(()) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let mut zip = ZipArchive::new(BufReader::with_capacity(64 * 1024, file))?;
        let Some(rules) = manifest(&mut zip)? else {
            return Ok(None);
        };
        let mut members = inventory(&mut zip)?;
        members.retain(|path, member| !rules.ignores(path, member.kind == EntryKind::Directory));
        // The archive-wide limit was checked above; reserve only the retained data.
        let size = members.values().map(|member| member.size).sum();
        Ok(Some(Self {
            zip,
            members,
            rules,
            size,
        }))
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    pub fn extract(&mut self, stage: &Path) -> Result<Expansion> {
        space::require(stage, self.size)?;
        fs::create_dir(stage)?;
        let mut included = BTreeMap::new();
        let mut hashes = MemberHashes::new();
        for (path, source) in &self.members {
            // Only validated member paths are written to this new private directory.
            let target = stage.join(path.as_str());
            if source.kind == EntryKind::Directory {
                fs::create_dir_all(&target)?;
            } else {
                fs::create_dir_all(parent(&target)?)?;
                let hash = extract_member(self.zip.by_index(source.index)?, &target, source.size)?;
                hashes.insert(path.clone(), hash);
            }
            included.insert(path.clone(), source.kind);
            for path in successors(path.parent(), LocalPath::parent).filter(|p| !p.is_root()) {
                included.entry(path).or_insert(EntryKind::Directory);
            }
        }
        Ok(Expansion {
            members: included,
            hashes,
        })
    }
}

fn extract_member(input: impl Read, path: &Path, size: u64) -> Result<Blake3Hash> {
    let file = File::create_new(path)?;
    let buffer = usize::try_from(size).unwrap_or(BUFFER).clamp(1, BUFFER);
    let (length, hash) = digest::copy(input.take(size.saturating_add(1)), &file, buffer)?;
    if length != size {
        return Err(invalid(format!(
            "目录工作区成员长度不匹配 {}",
            path.display()
        )));
    }
    file.sync_all()?;
    Ok(hash)
}

fn manifest(zip: &mut ZipArchive<impl Read + Seek>) -> Result<Option<Rules>> {
    if zip.is_empty() {
        return Ok(None);
    }
    let file = zip.by_index(0)?;
    if file.name() != IGNORE_FILE
        || file.header_start() != 0
        || file
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170_000, 0 | 0o100_000))
    {
        return Ok(None);
    }
    if file.size() > METADATA_LIMIT as u64 {
        return Err(invalid(".zxsignore exceeds 1 MiB"));
    }
    let mut text = Vec::new();
    file.take(METADATA_LIMIT as u64 + 1)
        .read_to_end(&mut text)?;
    if text.len() > METADATA_LIMIT {
        return Err(invalid(".zxsignore exceeds 1 MiB"));
    }
    Ok(Some(Rules::from_bytes(&text)?))
}

fn inventory(zip: &mut ZipArchive<BufReader<File>>) -> Result<BTreeMap<LocalPath, ArchiveMember>> {
    let mut budget = SizeBudget::new(zip.len())?;
    let mut members = BTreeMap::new();
    let mut known = HashMap::new();
    for index in 0..zip.len() {
        let file = zip.by_index(index)?;
        let (path, member) = archive_member(&file, index)?;
        budget.include(member.size)?;
        let entry = (path.clone(), member.kind);
        if known.insert(super::member_key(&path), entry).is_some() {
            return Err(invalid(format!("duplicate ZIP path: {}", path.as_str())));
        }
        members.insert(path, member);
    }
    for path in members.keys() {
        for path in successors(path.parent(), LocalPath::parent).filter(|p| !p.is_root()) {
            let (spelling, kind) = known
                .entry(super::member_key(&path))
                .or_insert_with(|| (path.clone(), EntryKind::Directory));
            if spelling != &path || *kind != EntryKind::Directory {
                return Err(invalid(format!(
                    "conflicting ZIP directory: {}",
                    path.as_str()
                )));
            }
        }
    }
    Ok(members)
}

fn archive_member(
    file: &zip::read::ZipFile<'_, impl Read>,
    index: usize,
) -> Result<(LocalPath, ArchiveMember)> {
    let raw =
        std::str::from_utf8(file.name_raw()).map_err(|_| invalid("ZIP paths must be UTF-8"))?;
    let directory = file.is_dir();
    let path = LocalPath::parse(if directory {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        raw
    })?;
    if path.is_root() {
        return Err(invalid(format!("unsafe ZIP entry: {raw}")));
    }
    let kind = if directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    if file.is_symlink() {
        return Err(invalid(format!("unsafe ZIP entry: {raw}")));
    }
    if file
        .unix_mode()
        .is_some_and(|mode| !matches!(mode & 0o170_000, 0 | 0o100_000 | 0o040_000))
    {
        return Err(invalid(format!("unsupported ZIP entry: {raw}")));
    }
    let member = ArchiveMember {
        index,
        size: file.size(),
        kind,
    };
    Ok((path, member))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;
    use crate::store::layout::TempDir;

    #[test]
    fn extraction_reserves_space_only_for_included_files() -> Result<()> {
        let scratch = TempDir::create(&std::env::temp_dir())?;
        let archive = scratch.child("manual.zip");
        let rules = b"*.local\n";
        let kept = b"project notes";
        let mut writer = ZipWriter::new(File::create(&archive)?);
        for (name, bytes) in [
            (".zxsignore", rules.as_slice()),
            ("note.txt", kept.as_slice()),
            ("scratch.local", b"local draft"),
        ] {
            writer.start_file(name, SimpleFileOptions::default())?;
            writer.write_all(bytes)?;
        }
        writer.finish()?;

        let mut bundle = Bundle::open(&archive)?.ok_or_else(|| invalid("expected a bundle"))?;
        assert_eq!(bundle.size, (rules.len() + kept.len()) as u64);
        let expanded = scratch.child("expanded");
        bundle.extract(&expanded)?;
        assert_eq!(fs::read(expanded.join("note.txt"))?, kept);
        assert!(!expanded.join("scratch.local").exists());
        Ok(())
    }
}
