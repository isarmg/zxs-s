use std::{
    fs::File,
    io::{self, BufReader, Read, Seek},
    path::Path,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;

use super::{
    Blake3Hash, Body, Commit, Container, ContainerId, Error, Method, NewContainer, NewVersion,
    PathMove, RecycleId, Recycled, Remote, Response, Restore, Result, TagChanges,
    TransferDirection, VersionNum, checked, decode, invalid,
};
use crate::{
    domain::{FileName, FolderPath, validate_tags},
    store::digest,
};

pub struct UploadFile {
    pub size: u64,
    pub hash: Option<Blake3Hash>,
    file: File,
}

impl UploadFile {
    /// # Errors
    /// Returns an error if the source file cannot be opened or measured.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        Ok(Self {
            size: file.metadata()?.len(),
            hash: None,
            file,
        })
    }

    /// Compares the upload bytes with an existing digest.
    ///
    /// # Errors
    /// Returns an error if the file changes or cannot be read.
    pub fn matches_digest(&mut self, expected: &Blake3Hash) -> Result<bool> {
        self.ensure_digest()?;
        Ok(self.hash.as_ref() == Some(expected))
    }

    fn checked_metadata(&self) -> Result<std::fs::Metadata> {
        let metadata = self.file.metadata()?;
        if metadata.len() != self.size {
            return Err(Error::LocalConflict(
                "local file size changed before upload".into(),
            ));
        }
        Ok(metadata)
    }

    pub(crate) fn ensure_digest(&mut self) -> Result<()> {
        if self.hash.is_some() {
            return Ok(());
        }
        self.file.rewind()?;
        let before = self.checked_metadata()?;
        let input = (&mut self.file).take(self.size);
        let (size, hash) = digest::copy(input, io::sink(), digest::buffer_size(self.size))?;
        if size != self.size || self.checked_metadata()?.modified()? != before.modified()? {
            return Err(Error::LocalConflict(
                "local file changed while calculating BLAKE3".into(),
            ));
        }
        self.hash = Some(hash);
        Ok(())
    }
}

struct UploadReader<'f> {
    input: io::Take<BufReader<&'f mut File>>,
    hasher: Option<blake3::Hasher>,
}

impl Read for UploadReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        if count == 0 && self.input.limit() > 0 && !buffer.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source was truncated during upload",
            ));
        }
        // Verify EOF before handing HTTP the final bytes it needs to publish.
        if count > 0 && self.input.limit() == 0 && self.input.get_mut().read(&mut [0])? != 0 {
            return Err(io::Error::other("source grew during upload"));
        }
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buffer[..count]);
        }
        Ok(count)
    }
}

fn exact_destination(
    container: &Container,
    folder: Option<&FolderPath>,
    name: Option<&str>,
) -> Result<()> {
    if folder != Some(&container.folder) || name.is_some_and(|name| container.name.as_str() != name)
    {
        return Err(Error::LocalConflict(
            "服务器返回的文件路径与请求目标不一致".into(),
        ));
    }
    Ok(())
}

impl Remote {
    /// Uploads a first version into an existing directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the upload or the outcome cannot be confirmed.
    pub fn create(&self, params: &NewContainer, body: &mut UploadFile) -> Result<Commit> {
        validate_tags(&params.tags)?;
        let commit = self.upload("/containers", params, body, 1)?;
        exact_destination(
            &commit.container,
            Some(&params.folder),
            Some(params.name.as_str()),
        )?;
        Ok(commit)
    }

    /// # Errors
    ///
    /// Returns an error if upload fails, the expected version or path changes, or confirmation is unavailable.
    pub fn append(
        &self,
        id: &ContainerId,
        params: &NewVersion,
        body: &mut UploadFile,
    ) -> Result<Commit> {
        let commit = self.upload(
            &format!("/containers/{id}/versions"),
            params,
            body,
            u64::from(params.expected_version.get()) + 1,
        )?;
        let container = &commit.container;
        if container.container_id != *id
            || container.folder.child(&container.name)? != params.expected_path
        {
            return Err(Error::LocalConflict(
                "服务器返回的文件路径与提交目标不一致".into(),
            ));
        }
        Ok(commit)
    }

    /// Applies the tags added or removed in this edit.
    /// # Errors
    /// Returns an error if the server rejects the change or its outcome cannot be confirmed.
    pub fn edit_tags(&self, id: &ContainerId, changes: &TagChanges) -> Result<Container> {
        validate_tags(changes.add.iter().chain(&changes.remove))?;
        if !changes.add.is_disjoint(&changes.remove) {
            return Err(invalid("不能同时添加和移除同一标签"));
        }
        let container: Container = decode(self.send_change(
            Method::PATCH,
            &format!("/containers/{id}/tags"),
            Some(changes),
        )?)?;
        if container.container_id != *id {
            return Err(invalid("服务器返回了不同的文件容器"));
        }
        Ok(container)
    }

    /// Moves a container after preparing any missing target directories.
    /// # Errors
    /// Returns an error if the server rejects the move or its outcome cannot be confirmed.
    pub fn move_file(&self, id: &ContainerId, change: &PathMove) -> Result<Container> {
        change.from.require_child()?;
        change.to.require_child()?;
        let parent = change
            .to
            .parent()
            .ok_or_else(|| invalid("无效的目标路径"))?;
        if parent.within(&change.from) {
            return Err(Error::LocalConflict(format!(
                "目标目录位于源文件 {} 内，请选择其他目录",
                change.from
            )));
        }
        self.prepare_move_parent(&change.from, &parent)?;
        self.move_file_existing(id, change)
    }

    pub(crate) fn move_file_existing(
        &self,
        id: &ContainerId,
        change: &PathMove,
    ) -> Result<Container> {
        let container: Container = decode(self.send_change(
            Method::POST,
            &format!("/containers/{id}/move"),
            Some(change),
        )?)?;
        if container.folder.child(&container.name)? != change.to {
            return Err(Error::LocalConflict(
                "服务器返回的文件路径与请求目标不一致".into(),
            ));
        }
        let same_disk = change.from.disk()? == change.to.disk()?;
        if same_disk != (*id == container.container_id) {
            return Err(invalid("服务器返回的容器 ID 与移动操作不一致"));
        }
        Ok(container)
    }

    /// Recycles a container, applying any path and version observed when it was selected.
    /// # Errors
    /// Returns an error if either condition changed, the operation failed, or the outcome is unknown.
    pub fn recycle_file(
        &self,
        id: &ContainerId,
        version: Option<VersionNum>,
        path: Option<&FolderPath>,
    ) -> Result<Recycled> {
        let expected_version = version.map(|number| number.to_string());
        let query = super::query(&[
            ("expected_version", expected_version.as_deref()),
            ("expected_path", path.map(FolderPath::as_str)),
        ]);
        let target = format!("/containers/{id}{query}");
        let entry: Recycled = self
            .send_change(Method::DELETE, &target, None::<&()>)
            .and_then(decode)?;
        if entry.container.container_id != *id
            || version.is_some_and(|expected| expected != entry.container.latest_version)
            || path.is_some_and(|expected| expected.basename() != entry.container.name.as_str())
        {
            return Err(invalid("服务器返回的回收项与所选文件不一致"));
        }
        Ok(entry)
    }

    /// # Errors
    ///
    /// Returns an error if the recycle entry cannot be restored or the outcome is unknown.
    pub fn restore(&self, id: &RecycleId, restore: &Restore) -> Result<Container> {
        super::KnownFolders::default().ensure(self, &restore.folder)?;
        let container = self
            .send_change(
                Method::POST,
                &format!("/recycle/{id}/restore"),
                Some(restore),
            )
            .and_then(decode)?;
        exact_destination(
            &container,
            Some(&restore.folder),
            restore.name.as_ref().map(FileName::as_str),
        )?;
        Ok(container)
    }

    pub(super) fn send_change<P: Serialize>(
        &self,
        method: Method,
        path: &str,
        value: Option<&P>,
    ) -> Result<Response<Body>> {
        let encoded = value.map(serde_json::to_vec).transpose()?;
        self.authorized(method, path, |mut request| {
            if encoded.is_some() {
                request = request.header("content-type", "application/json");
            }
            self.send_write(request, encoded.as_deref().unwrap_or_default(), None)
        })
        .and_then(checked)
    }

    fn send_write(
        &self,
        request: super::Builder,
        body: impl ureq::AsSendBody,
        receipt_wait: Option<Duration>,
    ) -> Result<Response<Body>> {
        let request = request.body(body).map_err(|e| invalid(e.to_string()))?;
        let request = self
            .agent
            .configure_request(request)
            .timeout_per_read(None)
            .timeout_recv_response(receipt_wait)
            .timeout_recv_body(self.agent.config().timeout_per_read())
            .build();
        self.agent.run(request).map_err(Into::into)
    }

    /// # Errors
    /// Returns an error if the recycle items cannot be removed or the result cannot be confirmed.
    pub fn purge(&self, id: &RecycleId) -> Result<crate::domain::Purged> {
        let result: crate::domain::Purged = self
            .send_change(Method::DELETE, &format!("/recycle/{id}"), None::<&()>)
            .and_then(decode)?;
        if result.purged != 1 {
            return Err(invalid("服务器未确认删除该回收项"));
        }
        Ok(result)
    }

    /// # Errors
    /// Returns a listing error or reports how many selected items were purged before an error.
    pub fn purge_all(&self) -> Result<crate::domain::Purged> {
        let ids = self.recycle_ids()?;
        let mut purged = 0;
        for (index, id) in ids.iter().enumerate() {
            match self.purge(id) {
                Ok(_) => purged += 1,
                Err(error) if error.status() == 404 => {}
                Err(error) => {
                    let remaining = ids.len() - index;
                    return Err(invalid(format!(
                        "已彻底删除 {purged} 项，剩余 {remaining} 项未确认。{error}"
                    )));
                }
            }
        }
        Ok(crate::domain::Purged { purged })
    }

    fn upload(
        &self,
        path: &str,
        params: &impl Serialize,
        file: &mut UploadFile,
        expected_version: u64,
    ) -> Result<Commit> {
        const UPLOAD_PARAMS_LIMIT: usize = 120 * 1024;
        let size = file.size;
        let params = URL_SAFE_NO_PAD.encode(serde_json::to_vec(params)?);
        if params.len() > UPLOAD_PARAMS_LIMIT {
            return Err(invalid(
                "Zxs-Params exceeds 120 KiB after Base64URL encoding",
            ));
        }
        let result = self.authorized(Method::POST, path, |request| {
            let request = request
                .header("zxs-params", &params)
                .header("content-length", size.to_string())
                .header("content-type", "application/octet-stream");
            self.send_file(request, file)
        });
        let commit: Commit = decode(checked(result?)?)?;
        if file.hash.as_ref() != Some(&commit.version.blake3)
            || commit.version.size != size
            || u64::from(commit.version.version.get()) != expected_version
            || commit.container.latest_version != commit.version.version
            || commit.container.latest_blake3 != commit.version.blake3
            || commit.container.name != commit.version.name_at_commit
        {
            return Err(invalid(
                "upload receipt did not match the submitted version",
            ));
        }
        Ok(commit)
    }

    fn send_file(
        &self,
        mut request: super::Builder,
        source: &mut UploadFile,
    ) -> Result<Response<Body>> {
        source.checked_metadata()?;
        source.file.rewind()?;
        if source.size > 0 {
            request = request.header("expect", "100-continue");
        }
        let input = BufReader::with_capacity(digest::buffer_size(source.size), &mut source.file)
            .take(source.size);
        if let Some(hash) = &source.hash {
            request = request.header("zxs-blake3", hash.as_str());
        }
        let mut reader = UploadReader {
            input,
            hasher: source.hash.is_none().then(blake3::Hasher::new),
        };
        let mut transfer = self.track(&mut reader, TransferDirection::Upload, source.size);
        // Final publication may wait on storage after the last byte has been sent.
        let result = self.send_write(
            request,
            ureq::SendBody::from_reader(&mut transfer),
            Some(Duration::from_mins(5)),
        );
        if let Some(hasher) = reader.hasher
            && reader.input.limit() == 0
        {
            source.hash = Some(Blake3Hash::parse(hasher.finalize().to_hex().to_string())?);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::layout::TempDir;

    #[test]
    fn moving_below_the_source_file_is_rejected_before_authentication() -> Result<()> {
        let remote = Remote::connect("http://127.0.0.1:1")?;
        let id = ContainerId::parse("a".repeat(32))?;
        let from = FolderPath::parse("/disk1/file")?;
        for (to, blocked) in [
            ("/disk1/file/child", true),
            ("/disk1/file/missing/child", true),
            ("/disk1/file", false),
            ("/disk1/files/child", false),
        ] {
            let movement = PathMove {
                from: from.clone(),
                to: FolderPath::parse(to)?,
            };
            let result = remote.move_file(&id, &movement);
            if blocked {
                assert!(
                    matches!(result, Err(Error::LocalConflict(message)) if message.contains(from.as_str()))
                );
            } else {
                assert!(matches!(result, Err(Error::Remote { status: 401, .. })));
            }
        }
        Ok(())
    }

    #[test]
    fn growth_after_open_cannot_confirm_or_upload_a_prefix() -> Result<()> {
        let dir = TempDir::create(&std::env::temp_dir())?;
        let path = dir.child("source");
        std::fs::write(&path, b"original")?;
        let expected = digest::file(&path)?;
        let mut fresh = UploadFile::open(&path)?;
        let mut cached = UploadFile::open(&path)?;
        cached.ensure_digest()?;
        std::fs::write(&path, b"original plus edit")?;
        assert!(matches!(
            fresh.matches_digest(&expected),
            Err(Error::LocalConflict(_))
        ));
        assert!(fresh.hash.is_none());
        let remote = Remote::connect("http://127.0.0.1:1")?;
        for file in [&mut fresh, &mut cached] {
            let request = ureq::http::Request::builder().uri("http://127.0.0.1:1/containers");
            assert!(matches!(
                remote.send_file(request, file),
                Err(Error::LocalConflict(_))
            ));
        }
        Ok(())
    }
}
