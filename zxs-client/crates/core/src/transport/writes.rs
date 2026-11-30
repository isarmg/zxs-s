use std::{
    fs::File,
    io::{self, BufReader, Read, Seek},
    path::Path,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use serde_json::json;

use super::{
    Blake3Hash, Body, Commit, Container, ContainerId, DeserializeOwned, Error, Method,
    NewContainer, NewVersion, Patch, RecycleId, Recycled, Remote, Response, Restore, Result,
    Session, TransferDirection, VersionNum, checked, decode, invalid,
};
use crate::{domain::Prune, store::digest};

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

    pub(crate) fn ensure_digest(&mut self) -> Result<()> {
        if self.hash.is_some() {
            return Ok(());
        }
        self.file.rewind()?;
        let before = self.file.metadata()?;
        let input = (&mut self.file).take(self.size);
        let (size, hash) = digest::copy(input, io::sink(), digest::buffer_size(self.size))?;
        let after = self.file.metadata()?;
        if size != self.size
            || after.len() != before.len()
            || after.modified()? != before.modified()?
        {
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
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buffer[..count]);
        }
        Ok(count)
    }
}

impl Remote {
    /// # Errors
    ///
    /// Returns an error if authentication or the session response fails.
    pub fn login(&self, password: &str) -> Result<Session> {
        let request = self
            .request(Method::POST, "/sessions")
            .header("content-type", "application/json");
        let response = self.send(
            request,
            &serde_json::to_vec(&json!({"password": password}))?,
        )?;
        decode(checked(response).map_err(|error| match error {
            Error::Remote {
                status: 401,
                message,
            } => Error::PasswordRejected(message),
            error => error,
        })?)
    }

    /// Revokes the session and closes this client's connections, including active requests.
    ///
    /// # Errors
    /// Returns an error if the server cannot confirm session revocation.
    pub fn logout(&self) -> Result<()> {
        // A login can hold the session lock while waiting on this agent.
        self.agent.clone().shutdown();
        self.revoke_session(self.take_session()?)
    }

    fn revoke_session(&self, token: Option<super::SessionToken>) -> Result<()> {
        let Some(token) = token else {
            return Ok(());
        };
        let reply = ureq::Agent::new_with_config(self.agent.config().clone())
            .delete(format!("{}/sessions/current", self.endpoint()))
            .header("authorization", format!("Bearer {token}"))
            .config()
            .timeout_global(Some(std::time::Duration::from_secs(2)))
            .build()
            .call()
            .map_err(Error::from)
            .and_then(checked);
        match reply {
            Ok(_) | Err(Error::Remote { status: 401, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// # Errors
    ///
    /// Returns an error if the server rejects the upload or the outcome cannot be confirmed.
    pub fn create(&self, params: &NewContainer, body: &mut UploadFile) -> Result<Commit> {
        self.upload("/containers", params, body)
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
        self.upload(&format!("/containers/{id}/versions"), params, body)
    }

    /// # Errors
    ///
    /// Returns an error if the update is rejected or its outcome cannot be confirmed.
    pub fn patch(&self, id: &ContainerId, patch: &Patch) -> Result<Container> {
        self.change(Method::PATCH, &format!("/containers/{id}"), Some(patch))
    }

    /// # Errors
    ///
    /// Returns an error if the container cannot be recycled or the outcome is unknown.
    pub fn recycle_file(&self, id: &ContainerId, expected: Option<VersionNum>) -> Result<Recycled> {
        let path = match expected {
            Some(version) => format!("/containers/{id}?expected_version={version}"),
            None => format!("/containers/{id}"),
        };
        self.change(Method::DELETE, &path, None::<&()>)
    }

    /// # Errors
    ///
    /// Returns an error if the recycle entry cannot be restored or the outcome is unknown.
    pub fn restore(&self, id: &RecycleId, restore: &Restore) -> Result<Container> {
        self.change(
            Method::POST,
            &format!("/recycle/{id}/restore"),
            Some(restore),
        )
    }

    /// Discards versions before the confirmed retained boundary.
    /// # Errors
    /// Returns an error if the history changed or the server rejects the change.
    pub fn prune(&self, id: &ContainerId, prune: &Prune) -> Result<()> {
        self.send_change(
            Method::POST,
            &format!("/containers/{id}/prune"),
            Some(prune),
        )?;
        Ok(())
    }

    fn change<T: DeserializeOwned, P: Serialize>(
        &self,
        method: Method,
        path: &str,
        value: Option<&P>,
    ) -> Result<T> {
        decode(self.send_change(method, path, value)?)
    }

    fn send_change<P: Serialize>(
        &self,
        method: Method,
        path: &str,
        value: Option<&P>,
    ) -> Result<Response<Body>> {
        let encoded = value.map(serde_json::to_vec).transpose()?;
        let response = self.authorized(method, path, |mut request| {
            if encoded.is_some() {
                request = request.header("content-type", "application/json");
            }
            self.send_write(request, encoded.as_deref().unwrap_or_default(), None)
        })?;
        checked(response)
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
    /// Returns an error if the directory cannot be created.
    pub fn create_folder(&self, folder: &super::Folder) -> Result<(super::Folder, bool)> {
        let response = self.send_change(Method::POST, "/folders", Some(folder))?;
        let created = response.status().as_u16() == 201;
        Ok((decode(response)?, created))
    }

    pub(crate) fn move_folder(&self, change: &super::FolderMove) -> Result<super::Folder> {
        self.change(Method::PATCH, "/folders", Some(change))
    }

    /// # Errors
    /// Returns an error if the server rejects the directory deletion.
    pub fn delete_folder(
        &self,
        folder: &super::FolderPath,
        recursive: bool,
    ) -> Result<super::Folder> {
        let path = super::folder_url(folder, recursive);
        self.change(Method::DELETE, &path, None::<&()>)
    }

    /// # Errors
    /// Returns an error if the recycle items cannot be removed or the result cannot be confirmed.
    pub fn purge(&self, id: Option<&RecycleId>) -> Result<crate::domain::Purged> {
        let path = id.map_or_else(|| "/recycle".into(), |id| format!("/recycle/{id}"));
        self.change(Method::DELETE, &path, None::<&()>)
    }

    fn upload(&self, path: &str, params: &impl Serialize, file: &mut UploadFile) -> Result<Commit> {
        let size = file.size;
        let params = URL_SAFE_NO_PAD.encode(serde_json::to_vec(params)?);
        let result = self.authorized(Method::POST, path, |request| {
            let request = request
                .header("zxs-params", &params)
                .header("content-length", size.to_string())
                .header("content-type", "application/octet-stream");
            self.send_file(request, file)
        });
        let commit: Commit = decode(checked(result?)?)?;
        if file.hash.as_ref() != Some(&commit.version.blake3) || commit.version.size != size {
            return Err(invalid(
                "upload receipt did not match the bytes read from disk",
            ));
        }
        Ok(commit)
    }

    fn send_file(
        &self,
        mut request: super::Builder,
        source: &mut UploadFile,
    ) -> Result<Response<Body>> {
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
