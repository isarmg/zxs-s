use std::{
    fs::{File, OpenOptions},
    io::{Cursor, Read, Seek, Write},
    path::Path,
    sync::LazyLock,
};

use rayon::prelude::*;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter, write::SimpleFileOptions};

use super::{
    SizeBudget,
    rules::{ScannedMember, check_source},
};
use crate::{
    domain::{
        BUFFER, BundleSnapshot, EntryKind, Error, FileSnapshot, METADATA_LIMIT, Result, Stamp,
        invalid,
    },
    store::{
        digest,
        layout::{ExactPaths, IGNORE_FILE, kind},
    },
};

const SMALL: u64 = BUFFER as u64;
const WINDOW: u64 = 40 * 1024 * 1024;

static PACKERS: LazyLock<std::result::Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> =
    LazyLock::new(|| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        rayon::ThreadPoolBuilder::new().num_threads(threads).build()
    });

pub fn pack(
    members: &[ScannedMember],
    destination: &Path,
    manifest_hash: blake3::Hash,
) -> Result<BundleSnapshot> {
    let mut budget = SizeBudget::new(members.len())?;
    for member in members {
        if let Some(stamp) = &member.stamp {
            budget.include(stamp.size)?;
        }
    }
    let missing_manifest = || invalid("a bundle requires a regular root file named .zxsignore");
    let manifest = members
        .iter()
        .find(|member| member.path.as_str() == IGNORE_FILE && member.stamp.is_some())
        .ok_or_else(missing_manifest)?;
    if manifest
        .stamp
        .as_ref()
        .is_some_and(|stamp| stamp.size > METADATA_LIMIT as u64)
    {
        return Err(changed(&manifest.source));
    }
    let mut source_paths = ExactPaths::default();
    for member in members {
        let source = &member.source;
        for ancestor in source.ancestors().take(member.path.depth()) {
            let expected = if ancestor == source {
                EntryKind::from_is_file(member.stamp.is_some())
            } else {
                EntryKind::Directory
            };
            if kind(ancestor)? != Some(expected) || !source_paths.contains(ancestor)? {
                return Err(changed(ancestor));
            }
        }
    }
    let output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)?;
    let mut writer = ZipWriter::new(output);
    let first = write_member(&mut writer, manifest, 64 * 1024)?.ok_or_else(missing_manifest)?;
    if first.blake3.as_str() != manifest_hash.to_hex().as_str() {
        return Err(changed(&manifest.source));
    }
    let mut snapshots = BundleSnapshot::from([(manifest.path.clone(), Some(first))]);
    let mut batch = Vec::new();
    let mut bytes = 0;
    for member in members
        .iter()
        .filter(|member| member.path.as_str() != IGNORE_FILE)
    {
        let size = member.stamp.as_ref().map_or(0, |stamp| stamp.size);
        if size > SMALL || bytes + size > WINDOW || batch.len() >= 512 {
            write_batch(&batch, &mut writer, &mut snapshots)?;
            batch.clear();
            bytes = 0;
        }
        if size > SMALL {
            let snapshot = write_member(&mut writer, member, BUFFER)?;
            snapshots.insert(member.path.clone(), snapshot);
        } else {
            batch.push(member);
            bytes += size;
        }
    }
    write_batch(&batch, &mut writer, &mut snapshots)?;
    writer.finish()?.sync_all()?;
    Ok(snapshots)
}

fn write_batch(
    members: &[&ScannedMember],
    writer: &mut ZipWriter<File>,
    snapshots: &mut BundleSnapshot,
) -> Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    let pool = PACKERS
        .as_ref()
        .map_err(|error| invalid(format!("compression thread pool: {error}")))?;
    let chunks = pool.install(|| {
        members
            .par_iter()
            .map(|member| {
                let size = usize::try_from(member.stamp.as_ref().map_or(0, |stamp| stamp.size))
                    .map_err(|_| invalid("bundle member exceeds addressable memory"))?;
                let capacity = size + size / 32 + 16 * 1024;
                let mut writer = ZipWriter::new(Cursor::new(Vec::with_capacity(capacity)));
                let snapshot = write_member(&mut writer, member, 64 * 1024)?;
                Ok((writer.finish()?, snapshot))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    for (member, (mini, snapshot)) in members.iter().zip(chunks) {
        writer.merge_archive(ZipArchive::new(mini)?)?;
        snapshots.insert(member.path.clone(), snapshot);
    }
    Ok(())
}

fn write_member<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    member: &ScannedMember,
    buffer: usize,
) -> Result<Option<FileSnapshot>> {
    let path = &member.source;
    let mut options = SimpleFileOptions::default()
        .system(zip::System::Unix)
        .last_modified_time(DateTime::default());
    let Some(stamp) = &member.stamp else {
        if kind(path)? != Some(EntryKind::Directory) {
            return Err(changed(path));
        }
        writer.add_directory(
            format!("{}/", member.path.as_str()),
            options.unix_permissions(0o755),
        )?;
        return Ok(None);
    };
    if stamp.size > (u64::from(u32::MAX) - 4 * 1024 * 1024) {
        options = options.large_file(true);
    }
    options = options
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        .unix_permissions(0o644);
    check_source(path, member.path.depth())?;
    let file = File::open(path)?;
    let current = Stamp::from_metadata(&file.metadata()?)?;
    if stamp != &current {
        return Err(changed(path));
    }
    writer.start_file(member.path.as_str(), options)?;
    let input = file.take(stamp.size);
    let (written, hash) = digest::copy(input, writer, buffer.min(digest::buffer_size(stamp.size)))?;
    if written != stamp.size || crate::store::layout::stamp(path)? != current {
        return Err(changed(path));
    }
    Ok(Some(FileSnapshot {
        stamp: current,
        blake3: hash,
    }))
}

fn changed(path: &Path) -> Error {
    Error::LocalConflict(format!("file changed during packaging: {}", path.display()))
}
