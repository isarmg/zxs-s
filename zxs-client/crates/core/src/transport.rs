mod auth;
mod folders;
mod payload;
mod progress;
mod writes;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufReader, Read},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use serde::de::DeserializeOwned;
use ureq::{
    Agent, Body,
    http::{Method, Response, Uri, request::Builder},
};

use crate::domain::{
    Blake3Hash, Commit, ConflictReason, Container, ContainerId, ContainerPage, Detail, Error,
    Filter, Folder, FolderMove, FolderPage, FolderPath, METADATA_LIMIT, NewContainer, NewVersion,
    Patch, RecycleFilter, RecycleId, RecyclePage, Recycled, Restore, Result, Session, SessionToken,
    Version, VersionNum, invalid, validate_tags,
};

pub(crate) use folders::KnownFolders;
pub(crate) use payload::DownloadVersion;
pub use progress::{TransferDirection, TransferObserver, TransferProgress};
pub use writes::UploadFile;

#[derive(Clone)]
pub struct Remote {
    agent: Agent,
    endpoint: String,
    auth: Arc<Mutex<auth::Credentials>>,
    closed: Arc<AtomicBool>,
    progress: Option<TransferObserver>,
}

impl Remote {
    /// # Errors
    ///
    /// Returns an error if the HTTP origin is invalid.
    pub fn connect(endpoint: &str) -> Result<Self> {
        let endpoint = origin(endpoint)?;
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_await_100(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(10)))
            .timeout_per_write(Some(Duration::from_secs(10)))
            .build();
        Ok(Self {
            agent: Agent::new_with_config(config),
            endpoint,
            auth: Arc::default(),
            closed: Arc::default(),
            progress: None,
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
    /// # Errors
    ///
    /// Returns an error if the server rejects the query or the response cannot be read.
    pub fn list(&self, filter: &Filter) -> Result<ContainerPage> {
        validate_tags(filter.tag.as_ref())?;
        let limit = filter.limit.map(|n| n.to_string());
        let query = query(&[
            ("folder", filter.folder.as_ref().map(FolderPath::as_str)),
            ("recursive", filter.recursive.then_some("true")),
            ("tag", filter.tag.as_deref()),
            ("q", filter.q.as_deref()),
            ("cursor", filter.cursor.as_deref()),
            ("limit", limit.as_deref()),
        ]);
        self.get(&format!("/containers{query}"))
    }

    /// # Errors
    /// Returns an error if the parent does not exist or its direct children cannot be read.
    pub fn folders(&self, parent: &FolderPath, recursive: bool) -> Result<Vec<Folder>> {
        Ok(self
            .get::<FolderPage>(&folder_url(parent, recursive))?
            .folders)
    }

    /// Reads the current metadata for known IDs in batches. Missing IDs are omitted.
    ///
    /// # Errors
    /// Returns an error if a batch cannot be read from the server.
    pub fn lookup_containers<'a>(
        &self,
        ids: impl Iterator<Item = &'a ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>> {
        const MAX_IDS: usize = 100;
        let ids: Vec<_> = ids.map(ContainerId::as_str).collect();
        let mut containers = BTreeMap::new();
        for chunk in ids.chunks(MAX_IDS) {
            let query = query(&[("ids", Some(&chunk.join(",")))]);
            let page: ContainerPage = self.get(&format!("/containers{query}"))?;
            if page.next_cursor.is_some()
                || page
                    .containers
                    .iter()
                    .any(|entry| !chunk.contains(&entry.container_id.as_str()))
            {
                return Err(invalid("服务器返回了不符合查询条件的文件清单"));
            }
            containers.extend(
                page.containers
                    .into_iter()
                    .map(|container| (container.container_id.clone(), container)),
            );
        }
        Ok(containers)
    }

    /// # Errors
    /// Returns an error if the container cannot be found or its metadata cannot be read.
    pub fn summary(&self, id: &ContainerId) -> Result<Container> {
        self.lookup_containers(std::iter::once(id))?
            .remove(id)
            .ok_or_else(|| Error::Remote {
                status: 404,
                message: "container not found".into(),
            })
    }

    /// # Errors
    ///
    /// Returns an error if the container cannot be found or the server response is invalid.
    pub fn detail(&self, id: &ContainerId) -> Result<Detail> {
        let detail: Detail = self.get(&format!("/containers/{id}"))?;
        if detail.container.container_id != *id {
            return Err(invalid("服务器返回了不同的文件容器"));
        }
        Ok(detail)
    }

    /// # Errors
    ///
    /// Returns an error if the recycle list cannot be queried or decoded.
    pub fn recycle(&self, filter: &RecycleFilter) -> Result<RecyclePage> {
        let limit = filter.limit.map(|n| n.to_string());
        let query = query(&[
            ("cursor", filter.cursor.as_deref()),
            ("limit", limit.as_deref()),
        ]);
        self.get(&format!("/recycle{query}"))
    }

    /// Collects the IDs on all recycle pages before any item is purged.
    /// # Errors
    /// Returns an error if a page cannot be read.
    pub fn recycle_ids(&self) -> Result<Vec<RecycleId>> {
        let mut ids = Vec::new();
        let mut cursors = BTreeSet::new();
        let mut filter = RecycleFilter::default();
        loop {
            let page = self.recycle(&filter)?;
            if let Some(next) = &page.next_cursor
                && (page.entries.is_empty() || !cursors.insert(next.clone()))
            {
                return Err(invalid("回收站清单分页未向前推进"));
            }
            ids.extend(
                page.entries
                    .into_iter()
                    .map(|entry| entry.recycle.recycle_id),
            );
            filter.cursor = page.next_cursor;
            if filter.cursor.is_none() {
                return Ok(ids);
            }
        }
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        decode(checked(self.get_response(path)?)?)
    }

    fn get_response(&self, path: &str) -> Result<Response<Body>> {
        self.authorized(Method::GET, path, |request| {
            let request = request
                .body(())
                .map_err(|error| invalid(error.to_string()))?;
            Ok(self.agent.run(request)?)
        })
    }
}

fn origin(endpoint: &str) -> Result<String> {
    let endpoint = endpoint.trim();
    let uri: Uri = endpoint
        .parse()
        .map_err(|_| invalid("enter an HTTP server address such as http://127.0.0.1:7738"))?;
    if uri.scheme_str() != Some("http") || uri.path() != "/" || uri.query().is_some() {
        return Err(invalid("the server address must be an HTTP origin"));
    }
    let authority = uri
        .authority()
        .filter(|a| !a.as_str().contains('@') && !a.host().is_empty())
        .ok_or_else(|| invalid("the server address requires a host"))?;
    if authority.host() != authority.as_str() && authority.port_u16().is_none_or(|port| port == 0) {
        return Err(invalid("server port must be between 1 and 65535"));
    }
    Ok(format!("http://{authority}"))
}

fn checked(response: Response<Body>) -> Result<Response<Body>> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(remote_error(response))
    }
}

fn remote_error(response: Response<Body>) -> Error {
    let (status, message, reason) = response_failure(response);
    match (status, reason) {
        (409, Some(reason)) => Error::RemoteConflict { reason, message },
        _ => Error::Remote { status, message },
    }
}

fn response_failure(response: Response<Body>) -> (u16, String, Option<ConflictReason>) {
    #[derive(serde::Deserialize)]
    struct RemoteMessage {
        message: String,
        reason: Option<String>,
    }
    let status = response.status();
    let body = response
        .into_body()
        .into_with_config()
        .limit(METADATA_LIMIT as u64);
    let Ok(failure) = serde_json::from_reader::<_, RemoteMessage>(BufReader::new(body.reader()))
    else {
        let fallback = status.canonical_reason().unwrap_or("request failed");
        return (status.as_u16(), fallback.to_owned(), None);
    };
    let reason = failure
        .reason
        .and_then(|reason| serde_json::from_value(reason.into()).ok());
    (status.as_u16(), failure.message, reason)
}

fn decode<T: DeserializeOwned>(response: Response<Body>) -> Result<T> {
    Ok(serde_json::from_reader(BufReader::new(
        response.into_body().into_reader(),
    ))?)
}

fn query(fields: &[(&str, Option<&str>)]) -> String {
    use std::fmt::Write;
    let mut output = String::new();
    for (key, value) in fields.iter().filter_map(|(k, v)| v.map(|v| (k, v))) {
        output.push(if output.is_empty() { '?' } else { '&' });
        output.push_str(key);
        output.push('=');
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                output.push(char::from(byte));
            } else {
                let _ = write!(output, "%{byte:02X}");
            }
        }
    }
    output
}

fn folder_url(parent: &FolderPath, recursive: bool) -> String {
    let query = query(&[
        ("folder", Some(parent.as_str())),
        ("recursive", recursive.then_some("true")),
    ]);
    format!("/folders{query}")
}

#[cfg(test)]
mod tests {
    use super::{Body, ConflictReason, Error, Response, remote_error};

    #[test]
    fn tag_edits_retry_only_on_a_complete_bounded_conflict_response() -> crate::Result<()> {
        let limit = super::METADATA_LIMIT;
        for (size, expected) in [
            (limit, Some(ConflictReason::TagsChanged)),
            (limit + 1, None),
        ] {
            let mut bytes = br#"{"message":"changed","reason":"tags_changed"}"#.to_vec();
            bytes.resize(size, b' ');
            let response = Response::builder()
                .status(409)
                .body(Body::builder().data(bytes))
                .map_err(|error| crate::invalid(error.to_string()))?;
            assert_eq!(remote_error(response).conflict_reason(), expected);
        }
        Ok(())
    }

    #[test]
    fn remote_conflict_reasons_preserve_the_server_message_and_status() -> crate::Result<()> {
        for (status, wire, expected) in [
            (409, "path_changed", Some(ConflictReason::PathChanged)),
            (409, "version_changed", Some(ConflictReason::VersionChanged)),
            (409, "tags_changed", Some(ConflictReason::TagsChanged)),
            (409, "container_busy", Some(ConflictReason::ContainerBusy)),
            (409, "target_occupied", Some(ConflictReason::TargetOccupied)),
            (
                409,
                "folder_not_empty",
                Some(ConflictReason::FolderNotEmpty),
            ),
            (409, "future_reason", None),
            (409, "", None),
            (400, "version_changed", None),
            (503, "container_busy", None),
        ] {
            let mut json = serde_json::json!({"code":"conflict", "message":"original detail"});
            if !wire.is_empty() {
                json["reason"] = wire.into();
            }
            let response = Response::builder()
                .status(status)
                .body(Body::builder().data(serde_json::to_vec(&json)?))
                .map_err(|err| crate::invalid(err.to_string()))?;
            let error = remote_error(response);
            assert_eq!(
                (error.status(), error.conflict_reason()),
                (status, expected)
            );
            assert!(error.to_string().contains("original detail"));
            match expected {
                Some(reason) => assert!(error.to_string().contains(&reason.to_string())),
                None => assert!(matches!(error, Error::Remote { .. })),
            }
        }
        Ok(())
    }
}
