use std::{fs::File, io, path::Path, sync::Arc};

use super::{
    Blake3Hash, Body, Container, ContainerId, Error, Method, Read, Remote, Response, Result,
    Version, VersionNum, invalid, progress::TransferDirection, remote_error,
};
use crate::store::digest;

pub type DownloadCancellation = Arc<dyn Fn() -> bool + Send + Sync>;

pub(crate) struct DownloadVersion {
    pub number: VersionNum,
    pub blake3: Blake3Hash,
    pub size: Option<u64>,
}

impl From<&Version> for DownloadVersion {
    fn from(version: &Version) -> Self {
        Self {
            number: version.version,
            blake3: version.blake3.clone(),
            size: Some(version.size),
        }
    }
}

fn download_size(response: &Response<Body>, version: &DownloadVersion) -> Result<u64> {
    let headers = response.headers();
    let etag = headers
        .get("etag")
        .and_then(|value| value.to_str().ok()?.strip_prefix('"')?.strip_suffix('"'));
    if etag != Some(version.blake3.as_str()) {
        return Err(invalid("payload ETag does not match the selected version"));
    }
    headers
        .get("content-length")
        .and_then(|size| size.to_str().ok()?.parse::<u64>().ok())
        .filter(|&size| version.size.is_none_or(|n| n == size))
        .ok_or_else(|| invalid("payload Content-Length does not match the selected version"))
}

impl Remote {
    /// Checks for cancellation before requesting a download and between body reads.
    #[must_use]
    pub fn with_download_cancellation(mut self, cancelled: Option<DownloadCancellation>) -> Self {
        self.download_cancelled = cancelled;
        self
    }

    fn check_download_cancelled(&self) -> Result<()> {
        if self
            .download_cancelled
            .as_ref()
            .is_some_and(|cancelled| cancelled())
        {
            return Err(Error::DownloadCancelled);
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error if the client cannot obtain a session for playback.
    pub fn media_request(&self, id: &ContainerId, version: VersionNum) -> Result<(String, String)> {
        Ok((
            format!("{}{}", self.endpoint(), path(id, version)),
            format!("Bearer {}", self.current_token(None)?),
        ))
    }

    fn copy_payload(
        &self,
        id: &ContainerId,
        version: &DownloadVersion,
        output: &File,
    ) -> Result<()> {
        self.check_download_cancelled()?;
        let response = self.authorized(Method::GET, &path(id, version.number), |request| {
            self.send(request, ())
        })?;
        match response.status().as_u16() {
            200 => (),
            206 | 416 => return Err(invalid("full payload download expected")),
            _ => return Err(remote_error(response)),
        }
        let size = download_size(&response, version)?;
        let mut reader = self.track(
            response.into_body().into_reader().take(size),
            TransferDirection::Download,
            size,
        );
        let (length, hash) =
            digest::copy_cancellable(&mut reader, output, digest::buffer_size(size), || {
                self.check_download_cancelled().is_err()
            })?;
        if size != length {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "payload is truncated").into(),
            );
        }
        if hash != version.blake3 {
            return Err(invalid("download failed BLAKE3 verification"));
        }
        self.check_download_cancelled()?;
        reader.verified();
        self.check_download_cancelled()
    }

    /// # Errors
    ///
    /// Returns an error if the destination exists, the stream fails, or the payload does not match its metadata.
    pub fn download_new(&self, id: &ContainerId, version: &Version, path: &Path) -> Result<()> {
        self.download_version(id, &version.into(), path)
    }

    pub(crate) fn download_version(
        &self,
        id: &ContainerId,
        version: &DownloadVersion,
        path: &Path,
    ) -> Result<()> {
        let file = File::create_new(path)?;
        let result = self
            .copy_payload(id, version, &file)
            .and_then(|()| Ok(file.sync_all()?));
        let result = self.check_download_cancelled().and(result);
        drop(file);
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// # Errors
    ///
    /// Returns an error if the container or requested version cannot be found or decoded.
    pub fn version(
        &self,
        id: &ContainerId,
        number: Option<VersionNum>,
    ) -> Result<(Container, Version)> {
        self.detail(id)?.select_version(number)
    }
}

fn path(id: &ContainerId, version: VersionNum) -> String {
    format!("/containers/{id}/versions/{version}/payload")
}
