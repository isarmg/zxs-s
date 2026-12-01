use std::{
    collections::{BTreeMap, BTreeSet, btree_map},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

use crate::{
    Result, bundle, identifier, invalid,
    paths::{self, BUFFER, Entry, EntryKind, SYSTEM, write_json},
};

pub struct Tree {
    pub originals: Vec<String>,
    pub published: Vec<String>,
    pub containers: usize,
}

pub fn stage(root: &Path, output: &Path, mount: &str, selected: &[String]) -> Result<Tree> {
    let prefix_bytes = mount.len() + 2;
    let remaining = {
        let mut spellings = BTreeMap::new();
        selected
            .iter()
            .map(|path| selection(root, path, prefix_bytes, &mut spellings))
            .collect::<Result<BTreeSet<_>>>()?
    };
    for path in &remaining {
        if path
            .match_indices('/')
            .any(|(end, _)| remaining.contains(&path[..end]))
        {
            return Err(invalid(format!(
                "找不到所选项目或它已包含在上级 ZIP 中 {path}"
            )));
        }
    }
    let mut builder = Builder {
        remaining,
        now: SystemTime::now().duration_since(UNIX_EPOCH)?,
        containers: 0,
    };
    let entries = paths::entries(root, true)?;
    let published = builder.level(&entries, output, "", prefix_bytes)?;
    if let Some(missing) = builder.remaining.first() {
        return Err(invalid(format!("找不到所选项目 {missing}")));
    }
    Ok(Tree {
        originals: entries
            .iter()
            .map(|entry| entry.utf8_name().map(str::to_owned))
            .collect::<Result<_>>()?,
        published,
        containers: builder.containers,
    })
}

fn selection(
    root: &Path,
    input: &str,
    mut prefix_bytes: usize,
    spellings: &mut BTreeMap<PathBuf, BTreeSet<OsString>>,
) -> Result<String> {
    let input = paths::relative_path(input);
    let path = paths::without_trailing_separator(&input);
    let mut parts = path.rsplit('/');
    let leaf = parts.next().unwrap_or_default();
    let mut source = root.to_owned();
    for part in parts.rev() {
        prefix_bytes += paths::name(part)?.len() + 1;
        if selected_kind(&source, part, path, spellings)? != EntryKind::Directory {
            return Err(invalid(format!("所选项目的上级不是普通目录 {path}")));
        }
        source.push(part);
    }
    let name = paths::name(leaf)?;
    let kind = selected_kind(&source, leaf, path, spellings)?;
    if path.len() != input.len() && kind != EntryKind::Directory {
        return Err(invalid(format!("所选项目不是目录 {input}")));
    }
    let filename = kind
        .bundle_name(name)
        .map_err(|error| invalid(format!("{path} · {error}")))?;
    checked_path_bytes(prefix_bytes, &filename, path)?;
    Ok(path.to_owned())
}

fn selected_kind(
    parent: &Path,
    name: &str,
    relative: &str,
    spellings: &mut BTreeMap<PathBuf, BTreeSet<OsString>>,
) -> Result<EntryKind> {
    let siblings = match spellings.entry(parent.to_owned()) {
        btree_map::Entry::Occupied(entry) => entry.into_mut(),
        btree_map::Entry::Vacant(entry) => entry
            .insert(paths::spellings(parent).map_err(|error| paths::path_error(parent, &error))?),
    };
    if !siblings.contains(OsStr::new(name)) {
        return Err(invalid(format!(
            "找不到所选项目 {relative}，请使用磁盘上的准确路径拼写"
        )));
    }
    let path = parent.join(name);
    let metadata = fs::symlink_metadata(&path).map_err(|error| paths::path_error(&path, &error))?;
    Ok(paths::kind(&metadata))
}

fn checked_path_bytes(prefix_bytes: usize, filename: &str, relative: &str) -> Result<usize> {
    let bytes = prefix_bytes + filename.len();
    if bytes > 1024 {
        return Err(invalid(format!("路径超出 zxs-s 长度限制 {relative}")));
    }
    Ok(bytes)
}

struct Builder {
    remaining: BTreeSet<String>,
    now: std::time::Duration,
    containers: usize,
}

impl Builder {
    fn level(
        &mut self,
        entries: &[Entry],
        output: &Path,
        source_parent: &str,
        output_prefix_bytes: usize,
    ) -> Result<Vec<String>> {
        let mut names = BTreeSet::new();
        let mut checked = Vec::with_capacity(entries.len());
        for entry in entries {
            let original = entry.utf8_name()?;
            let relative = paths::child(source_parent, original);
            let packed = self.remaining.remove(&relative);
            let filename = if packed {
                entry.kind.bundle_name(original)?
            } else {
                paths::name(original)?.to_owned()
            };
            let path_bytes = checked_path_bytes(output_prefix_bytes, &filename, &relative)?;
            if !names.insert(filename.clone()) {
                return Err(invalid(format!(
                    "name_conflict: 输出名称冲突 {relative} 生成 {filename}"
                )));
            }
            if entry.kind == EntryKind::Unsupported {
                return Err(invalid(format!("不支持符号链接或特殊文件 {relative}")));
            }
            checked.push((entry, relative, filename, packed, path_bytes + 1));
        }
        // Reserve all sibling destinations on this volume before copying any payload.
        for name in &names {
            let path = output.join(name);
            if let Err(error) = fs::create_dir(&path) {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    return Err(invalid(format!("name_conflict: 目标卷已有等价名称 {name}")));
                }
                return Err(paths::path_error(&path, &error).into());
            }
        }
        let spellings = paths::spellings(output)?;
        if names
            .iter()
            .any(|name| !spellings.contains(std::ffi::OsStr::new(name)))
        {
            return Err(invalid(
                "name_conflict: 目标文件系统无法保留输出名称的原始拼写",
            ));
        }
        let published = checked
            .into_iter()
            .map(|(entry, relative, filename, packed, child_prefix_bytes)| {
                self.write_entry(
                    entry,
                    &output.join(&filename),
                    (&relative, &filename),
                    packed,
                    child_prefix_bytes,
                )?;
                Ok(filename)
            })
            .collect::<Result<_>>()?;
        paths::sync_dir(output)?;
        Ok(published)
    }

    fn write_entry(
        &mut self,
        source: &Entry,
        output: &Path,
        names: (&str, &str),
        packed: bool,
        child_prefix_bytes: usize,
    ) -> Result<()> {
        let (relative, filename) = names;
        if source.kind == EntryKind::Directory && !packed {
            self.level(
                &paths::entries(&source.path, false)?,
                output,
                relative,
                child_prefix_bytes,
            )?;
        } else {
            self.container(source, output, filename, packed)?;
            self.containers += 1;
        }
        Ok(())
    }

    fn container(&self, source: &Entry, output: &Path, filename: &str, packed: bool) -> Result<()> {
        let version = output.join("v000001");
        fs::create_dir(&version)?;
        let capacity = if packed { BUFFER } else { 0 };
        let mut payload = Payload::new(&version.join(filename), capacity)?;
        if packed {
            bundle::pack(source, &mut payload)?;
        } else {
            paths::copy_file(source, &mut payload)?;
        }
        let (size, blake3) = payload.finish()?;
        write_json(
            &version.join(SYSTEM),
            &VersionMeta {
                number: 1,
                created_at: self.now.as_secs(),
                name_at_commit: filename,
                size,
                blake3,
            },
        )?;
        write_json(
            &output.join(SYSTEM),
            &ContainerMeta {
                id: identifier(Some(self.now))?,
                tags: Vec::new(),
                first_retained_version: 1,
                latest_version: 1,
                created_at: self.now.as_secs(),
                updated_at: self.now.as_secs(),
            },
        )?;
        paths::sync_dir(&version)?;
        paths::sync_dir(output)
    }
}

#[derive(Serialize)]
struct ContainerMeta {
    #[serde(rename = "container_id")]
    id: String,
    tags: Vec<String>,
    first_retained_version: u32,
    latest_version: u32,
    created_at: u64,
    updated_at: u64,
}

#[derive(Serialize)]
struct VersionMeta<'a> {
    #[serde(rename = "version")]
    number: u32,
    created_at: u64,
    name_at_commit: &'a str,
    size: u64,
    blake3: String,
}

struct Payload {
    output: BufWriter<File>,
    hasher: blake3::Hasher,
    size: u64,
}

impl Payload {
    fn new(path: &Path, capacity: usize) -> Result<Self> {
        Ok(Self {
            output: BufWriter::with_capacity(capacity, File::create_new(path)?),
            hasher: blake3::Hasher::new(),
            size: 0,
        })
    }

    fn finish(self) -> Result<(u64, String)> {
        paths::mark_readonly(&self.output.into_inner()?)?;
        Ok((self.size, self.hasher.finalize().to_hex().to_string()))
    }
}

impl Write for Payload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.output.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}
