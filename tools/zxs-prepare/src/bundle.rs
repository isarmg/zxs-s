use std::{
    io::{Seek, Write},
    path::Path,
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use zip::{CompressionMethod, System, ZipWriter, write::SimpleFileOptions};

use crate::{
    Result, invalid,
    paths::{self, Entry, EntryKind, MANIFEST},
};

const MANIFEST_LIMIT: u64 = 1024 * 1024;

pub fn pack(source: &Entry, output: impl Write) -> Result<()> {
    let mut entries = if source.kind == EntryKind::Directory {
        paths::entries(&source.path, false)?
    } else {
        Vec::new()
    };
    let manifest = entries
        .iter()
        .position(|entry| entry.name == MANIFEST)
        .map(|index| entries.remove(index));
    let text = manifest
        .as_ref()
        .map(read_manifest)
        .transpose()?
        .unwrap_or_default();
    let mut rules = GitignoreBuilder::new("");
    let patterns = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let rule_path = manifest.as_ref().map_or(&source.path, |entry| &entry.path);
    let rule_error = |error: ignore::Error| invalid(format!("{} · {error}", rule_path.display()));
    for line in patterns.lines() {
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
            source.kind.bundle_name(name)?;
            bundle.file(source, name)?;
        }
        EntryKind::Unsupported => return Err(invalid("不支持符号链接或特殊文件")),
    }
    bundle.zip.finish()?;
    Ok(())
}

fn read_manifest(entry: &Entry) -> Result<String> {
    let path = &entry.path;
    if entry.kind != EntryKind::File {
        return Err(invalid(format!("{} 必须是普通文件", path.display())));
    }
    if entry.bytes > MANIFEST_LIMIT {
        return Err(invalid(format!("{} 超过 1 MiB", path.display())));
    }
    let mut bytes = Vec::new();
    paths::copy_file(entry, &mut bytes)?;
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
        for entry in entries {
            let is_directory = entry.kind == EntryKind::Directory;
            let name = match entry.utf8_name() {
                Ok(name) => name,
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
            let relative = paths::child(parent, name);
            if self
                .rules
                .matched(Path::new(&relative), is_directory)
                .is_ignore()
            {
                continue;
            }
            paths::name(name)?;
            if relative.len() > 1024 {
                return Err(invalid(format!("ZIP 成员路径超限 {relative}")));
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

#[cfg(test)]
mod tests {
    use std::{fs, mem::DropGuard};

    use super::*;

    #[test]
    fn manifest_changed_after_listing_is_not_used_to_select_members() -> Result<()> {
        let root = std::env::temp_dir().join(format!("zxs-manifest-{}", crate::identifier(None)?));
        fs::create_dir(&root)?;
        let root = DropGuard::new(root, |path| drop(fs::remove_dir_all(path)));
        let path = root.join(MANIFEST);
        fs::write(&path, b"*.tmp\n")?;
        let entries = paths::entries(&root, false)?;
        let manifest = entries.first().ok_or_else(|| invalid("missing manifest"))?;
        fs::write(&path, b"*.tmp\nnotes/\n")?;
        assert!(matches!(read_manifest(manifest), Err(error)
            if error.to_string().contains(&path.display().to_string())));
        assert_eq!(fs::read(path)?, b"*.tmp\nnotes/\n");
        Ok(())
    }
}
