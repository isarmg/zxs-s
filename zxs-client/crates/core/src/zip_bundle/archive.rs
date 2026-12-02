use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom},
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
        BUFFER, Blake3Hash, EntryKind, Error, LocalPath, METADATA_LIMIT, MemberHashes, Result,
        invalid,
    },
    store::{
        digest,
        layout::{ExactPaths, IGNORE_FILE},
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
        let mut raw = BufReader::new(File::open(path)?);
        let Some(rules) = manifest(&mut zip, &mut raw)? else {
            return Ok(None);
        };
        let mut members = inventory(&mut zip, &mut raw)?;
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
            included.insert(path.clone(), source.kind);
            for path in successors(path.parent(), LocalPath::parent).filter(|p| !p.is_root()) {
                included.entry(path).or_insert(EntryKind::Directory);
            }
        }
        for (path, kind) in &included {
            let target = stage.join(path.as_str());
            let spelling = |error: Error| match error {
                Error::Io(error) if error.kind() == ErrorKind::AlreadyExists => {
                    Error::LocalConflict(format!(
                        "ZIP 成员名称与目标文件系统冲突 {}",
                        path.as_str()
                    ))
                }
                error => error,
            };
            if *kind == EntryKind::Directory {
                fs::create_dir(&target).map_err(|error| spelling(error.into()))?;
            } else {
                let source = &self.members[path];
                let hash = extract_member(self.zip.by_index(source.index)?, &target, source.size)
                    .map_err(spelling)?;
                hashes.insert(path.clone(), hash);
            }
        }
        let mut paths = ExactPaths::default();
        for path in included.keys() {
            if !paths.contains(&stage.join(path.as_str()))? {
                return Err(Error::LocalConflict(format!(
                    "目标文件系统改变了 ZIP 成员的名称 {}",
                    path.as_str()
                )));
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

fn manifest(
    zip: &mut ZipArchive<impl Read + Seek>,
    raw: &mut (impl Read + Seek),
) -> Result<Option<Rules>> {
    if zip.is_empty() {
        return Ok(None);
    }
    let start = zip.central_directory_start();
    let file = zip.by_index(0)?;
    if file.header_start() != 0
        || file.is_symlink()
        || file
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170_000, 0 | 0o100_000))
    {
        return Ok(None);
    }
    raw.seek(SeekFrom::Start(start))?;
    if original_name(raw, &file)? != IGNORE_FILE || file.is_dir() {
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

fn inventory(
    zip: &mut ZipArchive<BufReader<File>>,
    raw: &mut (impl Read + Seek),
) -> Result<BTreeMap<LocalPath, ArchiveMember>> {
    raw.seek(SeekFrom::Start(zip.central_directory_start()))?;
    let mut budget = SizeBudget::new(zip.len())?;
    let mut members = BTreeMap::new();
    for index in 0..zip.len() {
        let file = zip.by_index(index)?;
        let name = original_name(raw, &file)?;
        let (path, member) = archive_member(&file, &name, index)?;
        budget.include(member.size)?;
        if members.insert(path, member).is_some() {
            return Err(invalid("invalid_name: duplicate ZIP path"));
        }
    }
    let mut signature = [0; 4];
    raw.read_exact(&mut signature)?;
    if signature == *b"PK\x01\x02" {
        return Err(invalid(
            "invalid_name: duplicate ZIP central directory name",
        ));
    }
    for path in members.keys() {
        for path in successors(path.parent(), LocalPath::parent).filter(|p| !p.is_root()) {
            if members
                .get(&path)
                .is_some_and(|member| member.kind != EntryKind::Directory)
            {
                return Err(invalid(format!(
                    "conflicting ZIP directory: {}",
                    path.as_str()
                )));
            }
        }
    }
    Ok(members)
}

fn original_name(
    raw: &mut (impl Read + Seek),
    file: &zip::read::ZipFile<'_, impl Read>,
) -> Result<String> {
    let position = raw.stream_position()?;
    let mut central = [0; 46];
    raw.read_exact(&mut central)?;
    let invalid_name = || invalid("invalid_name: inconsistent or substituted ZIP member name");
    if position != file.central_header_start() || central[..4] != *b"PK\x01\x02" {
        return Err(invalid_name());
    }
    let length = |offset: usize| u16::from_le_bytes([central[offset], central[offset + 1]]);
    let mut name = vec![0; usize::from(length(28))];
    raw.read_exact(&mut name)?;
    let next = raw.seek(SeekFrom::Current(
        i64::from(length(30)) + i64::from(length(32)),
    ))?;
    raw.seek(SeekFrom::Start(file.header_start()))?;
    let mut local = [0; 30];
    raw.read_exact(&mut local)?;
    let mut local_name = vec![0; usize::from(u16::from_le_bytes([local[26], local[27]]))];
    raw.read_exact(&mut local_name)?;
    raw.seek(SeekFrom::Start(next))?;
    if local[..4] != *b"PK\x03\x04" || name != local_name || name.as_slice() != file.name_raw() {
        return Err(invalid_name());
    }
    String::from_utf8(name).map_err(|_| invalid("invalid_name: ZIP member name is not UTF-8"))
}

fn archive_member(
    file: &zip::read::ZipFile<'_, impl Read>,
    raw: &str,
    index: usize,
) -> Result<(LocalPath, ArchiveMember)> {
    let directory = raw.ends_with('/');
    let path = LocalPath::parse(raw.strip_suffix('/').unwrap_or(raw))?;
    if path.is_root() {
        return Err(invalid(format!(
            "invalid_name: unsafe ZIP member path {raw}"
        )));
    }
    if directory && file.size() != 0 {
        return Err(invalid(format!("ZIP 目录含有文件内容 {raw}")));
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
        let rules = b".zxsignore\n*.local\nhidden/\n!hidden/keep.txt\n";
        let kept = b"project notes";
        let mut writer = ZipWriter::new(File::create(&archive)?);
        for (name, bytes) in [
            (".zxsignore", rules.as_slice()),
            ("note.txt", kept.as_slice()),
            ("scratch.local", b"local draft"),
            ("hidden/keep.txt", b"ignored with its parent"),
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
        assert!(!expanded.join("hidden").exists());
        Ok(())
    }
}
