use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    io::{Read, Seek, Write},
    path::Path,
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use unicode_normalization::UnicodeNormalization;
use zip::{CompressionMethod, System, ZipWriter, write::SimpleFileOptions};

use crate::{
    Result, invalid,
    paths::{self, Entry, EntryKind},
};

const MANIFEST: &str = ".zxsignore";
const MANIFEST_LIMIT: u64 = 1024 * 1024;
const MEMBER_ERROR: &str = "此项目无法作为独立的 ZIP 成员";

pub fn check_file_member(name: &str) -> Result<()> {
    if name.eq_ignore_ascii_case(MANIFEST) {
        return Err(invalid(MEMBER_ERROR));
    }
    Ok(())
}

pub fn pack(source: &Entry, output: impl Write) -> Result<()> {
    let mut entries = if source.kind == EntryKind::Directory {
        paths::entries(&source.path, false)?
    } else {
        Vec::new()
    };
    let manifest = take_manifest(&mut entries)?;
    let text = manifest
        .as_ref()
        .map(read_manifest)
        .transpose()?
        .unwrap_or_default();
    let mut rules = GitignoreBuilder::new("");
    let patterns = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let rule_path = manifest.as_ref().map_or(&source.path, |entry| &entry.path);
    let rule_error = |error: ignore::Error| invalid(format!("{} · {error}", rule_path.display()));
    for line in patterns.nfc().collect::<String>().lines() {
        rules.add_line(None, line).map_err(rule_error)?;
    }
    let mut bundle = Bundle {
        zip: ZipWriter::new_stream(output),
        rules: rules.build().map_err(rule_error)?,
        entries: 1,
        bytes: text.len() as u64,
    };
    bundle.zip.start_file(
        MANIFEST,
        SimpleFileOptions::default()
            .system(System::Unix)
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(0o644),
    )?;
    bundle.zip.write_all(text.as_bytes())?;
    match source.kind {
        EntryKind::Directory => bundle.level(&entries, "")?,
        EntryKind::File => {
            let name = source.utf8_name()?;
            check_file_member(name)?;
            bundle.file(source, &paths::name(name)?)?;
        }
        EntryKind::Unsupported => return Err(invalid(MEMBER_ERROR)),
    }
    bundle.zip.finish()?;
    Ok(())
}

fn take_manifest(entries: &mut Vec<Entry>) -> Result<Option<Entry>> {
    let mut matches = entries.extract_if(.., |entry| {
        entry.name.eq_ignore_ascii_case(OsStr::new(MANIFEST))
    });
    let manifest = matches.next();
    if matches.next().is_some() {
        return Err(invalid(format!("ZIP 根目录有多个 {MANIFEST} 大小写变体")));
    }
    Ok(manifest)
}

fn read_manifest(entry: &Entry) -> Result<String> {
    let path = &entry.path;
    if entry.kind != EntryKind::File {
        return Err(invalid(format!("{} 必须是普通文件", path.display())));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|error| paths::path_error(path, &error))?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(invalid(format!("{} 超过 1 MiB", path.display())));
    }
    String::from_utf8(bytes)
        .map_err(|error| invalid(format!("{} · 清单必须是 UTF-8: {error}", path.display())))
}

struct Bundle<W: Write + Seek> {
    zip: ZipWriter<W>,
    rules: Gitignore,
    entries: usize,
    bytes: u64,
}

impl<W: Write + Seek> Bundle<W> {
    fn level(&mut self, entries: &[Entry], parent: &str) -> Result<()> {
        let mut names = BTreeSet::new();
        for entry in entries {
            let is_directory = entry.kind == EntryKind::Directory;
            let name: String = match entry.utf8_name() {
                Ok(name) => name.nfc().collect(),
                Err(error) => {
                    if !entry.name.as_encoded_bytes().contains(&b'\\')
                        && self
                            .rules
                            .matched(Path::new(parent).join(&entry.name), is_directory)
                            .is_ignore()
                    {
                        continue;
                    }
                    return Err(error);
                }
            };
            let relative = paths::child(parent, &name);
            if self
                .rules
                .matched(Path::new(&relative), is_directory)
                .is_ignore()
            {
                continue;
            }
            paths::name(&name)?;
            if relative.len() > 1024 || !names.insert(paths::key(&name)) {
                return Err(invalid(format!("ZIP 成员路径超限或冲突 {relative}")));
            }
            match entry.kind {
                EntryKind::Directory => {
                    self.add_entry(0)?;
                    self.zip.add_directory(
                        format!("{relative}/"),
                        SimpleFileOptions::default()
                            .system(System::Unix)
                            .unix_permissions(0o755),
                    )?;
                    self.level(&paths::entries(&entry.path, false)?, &relative)?;
                }
                EntryKind::File => self.file(entry, &relative)?,
                EntryKind::Unsupported => {
                    return Err(invalid(format!("不支持的 ZIP 成员 {relative}")));
                }
            }
        }
        Ok(())
    }

    fn file(&mut self, source: &Entry, relative: &str) -> Result<()> {
        self.add_entry(source.bytes)?;
        let options = SimpleFileOptions::default()
            .system(System::Unix)
            .unix_permissions(0o644)
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
            .large_file(true);
        self.zip.start_file(relative, options)?;
        paths::copy_file(source, &mut self.zip)
    }

    fn add_entry(&mut self, bytes: u64) -> Result<()> {
        self.entries += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.entries > 200_000 || self.bytes > 64 * 1024 * 1024 * 1024 {
            return Err(invalid("ZIP 超过客户端默认的 200,000 项或 64 GiB 解压上限"));
        }
        Ok(())
    }
}
