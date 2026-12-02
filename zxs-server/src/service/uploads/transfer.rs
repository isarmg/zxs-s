use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use tokio::sync::mpsc::Receiver;

use crate::domain::{Blake3Hash, Result, invalid, update_hash};

pub(super) fn receive(
    chunks: Receiver<Vec<u8>>,
    path: &Path,
    size: u64,
    expected: Option<&Blake3Hash>,
) -> Result<Blake3Hash> {
    let file = output(path)?;
    let actual = consume(chunks, &file, size)?;
    if expected.is_some_and(|expected| expected != &actual) {
        return Err(invalid("payload BLAKE3 does not match headers"));
    }
    seal(&file)?;
    Ok(actual)
}

fn consume(mut chunks: Receiver<Vec<u8>>, mut output: impl Write, size: u64) -> Result<Blake3Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut remaining = size;
    while let Some(chunk) = chunks.blocking_recv() {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or_else(|| invalid("payload exceeds Content-Length"))?;
        update_hash(&mut hasher, &chunk);
        output.write_all(&chunk)?;
    }
    if remaining != 0 {
        return Err(invalid("payload length does not match Content-Length"));
    }
    Blake3Hash::parse(hasher.finalize().to_hex().to_string())
}

fn output(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn seal(file: &File) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o444))?;
    file.sync_all()
}
