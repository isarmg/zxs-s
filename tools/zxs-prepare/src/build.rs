use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Result, bundle, identifier, invalid,
    inventory::Inventory,
    metadata::{ContainerMeta, VersionMeta},
    paths::{self, BUFFER, Entry, EntryKind, SYSTEM, write_json},
};

pub struct Tree {
    pub originals: Vec<String>,
    pub published: Vec<String>,
    pub inventory: Inventory,
}

pub fn stage(root: &Path, output: &Path, mount: &str, selected: &[String]) -> Result<Tree> {
    let prefix_bytes = mount.len() + 2;
    let remaining = selected
        .iter()
        .map(|path| selection(root, path, prefix_bytes))
        .collect::<Result<BTreeSet<_>>>()?;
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
        inventory: Inventory::default(),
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
        inventory: builder.inventory,
    })
}

fn selection(root: &Path, input: &str, mut prefix_bytes: usize) -> Result<String> {
    let input = paths::relative_path(input);
    let path = paths::without_trailing_separator(&input);
    let mut parts = path.rsplit('/');
    let leaf = parts.next().unwrap_or_default();
    let mut source = root.to_owned();
    for part in parts.rev() {
        prefix_bytes += paths::name(part)?.len() + 1;
        let entry = paths::exact_child(&source, part, path)?;
        let parent = entry.path();
        let metadata = entry
            .metadata()
            .map_err(|error| paths::path_error(&parent, &error))?;
        if paths::kind(&metadata) != EntryKind::Directory {
            return Err(invalid(format!("所选项目的上级不是普通目录 {path}")));
        }
        source = parent;
    }
    let name = paths::name(leaf)?;
    let entry = paths::exact_child(&source, leaf, path)?;
    let metadata = entry
        .metadata()
        .map_err(|error| paths::path_error(&entry.path(), &error))?;
    let kind = paths::kind(&metadata);
    if path.len() != input.len() && kind != EntryKind::Directory {
        return Err(invalid(format!("所选项目不是目录 {input}")));
    }
    let filename = kind
        .bundle_name(name)
        .map_err(|error| invalid(format!("{path} · {error}")))?;
    checked_path_bytes(prefix_bytes, &filename, path)?;
    Ok(path.to_owned())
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
    inventory: Inventory,
}

struct PlannedEntry<'a> {
    source: &'a Entry,
    relative: String,
    packed: bool,
    path_bytes: usize,
}

impl Builder {
    fn level(
        &mut self,
        entries: &[Entry],
        output: &Path,
        source_parent: &str,
        output_prefix_bytes: usize,
    ) -> Result<Vec<String>> {
        let mut planned = BTreeMap::new();
        let mut published = Vec::with_capacity(entries.len());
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
            if planned.contains_key(&filename) {
                return Err(invalid(format!(
                    "name_conflict: 输出名称冲突 {relative} 生成 {filename}"
                )));
            }
            if entry.kind == EntryKind::Unsupported {
                return Err(invalid(format!("不支持符号链接或特殊文件 {relative}")));
            }
            // Keep the source/output pairing even when packing changes the sort order.
            published.push(filename.clone());
            planned.insert(
                filename,
                PlannedEntry {
                    source: entry,
                    relative,
                    packed,
                    path_bytes,
                },
            );
        }
        reserve_outputs(output, &planned)?;
        for (filename, entry) in planned {
            let target = output.join(&filename);
            if entry.source.kind == EntryKind::Directory && !entry.packed {
                self.inventory.record(&entry.relative, None)?;
                self.level(
                    &paths::entries(&entry.source.path, false)?,
                    &target,
                    &entry.relative,
                    entry.path_bytes + 1,
                )?;
            } else {
                let (container, version) = self.container(&entry, &target, &filename)?;
                let relative = paths::child(source_parent, &filename);
                self.inventory
                    .record(&relative, Some((&container, &version)))?;
            }
        }
        paths::sync_dir(output)?;
        Ok(published)
    }

    fn container(
        &self,
        entry: &PlannedEntry<'_>,
        output: &Path,
        filename: &str,
    ) -> Result<(ContainerMeta, VersionMeta)> {
        let version = output.join("v000001");
        fs::create_dir(&version)?;
        let capacity = if entry.packed { BUFFER } else { 0 };
        let mut payload = Payload::new(&version.join(filename), capacity)?;
        if entry.packed {
            bundle::pack(entry.source, &mut payload)?;
        } else {
            paths::copy_file(entry.source, &mut payload)?;
        }
        let (size, blake3) = payload.finish()?;
        let revision = VersionMeta {
            created_at: self.now.as_secs(),
            name_at_commit: filename.to_owned(),
            size,
            blake3,
        };
        let container = ContainerMeta {
            id: identifier(Some(self.now))?,
            tags: Vec::new(),
            created_at: self.now.as_secs(),
            updated_at: self.now.as_secs(),
        };
        write_json(&version.join(SYSTEM), &revision)?;
        write_json(&output.join(SYSTEM), &container)?;
        paths::sync_dir(&version)?;
        paths::sync_dir(output)?;
        Ok((container, revision))
    }
}

// Reserve all sibling destinations on this volume before copying any payload.
fn reserve_outputs(output: &Path, planned: &BTreeMap<String, PlannedEntry<'_>>) -> Result<()> {
    for name in planned.keys() {
        let path = output.join(name);
        if let Err(error) = fs::create_dir(&path) {
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Err(invalid(format!("name_conflict: 目标卷已有等价名称 {name}")));
            }
            return Err(paths::path_error(&path, &error).into());
        }
    }
    let spellings = paths::spellings(output)?;
    if planned
        .keys()
        .any(|name| !spellings.contains(std::ffi::OsStr::new(name)))
    {
        return Err(invalid(
            "name_conflict: 目标文件系统无法保留输出名称的原始拼写",
        ));
    }
    Ok(())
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
        self.output.into_inner()?.sync_all()?;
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
